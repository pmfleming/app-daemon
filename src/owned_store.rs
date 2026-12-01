//! A Turso store owned exclusively by this process. Never repair, reset or
//! import an unknown file: a store whose contents are rejected is moved aside
//! while still owned. All writes are atomic; an uncertain outcome fences the
//! store until restart.
use crate::store_recovery::{Quarantined, SIDECARS, StoreBusy, present, quarantine, sidecar};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use turso::Connection;

/// The fixed identity and schema of one kind of store.
pub(crate) struct StoreSpec {
    /// Names the store in diagnostics, e.g. "history database".
    pub(crate) noun: &'static str,
    pub(crate) application_id: i64,
    pub(crate) version: i64,
    pub(crate) cache_kib: u32,
    /// Statements creating a pristine schema.
    pub(crate) schema: String,
    /// `LIMIT 0` queries validating an existing schema without decoding rows.
    pub(crate) probes: Vec<String>,
}

pub(crate) struct OwnedStore {
    pub(crate) connection: Connection,
    _database: turso::Database,
    _file: File,
    // Released only after the database/connection have been dropped.
    ownership: Option<Ownership>,
    path: PathBuf,
    noun: &'static str,
    blocked: bool,
    #[cfg(test)]
    pub(crate) fault: Option<Fault>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Fault {
    Write,
    Commit,
    Rollback,
}

struct Ownership(File);

impl Ownership {
    fn acquire(path: &Path, noun: &str) -> Result<Self> {
        let file = private_file(&sidecar(path, ".lock"), true, false, noun)?;
        file.try_lock()
            .map_err(|error| anyhow::Error::new(error).context(StoreBusy))?;
        Ok(Self(file))
    }
}

impl Drop for Ownership {
    fn drop(&mut self) {
        // Closing alone waits for every duplicated/inherited descriptor. A
        // concurrent fork may retain one until exec even with CLOEXEC set.
        // This field drops after the connection/database, so explicitly release
        // the finished owner's lock before its descriptor is closed.
        let _ = self.0.unlock();
    }
}

/// Content errors are quarantined only while the ownership lock is held.
/// Everything else (lock contention, unsafe ownership or links, a file
/// replaced while opening) leaves the files exactly where they are.
enum OpenFailure {
    Contents(anyhow::Error),
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for OpenFailure {
    fn from(error: E) -> Self {
        Self::Other(error.into())
    }
}

trait ContentsContext<T> {
    /// Mark this failure as a property of the store's contents.
    fn contents(self) -> Result<T, OpenFailure>;
}

impl<T, E: Into<anyhow::Error>> ContentsContext<T> for Result<T, E> {
    fn contents(self) -> Result<T, OpenFailure> {
        self.map_err(|error| OpenFailure::Contents(error.into()))
    }
}

fn private_file(path: &Path, create: bool, exclusive: bool, noun: &str) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .create_new(exclusive)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == rustix::process::geteuid().as_raw() && meta.nlink() == 1,
        "unsafe {noun} file {}",
        path.display()
    );
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn private_directory(path: &Path, noun: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let meta = fs::symlink_metadata(parent)?;
    ensure!(
        meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw(),
        "{noun} directory must be owned by this user and not a symlink"
    );
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Create the store exclusively, or open the existing one; `true` when fresh.
fn claim(path: &Path, noun: &str) -> Result<(File, bool), OpenFailure> {
    let (file, fresh) = match private_file(path, false, true, noun) {
        Ok(file) => (file, true),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
        {
            (private_file(path, false, false, noun)?, false)
        }
        Err(error) => return Err(error.into()),
    };
    if !(fresh || file.metadata()?.len() > 0 || sidecar(path, "-wal").try_exists()?) {
        return Err(anyhow!("preexisting empty {noun}; choose a fresh path")).contents();
    }
    for suffix in SIDECARS {
        let path = sidecar(path, suffix);
        if present(&path)? {
            if fresh {
                return Err(anyhow!("orphaned {noun} sidecar")).contents();
            }
            drop(private_file(&path, false, false, noun)?);
        }
    }
    Ok((file, fresh))
}

impl OwnedStore {
    pub(crate) async fn open(path: &Path, spec: &StoreSpec) -> Result<Self> {
        private_directory(path, spec.noun)?;
        let ownership = Ownership::acquire(path, spec.noun)?;
        match Self::open_owned(path, spec).await {
            Ok(mut store) => {
                store.ownership = Some(ownership);
                Ok(store)
            }
            Err(OpenFailure::Contents(error)) => {
                // Every handle opened above is closed, and this process still
                // holds the ownership lock: nobody can be using these files.
                let quarantined = quarantine(path).with_context(|| {
                    format!(
                        "unreadable {} could not be moved aside: {error:#}",
                        spec.noun
                    )
                })?;
                drop(ownership);
                Err(error.context(quarantined))
            }
            Err(OpenFailure::Other(error)) => Err(error),
        }
    }

    async fn open_owned(path: &Path, spec: &StoreSpec) -> Result<Self, OpenFailure> {
        let noun = spec.noun;
        let (file, fresh) = claim(path, noun)?;
        let database = turso::Builder::new_local(
            path.to_str()
                .with_context(|| format!("non-UTF8 {noun} path"))?,
        )
        .with_io(turso::IoBackend::Syscall)
        .experimental_multiprocess_wal(true)
        .build()
        .await
        .contents()?;
        let held = file.metadata()?;
        let opened = fs::symlink_metadata(path)?;
        if !(opened.is_file() && opened.ino() == held.ino() && opened.dev() == held.dev()) {
            return Err(anyhow!("{noun} changed while opening").into());
        }
        let mut store = Self {
            connection: database.connect().contents()?,
            _database: database,
            _file: file,
            ownership: None,
            path: path.to_owned(),
            noun,
            blocked: false,
            #[cfg(test)]
            fault: None,
        };
        store.initialize(spec, fresh).await.contents()?;
        store.harden_sidecars()?;
        tracing::info!(path = %path.display(), store = noun, engine = "turso", schema_version = spec.version, created = fresh, "store opened");
        Ok(store)
    }

    async fn initialize(&mut self, spec: &StoreSpec, fresh: bool) -> Result<()> {
        self.connection.busy_timeout(Duration::from_secs(5))?;
        self.connection
            .execute_batch(format!(
                "PRAGMA synchronous=FULL; PRAGMA cache_size=-{};",
                spec.cache_kib
            ))
            .await?;
        if fresh {
            self.begin().await?;
            let created = self
                .connection
                .execute_batch(format!(
                    "{} PRAGMA application_id={}; PRAGMA user_version={};",
                    spec.schema, spec.application_id, spec.version
                ))
                .await
                .map_err(Into::into);
            return self.finish(created).await;
        }
        ensure!(
            self.integer("PRAGMA application_id").await? == spec.application_id
                && self.integer("PRAGMA user_version").await? == spec.version,
            "unsupported {} identity/schema",
            self.noun
        );
        for probe in &spec.probes {
            self.connection.query(probe.as_str(), ()).await?;
        }
        Ok(())
    }

    pub(crate) fn healthy(&self) -> Result<()> {
        ensure!(
            !self.blocked,
            "{} fenced after an uncertain write; restart required",
            self.noun
        );
        Ok(())
    }

    pub(crate) async fn integer(&self, sql: &str) -> Result<i64> {
        Ok(self
            .connection
            .query(sql, ())
            .await?
            .next()
            .await?
            .context("missing database scalar")?
            .get(0)?)
    }

    pub(crate) async fn begin(&self) -> Result<()> {
        self.healthy()?;
        self.connection.execute("BEGIN IMMEDIATE", ()).await?;
        Ok(())
    }

    /// Commit a successful transaction body or roll back a failed one. An
    /// ambiguous commit or failed rollback fences the store.
    pub(crate) async fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
        let result = match result {
            Ok(value) => {
                let commit = self.connection.execute("COMMIT", ()).await;
                #[cfg(test)]
                let commit = self.inject(Fault::Commit, "injected ambiguous commit", commit);
                commit.map(|_| value).map_err(|error| {
                    self.blocked = true;
                    error.into()
                })
            }
            Err(error) => Err(error),
        };
        if result.is_err() && !self.connection.is_autocommit().unwrap_or(false) {
            let rollback = self.connection.execute("ROLLBACK", ()).await;
            #[cfg(test)]
            let rollback = self.inject(Fault::Rollback, "injected rollback failure", rollback);
            if rollback.is_err() {
                self.blocked = true;
            }
        }
        if let Err(error) = self.harden_sidecars() {
            self.blocked = true;
            return Err(error).context(format!("{} sidecar protection failed", self.noun));
        }
        result
    }

    #[cfg(test)]
    fn inject(
        &mut self,
        fault: Fault,
        message: &str,
        outcome: turso::Result<u64>,
    ) -> turso::Result<u64> {
        if self.fault != Some(fault) {
            return outcome;
        }
        self.fault = None;
        Err(turso::Error::Error(message.into()))
    }

    /// Fail a transaction body as an injected write or rollback fault requests.
    #[cfg(test)]
    pub(crate) fn inject_write_fault(&mut self) -> Result<()> {
        match self.fault {
            Some(Fault::Write) => self.fault = None,
            Some(Fault::Rollback) => {}
            _ => return Ok(()),
        }
        anyhow::bail!("injected write failure")
    }

    fn harden_sidecars(&self) -> Result<()> {
        for suffix in SIDECARS {
            let path = sidecar(&self.path, suffix);
            if present(&path)? {
                drop(private_file(&path, false, false, self.noun)?);
            }
        }
        Ok(())
    }

    pub(crate) async fn checkpoint(&self) -> Result<()> {
        self.healthy()?;
        let row = self
            .connection
            .query("PRAGMA wal_checkpoint(TRUNCATE)", ())
            .await?
            .next()
            .await?
            .context("missing checkpoint result")?;
        ensure!(
            row.get::<i64>(0)? == 0 && row.get::<i64>(1)? == row.get::<i64>(2)?,
            "{} checkpoint incomplete",
            self.noun
        );
        self.harden_sidecars()
    }

    /// Move this store aside after its rows were rejected. Every handle is
    /// closed first, and the ownership lock is released only afterwards.
    pub(crate) fn quarantine(self) -> Result<Quarantined> {
        let Self {
            connection,
            _database,
            _file,
            ownership,
            path,
            ..
        } = self;
        drop((connection, _database, _file));
        let moved = quarantine(&path);
        drop(ownership);
        moved
    }

    #[cfg(test)]
    pub(crate) fn ownership_lock(&self) -> Option<&File> {
        self.ownership.as_ref().map(|ownership| &ownership.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{OwnedStore, StoreSpec};
    use futures::executor::block_on;

    #[test]
    fn dropping_owner_releases_lock_even_with_an_inherited_descriptor() -> anyhow::Result<()> {
        let spec = StoreSpec {
            noun: "test store",
            application_id: 1,
            version: 1,
            cache_kib: 64,
            schema: "CREATE TABLE t (id INTEGER PRIMARY KEY) STRICT;".into(),
            probes: vec!["SELECT id FROM t LIMIT 0".into()],
        };
        let root = tempfile::tempdir()?;
        let path = root.path().join("store.db");
        let open = || block_on(OwnedStore::open(&path, &spec));
        let owner = open()?;
        // A descriptor duplicated by fork can outlive the parent until exec,
        // including a CLOEXEC descriptor in a concurrent process-spawn window.
        let inherited = owner.ownership_lock().map(std::fs::File::try_clone);
        assert!(open().is_err());
        drop(owner);
        let reopened = open()?;
        assert!(open().is_err());
        drop(inherited);
        assert!(open().is_err());
        drop(reopened);
        Ok(())
    }
}
