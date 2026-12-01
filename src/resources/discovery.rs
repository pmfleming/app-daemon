use super::{
    ProcessIdentity, ResourceSnapshot,
    provider::{ProcessScan, ProcessStat, ResourceProvider},
};
use crate::{
    catalog::Catalog,
    process::{descendants, descendants_where, process_children},
};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};

type Members = HashMap<String, HashSet<u32>>;
type Owners = HashMap<u32, Arc<str>>;

#[derive(Debug, Default)]
pub(super) struct KnownRoots {
    identities: HashMap<String, HashMap<u32, u64>>,
}

struct Targets {
    roots: HashMap<String, Vec<u32>>,
    owners: Owners,
    children: HashMap<u32, Vec<u32>>,
}

impl super::ResourceSampler {
    #[cfg(any(test, feature = "benchmarks"))]
    pub(super) fn sample_for_targets(
        &mut self,
        active_targets: &HashMap<String, Vec<u32>>,
    ) -> ResourceSnapshot {
        self.sample_with(|provider, _| {
            let processes = provider.scan().processes;
            let targets = Targets {
                roots: active_targets.clone(),
                owners: HashMap::new(),
                children: process_children(
                    processes.iter().map(|(&pid, stat)| (pid, stat.parent_pid)),
                ),
            };
            ProcessSample::discover(provider, targets, processes, None)
        })
    }

    #[cfg(test)]
    pub(crate) fn sample_for_applications(
        &mut self,
        windows: &HashMap<String, Vec<u32>>,
        catalog: &Catalog,
        ownership: &crate::ownership::Snapshot,
    ) -> ResourceSnapshot {
        let scan = self.scan();
        self.sample_scanned(windows, catalog, ownership, scan)
    }

    /// One procfs pass, shared with launch ownership reconciliation.
    pub(crate) fn scan(&self) -> ProcessScan {
        self.provider.scan()
    }

    pub(crate) fn sample_scanned(
        &mut self,
        windows: &HashMap<String, Vec<u32>>,
        catalog: &Catalog,
        ownership: &crate::ownership::Snapshot,
        scan: ProcessScan,
    ) -> ResourceSnapshot {
        self.sample_with(|provider, known| {
            let targets = known.discover(&scan, windows, catalog, ownership);
            ProcessSample::discover(provider, targets, scan.processes, Some(catalog))
        })
    }
}

/// Lightweight identity/topology discovery is separate from detailed sampling.
pub(super) struct ProcessSample {
    pub processes: HashMap<u32, ProcessStat>,
    pub active: HashSet<u32>,
    pub identities: HashSet<ProcessIdentity>,
}

impl ProcessSample {
    fn discover(
        provider: &dyn ResourceProvider,
        targets: Targets,
        processes: HashMap<u32, ProcessStat>,
        catalog: Option<&Catalog>,
    ) -> (Self, ResourceSnapshot) {
        let roots = targets
            .roots
            .values()
            .flatten()
            .copied()
            .filter(|pid| *pid > 0)
            .collect::<HashSet<_>>();
        let cgroup_path_by_root = roots
            .iter()
            .filter_map(|&root| {
                let path = provider.process_cgroup(root)?;
                Some((root, targets.cgroup_path(root, &path, catalog)?.to_owned()))
            })
            .collect();
        let cgroup_members_by_path = cgroup_members_for_paths(provider, &cgroup_path_by_root);
        let mut active = descendants(roots, &targets.children);
        active.extend(cgroup_members_by_path.values().flatten());
        active.retain(|pid| processes.contains_key(pid));
        let identities = active
            .iter()
            .filter_map(|&pid| Some((pid, processes.get(&pid)?.start_ticks)))
            .collect();
        let mut snapshot = ResourceSnapshot {
            target_roots: targets.roots,
            target_owners: targets.owners,
            children: targets.children,
            cgroup_path_by_root,
            cgroup_members_by_path,
            ..Default::default()
        };
        snapshot.shared_pids = snapshot.shared_target_pids(&snapshot.target_roots);
        snapshot
            .shared_pids
            .retain(|pid| !snapshot.target_owners.contains_key(pid));
        (
            Self {
                processes,
                active,
                identities,
            },
            snapshot,
        )
    }
}

impl Targets {
    fn cgroup_path<'a>(
        &self,
        root: u32,
        path: &'a str,
        catalog: Option<&Catalog>,
    ) -> Option<&'a str> {
        let Some(catalog) = catalog else {
            return application_cgroup_path(path);
        };
        let (target, path) = catalog.application_cgroup(path)?;
        // A PID match does not authorize charging its launcher's entire cgroup.
        self.roots.get(target)?.contains(&root).then_some(path)
    }
}

fn cgroup_members_for_paths(
    provider: &dyn ResourceProvider,
    paths: &HashMap<u32, String>,
) -> HashMap<String, HashSet<u32>> {
    paths
        .values()
        .collect::<HashSet<_>>()
        .into_iter()
        .filter_map(|path| {
            let members = provider.cgroup_members(path);
            (!members.is_empty()).then(|| (path.clone(), members))
        })
        .collect()
}

fn application_cgroup_path(mut path: &str) -> Option<&str> {
    loop {
        if specific_application_cgroup(path) {
            return Some(path);
        }
        path = path.rsplit_once('/')?.0;
    }
}

fn specific_application_cgroup(path: &str) -> bool {
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    name != "app-daemon.service"
        && (name.ends_with(".scope") || name.ends_with(".service"))
        && (name.starts_with("app-") || name.contains("flatpak") || name.contains("snap."))
}

impl KnownRoots {
    fn discover(
        &mut self,
        scan: &ProcessScan,
        windows: &HashMap<String, Vec<u32>>,
        catalog: &Catalog,
        ownership: &crate::ownership::Snapshot,
    ) -> Targets {
        let processes = &scan.processes;
        let (mut members, mut owners) = scoped_members(scan, catalog);
        apply_ownership(&mut members, &mut owners, processes, ownership);
        self.restore(&mut members, &owners, windows, processes);
        for (id, pids) in windows {
            members.entry(id.clone()).or_default().extend(
                pids.iter()
                    .filter(|pid| processes.contains_key(pid))
                    .copied(),
            );
        }
        members.retain(|id, _| !catalog.by_id(id).is_some_and(|entry| entry.launch_only));
        let children =
            process_children(processes.iter().map(|(&pid, stat)| (pid, stat.parent_pid)));
        inherit_owners(&mut owners, &children);
        let mut roots = HashMap::new();
        for (id, pids) in members {
            // Retain children as PID/start-time identities after their window or
            // parent exits, but never traverse another application's boundary.
            let pids = descendants_where(pids, &children, |pid| {
                owners.get(&pid).is_none_or(|owner| owner.as_ref() == id)
            });
            if pids.is_empty() {
                continue;
            }
            roots.insert(id.clone(), root_pids(&pids, processes));
            self.identities.insert(
                id,
                pids.into_iter()
                    .filter_map(|pid| Some((pid, processes.get(&pid)?.start_ticks)))
                    .collect(),
            );
        }
        Targets {
            roots,
            owners,
            children,
        }
    }

    fn restore(
        &mut self,
        members: &mut Members,
        owners: &Owners,
        windows: &HashMap<String, Vec<u32>>,
        processes: &HashMap<u32, ProcessStat>,
    ) {
        let window_pids = windows.values().flatten().copied().collect::<HashSet<_>>();
        for (id, mut known) in std::mem::take(&mut self.identities) {
            known.retain(|pid, start| {
                let same_process = processes
                    .get(pid)
                    .is_some_and(|process| process.start_ticks == *start);
                let same_owner = owners.get(pid).is_none_or(|owner| owner.as_ref() == id);
                let reassigned = !windows.get(&id).is_some_and(|pids| pids.contains(pid))
                    && window_pids.contains(pid);
                same_process && same_owner && !reassigned
            });
            members.entry(id).or_default().extend(known.into_keys());
        }
    }
}

// Verified ownership follows the process, not the name of a migrated browser scope.
fn apply_ownership(
    members: &mut Members,
    owners: &mut Owners,
    processes: &HashMap<u32, ProcessStat>,
    ownership: &crate::ownership::Snapshot,
) {
    for ((pid, _), target) in ownership.entries().filter(|((pid, start), _)| {
        processes
            .get(pid)
            .is_some_and(|process| process.start_ticks == *start)
    }) {
        if let Some(previous) = owners
            .remove(&pid)
            .and_then(|id| members.get_mut(id.as_ref()))
        {
            previous.remove(&pid);
        }
        owners.insert(pid, target.unwrap_or("ownership-conflict").into());
        if let Some(target) = target {
            members.entry(target.to_owned()).or_default().insert(pid);
        }
    }
}

fn scoped_members(scan: &ProcessScan, catalog: &Catalog) -> (Members, Owners) {
    // Resolve each unique cgroup only once, without cloning its catalog ID.
    let mut groups = HashMap::<&str, Vec<u32>>::new();
    for (pid, path) in scan.owned_cgroups() {
        groups.entry(path).or_default().push(pid);
    }
    let mut members = Members::new();
    let mut owners = Owners::new();
    for (path, pids) in groups {
        if let Some(id) = catalog.target_for_cgroup(path) {
            let owner = Arc::<str>::from(id);
            owners.extend(pids.iter().map(|&pid| (pid, Arc::clone(&owner))));
            members.entry(id.to_owned()).or_default().extend(pids);
        }
    }
    (members, owners)
}

fn root_pids(pids: &HashSet<u32>, processes: &HashMap<u32, ProcessStat>) -> Vec<u32> {
    let mut roots = pids
        .iter()
        .filter(|pid| {
            processes
                .get(pid)
                .is_none_or(|process| !pids.contains(&process.parent_pid))
        })
        .copied()
        .collect::<Vec<_>>();
    if roots.is_empty() {
        roots.extend(pids.iter().min().copied());
    }
    roots.sort_unstable();
    roots
}

/// Propagate definite cgroup ownership to helpers lacking their own observation.
/// Seed all explicit owners first, so nested application boundaries always win.
fn inherit_owners(owners: &mut Owners, children: &HashMap<u32, Vec<u32>>) {
    let mut pending = owners
        .iter()
        .map(|(&pid, owner)| (pid, Arc::clone(owner)))
        .collect::<Vec<_>>();
    while let Some((pid, owner)) = pending.pop() {
        for &child in children.get(&pid).into_iter().flatten() {
            if let Entry::Vacant(entry) = owners.entry(child) {
                entry.insert(Arc::clone(&owner));
                pending.push((child, Arc::clone(&owner)));
            }
        }
    }
}
