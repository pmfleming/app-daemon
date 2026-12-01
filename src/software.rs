//! Shared, user-owned software catalog. Worker observations are evidence, never
//! launch instructions. Desktop identities remain the launcher's exact IDs.
use crate::{catalog::Catalog, settings::SettingsStore};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};
pub(crate) mod store;
#[cfg(test)]
mod tests;

#[derive(Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CatalogParams {
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Release {
    pub version: Option<String>,
    pub source: String,
    pub checked_at: Option<u64>,
    pub attempted_at: Option<u64>,
    pub stale: bool,
    pub error: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Installation {
    pub stale: bool,
    pub scope: String,
    pub package_name: String,
    pub store_path: Option<String>,
    pub declared_version: Option<String>,
    pub active_version: Option<String>,
    pub version_origin: String,
    pub release: Option<Release>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_route: Option<UpdateRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_state: Option<ReleaseState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateRoute {
    Nixos,
    Vendor,
    SelfUpdater,
    Local,
    #[default]
    Unknown,
}
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum ReleaseState {
    Current,
    Newer,
    Different,
    Cached,
    Failed,
    NotChecked,
    Local,
    #[default]
    Unsupported,
}
fn release_state(
    release: Option<&Release>,
    version: Option<&str>,
    route: UpdateRoute,
) -> ReleaseState {
    if route == UpdateRoute::Local {
        return ReleaseState::Local;
    }
    let Some(release) = release else {
        return ReleaseState::Unsupported;
    };
    if release.error.is_some() {
        return ReleaseState::Failed;
    }
    let Some(latest) = release.version.as_deref() else {
        return ReleaseState::NotChecked;
    };
    if release.stale {
        return ReleaseState::Cached;
    }
    if version == Some(latest) {
        return ReleaseState::Current;
    }
    let numeric = |v: &str| {
        let mut parts = v
            .split('.')
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        while parts.last() == Some(&0) {
            parts.pop();
        }
        Some(parts)
    };
    match version
        .and_then(numeric)
        .zip(numeric(latest))
        .map(|(local, remote)| remote.cmp(&local))
    {
        Some(std::cmp::Ordering::Equal) => ReleaseState::Current,
        Some(std::cmp::Ordering::Greater) => ReleaseState::Newer,
        _ => ReleaseState::Different,
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub kind: String,
    pub category: String,
    pub installations: Vec<Installation>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Snapshot {
    pub revision: u64,
    pub observed_at: u64,
    pub inventory_available: bool,
    pub inventory_total: usize,
    pub inventory_included: usize,
    pub error: Option<String>,
    pub entries: Vec<Record>,
}
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Package {
    pub scope: String,
    pub name: String,
    pub version: Option<String>,
    pub release: Option<Release>,
    pub store_path: Option<String>,
    #[serde(default)]
    pub desktop_ids: Vec<String>,
    pub kind: Option<String>,
    pub vendor_tool: Option<String>,
    #[serde(default)]
    pub update_route: UpdateRoute,
    #[serde(default)]
    pub channel: Option<String>,
}
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Inventory {
    pub available: bool,
    pub total: usize,
    pub packages: Vec<Package>,
    pub error: Option<String>,
}
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Observations {
    pub schema_version: u32,
    pub applications: Inventory,
    pub tools: Vec<Value>,
    #[serde(default)]
    pub stale: bool,
}
impl Observations {
    pub(crate) fn mark_unavailable(&mut self, error: String) {
        self.stale = true;
        self.applications.available = false;
        self.applications.error = Some(error);
    }
    #[cfg(test)]
    pub(crate) fn unavailable(error: String) -> Self {
        Self {
            applications: Inventory {
                error: Some(error),
                ..Default::default()
            },
            ..Default::default()
        }
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        let value: Self = serde_json::from_slice(bytes)?;
        ensure!(
            value.schema_version == 1
                && value.applications.packages.len() <= 512
                && value.applications.total <= 4096
                && value.tools.len() <= 5,
            "invalid worker catalog bounds"
        );
        ensure!(
            value
                .applications
                .packages
                .iter()
                .all(|p| !p.name.is_empty()
                    && p.name.len() <= 160
                    && p.scope.len() <= 80
                    && p.desktop_ids.len() <= 32
                    && p.desktop_ids.iter().all(|id| id.len() <= 160)),
            "invalid worker package identity"
        );
        Ok(value)
    }
}

pub(crate) async fn read_worker(path: &Path) -> Result<Observations> {
    use tokio::io::AsyncReadExt;
    ensure!(path.is_absolute(), "worker path must be absolute");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut child = tokio::process::Command::new(path)
            .args(["application-status", "--json"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .context("missing catalog output")?
            .take(2_097_153)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= 2_097_152, "worker catalog exceeds 2 MiB");
        ensure!(
            child.wait().await?.success(),
            "worker application-status unavailable; install matching update-worker"
        );
        Observations::decode(&bytes)
    })
    .await
    .context("worker catalog timed out")?
}

pub(crate) struct Cache {
    /// The reason when the store could not be opened: the catalog is composed
    /// in memory for this run and preference changes are refused.
    store: Result<store::Store, String>,
    pub observations: Observations,
    pub attempted: Option<Instant>,
    pub worker: std::path::PathBuf,
    /// The last snapshot read from or written to the exclusively owned store.
    current: Option<Snapshot>,
}

impl Cache {
    pub(crate) fn new(
        store: store::Store,
        observations: Observations,
        worker: std::path::PathBuf,
    ) -> Self {
        Self {
            store: Ok(store),
            observations,
            attempted: None,
            worker,
            current: None,
        }
    }

    /// An in-memory catalog for a run whose store could not be opened.
    pub(crate) fn degraded(reason: String, worker: std::path::PathBuf) -> Self {
        Self {
            store: Err(reason),
            observations: Observations::default(),
            attempted: None,
            worker,
            current: None,
        }
    }

    /// The durable snapshot for the current composition. An unchanged
    /// composition keeps its recorded observation time and needs no store I/O.
    pub(crate) fn current(
        &mut self,
        catalog: &Catalog,
        settings: &SettingsStore,
    ) -> Result<Snapshot> {
        let mut next = compose(catalog, settings, &self.observations);
        let store = match &mut self.store {
            Ok(store) => store,
            Err(reason) => {
                // Report the degradation through the catalog's existing error.
                next.error = Some(match next.error {
                    Some(error) => format!("{reason}; {error}"),
                    None => reason.clone(),
                });
                return Ok(match &self.current {
                    Some(current) if current.revision == next.revision => current.clone(),
                    _ => self.current.insert(next).clone(),
                });
            }
        };
        if self.current.is_none() {
            self.current = store.snapshot()?;
        }
        match &self.current {
            Some(current) if current.revision == next.revision => Ok(current.clone()),
            _ => {
                store.replace(&next, None, &self.observations)?;
                self.current = Some(next.clone());
                Ok(next)
            }
        }
    }

    /// Persist a settings change together with its composed snapshot. Without
    /// a store the change is refused rather than acknowledged and then lost.
    pub(crate) fn replace(
        &mut self,
        catalog: &Catalog,
        settings: &SettingsStore,
    ) -> Result<Snapshot> {
        let store = self
            .store
            .as_mut()
            .map_err(|reason| anyhow::anyhow!("{reason}; preferences cannot be saved"))?;
        let snapshot = compose(catalog, settings, &self.observations);
        store.replace(&snapshot, Some(settings), &self.observations)?;
        self.current = Some(snapshot.clone());
        Ok(snapshot)
    }
}

impl Package {
    fn installation(&self, observations: &Observations) -> Installation {
        let tool = self
            .vendor_tool
            .as_deref()
            .and_then(|id| observations.tools.iter().find(|t| t["tool"] == id));
        let active = tool
            .and_then(|t| t["installed_version"].as_str())
            .map(str::to_owned);
        let release = tool
            .and_then(tool_release)
            .or_else(|| self.release.clone())
            .map(|mut release| {
                release.stale |= observations.stale;
                release
            });
        let update_route = self.route();
        let release_state = release_state(
            release.as_ref(),
            active.as_deref().or(self.version.as_deref()),
            update_route,
        );
        Installation {
            stale: observations.stale,
            scope: self.scope.clone(),
            package_name: self.name.clone(),
            store_path: self.store_path.clone(),
            declared_version: self.version.clone(),
            version_origin: if active.is_some() {
                "active-profile"
            } else {
                "generation"
            }
            .into(),
            active_version: active,
            release,
            update_route: Some(update_route),
            release_state: Some(release_state),
            channel: self.channel.clone(),
        }
    }

    fn route(&self) -> UpdateRoute {
        if self.vendor_tool.is_some() {
            UpdateRoute::Vendor
        } else if self.kind.as_deref() == Some("local-helper") {
            UpdateRoute::Local
        } else if self.update_route != UpdateRoute::Unknown {
            self.update_route
        } else if self.store_path.is_some() {
            UpdateRoute::Nixos
        } else {
            UpdateRoute::Unknown
        }
    }

    /// The catalog records this package belongs to: an explicit reviewed
    /// desktop ID, or the exact store output owning the desktop file. Never
    /// infer identity from display names.
    fn owns(&self, id: &str, owner: Option<&String>) -> bool {
        self.desktop_ids.iter().any(|desktop| desktop == id)
            || self
                .store_path
                .as_ref()
                .is_some_and(|path| owner == Some(path))
    }

    fn fallback_record(&self) -> Record {
        Record {
            id: format!("package:{}", self.name),
            name: self.name.clone(),
            icon: "application-x-executable".into(),
            kind: self.kind.clone().unwrap_or_else(|| "system".into()),
            category: String::new(),
            installations: Vec::new(),
        }
    }
}

/// The latest successful release a vendor tool observed.
fn tool_release(tool: &serde_json::Value) -> Option<Release> {
    let source = tool["latest_release"]["source"].as_str()?;
    let version = tool["latest_version"].as_str()?;
    let checked_at = tool["last_successful_check"].as_u64()?;
    Some(Release {
        version: Some(version.into()),
        source: source.into(),
        checked_at: Some(checked_at),
        attempted_at: tool["last_attempt"].as_u64().or(Some(checked_at)),
        stale: tool["stale"].as_bool().unwrap_or(true),
        // Installation/build failures do not invalidate successful release observations.
        error: None,
    })
}

pub(crate) fn compose(
    catalog: &Catalog,
    settings: &SettingsStore,
    observations: &Observations,
) -> Snapshot {
    let owners: BTreeMap<_, _> = catalog
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry.store_path()))
        .collect();
    let mut records: BTreeMap<String, Record> = catalog
        .entries
        .iter()
        .map(|entry| {
            (
                entry.id.clone(),
                Record {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                    icon: entry.icon.clone(),
                    kind: entry.kind().into(),
                    category: settings.category_for(&entry.id, &entry.categories).into(),
                    installations: Vec::new(),
                },
            )
        })
        .collect();
    for package in &observations.applications.packages {
        let installation = package.installation(observations);
        let mut owned = records.iter_mut().filter(|(id, _)| {
            owners
                .get(id.as_str())
                .is_some_and(|path| package.owns(id, path.as_ref()))
        });
        if let Some((_, first)) = owned.next() {
            // Only additional desktop identities need a copy of the installation.
            for (_, record) in owned {
                record.installations.push(installation.clone());
            }
            first.installations.push(installation);
        } else {
            let record = package.fallback_record();
            records
                .entry(record.id.clone())
                .or_insert(record)
                .installations
                .push(installation);
        }
    }
    let mut entries: Vec<_> = records.into_values().collect();
    for record in &mut entries {
        record.installations.sort_by(|a, b| {
            (
                &a.scope,
                &a.package_name,
                &a.store_path,
                &a.declared_version,
            )
                .cmp(&(
                    &b.scope,
                    &b.package_name,
                    &b.store_path,
                    &b.declared_version,
                ))
        });
        record.installations.dedup();
    }
    entries.sort_by_cached_key(|r| {
        (
            group_rank(&r.kind),
            r.category.clone(),
            r.name.to_lowercase(),
            r.id.clone(),
        )
    });
    let inventory = &observations.applications;
    let revision = crate::metrics::json_revision(crate::metrics::revision(
        &serde_json::to_string(&(
            &entries,
            inventory.available,
            &inventory.error,
            inventory.total,
        ))
        .unwrap_or_default(),
    ));
    Snapshot {
        revision,
        observed_at: crate::history::now_milliseconds() / 1000,
        inventory_available: inventory.available,
        inventory_total: inventory.total,
        inventory_included: inventory.packages.len(),
        error: inventory.error.clone(),
        entries,
    }
}
fn group_rank(kind: &str) -> u8 {
    match kind {
        "desktop-application" => 0,
        "desktop-shortcut" => 1,
        "command-line" => 2,
        "system" => 3,
        _ => 4,
    }
}
