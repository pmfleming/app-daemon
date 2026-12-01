//! Rust-only routing and durable launch receipts. Recovery never starts a process.
use crate::{model::OperationResult, settings::ApplicationSettings};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelllist_daemon_core::{
    AtomicFilePolicy, read_bytes_bounded,
    workspace_wire::{self as wire, Context, Create, LaunchTarget, Lease},
};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

#[derive(Debug)]
struct UnsupportedWorkspaceProtocol;
impl std::fmt::Display for UnsupportedWorkspaceProtocol {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("workspace owner lacks lifecycle protocol")
    }
}
impl std::error::Error for UnsupportedWorkspaceProtocol {}

fn decode_reply(value: Value) -> Result<Value> {
    if value["ok"] == false && value["error"]["code"] == "unsupported-method" {
        return Err(UnsupportedWorkspaceProtocol.into());
    }
    ensure!(
        value["ok"] == true,
        "workspace owner rejected request: {}",
        value["error"]
    );
    value["data"]
        .get("workspace_operation")
        .cloned()
        .context("workspace owner returned malformed lifecycle reply")
}

pub(super) async fn call(method: &str, params: impl Serialize) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let connection = zbus::Connection::session().await?;
        let proxy = zbus::Proxy::new(
            &connection,
            "org.laufan.BarCompositorDaemon",
            "/org/laufan/BarDaemon",
            "org.laufan.BarDaemon2",
        )
        .await?;
        let reply: String = proxy
            .call("Call", &(method, serde_json::to_string(&params)?))
            .await?;
        decode_reply(serde_json::from_str(&reply)?)
    })
    .await
    .context("workspace owner outcome unknown; do not replay effects")?
}

pub(super) async fn capture() -> Result<Option<Context>> {
    let response = match call("workspace.context", json!({})).await {
        Err(error) if error.is::<UnsupportedWorkspaceProtocol>() => return Ok(None),
        result => result?,
    };
    if response["version"] != wire::VERSION {
        return Ok(None);
    }
    Ok(Some(serde_json::from_value(response["context"].clone())?))
}

pub(super) fn destination(
    target: LaunchTarget,
    settings: Option<&ApplicationSettings>,
    context: &Context,
    desktop_action: bool,
) -> Option<i64> {
    match target {
        LaunchTarget::Current => Some(context.workspace_id),
        LaunchTarget::New => None,
        LaunchTarget::Default => {
            if !desktop_action && settings.is_some_and(|s| s.new_workspace) {
                return None;
            }
            Some(
                settings
                    .and_then(|s| s.workspace_id.as_ref())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(context.workspace_id),
            )
        }
    }
}

pub(super) struct Reservation(pub Lease);
impl Drop for Reservation {
    fn drop(&mut self) {
        let lease = self.0.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = call("workspace.lease.release", lease).await;
            });
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    owner: Option<String>,
    request: Value,
    result: OperationResult,
    reservation: Option<Create>,
    receipt: Option<Value>,
    /// Dispatch evidence while a launch may still be starting; dropped once
    /// the launch settles, since recovery never reads it.
    #[serde(default)]
    baseline: Option<Value>,
    /// When the result became terminal; retained for idempotent lookups and
    /// lease recovery for as long as operation status itself.
    #[serde(default)]
    settled_at_ms: Option<u64>,
}

impl Record {
    fn settle(&mut self, now_ms: u64) {
        if settled(&self.result) {
            self.baseline = None;
            self.settled_at_ms.get_or_insert(now_ms);
        }
    }
}

fn settled(result: &OperationResult) -> bool {
    !matches!(result.status.as_str(), "accepted" | "running")
}

/// Settled records stay as long as `RecentResults` keeps operation status:
/// idempotent request keys, owner lookups, and startup lease recovery (for a
/// release reply lost by a crash shortly after settling) all fit inside it.
const SETTLED_RETENTION_MS: u64 = super::operations::RETENTION.as_millis() as u64;
const MAX_RECORDS: usize = 4096;

#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    session: String,
    records: BTreeMap<String, Record>,
}

impl Journal {
    fn read(path: &std::path::Path, session: &str) -> Result<Self> {
        let mut journal: Self = match read_bytes_bounded(path, 16 * 1024 * 1024)? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Self {
                version: 1,
                session: session.into(),
                records: BTreeMap::new(),
            },
        };
        ensure!(
            journal.version == 1
                && journal.session == session
                && journal.records.len() <= MAX_RECORDS,
            "invalid launch journal"
        );
        let now = crate::history::now_milliseconds();
        for record in journal.records.values_mut() {
            if !settled(&record.result) {
                record.result.status = "unknown".into();
                record.result.message = "Daemon restarted; launch outcome may be indeterminate. Inspect windows; do not automatically relaunch.".into();
                record.result.revision += 1;
            }
            // Journals written before retention existed settle on this start.
            record.settle(now);
        }
        Ok(journal)
    }

    fn prune(&mut self, now_ms: u64) {
        self.records.retain(|_, record| {
            record
                .settled_at_ms
                .is_none_or(|at| now_ms.saturating_sub(at) < SETTLED_RETENTION_MS)
        });
    }
}

/// The in-memory journal is authoritative; the file is its durable copy.
/// After a failed write the file may lag behind (or, for an ambiguous atomic
/// replace, be either version), so `dirty` fences further admission: the next
/// admission first rewrites the whole journal and is refused while that still
/// fails. A failed admission is removed from memory again, so no lookup can
/// report an operation that never ran. Unlike a permanent poison flag, one
/// transient write failure (a full runtime directory, an interrupted rename)
/// no longer disables durable launches until the compositor session restarts.
#[derive(Default)]
pub(super) struct LaunchJournal {
    loaded: Option<(PathBuf, Journal)>,
    dirty: bool,
}

impl LaunchJournal {
    fn load(&mut self) -> Result<&mut Journal> {
        let loaded = match self.loaded.take() {
            Some(loaded) => loaded,
            None => {
                let client = shelllist_hyprland::Client::default();
                let session = client
                    .instance_signature()?
                    .context("compositor session required")?
                    .to_owned();
                let root =
                    std::env::var_os("XDG_RUNTIME_DIR").context("runtime directory required")?;
                let path = PathBuf::from(root)
                    .join("app-daemon")
                    .join(format!("launches-{session}.json"));
                let journal = Journal::read(&path, &session)?;
                (path, journal)
            }
        };
        Ok(&mut self.loaded.insert(loaded).1)
    }

    async fn save(&mut self) -> Result<()> {
        // Until this write succeeds the file may not reflect memory.
        self.dirty = true;
        let (path, journal) = self.loaded.as_mut().context("launch journal not loaded")?;
        journal.prune(crate::history::now_milliseconds());
        let bytes = serde_json::to_vec(journal)?;
        ensure!(bytes.len() <= 16 * 1024 * 1024, "launch journal full");
        shelllist_daemon_tokio::write_bytes_atomic_async(
            path.clone(),
            bytes,
            AtomicFilePolicy::PRIVATE,
        )
        .await
        .context("launch journal write failed; it is retried before the next launch")?;
        self.dirty = false;
        Ok(())
    }

    fn mutate(&mut self, id: &str, change: impl FnOnce(&mut Record)) -> Result<()> {
        let record = self
            .load()?
            .records
            .get_mut(id)
            .context("launch not admitted")?;
        change(record);
        record.settle(crate::history::now_milliseconds());
        Ok(())
    }

    pub fn lookup(
        &mut self,
        id: &str,
        owner: Option<&str>,
        request: Option<&Value>,
    ) -> Result<Option<OperationResult>> {
        let Some(record) = self.load()?.records.get(id) else {
            return Ok(None);
        };
        ensure!(
            record.owner.as_deref() == owner,
            "operation belongs to another caller"
        );
        if let Some(request) = request {
            ensure!(
                &record.request == request,
                "request key reused with different parameters"
            );
        }
        Ok(Some(record.result.clone()))
    }

    pub async fn admit(
        &mut self,
        owner: Option<String>,
        request: Value,
        result: OperationResult,
    ) -> Result<()> {
        self.load()?;
        if self.dirty {
            // Never admit a launch on top of state that is not yet durable.
            self.save().await?;
        }
        let journal = self.load()?;
        journal.prune(crate::history::now_milliseconds());
        ensure!(
            journal.records.len() < MAX_RECORDS,
            "launch journal admission limit reached"
        );
        let id = result.id.clone();
        ensure!(
            !journal.records.contains_key(&result.id),
            "duplicate launch operation"
        );
        journal.records.insert(
            result.id.clone(),
            Record {
                owner,
                request,
                result,
                reservation: None,
                receipt: None,
                baseline: None,
                settled_at_ms: None,
            },
        );
        let saved = self.save().await;
        if saved.is_err()
            && let Some((_, journal)) = self.loaded.as_mut()
        {
            // Refused: no later lookup may report it as accepted.
            journal.records.remove(&id);
        }
        saved
    }

    pub async fn reserve(&mut self, id: &str, request: Create) -> Result<()> {
        self.mutate(id, |record| record.reservation = Some(request))?;
        self.save().await
    }

    pub async fn receipt(
        &mut self,
        id: &str,
        receipt: &crate::launch::LaunchReceipt,
    ) -> Result<()> {
        let value = json!({"launch":receipt, "unit":receipt.unit, "roots":receipt.ownership_roots().collect::<Vec<_>>()});
        self.mutate(id, |record| record.receipt = Some(value))?;
        self.save().await
    }

    pub async fn handoff(&mut self, id: &str, baseline: Value) -> Result<()> {
        self.mutate(id, |record| record.baseline = Some(baseline))?;
        self.save().await
    }

    pub async fn update(&mut self, result: &OperationResult) -> Result<()> {
        // Non-launch operations retain their existing in-memory registry.
        let Some((_, journal)) = self.loaded.as_mut() else {
            return Ok(());
        };
        let Some(record) = journal.records.get_mut(&result.id) else {
            return Ok(());
        };
        record.result = result.clone();
        record.settle(crate::history::now_milliseconds());
        self.save().await
    }

    pub async fn recover(&mut self) -> Result<()> {
        let requests: Vec<_> = self
            .load()?
            .records
            .values()
            // A completed launch can also have lost its final release reply.
            // Fresh admissions may race startup recovery; leave those alone.
            .filter(|r| !matches!(r.result.status.as_str(), "accepted" | "running"))
            .filter_map(|r| r.reservation.clone())
            .collect();
        self.save().await?;
        for request in requests {
            if let Ok(value) = call(
                "workspace.operation.get",
                wire::Lookup {
                    session: request.context.session,
                    request_id: request.request_id,
                },
            )
            .await
                && let Some(lease) = value.get("lease")
            {
                let _ = call("workspace.lease.release", lease).await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_unsupported_reply_permits_legacy_compatibility() {
        let unsupported =
            decode_reply(json!({"ok":false,"error":{"code":"unsupported-method"}})).unwrap_err();
        assert!(unsupported.is::<UnsupportedWorkspaceProtocol>());
        for reply in [
            json!({"ok":false,"error":{"code":"outcome-unknown"}}),
            json!({"ok":true,"data":{}}),
        ] {
            assert!(
                !decode_reply(reply)
                    .unwrap_err()
                    .is::<UnsupportedWorkspaceProtocol>()
            );
        }
    }

    fn journal(path: PathBuf) -> LaunchJournal {
        let loaded = Journal::read(&path, "test-session").unwrap();
        LaunchJournal {
            loaded: Some((path, loaded)),
            dirty: false,
        }
    }

    fn accepted() -> OperationResult {
        super::super::action::operation_result(
            "operation-key".into(),
            &super::super::ExecuteParams {
                target_id: "editor".into(),
                action: super::super::ApplicationAction::Launch,
                window_id: None,
                desktop_action_id: None,
                expected_revision: None,
                workspace_id: None,
                launch_target: LaunchTarget::New,
                request_id: Some("key".into()),
            },
            "accepted",
            "accepted".into(),
            None,
        )
    }

    #[tokio::test]
    async fn durable_admission_recovers_unknown_without_replaying_or_writing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("launches.json");
        let request = json!({"launch_target":"new"});
        let mut owner = journal(path.clone());
        owner
            .admit(Some("caller".into()), request.clone(), accepted())
            .await
            .unwrap();
        assert!(
            owner
                .admit(Some("caller".into()), request.clone(), accepted())
                .await
                .is_err()
        );
        let original = std::fs::read(&path).unwrap();
        let mut restarted = journal(path.clone());
        assert_eq!(
            restarted
                .lookup("operation-key", Some("caller"), Some(&request))
                .unwrap()
                .unwrap()
                .status,
            "unknown"
        );
        assert!(
            restarted
                .lookup("operation-key", Some("other"), None)
                .is_err()
        );
        assert!(
            restarted
                .lookup("operation-key", Some("caller"), Some(&json!({})))
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(Journal::read(&path, "other-session").is_err());
        std::fs::write(&path, "broken").unwrap();
        assert!(Journal::read(&path, "test-session").is_err());
    }

    #[tokio::test]
    async fn failed_persistence_fences_admission_until_the_journal_is_written_again() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("launches.json");
        let mut owner = journal(path.clone());
        let mut other = accepted();
        other.id = "operation-other".into();
        owner.admit(None, json!({}), other).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        // An unwritable journal refuses the launch, and forgets the refusal.
        std::fs::create_dir(&path).unwrap();
        assert!(owner.admit(None, json!({}), accepted()).await.is_err());
        assert!(owner.dirty);
        assert!(owner.lookup("operation-key", None, None).unwrap().is_none());
        // While the earlier state is still not durable, nothing is admitted.
        assert!(owner.admit(None, json!({}), accepted()).await.is_err());
        // Once writable again, the next admission first persists every earlier
        // change, then proceeds: no daemon or compositor restart is needed.
        std::fs::remove_dir(&path).unwrap();
        owner.admit(None, json!({}), accepted()).await.unwrap();
        assert!(!owner.dirty);
        let restarted = Journal::read(&path, "test-session").unwrap();
        assert!(restarted.records.contains_key("operation-other"));
        assert!(restarted.records.contains_key("operation-key"));
    }

    #[tokio::test]
    async fn settled_launches_drop_their_baseline_and_expire_with_operation_status() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("launches.json");
        let mut owner = journal(path.clone());
        let mut running = accepted();
        running.id = "operation-running".into();
        owner.admit(None, json!({}), running).await.unwrap();
        owner.admit(None, json!({}), accepted()).await.unwrap();
        owner
            .handoff("operation-key", json!({"windows": ["0x1"]}))
            .await
            .unwrap();
        let mut completed = accepted();
        completed.status = "completed".into();
        owner.update(&completed).await.unwrap();
        let record = &Journal::read(&path, "test-session").unwrap().records["operation-key"];
        assert!(record.baseline.is_none());
        let settled = record.settled_at_ms.unwrap();
        // Status lookups and request keys stay valid for the retention window.
        let journal = &mut owner.loaded.as_mut().unwrap().1;
        journal.prune(settled + SETTLED_RETENTION_MS - 1);
        assert!(journal.records.contains_key("operation-key"));
        journal.prune(settled + SETTLED_RETENTION_MS);
        assert!(!journal.records.contains_key("operation-key"));
        // An unsettled launch is never pruned.
        assert!(journal.records.contains_key("operation-running"));
        journal.prune(u64::MAX);
        assert!(journal.records.contains_key("operation-running"));
        // Journals from before retention existed settle on load, not expire.
        let mut legacy = serde_json::to_value(&*journal).unwrap();
        legacy["records"]["operation-legacy"] = json!({"owner": null, "request": {}, "result": completed, "reservation": null, "receipt": null, "baseline": {"windows": []}});
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let loaded = Journal::read(&path, "test-session").unwrap();
        let record = &loaded.records["operation-legacy"];
        assert!(record.baseline.is_none() && record.settled_at_ms.is_some());
        assert_eq!(loaded.records["operation-running"].result.status, "unknown");
    }
    #[test]
    fn routing_precedence_and_desktop_action_exception() {
        let context = Context {
            session: "s".into(),
            monitor: "m".into(),
            workspace_id: 17,
        };
        let settings = ApplicationSettings {
            category: "code".into(),
            workspace_id: Some("3".into()),
            new_workspace: true,
            category_set: true,
        };
        assert_eq!(
            destination(LaunchTarget::Default, Some(&settings), &context, false),
            None
        );
        assert_eq!(
            destination(LaunchTarget::Default, Some(&settings), &context, true),
            Some(3)
        );
        assert_eq!(
            destination(LaunchTarget::Current, Some(&settings), &context, false),
            Some(17)
        );
        assert_eq!(destination(LaunchTarget::New, None, &context, false), None);
        assert_eq!(
            destination(LaunchTarget::Default, None, &context, false),
            Some(17)
        );
    }
}
