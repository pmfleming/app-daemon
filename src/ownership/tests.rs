use super::{Ownership, Process, process_identity};
use crate::catalog::Catalog;
use anyhow::Context;
use std::collections::HashMap;

fn catalog() -> anyhow::Result<(tempfile::TempDir, Catalog)> {
    let dir = tempfile::tempdir()?;
    for id in ["pocket", "audible", "chrome", "other", "shortcut"] {
        std::fs::write(
            dir.path().join(format!("{id}.desktop")),
            format!(
                "[Desktop Entry]\nType=Application\nName={id}\nExec=true\nX-Shelllist-LaunchOnly={}\n",
                id == "shortcut"
            ),
        )?;
    }
    let catalog = Catalog::from_paths(vec![dir.path().into()]);
    Ok((dir, catalog))
}

fn process(parent: u32, start: u64, cgroup: &str) -> Process {
    Process {
        parent,
        start,
        cgroup: Some(cgroup.into()),
    }
}

/// `None`: unowned; `Some(None)`: a contained conflict; `Some(Some(id))`: owned.
#[track_caller]
fn assert_owner(tracker: &Ownership, identities: &[(u32, u64)], expected: Option<Option<&str>>) {
    let snapshot = tracker.snapshot();
    for &identity in identities {
        assert_eq!(snapshot.target(identity), expected, "{identity:?}");
    }
}

const POCKET: Option<Option<&str>> = Some(Some("pocket.desktop"));
const OTHER: Option<Option<&str>> = Some(Some("other.desktop"));

#[test]
fn ownership_survives_reparenting_but_expires_on_pid_reuse_and_catalog_removal()
-> anyhow::Result<()> {
    let (_dir, mut catalog) = catalog()?;
    let mut tracker = Ownership::default();
    let (pid, start) = process_identity(std::process::id()).context("own process identity")?;
    let (root, child) = (pid + 1, pid + 2);
    let mut processes = HashMap::from([
        (root, process(0, 0, "/app-chrome-10.scope")),
        (pid, process(root, start, "/app-chrome-10.scope")),
    ]);
    tracker.remember("pocket.desktop", [(root, 0)]);
    tracker.reconcile(&catalog, &processes);
    processes.remove(&root);
    processes.insert(pid, process(0, start, "/app-chrome-10.scope"));
    processes.insert(child, process(pid, start + 1, "/app-chrome-10.scope"));
    tracker.reconcile(&catalog, &processes);
    assert_eq!(
        tracker.snapshot().live_target(pid),
        Some(Some("pocket.desktop"))
    );
    assert_owner(&tracker, &[(child, start + 1)], POCKET);
    processes.insert(pid, process(0, start + 2, "/app-chrome-10.scope"));
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(pid, start + 2)], None);
    // A cached claim cannot authorize a different live identity.
    tracker.remember("pocket.desktop", [(pid, start + 2)]);
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(pid, start + 2)], POCKET);
    assert_eq!(tracker.snapshot().live_target(pid), None);
    catalog.entries.retain(|entry| entry.id != "pocket.desktop");
    tracker.reconcile(&catalog, &processes);
    assert_eq!(tracker.snapshot().entries().count(), 0);
    Ok(())
}

#[test]
fn reused_parents_do_not_suppress_retained_roots_and_cycles_terminate() -> anyhow::Result<()> {
    let (_dir, catalog) = catalog()?;
    let mut tracker = Ownership::default();
    let mut processes = HashMap::from([
        (10, process(0, 100, "/unidentified")),
        (11, process(10, 101, "/unidentified")),
    ]);
    tracker.remember("pocket.desktop", [(10, 100)]);
    tracker.reconcile(&catalog, &processes);
    processes.insert(10, process(0, 200, "/unidentified"));
    processes.insert(12, process(11, 102, "/unidentified"));
    tracker.remember("other.desktop", [(10, 200)]);
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(10, 200)], OTHER);
    assert_owner(&tracker, &[(11, 101), (12, 102)], POCKET);
    // Malformed same-start ancestry must not loop or overwrite the explicit anchor.
    processes.insert(13, process(11, 101, "/unidentified"));
    processes.insert(11, process(13, 101, "/unidentified"));
    processes.insert(10, process(13, 200, "/unidentified"));
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(13, 101)], POCKET);
    assert_owner(&tracker, &[(10, 200)], OTHER);
    Ok(())
}

#[test]
fn application_boundaries_override_retained_descendants_and_contain_conflicts() -> anyhow::Result<()>
{
    let (_dir, catalog) = catalog()?;
    let mut tracker = Ownership::default();
    let mut processes = HashMap::from([
        (10, process(1, 100, "/app-chrome-10.scope")),
        (11, process(10, 101, "/app-chrome-10.scope")),
        (12, process(11, 102, "/unidentified")),
        (13, process(12, 103, "/unidentified")),
        (20, process(10, 200, "/app-chrome-10.scope")),
        (21, process(20, 201, "/app-chrome-10.scope")),
        (30, process(1, 300, "/app-shortcut@123.service")),
    ]);
    tracker.remember("pocket.desktop", [(10, 100)]);
    tracker.remember("audible.desktop", [(20, 200)]);
    tracker.remember("shortcut.desktop", [(30, 300)]);
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(13, 103)], POCKET);
    assert_owner(&tracker, &[(21, 201)], Some(Some("audible.desktop")));
    assert_owner(&tracker, &[(30, 300)], None);

    processes.insert(11, process(10, 101, "/app-other@456.service"));
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(11, 101), (12, 102), (13, 103)], None);
    // Reparenting below a newly discovered foreign process is a boundary too.
    processes.insert(40, process(1, 99, "/app-other@456.service"));
    processes.insert(11, process(10, 101, "/app-chrome-10.scope"));
    tracker.reconcile(&catalog, &processes);
    processes.insert(12, process(40, 102, "/unidentified"));
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(12, 102), (13, 103)], None);

    processes.insert(11, process(10, 101, "/app-other@456.service"));
    tracker.remember("other.desktop", [(20, 200)]);
    processes.insert(22, process(21, 202, "/app-chrome-10.scope"));
    tracker.reconcile(&catalog, &processes);
    assert_owner(&tracker, &[(20, 200), (21, 201), (22, 202)], Some(None));
    tracker.remember("other.desktop", [(10, 100)]);
    tracker.reconcile(&catalog, &processes);
    // Conflicts stop at independent units.
    assert_owner(&tracker, &[(11, 101), (12, 102)], None);
    Ok(())
}

#[test]
fn repeated_service_recovery_claims_need_no_reconciliation() {
    let mut tracker = Ownership::default();
    let claim = || vec![("pocket.desktop".to_owned(), (42, 7))];
    assert!(tracker.claim(claim()));
    assert!(!tracker.claim(claim()));
    assert!(tracker.claim(vec![("audible.desktop".to_owned(), (42, 7))]));
}
