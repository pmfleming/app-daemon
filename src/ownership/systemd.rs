//! Bounded recovery from live user-manager services, never ExecMainPID history.
//!
//! One long-lived session-bus connection observes the user manager. A service
//! obtains a new main process only through a start or restart job, so completed
//! `JobRemoved` signals drive targeted recovery of catalog services. A slow full
//! `ListUnits` reconciliation (and one after every (re)connection, resume or
//! catalog change) covers signals lost while disconnected or lagging.
use crate::{
    catalog::Catalog,
    process::{Identity, process_identity},
};
use futures::{StreamExt, stream};
use std::time::Duration;
use zbus::{OwnedObjectPath, proxy::SignalStream};

type Unit = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);
const BUS: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct Tracker {
    connection: zbus::Connection,
    manager: zbus::Proxy<'static>,
}

/// The result of one recovery pass.
#[derive(Debug, Default)]
pub(crate) struct Recovery {
    pub(crate) claims: Vec<(String, Identity)>,
    /// An active catalog service yielded no verified claim (manager timeout,
    /// start-up race, restart during observation): worth an early retry.
    pub(crate) incomplete: bool,
}

impl Tracker {
    /// Connect once. With `jobs`, the manager reports every completed job for
    /// this connection's lifetime; without, callers must poll.
    pub(crate) async fn connect() -> Option<(Self, Option<SignalStream<'static>>)> {
        let connection = zbus::Connection::session().await.ok()?;
        let manager = zbus::proxy::Builder::<zbus::Proxy<'static>>::new(&connection)
            .destination(BUS)
            .path(MANAGER_PATH)
            .interface(MANAGER)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .ok()?;
        // Install the match before subscribing so no completion is missed.
        // Successful completions only; the bus filters out everything else.
        let jobs = manager
            .receive_signal_with_args("JobRemoved", &[(3, "done")])
            .await
            .ok();
        // The manager only emits job signals once a client subscribed; the
        // subscription ends with this connection.
        let subscribed = matches!(
            tokio::time::timeout(RECOVERY_TIMEOUT, manager.call::<_, _, ()>("Subscribe", &()))
                .await,
            Ok(Ok(()))
        );
        let tracker = Self {
            connection,
            manager,
        };
        Some((tracker, jobs.filter(|_| subscribed)))
    }

    /// Claims for every active catalog service. Bounded: a missing or
    /// unresponsive manager must not block ownership; claims already observed
    /// remain valid for their process lifetime during an outage.
    pub(crate) async fn recover_all(&self, catalog: &Catalog) -> Recovery {
        let mut recovery = Recovery::default();
        let complete = tokio::time::timeout(
            RECOVERY_TIMEOUT,
            self.recover_all_inner(catalog, &mut recovery),
        )
        .await;
        recovery.incomplete |= !matches!(complete, Ok(Some(())));
        recovery
    }

    async fn recover_all_inner(&self, catalog: &Catalog, recovery: &mut Recovery) -> Option<()> {
        let units: Vec<Unit> = self.manager.call("ListUnits", &()).await.ok()?;
        let candidates = units.into_iter().filter_map(|unit| {
            if unit.3 != "active" || !unit.0.ends_with(".service") {
                return None;
            }
            Some((catalog.target_for_cgroup(&unit.0)?.to_owned(), unit.6))
        });
        let mut claims = stream::iter(candidates)
            .map(|(target, path)| async move {
                let identity = tokio::time::timeout(
                    Duration::from_millis(250),
                    live_main_process(&self.connection, path),
                )
                .await
                .ok()
                .flatten()?;
                Some((target, identity))
            })
            .buffer_unordered(8);
        while let Some(claim) = claims.next().await {
            match claim {
                Some(claim) => recovery.claims.push(claim),
                None => recovery.incomplete = true,
            }
        }
        Some(())
    }

    /// Recover one completed job, if its unit is a service naming a catalog
    /// target; other jobs need no manager calls at all.
    pub(crate) async fn recover_job(&self, catalog: &Catalog, job: &zbus::Message) -> Recovery {
        let Some(unit) = completed_service(job) else {
            return Recovery::default();
        };
        let Some(target) = catalog.target_for_cgroup(&unit).map(str::to_owned) else {
            return Recovery::default();
        };
        let claim = tokio::time::timeout(RECOVERY_TIMEOUT, async {
            let path: OwnedObjectPath =
                self.manager.call("GetUnit", &(unit.as_str(),)).await.ok()?;
            live_main_process(&self.connection, path).await
        })
        .await
        .ok()
        .flatten();
        Recovery {
            incomplete: claim.is_none(),
            claims: claim
                .map(|identity| (target, identity))
                .into_iter()
                .collect(),
        }
    }
}

/// `JobRemoved(u id, o job, s unit, s result)` for a service unit.
pub(crate) fn completed_service(job: &zbus::Message) -> Option<String> {
    let (_, _, unit, result): (u32, OwnedObjectPath, String, String) =
        job.body().deserialize().ok()?;
    (result == "done" && unit.ends_with(".service")).then_some(unit)
}

async fn live_main_process(
    connection: &zbus::Connection,
    path: OwnedObjectPath,
) -> Option<Identity> {
    let unit = uncached_proxy(connection, &path, "org.freedesktop.systemd1.Unit").await?;
    let service = uncached_proxy(connection, &path, "org.freedesktop.systemd1.Service").await?;
    let invocation = invocation_id(&unit).await?;
    let pid = main_pid(&service).await?;
    let identity = process_identity(pid)?;
    // Never cache or reorder these reads: InvocationID brackets both PID reads
    // and the initial procfs identity, rejecting a restart during observation.
    let current_pid = main_pid(&service).await?;
    let current_invocation = invocation_id(&unit).await?;
    let active: String = unit.get_property("ActiveState").await.ok()?;
    (active == "active"
        && current_pid == pid
        && invocation == current_invocation
        && process_identity(pid) == Some(identity))
    .then_some(identity)
}

async fn invocation_id(unit: &zbus::Proxy<'_>) -> Option<[u8; 16]> {
    let bytes: Vec<u8> = unit.get_property("InvocationID").await.ok()?;
    let invocation = bytes.try_into().ok()?;
    (invocation != [0; 16]).then_some(invocation)
}

async fn main_pid(service: &zbus::Proxy<'_>) -> Option<u32> {
    let pid = service.get_property("MainPID").await.ok()?;
    (pid != 0).then_some(pid)
}

async fn uncached_proxy<'a>(
    connection: &zbus::Connection,
    path: &'a OwnedObjectPath,
    interface: &'static str,
) -> Option<zbus::Proxy<'a>> {
    zbus::proxy::Builder::new(connection)
        .destination(BUS)
        .path(path.as_str())
        .interface(interface)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

#[cfg(test)]
mod tests {
    use super::completed_service;

    fn job(unit: &str, result: &str) -> zbus::Message {
        zbus::Message::signal(super::MANAGER_PATH, super::MANAGER, "JobRemoved")
            .build(&(
                7_u32,
                zbus::ObjectPath::try_from("/org/freedesktop/systemd1/job/7").unwrap(),
                unit,
                result,
            ))
            .unwrap()
    }

    #[test]
    fn only_completed_service_jobs_trigger_recovery() {
        assert_eq!(
            completed_service(&job("app-editor@autostart.service", "done")).as_deref(),
            Some("app-editor@autostart.service")
        );
        assert_eq!(completed_service(&job("app-editor.scope", "done")), None);
        assert_eq!(completed_service(&job("editor.service", "failed")), None);
    }
}
