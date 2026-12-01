use crate::metrics::{rate, rounded};
use serde::{Deserialize, Serialize};

/// CPU, memory, and GPU observations for the current interval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ComputeUsage {
    /// Top-compatible CPU usage: 100% is one fully occupied logical CPU.
    pub cpu_percent: f64,
    /// CPU usage as a percentage of the whole machine, always capped at 100%.
    pub cpu_percent_of_machine: f64,
    /// Best available physical-memory estimate: PSS when readable, RSS otherwise.
    pub memory_bytes: u64,
    pub memory_rss_bytes: u64,
    pub memory_pss_bytes: u64,
    pub memory_private_bytes: u64,
    pub memory_swap_bytes: u64,
    pub memory_cgroup_bytes: u64,
    pub process_count: u64,
    pub thread_count: u64,
    pub major_faults_per_second: f64,
    /// Aggregate DRM engine occupancy; it can exceed 100% across engines.
    pub gpu_percent: f64,
    /// Occupancy of the busiest DRM engine, capped at 100%.
    pub gpu_busy_percent: f64,
    /// Resident GPU memory reported by DRM, falling back to allocated memory.
    pub gpu_memory_bytes: u64,
    pub gpu_memory_resident_bytes: u64,
    pub gpu_memory_allocated_bytes: u64,
}

impl ComputeUsage {
    pub(crate) fn normalize_cpu(&mut self, logical_cpus: usize) {
        let raw_cpu = self.cpu_percent.max(0.0);
        self.cpu_percent = rounded(raw_cpu, 1);
        self.cpu_percent_of_machine =
            rounded((raw_cpu / logical_cpus.max(1) as f64).clamp(0.0, 100.0), 1);
        self.gpu_percent = rounded(self.gpu_percent, 1);
        self.gpu_busy_percent = rounded(self.gpu_busy_percent.clamp(0.0, 100.0), 1);
    }
}

/// Interval I/O and allocated storage footprints, in bytes unless named otherwise.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct StorageUsage {
    /// Physical storage bytes completed during the current interval.
    pub disk_read_bytes: u64,
    pub disk_write_bytes: u64,
    pub disk_read_bytes_per_second: f64,
    pub disk_write_bytes_per_second: f64,
    /// Logical process I/O, including page-cache hits.
    pub logical_read_bytes: u64,
    pub logical_write_bytes: u64,
    pub logical_read_bytes_per_second: f64,
    pub logical_write_bytes_per_second: f64,
    pub read_operations: u64,
    pub write_operations: u64,
    pub read_operations_per_second: f64,
    pub write_operations_per_second: f64,
    pub cancelled_write_bytes: u64,
    /// Allocated size of unique regular files currently held open.
    pub open_file_disk_bytes: u64,
    /// Allocated size of unique open or mapped regular files.
    pub referenced_file_disk_bytes: u64,
    pub referenced_file_temporary_bytes: u64,
    pub referenced_file_permanent_bytes: u64,
    /// Allocated size of identified application-owned data directories.
    pub disk_space_total_bytes: u64,
    pub disk_space_temporary_bytes: u64,
    pub disk_space_permanent_bytes: u64,
}

impl StorageUsage {
    pub(crate) fn with_rates(mut self, seconds: f64) -> Self {
        self.disk_read_bytes_per_second = rate(self.disk_read_bytes as f64, seconds, 1);
        self.disk_write_bytes_per_second = rate(self.disk_write_bytes as f64, seconds, 1);
        self.logical_read_bytes_per_second = rate(self.logical_read_bytes as f64, seconds, 1);
        self.logical_write_bytes_per_second = rate(self.logical_write_bytes as f64, seconds, 1);
        self.read_operations_per_second = rate(self.read_operations as f64, seconds, 1);
        self.write_operations_per_second = rate(self.write_operations as f64, seconds, 1);
        self
    }
}

/// Socket-attributed byte deltas, rates, and connection count.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct NetworkUsage {
    pub network_receive_bytes: u64,
    pub network_transmit_bytes: u64,
    pub network_receive_bytes_per_second: f64,
    pub network_transmit_bytes_per_second: f64,
    pub network_connection_count: u64,
}

impl NetworkUsage {
    pub(crate) fn with_rates(mut self, seconds: f64) -> Self {
        self.network_receive_bytes_per_second = rate(self.network_receive_bytes as f64, seconds, 1);
        self.network_transmit_bytes_per_second =
            rate(self.network_transmit_bytes as f64, seconds, 1);
        self
    }
}

/// Estimated energy attribution together with its source and confidence labels.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct EnergyUsage {
    /// Application-attributed energy. This is only populated for attributable domains.
    pub energy_mwh: f64,
    pub battery_percent: f64,
    /// Estimated application power, retained under the v1-compatible field name.
    pub power_watts: f64,
    pub estimated_app_power_watts: f64,
    pub system_power_watts: f64,
    pub battery_percent_per_hour: f64,
    pub attributed_fraction: f64,
    pub energy_source: String,
    pub energy_confidence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ResourceMeasurement {
    pub sample_interval_ms: u64,
    pub attribution_method: String,
    pub coverage: f64,
    pub memory_source: String,
    pub gpu_available: bool,
    pub storage_available: bool,
    pub referenced_files_available: bool,
    pub disk_space_scope: String,
    pub network_available: bool,
    pub network_bytes_available: bool,
    pub network_connections_available: bool,
    pub resources_shared: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ResourceUsage {
    #[serde(default)]
    pub metric_availability: crate::projection::MetricAvailability,
    #[serde(flatten)]
    pub compute: ComputeUsage,
    #[serde(flatten)]
    pub storage: StorageUsage,
    #[serde(flatten)]
    pub network: NetworkUsage,
    #[serde(flatten)]
    pub energy: EnergyUsage,
    pub measurement: ResourceMeasurement,
}

impl ResourceUsage {
    /// Acquisition starts without a response projection. Unlike public Default,
    /// this constructor does not allocate the unavailable-metric map.
    pub(crate) fn unprojected() -> Self {
        Self {
            metric_availability: crate::projection::MetricAvailability::empty(),
            compute: ComputeUsage::default(),
            storage: StorageUsage::default(),
            network: NetworkUsage::default(),
            energy: EnergyUsage::default(),
            measurement: ResourceMeasurement::default(),
        }
    }

    /// Project only after acquisition metadata and target-specific storage are final.
    pub(crate) fn with_availability(mut self) -> Self {
        self.metric_availability = ResourceAvailability::for_usage(&self).project();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DesktopActionSummary {
    pub id: String,
    pub name: String,
    pub icon: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WindowSummary {
    pub id: String,
    pub title: String,
    pub class: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub focused: bool,
    pub focus_rank: i64,
    #[serde(flatten)]
    pub resources: ResourceUsage,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApplicationIdentity {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub generic_name: String,
    pub comment: String,
    pub icon: String,
    pub keywords: Vec<String>,
    pub categories: Vec<String>,
    /// One of Shelllist's five launcher categories.
    pub category: String,
    /// Preferred Hyprland workspace for newly launched windows.
    pub default_workspace_id: Option<String>,
    #[serde(default)]
    pub new_workspace: bool,
    /// Configured XDG login autostart; null when the entry cannot be read.
    #[serde(default)]
    pub autostart: Option<bool>,
    pub startup_class: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApplicationRuntime {
    pub running: bool,
    pub focused: bool,
    pub running_count: usize,
    #[serde(flatten)]
    pub resources: ResourceUsage,
    pub instances: Vec<WindowSummary>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApplicationSummary {
    pub software: Option<crate::software::Record>,
    #[serde(flatten)]
    pub identity: ApplicationIdentity,
    // Target-scoped action precondition; intentionally distinct from the page revision.
    pub revision: u64,
    #[serde(flatten)]
    pub runtime: ApplicationRuntime,
    pub desktop_actions: Vec<DesktopActionSummary>,
    /// Textual relevance for the active query.
    pub match_score: i64,
    /// The strongest textual match tier, such as `exact-name` or `acronym`.
    pub match_kind: String,
    /// Focus/recency score independent of textual relevance.
    pub runtime_score: i64,
    /// Combined sort score retained for clients that consume a single value.
    pub score: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApplicationPage {
    // Whole-state invalidation token for refreshing cached queries.
    pub revision: u64,
    pub generation: u64,
    pub applications: Vec<ApplicationSummary>,
    pub has_more: bool,
    pub hyprland_available: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ResourcePeaks {
    pub cpu_percent: f64,
    pub cpu_percent_of_machine: f64,
    pub memory_bytes: u64,
    pub gpu_percent: f64,
    pub gpu_busy_percent: f64,
    pub disk_read_bytes_per_second: f64,
    pub disk_write_bytes_per_second: f64,
    pub estimated_app_power_watts: f64,
    pub network_receive_bytes_per_second: f64,
    pub network_transmit_bytes_per_second: f64,
}

impl ResourcePeaks {
    pub(crate) fn for_usage(usage: &ResourceUsage) -> Self {
        Self {
            cpu_percent: usage.compute.cpu_percent,
            cpu_percent_of_machine: usage.compute.cpu_percent_of_machine,
            memory_bytes: usage.compute.memory_bytes,
            gpu_percent: usage.compute.gpu_percent,
            gpu_busy_percent: usage.compute.gpu_busy_percent,
            disk_read_bytes_per_second: usage.storage.disk_read_bytes_per_second,
            disk_write_bytes_per_second: usage.storage.disk_write_bytes_per_second,
            network_receive_bytes_per_second: usage.network.network_receive_bytes_per_second,
            network_transmit_bytes_per_second: usage.network.network_transmit_bytes_per_second,
            estimated_app_power_watts: usage.energy.estimated_app_power_watts,
        }
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        self.memory_bytes = self.memory_bytes.max(other.memory_bytes);
        for (peak, value) in [
            (&mut self.cpu_percent, other.cpu_percent),
            (
                &mut self.cpu_percent_of_machine,
                other.cpu_percent_of_machine,
            ),
            (&mut self.gpu_percent, other.gpu_percent),
            (&mut self.gpu_busy_percent, other.gpu_busy_percent),
            (
                &mut self.disk_read_bytes_per_second,
                other.disk_read_bytes_per_second,
            ),
            (
                &mut self.disk_write_bytes_per_second,
                other.disk_write_bytes_per_second,
            ),
            (
                &mut self.network_receive_bytes_per_second,
                other.network_receive_bytes_per_second,
            ),
            (
                &mut self.network_transmit_bytes_per_second,
                other.network_transmit_bytes_per_second,
            ),
            (
                &mut self.estimated_app_power_watts,
                other.estimated_app_power_watts,
            ),
        ] {
            *peak = peak.max(value);
        }
    }
}

/// A capability is true only when available throughout the observed bucket.
/// Missing metadata in older history files means unknown, not measured zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ResourceAvailability {
    pub cpu: bool,
    pub memory: bool,
    pub gpu: bool,
    pub storage: bool,
    pub referenced_files: bool,
    pub disk_space: bool,
    pub network_bytes: bool,
    pub network_connections: bool,
    pub energy: bool,
}

impl ResourceAvailability {
    pub(crate) fn for_usage(usage: &ResourceUsage) -> Self {
        let measurement = &usage.measurement;
        Self {
            cpu: measurement.coverage > 0.0,
            memory: matches!(measurement.memory_source.as_str(), "pss" | "rss-fallback"),
            gpu: measurement.gpu_available,
            storage: measurement.storage_available,
            referenced_files: measurement.referenced_files_available,
            disk_space: measurement.disk_space_scope == "identified-app-directories",
            network_bytes: measurement.network_bytes_available,
            network_connections: measurement.network_connections_available,
            energy: usage.energy.energy_source == "rapl",
        }
    }

    pub(crate) fn intersect(&mut self, other: &Self) {
        self.cpu &= other.cpu;
        self.memory &= other.memory;
        self.gpu &= other.gpu;
        self.storage &= other.storage;
        self.referenced_files &= other.referenced_files;
        self.disk_space &= other.disk_space;
        self.network_bytes &= other.network_bytes;
        self.network_connections &= other.network_connections;
        self.energy &= other.energy;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct HistoricalResourceUsage {
    // Historical storage keeps only compact flags. Project the map at the API boundary.
    #[serde(
        skip_deserializing,
        skip_serializing_if = "crate::projection::MetricAvailability::is_empty"
    )]
    #[schemars(!skip_serializing_if, default = "crate::projection::MetricAvailability::default")]
    pub metric_availability: crate::projection::MetricAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<ResourceAvailability>,
    #[serde(flatten)]
    pub compute: ComputeUsage,
    #[serde(flatten)]
    pub storage: StorageUsage,
    #[serde(flatten)]
    pub network: NetworkUsage,
    pub energy_mwh: f64,
    pub battery_percent: f64,
    pub average_power_watts: f64,
    pub system_power_watts: f64,
    pub attributed_fraction: f64,
    pub energy_source: String,
    pub energy_confidence: String,
    pub sample_count: u64,
    pub coverage: f64,
    pub peaks: ResourcePeaks,
}

impl Default for HistoricalResourceUsage {
    fn default() -> Self {
        Self {
            metric_availability: crate::projection::MetricAvailability::empty(),
            availability: None,
            compute: ComputeUsage::default(),
            storage: StorageUsage::default(),
            network: NetworkUsage::default(),
            energy_mwh: 0.0,
            battery_percent: 0.0,
            average_power_watts: 0.0,
            system_power_watts: 0.0,
            attributed_fraction: 0.0,
            energy_source: String::new(),
            energy_confidence: String::new(),
            sample_count: 0,
            coverage: 0.0,
            peaks: ResourcePeaks::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ResourceHistoryPoint {
    pub timestamp_ms: u64,
    pub duration_ms: u64,
    #[serde(flatten)]
    pub resources: HistoricalResourceUsage,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApplicationResourceHistory {
    pub target_id: String,
    pub summary: HistorySummary,
    /// Chronological page ordered from oldest to newest.
    pub points: Vec<ResourceHistoryPoint>,
    pub has_more: bool,
    /// Opaque forward-pagination cursor. Pass it back as `cursor` to fetch the next page.
    pub next_cursor: Option<String>,
}

/// Canonical statistics over a selected window, independent of response pagination.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistorySummary {
    #[serde(default)]
    pub energy_confidence: String,
    pub window_start_ms: u64,
    pub window_end_ms: u64,
    pub revision: String,
    pub weighting: String,
    pub metrics: std::collections::BTreeMap<String, MetricSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MetricSummary {
    #[serde(default)]
    pub observed_total: Option<f64>,
    #[serde(default)]
    pub total_unit: Option<String>,
    pub available: bool,
    pub mean: Option<f64>,
    pub peak: Option<f64>,
    pub observed_ms: u64,
    pub coverage: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ApplicationEnergySummary {
    pub energy_label: String,
    pub target_id: String,
    pub name: String,
    pub icon: String,
    pub energy_mwh: f64,
    pub share: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ApplicationEnergyOverview {
    pub total_energy_label: String,
    pub since_ms: u64,
    pub until_ms: u64,
    pub total_energy_mwh: f64,
    pub energy_source: String,
    pub energy_confidence: String,
    pub applications: Vec<ApplicationEnergySummary>,
}

/// Launch handoff and workspace placement have independent outcomes. A
/// completed launch with unavailable/failed placement must never be replayed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkspacePlacement {
    pub workspace_id: String,
    pub status: PlacementStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PlacementStatus {
    Pending,
    Placed,
    Unavailable,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CloseObservation {
    pub targeted_window_ids: Vec<String>,
    pub dispatched_window_ids: Vec<String>,
    pub remaining_window_ids: Vec<String>,
    pub status: String,
    pub dispatch_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OperationResult {
    /// Monotonic within this never-reused operation ID, assigned with cached status.
    /// Each operation has finitely many phases; this is not a transport sequence.
    #[schemars(range(min = 1, max = 9007199254740991_u64))]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<CloseObservation>,
    pub id: String,
    pub action: String,
    pub target_id: String,
    pub status: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<WorkspacePlacement>,
}
