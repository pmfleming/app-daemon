//! Unreadable persisted state degrades one feature; the launcher still starts.
use super::{ApplicationService, QueryParams, UpdateSettingsParams, open_software_catalog};
use crate::{
    history::{History, HistoryStore},
    model::ResourceUsage,
    software::store::Store,
};
use std::path::{Path, PathBuf};

fn moved_aside(directory: &Path) -> Vec<PathBuf> {
    let mut moved: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains(".unreadable-"))
        .collect();
    moved.sort();
    moved
}

fn disabled_reason(history: &History) -> &str {
    match history {
        History::Disabled(reason) => reason,
        History::Enabled(_) => panic!("history unexpectedly enabled"),
    }
}

#[test]
fn unreadable_history_is_moved_aside_and_only_history_is_disabled() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("history.db");
    // Preexisting empty database.
    std::fs::write(&path, b"")?;
    let mut history = History::open_at(&path);
    let reason = disabled_reason(&history).to_owned();
    assert!(
        reason.contains("preexisting empty history database"),
        "{reason}"
    );
    assert!(reason.contains("moved aside"), "{reason}");
    assert!(!path.exists());
    assert_eq!(moved_aside(directory.path()).len(), 1);
    // Sampling continues without recording; readers learn why.
    history.record_batch(1_000, 1.0, [("app", &ResourceUsage::default())])?;
    history.flush(true)?;
    let error = history
        .query_window("app", None, None, None, 10)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("resource history unavailable")
    );
    assert!(history.energy_totals(0, 1).is_err());
    // The quarantined copy is preserved; the next start uses a pristine path.
    assert!(matches!(History::open_at(&path), History::Enabled(_)));

    // An orphaned WAL is moved together with the main file created beside it.
    let orphan = directory.path().join("orphan.db");
    std::fs::write(crate::store_recovery::sidecar(&orphan, "-wal"), b"wal")?;
    let history = History::open_at(&orphan);
    assert!(disabled_reason(&history).contains("orphaned history database sidecar"));
    assert!(!orphan.exists());
    assert!(!crate::store_recovery::sidecar(&orphan, "-wal").exists());

    // A valid database with another identity is not ours to migrate.
    let foreign = directory.path().join("foreign.db");
    drop(Store::open(&foreign)?);
    let history = History::open_at(&foreign);
    assert!(disabled_reason(&history).contains("identity"));
    assert!(!foreign.exists());
    assert!(crate::store_recovery::sidecar(&foreign, ".lock").exists());
    Ok(())
}

#[test]
fn a_store_owned_by_another_process_is_never_moved_aside() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("history.db");
    let owner = HistoryStore::open(&path)?;
    let history = History::open_at(&path);
    assert!(disabled_reason(&history).contains("already owned"));
    assert!(path.exists());
    let catalog = directory.path().join("catalog.db");
    let held = Store::open(&catalog)?;
    let (cache, _) = open_software_catalog(Ok(catalog.clone()), "/nonexistent".into());
    assert!(catalog.exists());
    assert!(moved_aside(directory.path()).is_empty());
    drop((owner, held, cache));
    assert!(matches!(History::open_at(&path), History::Enabled(_)));
    Ok(())
}

#[tokio::test]
async fn unreadable_catalog_rows_degrade_to_an_in_memory_catalog() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("editor.desktop"),
        "[Desktop Entry]\nType=Application\nName=Editor\nExec=editor\n",
    )?;
    let path = directory.path().join("state/catalog.db");
    let store = Store::open(&path)?;
    store.test_sql("INSERT INTO preferences(id,payload) VALUES ('editor.desktop','not json')")?;
    drop(store);
    let (cache, settings) = open_software_catalog(Ok(path.clone()), "/nonexistent".into());
    assert!(!path.exists());
    assert!(!moved_aside(&directory.path().join("state")).is_empty());
    assert!(settings.for_application("editor.desktop").is_none());
    let service =
        ApplicationService::with_fixture_catalog(crate::catalog::Catalog::from_paths(vec![
            directory.path().into(),
        ]))
        .await;
    *service.software.lock().await = Some(cache);
    // The launcher works; the catalog reports the degradation in its error.
    let page = service
        .query(QueryParams {
            query: String::new(),
            category: String::new(),
            generation: 1,
            limit: 10,
        })
        .await?;
    assert_eq!(page.applications.len(), 1);
    let catalog = service.software_catalog(false).await?;
    let error = catalog.error.unwrap();
    assert!(
        error.contains("software catalog store unavailable"),
        "{error}"
    );
    assert_eq!(catalog.entries.len(), 1);
    // A preference that cannot be stored is refused, not acknowledged and lost.
    let refused = service
        .update_settings(UpdateSettingsParams {
            target_id: "editor.desktop".into(),
            category: Some(Some("text".into())),
            new_workspace: None,
            autostart: None,
        })
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("preferences cannot be saved"));
    service.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn disabled_history_is_reported_through_the_history_error() {
    let service = ApplicationService::build(false);
    *service.history.lock().await = History::Disabled("resource history unavailable: test".into());
    let api = crate::api::ApiService::new(std::sync::Arc::clone(&service));
    for (method, params) in [
        (
            "applications.history",
            serde_json::json!({"target_id": "app"}),
        ),
        (
            "applications.energyOverview",
            serde_json::json!({"since_ms": 0}),
        ),
    ] {
        let reply = api.dispatch_owned(method, params, None).await;
        assert_eq!(reply["error"]["code"], "daemon-unavailable", "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("resource history unavailable")
        );
    }
    service.shutdown().await;
}
