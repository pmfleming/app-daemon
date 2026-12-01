use super::{
    ENERGY_RETENTION_MILLISECONDS, FinishedBuckets, HistoryPage, PendingEnergy,
    RETENTION_MILLISECONDS, ResourceHistoryPoint, aggregate, decode_cursor, encode_cursor, invalid,
    new_cursor_epoch, summary,
};
use anyhow::{Context, Result, ensure};
use std::{collections::HashMap, sync::LazyLock};
use turso::{Value, params};

pub(super) fn timestamp(value: u64) -> Result<i64> {
    value
        .try_into()
        .context("history timestamp exceeds signed 64-bit milliseconds")
}

impl super::database::Database {
    pub(super) async fn apply(
        &mut self,
        finished: FinishedBuckets,
        now: u64,
        force_prune: bool,
    ) -> Result<()> {
        self.store.healthy()?;
        let prune = force_prune
            || self
                .last_prune
                .is_none_or(|last| now < last || now - last >= 60_000);
        if finished.resources.is_empty() && finished.energy.is_empty() && !prune {
            return Ok(());
        }
        self.store.begin().await?;
        let result = async {
            for (id, point) in finished.resources {
                self.insert_resource(&id, point).await?;
            }
            for (id, point) in finished.energy {
                self.add_energy(&id, point).await?;
            }
            if prune {
                self.prune(now).await?;
            }
            #[cfg(test)]
            self.store.inject_write_fault()?;
            Ok(())
        }
        .await;
        self.store.finish(result).await?;
        if prune {
            self.last_prune = Some(now);
        }
        Ok(())
    }

    async fn add_energy(&self, id: &str, point: super::EnergyHistoryPoint) -> Result<()> {
        ensure!(
            point.energy_mwh.is_finite() && point.energy_mwh >= 0.0,
            "invalid energy history value"
        );
        // Labels keep the known value; distinct known values become "mixed".
        static UPSERT: LazyLock<String> = LazyLock::new(|| {
            let merge = |column: &str| {
                format!(
                    "{column}=CASE WHEN energy_points.{column} IN ('','unavailable') THEN excluded.{column} \
                     WHEN excluded.{column} IN ('','unavailable') OR energy_points.{column}=excluded.{column} THEN energy_points.{column} ELSE 'mixed' END"
                )
            };
            format!(
                "INSERT INTO energy_points(target_id,timestamp_ms,energy_mwh,energy_source,energy_confidence) VALUES (?1,?2,?3,?4,?5) \
                 ON CONFLICT(target_id,timestamp_ms) DO UPDATE SET energy_mwh=energy_points.energy_mwh+excluded.energy_mwh, {}, {}",
                merge("energy_source"),
                merge("energy_confidence")
            )
        });
        self.store
            .connection
            .execute(
                UPSERT.as_str(),
                params![
                    id,
                    timestamp(point.timestamp_ms)?,
                    point.energy_mwh,
                    point.energy_source,
                    point.energy_confidence
                ],
            )
            .await?;
        Ok(())
    }

    async fn prune(&self, now: u64) -> Result<()> {
        let connection = &self.store.connection;
        connection
            .execute(
                "DELETE FROM resource_points WHERE timestamp_ms < ?",
                [timestamp(now.saturating_sub(RETENTION_MILLISECONDS))?],
            )
            .await?;
        connection
            .execute(
                "DELETE FROM energy_points WHERE timestamp_ms < ?",
                [timestamp(
                    now.saturating_sub(ENERGY_RETENTION_MILLISECONDS),
                )?],
            )
            .await?;
        connection.execute("DELETE FROM cursor_epochs WHERE NOT EXISTS (SELECT 1 FROM resource_points WHERE resource_points.target_id=cursor_epochs.target_id)", ()).await?;
        Ok(())
    }

    async fn point(&self, id: &str, timestamp_ms: u64) -> Result<Option<ResourceHistoryPoint>> {
        self.store.connection
            .query(
                "SELECT payload,timestamp_ms,start_ms FROM resource_points WHERE target_id=? AND timestamp_ms=?",
                params![id, timestamp(timestamp_ms)?],
            )
            .await?
            .next()
            .await?
            .map(|row| decode_point(&row))
            .transpose()
    }

    async fn insert_resource(&self, id: &str, mut point: ResourceHistoryPoint) -> Result<()> {
        let latest = self
            .first_integer("SELECT timestamp_ms FROM resource_points WHERE target_id=? ORDER BY timestamp_ms DESC LIMIT 1", [id])
            .await?;
        let mut rewrite = latest.is_some_and(|latest| point.timestamp_ms <= latest as u64);
        if let Some(previous) = self
            .point(id, point.timestamp_ms.saturating_sub(point.duration_ms))
            .await?
            && aggregate::adjacent_in_bucket(&previous, &point)
        {
            self.store
                .connection
                .execute(
                    "DELETE FROM resource_points WHERE target_id=? AND timestamp_ms=?",
                    params![id, timestamp(previous.timestamp_ms)?],
                )
                .await?;
            point = aggregate::PendingPoint::merge_finished(&previous, point);
            rewrite = true;
        }
        if let Some(previous) = self.point(id, point.timestamp_ms).await? {
            point = aggregate::PendingPoint::merge_finished(&previous, point);
        }
        point.resources.metric_availability = crate::projection::MetricAvailability::empty();
        // This shape depends only on the fixed schema, never on row values.
        static UPSERT: LazyLock<String> = LazyLock::new(|| {
            let names = summary::sql_column_names();
            let columns = format!(
                "target_id,timestamp_ms,start_ms,payload,energy_confidence,{}",
                names.join(",")
            );
            let placeholders = vec!["?"; 5 + names.len()].join(",");
            let updates = ["start_ms", "payload", "energy_confidence"]
                .into_iter()
                .chain(names.iter().map(String::as_str))
                .map(|name| format!("{name}=excluded.{name}"))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "INSERT INTO resource_points({columns}) VALUES ({placeholders}) ON CONFLICT(target_id,timestamp_ms) DO UPDATE SET {updates}"
            )
        });
        let mut values = vec![
            Value::Text(id.to_owned()),
            Value::Integer(timestamp(point.timestamp_ms)?),
            Value::Integer(timestamp(
                point.timestamp_ms.saturating_sub(point.duration_ms),
            )?),
            Value::Text(serde_json::to_string(&point)?),
        ];
        values.extend(summary::sql_values(&point));
        self.store
            .connection
            .execute(UPSERT.as_str(), values)
            .await?;
        // Rewriting retained points invalidates outstanding cursors.
        let conflict = if rewrite {
            "UPDATE SET epoch=excluded.epoch"
        } else {
            "NOTHING"
        };
        self.store.connection.execute(format!("INSERT INTO cursor_epochs(target_id,epoch) VALUES (?,?) ON CONFLICT(target_id) DO {conflict}"), params![id, new_cursor_epoch()]).await?;
        Ok(())
    }

    pub(super) async fn epoch(&self, id: &str) -> Result<String> {
        Ok(self
            .store
            .connection
            .query("SELECT epoch FROM cursor_epochs WHERE target_id=?", [id])
            .await?
            .next()
            .await?
            .map(|row| row.get::<String>(0))
            .transpose()?
            .unwrap_or_default())
    }

    /// The first column of the first row matching `sql`, if any.
    async fn first_integer(
        &self,
        sql: &str,
        values: impl turso::IntoParams,
    ) -> Result<Option<i64>> {
        self.store
            .connection
            .query(sql, values)
            .await?
            .next()
            .await?
            .map(|row| row.get::<i64>(0))
            .transpose()
            .map_err(Into::into)
    }

    /// Decode a pagination cursor that still names a retained point.
    async fn cursor_position(
        &self,
        id: &str,
        cursor: Option<&str>,
        epoch: &str,
        cutoff: u64,
    ) -> Result<Option<u64>> {
        let Some(after) = cursor
            .map(|cursor| decode_cursor(cursor, id, epoch).map_err(invalid))
            .transpose()?
        else {
            return Ok(None);
        };
        let exists = after >= cutoff
            && self
                .first_integer(
                    "SELECT 1 FROM resource_points WHERE target_id=? AND timestamp_ms=?",
                    params![id, timestamp(after).map_err(invalid)?],
                )
                .await?
                .is_some();
        if !exists {
            return Err(invalid(
                "history cursor expired; restart pagination without a cursor",
            ));
        }
        Ok(Some(after))
    }

    /// The earliest start and latest end of points overlapping the window.
    async fn extent(&self, id: &str, lower: u64, upper: u64) -> Result<(Option<i64>, Option<i64>)> {
        // The primary key seeks by target and endpoint; no other application's rows decode.
        let bounds = "target_id=?1 AND timestamp_ms>=?2 AND (timestamp_ms<=?3 OR start_ms<?3)";
        let first = self.first_integer(&format!("SELECT start_ms FROM resource_points WHERE {bounds} ORDER BY timestamp_ms LIMIT 1"), params![id, timestamp(lower)?, timestamp(upper)?]).await?;
        let last = self.first_integer(&format!("SELECT timestamp_ms FROM resource_points WHERE {bounds} ORDER BY timestamp_ms DESC LIMIT 1"), params![id, timestamp(lower)?, timestamp(upper)?]).await?;
        Ok((first, last))
    }

    pub(super) async fn query_window(
        &self,
        id: &str,
        since: Option<u64>,
        until: Option<u64>,
        cursor: Option<&str>,
        limit: usize,
        now: u64,
    ) -> Result<HistoryPage> {
        self.store.healthy()?;
        let cutoff = now.saturating_sub(RETENTION_MILLISECONDS);
        let epoch = self.epoch(id).await?;
        let after = self.cursor_position(id, cursor, &epoch, cutoff).await?;
        let lower = since.unwrap_or(0).max(cutoff);
        // Bounds and summaries are independent of the page/cursor.
        let upper = until.unwrap_or(i64::MAX as u64);
        let (first, last) = self.extent(id, lower, upper).await?;
        let end = until.unwrap_or_else(|| now.max(last.unwrap_or(0) as u64));
        let start = since.unwrap_or_else(|| first.map_or(end, |value| value as u64));
        let summary =
            summary::sql_summary(&self.store.connection, id, lower, start, end, &epoch).await?;
        let mut page = HistoryPage {
            points: Vec::new(),
            summary,
            has_more: false,
            next_cursor: cursor.map(str::to_owned),
        };
        if after.is_some_and(|after| after >= upper) {
            return Ok(page);
        }
        // Use a range constraint rather than an OR around the cursor so the
        // composite index can seek directly, including deep pagination.
        let page_lower = lower.max(after.map_or(0, |after| after.saturating_add(1)));
        let mut rows = self.store.connection.query("SELECT payload,timestamp_ms,start_ms FROM resource_points WHERE target_id=? AND timestamp_ms>=? AND timestamp_ms<=? ORDER BY timestamp_ms LIMIT ?", params![id, timestamp(page_lower)?, timestamp(upper)?, (limit + 1) as i64]).await?;
        page.points.reserve(limit.min(256));
        while let Some(row) = rows.next().await? {
            if page.points.len() == limit {
                page.has_more = true;
                break;
            }
            page.points.push(summary::normalize(decode_point(&row)?));
        }
        if let Some(point) = page.points.last() {
            page.next_cursor = Some(encode_cursor(id, point.timestamp_ms, &epoch)?);
        }
        Ok(page)
    }

    pub(super) async fn energy_totals(
        &self,
        since: u64,
        until: u64,
        now: u64,
    ) -> Result<HashMap<String, PendingEnergy>> {
        self.store.healthy()?;
        let label = |column: &str| {
            format!(
                "CASE COUNT(DISTINCT CASE WHEN {column} NOT IN ('','unavailable') THEN {column} END) WHEN 0 THEN '' WHEN 1 THEN MIN(CASE WHEN {column} NOT IN ('','unavailable') THEN {column} END) ELSE 'mixed' END"
            )
        };
        let mut rows = self.store.connection.query(format!("SELECT target_id,SUM(energy_mwh),{},{} FROM energy_points WHERE timestamp_ms>=? AND timestamp_ms<=? GROUP BY target_id", label("energy_source"), label("energy_confidence")), params![timestamp(since.max(now.saturating_sub(ENERGY_RETENTION_MILLISECONDS)))?, timestamp(until)?]).await?;
        let mut totals = HashMap::new();
        while let Some(row) = rows.next().await? {
            totals.insert(
                row.get(0)?,
                PendingEnergy {
                    energy_mwh: row.get(1)?,
                    energy_source: row.get(2)?,
                    energy_confidence: row.get(3)?,
                    ..Default::default()
                },
            );
        }
        Ok(totals)
    }
}

fn decode_point(row: &turso::Row) -> Result<ResourceHistoryPoint> {
    let point: ResourceHistoryPoint = serde_json::from_str(&row.get::<String>(0)?)
        .context("invalid resource history row; database was not reset")?;
    ensure!(
        timestamp(point.timestamp_ms)? == row.get::<i64>(1)?
            && timestamp(point.timestamp_ms.saturating_sub(point.duration_ms))?
                == row.get::<i64>(2)?,
        "resource history payload disagrees with its indexed interval; database was not reset"
    );
    Ok(point)
}
