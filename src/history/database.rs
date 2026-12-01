//! The resource history store: one owned Turso database whose rows are never
//! repaired, reset or imported in place.
#[cfg(test)]
pub(super) use crate::owned_store::Fault;
use crate::owned_store::{OwnedStore, StoreSpec};
use anyhow::{Context, Result};
use std::path::Path;

pub(super) struct Database {
    pub(super) store: OwnedStore,
    pub(super) last_prune: Option<u64>,
    #[cfg(test)]
    _temporary: Option<Box<tempfile::TempDir>>,
}

fn spec() -> StoreSpec {
    let metric_columns = super::summary::sql_columns();
    StoreSpec {
        noun: "history database",
        application_id: 0x41504853, // APHS
        version: 1,
        cache_kib: 8192,
        schema: format!("
            CREATE TABLE resource_points (
                target_id TEXT NOT NULL, timestamp_ms INTEGER NOT NULL CHECK(timestamp_ms >= 0),
                start_ms INTEGER NOT NULL CHECK(start_ms >= 0 AND start_ms <= timestamp_ms),
                payload TEXT NOT NULL, energy_confidence INTEGER,
                {metric_columns}, PRIMARY KEY(target_id, timestamp_ms)
            ) STRICT;
            CREATE INDEX resource_retention ON resource_points(timestamp_ms);
            CREATE TABLE energy_points (
                target_id TEXT NOT NULL, timestamp_ms INTEGER NOT NULL CHECK(timestamp_ms >= 0),
                energy_mwh REAL NOT NULL CHECK(energy_mwh >= 0),
                energy_source TEXT NOT NULL, energy_confidence TEXT NOT NULL,
                PRIMARY KEY(target_id, timestamp_ms)
            ) STRICT;
            CREATE INDEX energy_retention ON energy_points(timestamp_ms);
            CREATE TABLE cursor_epochs (target_id TEXT PRIMARY KEY, epoch TEXT NOT NULL) STRICT;
        "),
        probes: vec![
            format!(
                "SELECT target_id,timestamp_ms,start_ms,payload,energy_confidence,{} FROM resource_points LIMIT 0",
                super::summary::sql_column_names().join(",")
            ),
            "SELECT target_id,timestamp_ms,energy_mwh,energy_source,energy_confidence FROM energy_points LIMIT 0".into(),
            "SELECT target_id,epoch FROM cursor_epochs LIMIT 0".into(),
        ],
    }
}

impl Database {
    pub(super) async fn open(path: &Path) -> Result<Self> {
        let store = OwnedStore::open(path, &spec()).await.with_context(|| format!("open application history {}; incompatible/corrupt stores are not reset, repaired or migrated in place", path.display()))?;
        Ok(Self {
            store,
            last_prune: None,
            #[cfg(test)]
            _temporary: None,
        })
    }

    #[cfg(test)]
    pub(super) async fn temporary() -> Result<Self> {
        // Use unique on-disk paths with syscall I/O, never a literal :memory:
        // filename. This also exercises the production WAL/permission policy.
        let directory = tempfile::tempdir()?;
        let mut store = Self::open(&directory.path().join("history.db")).await?;
        store._temporary = Some(Box::new(directory));
        Ok(store)
    }
}
