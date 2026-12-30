use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Battery {
    pub id: String,
    pub status: Option<String>,
    pub power_w: Option<f64>,
    pub power_source: Option<String>,
    pub energy_wh: Option<f64>,
    pub full_wh: Option<f64>,
    pub design_wh: Option<f64>,
    pub capacity_pct: Option<f64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cpu {
    pub total_ticks: Option<u64>,
    pub idle_ticks: Option<u64>,
    pub logical_cpus: usize,
    pub context_switches: Option<u64>,
    pub interrupts: Option<u64>,
    pub idle_state_us: BTreeMap<String, u64>,
    pub cpufreq_khz: BTreeMap<String, u64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub start_ticks: u64,
    pub comm: String,
    pub cpu_ticks: u64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessCoverage {
    pub seen: usize,
    pub read: usize,
    pub failed: usize,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Gpu {
    pub id: String,
    pub driver: Option<String>,
    pub runtime_status: Option<String>,
    pub busy_pct: Option<f64>,
    pub memory_busy_pct: Option<f64>,
    pub power_w: Option<f64>,
    pub power_label: Option<String>,
    pub sclk: Option<String>,
    pub mclk: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DrmClient {
    pub key: String,
    pub driver: String,
    pub owners: Vec<String>,
    pub engines_ns: BTreeMap<String, u64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DrmCoverage {
    pub enabled: bool,
    pub fds_examined: usize,
    pub clients: usize,
    pub failed: usize,
    pub budget_exhausted: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PowerZone {
    pub path: String,
    pub name: String,
    pub energy_uj: u64,
    pub max_energy_range_uj: Option<u64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Backlight {
    pub id: String,
    pub brightness: Option<u64>,
    pub max_brightness: Option<u64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Connector {
    pub id: String,
    pub status: Option<String>,
    pub enabled: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Device {
    pub bus: String,
    pub id: String,
    pub runtime_status: Option<String>,
    pub control: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OutputStats {
    pub output: String,
    pub counters: BTreeMap<String, u64>,
    pub refresh_hz: Option<f64>,
    pub pacing_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_cpu_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gauges: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub states: BTreeMap<String, String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Sample {
    pub elapsed_ms: u64,
    pub collection_ms: u64,
    pub batteries: Vec<Battery>,
    #[serde(default)]
    pub external_online: BTreeMap<String, bool>,
    pub cpu: Cpu,
    pub processes: Vec<Process>,
    pub process_coverage: ProcessCoverage,
    pub gpus: Vec<Gpu>,
    pub drm_clients: Vec<DrmClient>,
    pub drm_coverage: DrmCoverage,
    pub power_zones: Vec<PowerZone>,
    pub backlights: Vec<Backlight>,
    pub connectors: Vec<Connector>,
    pub devices: Vec<Device>,
    pub compositor: Vec<OutputStats>,
    pub compositor_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extended: Option<crate::extended::Telemetry>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    pub schema: u32,
    pub label: String,
    pub started_unix_s: u64,
    pub requested_interval_ms: u64,
    pub power_profile_start: Option<String>,
    pub power_profile_end: Option<String>,
    pub platform_profile: Option<String>,
    pub cutefish_requested: bool,
    pub drm_clients_requested: bool,
    #[serde(default)]
    pub battery_only_requested: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub extended_requested: bool,
    pub samples: Vec<Sample>,
}

fn is_false(value: &bool) -> bool {
    !*value
}
