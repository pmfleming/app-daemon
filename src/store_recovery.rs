//! Degraded start for unreadable persistent stores. A store that cannot be
//! opened is moved aside (never deleted, reset or repaired in place) so the
//! launcher keeps working and the next start begins from a pristine path.
use std::{
    fmt,
    path::{Path, PathBuf},
};

pub(crate) const SIDECARS: [&str; 2] = ["-wal", "-shm"];

pub(crate) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Another live process holds the store's ownership lock. Its files are in
/// use and must never be quarantined; the caller may retry or degrade.
#[derive(Debug)]
pub(crate) struct StoreBusy;

impl fmt::Display for StoreBusy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("store already owned by another process")
    }
}

impl std::error::Error for StoreBusy {}

/// The store's own contents were rejected while this process held its
/// ownership lock, and its files were moved aside.
#[derive(Debug)]
pub(crate) struct Quarantined {
    pub(crate) files: Vec<PathBuf>,
}

impl fmt::Display for Quarantined {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let files = self
            .files
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        write!(formatter, "unreadable store moved aside to {files}")
    }
}

impl std::error::Error for Quarantined {}

/// Rename a store and its WAL sidecars to `<name>.unreadable-<unix-ms>`.
///
/// The caller must hold the store's ownership lock and must already have
/// closed every database handle, so no live process can still be using these
/// files. Renames never replace an existing file. The lock file itself stays:
/// it is the ownership marker, not store contents.
pub(crate) fn quarantine(path: &Path) -> anyhow::Result<Quarantined> {
    let stamp = crate::history::now_milliseconds();
    let mut files = Vec::new();
    for source in
        std::iter::once(path.to_owned()).chain(SIDECARS.map(|suffix| sidecar(path, suffix)))
    {
        match std::fs::symlink_metadata(&source) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        let target = sidecar(&source, &format!(".unreadable-{stamp}"));
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &source,
            rustix::fs::CWD,
            &target,
            rustix::fs::RenameFlags::NOREPLACE,
        )?;
        files.push(target);
    }
    tracing::warn!(files = ?files, "unreadable store moved aside");
    Ok(Quarantined { files })
}

/// A previous instance may still be releasing its stores while it shuts down.
#[cfg(not(test))]
const BUSY_RETRY: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const BUSY_RETRY: std::time::Duration = std::time::Duration::from_millis(300);

/// Open a store, waiting briefly while another process still owns it.
pub(crate) fn retry_busy<T>(open: impl Fn() -> anyhow::Result<T>) -> anyhow::Result<T> {
    let deadline = std::time::Instant::now() + BUSY_RETRY;
    loop {
        match open() {
            Err(error)
                if error.downcast_ref::<StoreBusy>().is_some()
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

/// Content errors are quarantined only while the ownership lock is held.
/// Everything else (lock contention, unsafe ownership or links, a file
/// replaced while opening) leaves the files exactly where they are.
pub(crate) enum OpenFailure {
    Contents(anyhow::Error),
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for OpenFailure {
    fn from(error: E) -> Self {
        Self::Other(error.into())
    }
}

pub(crate) trait ContentsContext<T> {
    /// Mark this failure as a property of the store's contents.
    fn contents(self) -> Result<T, OpenFailure>;
}

impl<T, E: Into<anyhow::Error>> ContentsContext<T> for Result<T, E> {
    fn contents(self) -> Result<T, OpenFailure> {
        self.map_err(|error| OpenFailure::Contents(error.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::{quarantine, sidecar};

    #[test]
    fn quarantine_moves_store_and_sidecars_without_replacing_anything() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("store.db");
        std::fs::write(&path, "main")?;
        std::fs::write(sidecar(&path, "-wal"), "wal")?;
        std::fs::write(sidecar(&path, ".lock"), "")?;
        let moved = quarantine(&path)?;
        assert_eq!(moved.files.len(), 2);
        assert!(!path.exists() && !sidecar(&path, "-wal").exists());
        assert!(
            sidecar(&path, ".lock").exists(),
            "the lock is not store contents"
        );
        assert_eq!(std::fs::read_to_string(&moved.files[0])?, "main");
        let name = moved.files[1].file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("store.db-wal.unreadable-"), "{name}");
        Ok(())
    }
}
