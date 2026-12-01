//! Ownership claims for applications running as user-manager services.
use super::ApplicationService;
use crate::ownership::{SystemdRecovery as Recovery, SystemdTracker};
use futures::StreamExt;
use std::{
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{sync::broadcast::error::RecvError, time};

// A service gains a new main process only through a start or restart job, so
// job signals report every new claim; the full pass only repairs signals lost
// to a lagging stream. Without signals (no Subscribe), poll at the background
// sampling rate. Reconnection, resume and catalog changes recover at once.
const SIGNALLED_RECOVERY_INTERVAL: Duration = Duration::from_secs(15 * 60);
const POLLED_RECOVERY_INTERVAL: Duration = Duration::from_secs(60);
// An active catalog service without a verified claim is retried with backoff:
// a start-up race resolves quickly, a permanently PID-less service costs little.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(30);

/// When the next full recovery runs after a pass, and the following backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RecoverySchedule {
    interval: Duration,
    retry: Duration,
}

impl RecoverySchedule {
    pub(super) fn new(signalled: bool) -> Self {
        Self {
            interval: if signalled {
                SIGNALLED_RECOVERY_INTERVAL
            } else {
                POLLED_RECOVERY_INTERVAL
            },
            retry: FIRST_RETRY,
        }
    }

    /// Delay until the next full pass after one that was (in)complete.
    pub(super) fn after(&mut self, incomplete: bool) -> Duration {
        if !incomplete {
            self.retry = FIRST_RETRY;
            return self.interval;
        }
        let delay = self.retry;
        self.retry = (self.retry * 2).min(self.interval);
        delay
    }
}

pub(super) async fn track(service: Weak<ApplicationService>) {
    let Some(initial) = service.upgrade() else {
        return;
    };
    let mut events = Events {
        resumes: initial.resume_events.clone(),
        states: initial.subscribe_state(),
    };
    drop(initial);
    loop {
        if let Some((tracker, jobs)) = SystemdTracker::connect().await {
            if follow(&service, &tracker, jobs, &mut events)
                .await
                .is_none()
            {
                return;
            }
            tracing::warn!("systemd user manager connection lost; reconnecting");
        }
        time::sleep(RECONNECT_INTERVAL).await;
        if service.strong_count() == 0 {
            return;
        }
    }
}

struct Events {
    resumes: tokio::sync::watch::Receiver<u64>,
    states: tokio::sync::broadcast::Receiver<super::StateRevision>,
}

/// The user-manager connection was lost; reconnect.
struct Disconnected;

/// Claim services over one user-manager connection until it is lost, or
/// `None` once the service has stopped.
async fn follow(
    service: &Weak<ApplicationService>,
    tracker: &SystemdTracker,
    jobs: Option<zbus::proxy::SignalStream<'static>>,
    events: &mut Events,
) -> Option<Disconnected> {
    let mut schedule = RecoverySchedule::new(jobs.is_some());
    let mut jobs = jobs.map(|jobs| jobs.fuse());
    let mut catalog_revision = None;
    let mut next_full = time::Instant::now();
    loop {
        if time::Instant::now() >= next_full {
            let service = service.upgrade()?;
            let catalog = Arc::clone(&*service.catalog.read().await);
            catalog_revision = Some(catalog.revision);
            let recovery = tracker.recover_all(&catalog).await;
            next_full = time::Instant::now() + schedule.after(recovery.incomplete);
            service.claim_services(recovery.claims).await;
        }
        tokio::select! {
            job = next_job(&mut jobs) => {
                // A closed stream means the bus connection is gone.
                let Some(job) = job else { return Some(Disconnected) };
                let service = service.upgrade()?;
                let catalog = Arc::clone(&*service.catalog.read().await);
                let Recovery { claims, incomplete } = tracker.recover_job(&catalog, &job).await;
                if incomplete {
                    next_full = next_full.min(time::Instant::now() + FIRST_RETRY);
                }
                service.claim_services(claims).await;
            }
            () = time::sleep_until(next_full) => {}
            _ = events.resumes.changed(), if events.resumes.has_changed().is_ok() => {
                next_full = time::Instant::now();
            }
            state = events.states.recv() => {
                // A catalog change can make a running service eligible.
                if matches!(state, Err(RecvError::Closed)) {
                    return None;
                }
                let current = service.upgrade()?.catalog.read().await.revision;
                if catalog_revision != Some(current) {
                    next_full = time::Instant::now();
                }
            }
        }
    }
}

async fn next_job(
    jobs: &mut Option<futures::stream::Fuse<zbus::proxy::SignalStream<'static>>>,
) -> Option<zbus::Message> {
    match jobs {
        Some(jobs) => jobs.next().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FIRST_RETRY, POLLED_RECOVERY_INTERVAL, RecoverySchedule, SIGNALLED_RECOVERY_INTERVAL,
    };
    use std::time::Duration;

    #[test]
    fn signals_replace_per_sample_listing_and_failures_retry_with_backoff() {
        let mut signalled = RecoverySchedule::new(true);
        assert_eq!(signalled.after(false), SIGNALLED_RECOVERY_INTERVAL);
        assert!(SIGNALLED_RECOVERY_INTERVAL >= Duration::from_secs(600));
        let retries: Vec<_> = (0..12).map(|_| signalled.after(true)).collect();
        assert_eq!(retries[..4], [1, 2, 4, 8].map(Duration::from_secs));
        assert_eq!(*retries.last().unwrap(), SIGNALLED_RECOVERY_INTERVAL);
        assert_eq!(signalled.after(false), SIGNALLED_RECOVERY_INTERVAL);
        assert_eq!(signalled.after(true), FIRST_RETRY);

        let mut polled = RecoverySchedule::new(false);
        assert_eq!(polled.after(false), POLLED_RECOVERY_INTERVAL);
        assert!((0..10).all(|_| polled.after(true) <= POLLED_RECOVERY_INTERVAL));
    }
}
