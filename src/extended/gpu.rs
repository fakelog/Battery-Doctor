use super::Telemetry;
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

const LIMIT: u64 = 4096;
const DEVICE_LIMIT: usize = 128;
const GPU_HWMON_LIMIT: usize = 16;
const CHANNEL_LIMIT: usize = 256;

fn read(path: impl AsRef<Path>) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    Some(String::from_utf8(bytes).ok()?.trim().to_owned())
}
fn unsigned(path: impl AsRef<Path>) -> Option<u64> {
    read(path)?.parse().ok()
}
fn temperature(path: impl AsRef<Path>) -> Option<f64> {
    let value = read(path)?.parse::<i64>().ok()? as f64 / 1000.0;
    (-273.15..=1000.0).contains(&value).then_some(value)
}
fn indexed(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) && rest.parse::<u32>().is_ok()
    })
}
fn name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}
fn entries(path: impl AsRef<Path>, limit: usize) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .take(limit)
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    entries
}
fn device_id(card: &Path, dev: &Path) -> Option<String> {
    let pci = fs::read_link(dev)
        .ok()
        .and_then(|p| name(&p).map(str::to_owned));
    if let Some(id) = pci {
        let bytes = id.as_bytes();
        if bytes.len() == 12
            && bytes[4] == b':'
            && bytes[7] == b':'
            && bytes[10] == b'.'
            && bytes
                .iter()
                .enumerate()
                .all(|(i, b)| matches!(i, 4 | 7 | 10) || b.is_ascii_hexdigit())
            && matches!(bytes[11], b'0'..=b'7')
        {
            return Some(format!("pci_{}", id.replace([':', '.'], "_")));
        }
    }
    Some(name(card)?.to_owned())
}
fn selected_mhz(text: &str) -> Option<f64> {
    let mut marked = text.lines().filter(|line| line.contains('*'));
    let line = marked.next()?.trim().strip_suffix('*')?.trim();
    if marked.next().is_some() {
        return None;
    }
    let (index, rate) = line.split_once(':')?;
    index.trim().parse::<u32>().ok()?;
    let rate: String = rate
        .split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase();
    let mhz = rate.strip_suffix("mhz")?.parse::<f64>().ok()?;
    (mhz.is_finite() && mhz >= 0.0).then_some(mhz)
}
fn link_speed(text: &str) -> Option<f64> {
    let mut words = text.split_whitespace();
    let speed = words.next()?.parse::<f64>().ok()?;
    if words.next()? != "GT/s"
        || words.next().is_some_and(|word| word != "PCIe")
        || words.next().is_some()
    {
        return None;
    }
    (speed.is_finite() && speed > 0.0).then_some(speed)
}
fn sensors_allowed(status: Option<&str>) -> bool {
    // Missing or transitional runtime PM state is not evidence a GPU is awake.
    matches!(status, Some("active" | "unsupported"))
}
fn gauge_u64(out: &mut Telemetry, path: &Path, key: String, unit: &str, divisor: f64) {
    if let Some(value) = unsigned(path) {
        out.gauge(key, value as f64 / divisor, unit);
    }
}
fn hwmon(out: &mut Telemetry, path: &Path, prefix: &str, gpu: bool) {
    for attr in entries(path, CHANNEL_LIMIT) {
        let Some(attr_name) = name(&attr) else {
            continue;
        };
        let Some((channel, field)) = attr_name.split_once('_') else {
            continue;
        };
        if indexed(channel, "temp") && field == "input" {
            if let Some(value) = temperature(&attr) {
                out.gauge(format!("{prefix}.{channel}"), value, "C");
            }
        } else if indexed(channel, "fan") && field == "input" {
            gauge_u64(out, &attr, format!("{prefix}.{channel}"), "rpm", 1.0);
        } else if gpu && indexed(channel, "power") && field == "cap" {
            gauge_u64(out, &attr, format!("{prefix}.{channel}_cap"), "W", 1e6);
        } else if gpu && indexed(channel, "freq") && field == "input" {
            gauge_u64(out, &attr, format!("{prefix}.{channel}"), "MHz", 1e6);
        }
    }
}
fn gpu(out: &mut Telemetry, card: &Path, dev: &Path) {
    let Some(id) = device_id(card, dev) else {
        return;
    };
    let prefix = format!("gpu.{id}");
    let runtime = read(dev.join("power/runtime_status"));
    // PCI device PM residency is already read by the generic power collector.
    // Keep these counters only for DRM devices without a PCI identity.
    if !id.starts_with("pci_")
        && matches!(
            runtime.as_deref(),
            Some("active" | "suspended" | "suspending" | "resuming")
        )
    {
        for field in ["runtime_active_time", "runtime_suspended_time"] {
            if let Some(value) = unsigned(dev.join("power").join(field)) {
                out.counter(format!("{prefix}.{field}"), value, "ms");
            }
        }
    }
    match runtime.as_deref() {
        Some("active") => out.gauge(format!("{prefix}.runtime_active"), 1.0, "bool"),
        Some("suspended") => out.gauge(format!("{prefix}.runtime_active"), 0.0, "bool"),
        _ => (),
    }
    if !sensors_allowed(runtime.as_deref()) {
        return;
    }
    for (file, field) in [
        ("mem_info_vram_used", "vram_used"),
        ("mem_info_vram_total", "vram_total"),
        ("mem_info_gtt_used", "gtt_used"),
        ("mem_info_gtt_total", "gtt_total"),
    ] {
        gauge_u64(out, &dev.join(file), format!("{prefix}.{field}"), "B", 1.0);
    }
    // AMD's star denotes the selected clock level, not an instantaneous frequency sample.
    for (file, field) in [
        ("pp_dpm_sclk", "sclk_selected"),
        ("pp_dpm_mclk", "mclk_selected"),
    ] {
        if let Some(value) = read(dev.join(file)).and_then(|s| selected_mhz(&s)) {
            out.gauge(format!("{prefix}.{field}"), value, "MHz");
        }
    }
    if let Some(value) = read(dev.join("current_link_speed")).and_then(|s| link_speed(&s)) {
        out.gauge(format!("{prefix}.pcie_link_speed"), value, "GT/s");
    }
    if let Some(width) = unsigned(dev.join("current_link_width")).filter(|v| *v > 0 && *v <= 64) {
        out.gauge(format!("{prefix}.pcie_link_width"), width as f64, "lanes");
    }
    for path in entries(dev.join("hwmon"), GPU_HWMON_LIMIT) {
        if let Some(sensor) = name(&path).filter(|s| indexed(s, "hwmon")) {
            hwmon(out, &path, &format!("{prefix}.{sensor}"), true);
        }
    }
}
pub fn collect(root: &Path) -> Telemetry {
    let mut out = Telemetry::default();
    for path in entries(root.join("sys/class/drm"), DEVICE_LIMIT) {
        if name(&path).is_some_and(|n| indexed(n, "card")) {
            gpu(&mut out, &path, &path.join("device"));
        }
    }
    // Avoid GPU duplicates and probing potentially suspended peripheral sensors.
    for path in entries(root.join("sys/class/hwmon"), DEVICE_LIMIT) {
        let Some(sensor) = name(&path).filter(|s| indexed(s, "hwmon")) else {
            continue;
        };
        if matches!(
            read(path.join("name")).as_deref(),
            Some(
                "coretemp"
                    | "k10temp"
                    | "zenpower"
                    | "acpitz"
                    | "thinkpad"
                    | "asus_wmi"
                    | "dell_smm"
            )
        ) {
            hwmon(&mut out, &path, &format!("thermal.{sensor}"), false);
        }
    }
    for path in entries(root.join("sys/class/thermal"), DEVICE_LIMIT) {
        let Some(zone) = name(&path).filter(|s| indexed(s, "thermal_zone")) else {
            continue;
        };
        if matches!(
            read(path.join("type")).as_deref(),
            Some("x86_pkg_temp" | "acpitz")
        ) {
            if let Some(value) = temperature(path.join("temp")) {
                out.gauge(format!("thermal.{zone}.temperature"), value, "C");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extended::Metric;
    #[test]
    fn selected_clock_needs_exactly_one_valid_marker() {
        assert_eq!(selected_mhz("0: 500Mhz\n1: 1000 MHz *\n"), Some(1000.0));
        assert_eq!(selected_mhz("0: 12.5MHz*"), Some(12.5));
        for text in [
            "0: 500Mhz",
            "0: 500MHz *\n1: 1000MHz *",
            "0: NaNMHz *",
            "0: 500mV *",
            "0: -5MHz *",
            "* 0: 500MHz",
        ] {
            assert_eq!(selected_mhz(text), None, "{text}");
        }
    }
    #[test]
    fn pcie_link_speed_has_explicit_units() {
        assert_eq!(link_speed("2.5 GT/s PCIe\n"), Some(2.5));
        assert_eq!(link_speed("16.0 GT/s"), Some(16.0));
        for text in [
            "Unknown",
            "0 GT/s",
            "NaN GT/s",
            "16 GB/s",
            "16 GT/s extra",
            "16 GT/s PCIe extra",
        ] {
            assert_eq!(link_speed(text), None);
        }
    }
    #[test]
    fn unknown_or_transitioning_gpu_sensors_are_never_read() {
        assert!(sensors_allowed(Some("active")));
        assert!(sensors_allowed(Some("unsupported")));
        for status in [
            None,
            Some("suspended"),
            Some("suspending"),
            Some("resuming"),
            Some("error"),
            Some("unknown"),
        ] {
            assert!(!sensors_allowed(status));
        }
        assert!(indexed("card0", "card"));
        assert!(!indexed("card0-DP-1", "card"));
    }
    struct Cleanup(PathBuf);
    impl Cleanup {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "battery-doctor-gpu-test-{}-{tag}",
                std::process::id()
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn sysfs_values_are_bounded_and_malformed_is_not_zero() {
        let dir = Cleanup::new("bounded");
        let path = dir.0.join("temperature");
        fs::write(&path, "-1250\n").unwrap();
        assert_eq!(temperature(&path), Some(-1.25));
        assert_eq!(unsigned(&path), None);
        fs::write(&path, "0\n").unwrap();
        assert_eq!(unsigned(&path), Some(0));
        fs::write(&path, vec![b'1'; LIMIT as usize + 1]).unwrap();
        assert!(read(&path).is_none());
        assert!(read(dir.0.join("missing")).is_none());
    }
    #[test]
    fn suspended_gpu_preserves_runtime_counter_but_omits_sensor_readings() {
        let dir = Cleanup::new("suspended");
        let dev = dir.0.join("sys/class/drm/card0/device");
        fs::create_dir_all(dev.join("power")).unwrap();
        fs::write(dev.join("power/runtime_status"), "suspended").unwrap();
        fs::write(dev.join("power/runtime_suspended_time"), "123").unwrap();
        fs::write(dev.join("mem_info_vram_used"), "4096").unwrap();
        let out = collect(&dir.0);
        assert!(matches!(
            out.metrics["gpu.card0.runtime_suspended_time"],
            Metric::Counter { value: 123, .. }
        ));
        assert!(!out.metrics.contains_key("gpu.card0.vram_used"));
        fs::write(dev.join("power/runtime_status"), "active").unwrap();
        let active = collect(&dir.0);
        assert!(matches!(
            active.metrics["gpu.card0.vram_used"],
            Metric::Gauge { value: 4096., .. }
        ));
    }
}
