//! Shared /proc reads and cycle-safe process-tree traversal.
use std::{
    collections::{HashMap, HashSet},
    fs,
};

pub(crate) type Identity = (u32, u64);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Process {
    pub(crate) parent: u32,
    pub(crate) start: u64,
    pub(crate) cgroup: Option<String>,
}

impl Process {
    /// A reused parent PID cannot establish ancestry for an older process.
    pub(crate) fn live_parent<'a>(&self, processes: &'a HashMap<u32, Self>) -> Option<&'a Self> {
        processes
            .get(&self.parent)
            .filter(|parent| parent.start <= self.start)
    }
}

pub(crate) fn process_identity(pid: u32) -> Option<Identity> {
    Some((pid, read_process(pid)?.start))
}

pub(crate) fn read_process(pid: u32) -> Option<Process> {
    parse_process(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

pub(crate) fn parse_process(stat: &str) -> Option<Process> {
    let mut fields = process_stat_fields(stat)?;
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    Some(Process {
        parent: fields.next()?.parse().ok()?,
        start: fields.nth(17)?.parse().ok()?, // starttime, field 22 in proc_pid_stat(5).
        cgroup: None,
    })
}

/// Exclude impossible ancestry edges caused by PID reuse during a procfs scan.
pub(crate) fn live_process_children(processes: &HashMap<u32, Process>) -> HashMap<u32, Vec<u32>> {
    process_children(processes.iter().filter_map(|(&pid, process)| {
        process.live_parent(processes)?;
        Some((pid, process.parent))
    }))
}

pub(crate) fn process_cgroup(pid: u32) -> Option<String> {
    parse_cgroup(&fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?)
}

pub(crate) fn read_processes<T>(parse: impl Fn(&str) -> Option<T>) -> HashMap<u32, T> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return HashMap::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            Some((pid, parse(&stat)?))
        })
        .collect()
}

/// One procfs pass for both launch ownership and resource sampling.
#[derive(Debug)]
pub(crate) struct ScannedProcess<T> {
    pub(crate) stat: T,
    pub(crate) zombie: bool,
    /// Read only for processes owned by this user, like the cgroup itself.
    pub(crate) owned: bool,
    pub(crate) cgroup: Option<String>,
}

/// Scan every process once. Each `/proc/<pid>` directory is opened once and
/// its files are read relative to that handle: a handle to an exited process
/// fails instead of resolving a reused PID, so `stat`, ownership and `cgroup`
/// always describe the same process without re-reading `stat` to verify it.
pub(crate) fn scan_processes<T>(
    parse: impl Fn(&str) -> Option<T>,
) -> HashMap<u32, ScannedProcess<T>> {
    use rustix::fs::{CWD, Mode, OFlags, openat, statat};
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let (Ok(proc), Ok(entries)) = (
        openat(CWD, "/proc", directory, Mode::empty()),
        fs::read_dir("/proc"),
    ) else {
        return HashMap::new();
    };
    let Ok(own) = statat(&proc, "self", rustix::fs::AtFlags::empty()) else {
        return HashMap::new();
    };
    // Reused across all processes: stat/cgroup are small single-record files.
    let mut buffer = Vec::with_capacity(4096);
    let mut processes = HashMap::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(handle) = openat(&proc, name.as_os_str(), directory, Mode::empty()) else {
            continue;
        };
        let Ok(metadata) = rustix::fs::fstat(&handle) else {
            continue;
        };
        if read_at(&handle, "stat", &mut buffer).is_none() {
            continue;
        }
        // comm may contain arbitrary bytes; every field after its final ')' is ASCII.
        let Some(tail) = buffer
            .iter()
            .rposition(|byte| *byte == b')')
            .and_then(|end| std::str::from_utf8(&buffer[end..]).ok())
        else {
            continue;
        };
        let zombie = process_stat_fields(tail)
            .and_then(|mut fields| fields.next())
            .is_some_and(|state| matches!(state, "Z" | "X"));
        let Some(stat) = parse(tail) else {
            continue;
        };
        let owned = metadata.st_uid == own.st_uid;
        let cgroup = owned
            .then(|| read_at(&handle, "cgroup", &mut buffer))
            .flatten()
            .and_then(|()| parse_cgroup(std::str::from_utf8(&buffer).ok()?));
        processes.insert(
            pid,
            ScannedProcess {
                stat,
                zombie,
                owned,
                cgroup,
            },
        );
    }
    processes
}

fn read_at(directory: &impl rustix::fd::AsFd, name: &str, buffer: &mut Vec<u8>) -> Option<()> {
    use rustix::fs::{Mode, OFlags, openat};
    let file = openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .ok()?;
    buffer.clear();
    loop {
        if buffer.capacity() == buffer.len() {
            buffer.reserve(4096);
        }
        let capacity = buffer.capacity() - buffer.len();
        let read = rustix::io::read(&file, rustix::buffer::spare_capacity(buffer)).ok()?;
        // These single-record seq files return their whole record in one read;
        // a short read is therefore the end, saving an extra EOF syscall.
        if read == 0 || read < capacity {
            return Some(());
        }
    }
}

fn parse_cgroup(value: &str) -> Option<String> {
    value
        .lines()
        .find_map(|line| line.strip_prefix("0::").map(str::to_owned))
}

pub(crate) fn process_stat_fields(value: &str) -> Option<std::str::SplitWhitespace<'_>> {
    // comm can contain spaces and parentheses; state follows its final ')'.
    Some(value.rsplit_once(')')?.1.split_whitespace())
}

pub(crate) fn process_children(
    parents: impl IntoIterator<Item = (u32, u32)>,
) -> HashMap<u32, Vec<u32>> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, parent) in parents {
        children.entry(parent).or_default().push(pid);
    }
    children
}

pub(crate) fn descendants(
    roots: impl IntoIterator<Item = u32>,
    children: &HashMap<u32, Vec<u32>>,
) -> HashSet<u32> {
    descendants_where(roots.into_iter().filter(|pid| *pid > 0), children, |_| true)
}

/// Traverse accepted processes only: rejecting a parent also prunes its children.
pub(crate) fn descendants_where(
    roots: impl IntoIterator<Item = u32>,
    children: &HashMap<u32, Vec<u32>>,
    accept: impl Fn(u32) -> bool,
) -> HashSet<u32> {
    let mut pending = roots.into_iter().collect::<Vec<_>>();
    let mut included = HashSet::new();
    while let Some(pid) = pending.pop() {
        if accept(pid) && included.insert(pid) {
            pending.extend(children.get(&pid).into_iter().flatten());
        }
    }
    included
}

#[cfg(test)]
mod tests {
    use super::{parse_process, process_cgroup, read_process, scan_processes};

    #[test]
    fn one_scan_reads_identity_ownership_and_cgroup_and_marks_zombies() {
        let own = std::process::id();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let zombie = child.id();
        // Unreaped, the exited child stays a zombie until wait().
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::fs::read_to_string(format!("/proc/{zombie}/stat")).is_ok_and(|stat| {
            !stat
                .rsplit_once(')')
                .unwrap()
                .1
                .trim_start()
                .starts_with('Z')
        }) {
            assert!(std::time::Instant::now() < deadline, "child did not exit");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let scan = scan_processes(parse_process);
        let raw = scan_processes(|stat| Some(stat.to_owned()));
        let owned = crate::ownership::processes();
        child.wait().unwrap();
        assert!(raw[&zombie].zombie && raw[&zombie].owned);
        let current = &scan[&own];
        assert!(current.owned && !current.zombie);
        assert_eq!(current.cgroup, process_cgroup(own));
        assert_eq!(current.stat.start, read_process(own).unwrap().start);
        // parse_process rejects zombies, so they never enter launch ownership.
        assert!(!scan.contains_key(&zombie));
        assert!(owned.contains_key(&own) && !owned.contains_key(&zombie));
        assert_eq!(owned[&own].cgroup, process_cgroup(own));
        assert!(
            raw.values()
                .all(|process| process.owned || process.cgroup.is_none())
        );
    }
}
