use super::*;
use crate::software::{self, Snapshot};

const SOFTWARE_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
// Ticks and worker runs jitter by milliseconds; never skip a whole period.
const SOFTWARE_REFRESH_SLACK: Duration = Duration::from_secs(5);

/// Whether the periodic tracker should run the worker. `attempted` is when the
/// previous worker run started, so a slow worker cannot push the next run past
/// the following tick; a recent explicit refresh still satisfies a tick.
fn software_refresh_due(attempted: Option<Instant>, now: Instant) -> bool {
    attempted.is_none_or(|started| {
        now.saturating_duration_since(started) + SOFTWARE_REFRESH_SLACK >= SOFTWARE_REFRESH_INTERVAL
    })
}

impl ApplicationService {
    pub async fn software_catalog(&self, refresh: bool) -> anyhow::Result<Snapshot> {
        if refresh {
            // An explicit request may wait for the worker; queries never do.
            self.refresh_software_observations(true).await;
        }
        Ok(self.software_view().await?.0)
    }

    /// Run the update worker without holding catalog, settings or software
    /// locks, so concurrent queries keep using the last observations.
    async fn refresh_software_observations(&self, forced: bool) {
        let _serialized = self.software_refresh.lock().await;
        let worker = {
            let held = self.software.lock().await;
            let Some(cache) = held.as_ref() else {
                return;
            };
            if !forced && !software_refresh_due(cache.attempted, Instant::now()) {
                return;
            }
            cache.worker.clone()
        };
        let started = Instant::now();
        let observed = software::read_worker(&worker).await;
        if let Some(cache) = self.software.lock().await.as_mut() {
            match observed {
                Ok(observations) => cache.observations = observations,
                Err(error) => cache.observations.mark_unavailable(format!("{error:#}")),
            }
            cache.attempted = Some(started);
        }
    }

    /// Compose the catalog from the current observations. No worker run and,
    /// unless the composition changed, no store access.
    pub(super) async fn software_view(
        &self,
    ) -> anyhow::Result<(Snapshot, Arc<Catalog>, Arc<SettingsStore>)> {
        let _settings_update = self.settings_updates.lock().await;
        let catalog = Arc::clone(&*self.catalog.read().await);
        let settings = Arc::clone(&*self.settings.read().await);
        let mut held = Arc::clone(&self.software).lock_owned().await;
        if held.is_none() {
            // Only synthetic services omit persistent storage.
            let snapshot = software::compose(&catalog, &settings, &Default::default());
            return Ok((snapshot, catalog, settings));
        }
        let (snapshot, catalog, settings) = tokio::task::spawn_blocking(move || {
            let cache = held
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("software cache missing"))?;
            let snapshot = cache.current(&catalog, &settings)?;
            Ok::<_, anyhow::Error>((snapshot, catalog, settings))
        })
        .await??;
        let previous = self
            .software_revision
            .swap(snapshot.revision, Ordering::AcqRel);
        if previous != snapshot.revision {
            self.publish_state().await;
        }
        Ok((snapshot, catalog, settings))
    }

    pub(super) async fn persist_software_settings(
        &self,
        settings: Arc<SettingsStore>,
        update: tokio::sync::OwnedMutexGuard<()>,
    ) -> anyhow::Result<()> {
        let mut held = Arc::clone(&self.software).lock_owned().await;
        let catalog = Arc::clone(&*self.catalog.read().await);
        let memory = Arc::clone(&self.settings);
        let revision = Arc::clone(&self.software_revision);
        tokio::task::spawn_blocking(move || {
            let _update = update;
            if let Some(cache) = held.as_mut() {
                let snapshot = cache.replace(&catalog, &settings)?;
                revision.store(snapshot.revision, Ordering::Release);
            }
            // Publish the acknowledged preference in the same non-cancellable
            // task as its commit, before admitting the next category change.
            *memory.blocking_write() = settings;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}

pub(super) async fn track(service: std::sync::Weak<ApplicationService>) {
    let mut interval = time::interval(SOFTWARE_REFRESH_INTERVAL);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Some(service) = service.upgrade() else {
            return;
        };
        // The only periodic worker run; queries compose from its observations.
        service.refresh_software_observations(false).await;
        if let Err(error) = service.software_view().await {
            tracing::warn!(%error, "software catalog refresh failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn launcher_and_catalog_share_durable_category_and_version_records() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("editor.desktop"), "[Desktop Entry]\nType=Application\nName=Editor\nExec=editor\nCategories=Development;\n").unwrap();
        let service =
            ApplicationService::with_fixture_catalog(crate::catalog::Catalog::from_paths(vec![
                directory.path().into(),
            ]))
            .await;
        let observations = serde_json::from_value(serde_json::json!({"schema_version":1,"applications":{"available":true,"total":1,
            "packages":[{"scope":"system","name":"editor","version":"1.2","desktop_ids":["editor.desktop"]}]},"tools":[]})).unwrap();
        let mut cache = software::Cache::new(
            software::store::Store::open(&directory.path().join("db/catalog.db")).unwrap(),
            observations,
            "/nonexistent/worker".into(),
        );
        cache.attempted = Some(Instant::now());
        *service.software.lock().await = Some(cache);
        let query = || QueryParams {
            query: String::new(),
            category: String::new(),
            generation: 1,
            limit: 100,
        };
        let page = service.query(query()).await.unwrap();
        let catalog = service.software_catalog(false).await.unwrap();
        assert_eq!(
            page.applications[0].software.as_ref(),
            Some(&catalog.entries[0])
        );
        service
            .update_settings(super::super::UpdateSettingsParams {
                target_id: "editor.desktop".into(),
                category: Some(Some("text".into())),
                new_workspace: Some(true),
                autostart: None,
            })
            .await
            .unwrap();
        let page = service.query(query()).await.unwrap();
        let catalog = service.software_catalog(false).await.unwrap();
        assert_eq!(page.applications[0].identity.category, "text");
        assert_eq!(
            page.applications[0].software.as_ref(),
            Some(&catalog.entries[0])
        );
        assert_eq!(catalog.entries[0].category, "text");
        assert_eq!(
            catalog.entries[0].installations[0]
                .declared_version
                .as_deref(),
            Some("1.2")
        );
        assert_eq!(service.revision().await, page.revision);
        service.shutdown().await;
    }

    #[test]
    fn periodic_worker_runs_every_tick_despite_its_own_duration() {
        let started = Instant::now();
        assert!(software_refresh_due(None, started));
        // A tick arrives one period after the previous run started, even when
        // that run took seconds; jitter must not skip a whole period.
        for elapsed in [60_000, 59_990, 56_000] {
            assert!(software_refresh_due(
                Some(started),
                started + Duration::from_millis(elapsed)
            ));
        }
        // A recent explicit refresh satisfies the next tick.
        assert!(!software_refresh_due(
            Some(started),
            started + Duration::from_secs(10)
        ));
    }

    #[tokio::test]
    async fn queries_and_catalog_reads_never_run_the_worker() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("editor.desktop"),
            "[Desktop Entry]\nType=Application\nName=Editor\nExec=editor\n",
        )
        .unwrap();
        let service =
            ApplicationService::with_fixture_catalog(crate::catalog::Catalog::from_paths(vec![
                directory.path().into(),
            ]))
            .await;
        // Never attempted: the old query path would have run this worker inline.
        *service.software.lock().await = Some(software::Cache::new(
            software::store::Store::open(&directory.path().join("db/catalog.db")).unwrap(),
            Default::default(),
            directory.path().join("missing-worker"),
        ));
        let query = QueryParams {
            query: String::new(),
            category: String::new(),
            generation: 1,
            limit: 100,
        };
        service.query(query).await.unwrap();
        service.software_catalog(false).await.unwrap();
        {
            let held = service.software.lock().await;
            let cache = held.as_ref().unwrap();
            assert!(cache.attempted.is_none());
            assert!(cache.observations.applications.error.is_none());
        }
        // Only the background tracker (or an explicit refresh) observes the worker.
        service.refresh_software_observations(false).await;
        let held = service.software.lock().await;
        let cache = held.as_ref().unwrap();
        assert!(cache.attempted.is_some());
        assert!(cache.observations.applications.error.is_some());
        drop(held);
        service.shutdown().await;
    }
}
