//! Verified launch ownership, independent of a process's current cgroup.
//! No process control, browser heuristics, or persisted PID-only identities.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use crate::{
    catalog::Catalog,
    process::{
        Identity, Process, ScannedProcess, live_process_children, parse_process, process_identity,
        scan_processes,
    },
};

mod systemd;
#[cfg(test)]
mod tests;
pub(crate) use systemd::{Recovery as SystemdRecovery, Tracker as SystemdTracker};

/// Live processes owned by this user, each with the cgroup read from the same
/// process handle as its identity.
pub(crate) fn processes() -> HashMap<u32, Process> {
    owned_processes(scan_processes(parse_process))
}

pub(crate) fn owned_processes(
    scan: impl IntoIterator<Item = (u32, ScannedProcess<Process>)>,
) -> HashMap<u32, Process> {
    scan.into_iter()
        .filter(|(_, process)| process.owned && !process.zombie)
        .map(|(pid, process)| {
            (
                pid,
                Process {
                    cgroup: process.cgroup,
                    ..process.stat
                },
            )
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct Owner {
    // None is conflicting verified evidence: never fall back to a guessed owner.
    target: Option<String>,
    // Only descendants of the verified root can inherit its migrated scope.
    // Sharing that scope alone is not evidence of ownership.
    scope: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    owners: HashMap<Identity, Arc<Owner>>,
}

impl Snapshot {
    pub(crate) fn target(&self, identity: Identity) -> Option<Option<&str>> {
        self.owners
            .get(&identity)
            .map(|owner| owner.target.as_deref())
    }

    pub(crate) fn live_target(&self, pid: u32) -> Option<Option<&str>> {
        self.target(process_identity(pid)?)
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = (Identity, Option<&str>)> {
        self.owners
            .iter()
            .map(|(&identity, owner)| (identity, owner.target.as_deref()))
    }

    pub(crate) fn revision(&self) -> u64 {
        crate::metrics::unordered_revision(self.entries())
    }
}

#[derive(Default)]
pub(crate) struct Ownership {
    anchors: HashMap<Identity, HashSet<String>>,
    snapshot: Arc<Snapshot>,
}

impl Ownership {
    pub(crate) fn remember(
        &mut self,
        target: &str,
        identities: impl IntoIterator<Item = Identity>,
    ) {
        for identity in identities {
            self.anchors
                .entry(identity)
                .or_default()
                .insert(target.to_owned());
        }
    }

    /// Remember recovered service claims; true when any was not yet anchored,
    /// so repeated recovery of the same services needs no reconciliation.
    pub(crate) fn claim(&mut self, claims: impl IntoIterator<Item = (String, Identity)>) -> bool {
        let mut added = false;
        for (target, identity) in claims {
            added |= self.anchors.entry(identity).or_default().insert(target);
        }
        added
    }

    pub(crate) fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshot)
    }

    pub(crate) fn reconcile(
        &mut self,
        catalog: &Catalog,
        processes: &HashMap<u32, Process>,
    ) -> bool {
        let valid =
            |&(pid, start): &Identity| processes.get(&pid).is_some_and(|p| p.start == start);
        let eligible = |target: &str| {
            catalog
                .by_id(target)
                .is_some_and(|entry| !entry.launch_only)
        };
        self.anchors.retain(|identity, targets| {
            targets.retain(|target| eligible(target));
            valid(identity) && !targets.is_empty()
        });
        let mut next = Snapshot::default();
        for (&identity, targets) in &self.anchors {
            next.owners.insert(
                identity,
                Arc::new(Owner {
                    target: targets
                        .iter()
                        .next()
                        .filter(|_| targets.len() == 1)
                        .cloned(),
                    scope: processes[&identity.0].cgroup.as_deref().map(|path| {
                        catalog
                            .application_cgroup(path)
                            .map_or(path, |(_, path)| path)
                            .to_owned()
                    }),
                }),
            );
        }
        // Keep already observed descendants across reparenting, but not a new
        // explicit application boundary, catalog removal, exit or PID reuse.
        for (&identity, owner) in &self.snapshot.owners {
            if valid(&identity)
                && owner.target.as_deref().is_none_or(eligible)
                && can_retain(catalog, processes, &self.anchors, identity, owner)
            {
                next.owners
                    .entry(identity)
                    .or_insert_with(|| Arc::clone(owner));
            }
        }
        next.inherit(catalog, processes, &self.anchors);
        let changed = *self.snapshot != next;
        self.snapshot = Arc::new(next);
        changed
    }
}

impl Snapshot {
    fn inherit(
        &mut self,
        catalog: &Catalog,
        processes: &HashMap<u32, Process>,
        anchors: &HashMap<Identity, HashSet<String>>,
    ) {
        let children = live_process_children(processes);
        // Ancestors before descendants. Explicit anchors always win; retained
        // descendants are refreshed by their live parent, not traversal order.
        let mut pending = VecDeque::from_iter(
            self.owners
                .keys()
                .filter(|identity| {
                    let process = &processes[&identity.0];
                    anchors.contains_key(identity)
                        || self.parent_owner(catalog, process, processes).is_none()
                })
                .map(|id| id.0),
        );
        let mut visited = HashSet::new();
        while let Some(pid) = pending.pop_front() {
            if !visited.insert(pid) {
                continue;
            }
            let identity = (pid, processes[&pid].start);
            let owner = Arc::clone(&self.owners[&identity]);
            let inheriting = children
                .get(&pid)
                .into_iter()
                .flatten()
                .filter_map(|&child| {
                    let process = &processes[&child];
                    let identity = (child, process.start);
                    (!anchors.contains_key(&identity) && accepts(catalog, process, &owner))
                        .then_some(identity)
                });
            for identity in inheriting {
                self.owners
                    .insert(identity, self.inherited_owner(identity, &owner));
                pending.push_back(identity.0);
            }
        }
    }

    fn parent_owner(
        &self,
        catalog: &Catalog,
        process: &Process,
        processes: &HashMap<u32, Process>,
    ) -> Option<&Owner> {
        let parent = process.live_parent(processes)?;
        self.owners
            .get(&(process.parent, parent.start))
            .map(Arc::as_ref)
            .filter(|owner| accepts(catalog, process, owner))
    }

    fn inherited_owner(&self, identity: Identity, owner: &Arc<Owner>) -> Arc<Owner> {
        if self
            .owners
            .get(&identity)
            .is_some_and(|existing| existing.target != owner.target)
        {
            // Conflicting lineage is not a reason to choose a winner.
            Arc::new(Owner {
                target: None,
                scope: owner.scope.clone(),
            })
        } else {
            Arc::clone(owner)
        }
    }
}

fn can_retain(
    catalog: &Catalog,
    processes: &HashMap<u32, Process>,
    anchors: &HashMap<Identity, HashSet<String>>,
    identity: Identity,
    owner: &Owner,
) -> bool {
    let mut pid = identity.0;
    let mut seen = HashSet::new();
    while seen.insert(pid) {
        let Some(process) = processes.get(&pid) else {
            break;
        };
        if let Some(targets) = anchors.get(&(pid, process.start)) {
            return targets.len() == 1
                && owner
                    .target
                    .as_ref()
                    .is_some_and(|target| targets.contains(target));
        }
        if !accepts(catalog, process, owner) {
            return false;
        }
        if process.live_parent(processes).is_none() {
            break;
        }
        pid = process.parent;
    }
    true
}

fn accepts(catalog: &Catalog, process: &Process, owner: &Owner) -> bool {
    process
        .cgroup
        .as_deref()
        .and_then(|path| catalog.application_cgroup(path))
        .is_none_or(|(scoped, path)| {
            Some(scoped) == owner.target.as_deref() || Some(path) == owner.scope.as_deref()
        })
}
