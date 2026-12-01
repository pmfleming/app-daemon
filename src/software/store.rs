//! The software catalog store, owned exclusively by app-daemon. No JSON
//! import, automatic schema upgrade, reset, or second writer.
use super::Snapshot;
use crate::owned_store::{OwnedStore, StoreSpec};
use crate::settings::{ApplicationSettings, SettingsStore};
use crate::store_recovery::Quarantined;
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, path::Path};

pub(crate) struct Store {
    db: OwnedStore,
}

fn spec() -> StoreSpec {
    StoreSpec {
        noun: "catalog",
        application_id: 0x41504341, // APCA
        version: 1,
        cache_kib: 4096,
        schema: "
            CREATE TABLE applications (id TEXT PRIMARY KEY, kind TEXT NOT NULL, category TEXT NOT NULL, sort_name TEXT NOT NULL, payload TEXT NOT NULL) STRICT;
            CREATE INDEX application_groups ON applications(kind,category,sort_name,id);
            CREATE TABLE preferences (id TEXT PRIMARY KEY, payload TEXT NOT NULL) STRICT;
            CREATE TABLE snapshot (id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL) STRICT;
            CREATE TABLE worker_observation (id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL) STRICT;
        "
        .into(),
        probes: [
            "SELECT id,kind,category,sort_name,payload FROM applications LIMIT 0",
            "SELECT id,payload FROM preferences LIMIT 0",
            "SELECT id,payload FROM snapshot LIMIT 0",
            "SELECT id,payload FROM worker_observation LIMIT 0",
        ]
        .map(String::from)
        .into(),
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) fn test_sql(&self, sql: &str) -> Result<()> {
        Ok(futures::executor::block_on(
            self.db.connection.execute_batch(sql),
        )?)
    }
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let db = futures::executor::block_on(OwnedStore::open(path, &spec()))?;
        Ok(Self { db })
    }
    /// Move this store aside after its rows were rejected.
    pub(crate) fn quarantine(self) -> Result<Quarantined> {
        self.db.quarantine()
    }
    pub(crate) fn settings(&self) -> Result<SettingsStore> {
        self.db.healthy()?;
        futures::executor::block_on(async {
            let mut rows = self
                .db
                .connection
                .query("SELECT id,payload FROM preferences", ())
                .await?;
            let mut entries = BTreeMap::new();
            while let Some(row) = rows.next().await? {
                let settings: ApplicationSettings = serde_json::from_str(&row.get::<String>(1)?)?;
                ensure!(
                    settings.category.is_empty()
                        || crate::settings::workspace_for_category(&settings.category).is_some(),
                    "invalid catalog category"
                );
                entries.insert(row.get::<String>(0)?, settings);
            }
            Ok(SettingsStore::from_entries(entries))
        })
    }
    pub(crate) fn snapshot(&self) -> Result<Option<Snapshot>> {
        self.db.healthy()?;
        futures::executor::block_on(async {
            let Some(mut snapshot) = self.singleton::<Snapshot>("snapshot").await? else {
                return Ok(None);
            };
            let mut rows = self.db.connection.query("SELECT payload FROM applications ORDER BY CASE kind WHEN 'desktop-application' THEN 0 WHEN 'desktop-shortcut' THEN 1 WHEN 'command-line' THEN 2 WHEN 'system' THEN 3 ELSE 4 END, category,sort_name,id", ()).await?;
            while let Some(row) = rows.next().await? {
                snapshot
                    .entries
                    .push(serde_json::from_str(&row.get::<String>(0)?)?);
            }
            Ok(Some(snapshot))
        })
    }
    pub(crate) fn observations(&self) -> Result<super::Observations> {
        self.db.healthy()?;
        futures::executor::block_on(self.singleton("worker_observation"))
            .map(Option::unwrap_or_default)
    }
    /// Decode the payload of a single-row table.
    async fn singleton<T: serde::de::DeserializeOwned>(&self, table: &str) -> Result<Option<T>> {
        let sql = format!("SELECT payload FROM {table} WHERE id=1");
        match self.db.connection.query(sql, ()).await?.next().await? {
            Some(row) => Ok(Some(serde_json::from_str(&row.get::<String>(0)?)?)),
            None => Ok(None),
        }
    }
    async fn put_singleton(&self, table: &str, payload: &impl serde::Serialize) -> Result<()> {
        let sql = format!(
            "INSERT INTO {table}(id,payload) VALUES (1,?1) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload"
        );
        self.db
            .connection
            .execute(sql, [serde_json::to_string(payload)?])
            .await?;
        Ok(())
    }
    // Runs while holding an owned mutex in spawn_blocking: cancellation cannot
    // interrupt a transaction or publish an uncommitted category change.
    pub(crate) fn replace(
        &mut self,
        snapshot: &Snapshot,
        settings: Option<&SettingsStore>,
        observations: &super::Observations,
    ) -> Result<()> {
        self.db.healthy()?;
        ensure!(
            snapshot.entries.len() <= 8192,
            "software catalog exceeds 8192 records"
        );
        futures::executor::block_on(async {
            self.db.begin().await?;
            let result = self.write(snapshot, settings, observations).await;
            self.db.finish(result).await
        })
    }
    async fn write(
        &self,
        snapshot: &Snapshot,
        settings: Option<&SettingsStore>,
        observations: &super::Observations,
    ) -> Result<()> {
        let connection = &self.db.connection;
        connection.execute("DELETE FROM applications", ()).await?;
        for record in &snapshot.entries {
            connection.execute("INSERT INTO applications(id,kind,category,sort_name,payload) VALUES (?1,?2,?3,?4,?5)",
                turso::params![record.id.clone(), record.kind.clone(), record.category.clone(), record.name.to_lowercase(), serde_json::to_string(record)?]).await?;
        }
        let metadata = Snapshot {
            entries: Vec::new(),
            error: snapshot.error.clone(),
            ..*snapshot
        };
        self.put_singleton("snapshot", &metadata).await?;
        self.put_singleton("worker_observation", observations)
            .await?;
        let Some(settings) = settings else {
            return Ok(());
        };
        connection.execute("DELETE FROM preferences", ()).await?;
        for (id, preference) in settings.entries() {
            connection
                .execute(
                    "INSERT INTO preferences(id,payload) VALUES (?1,?2)",
                    turso::params![id.clone(), serde_json::to_string(preference)?],
                )
                .await?;
        }
        Ok(())
    }
}
