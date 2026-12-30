use super::Telemetry;
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

const SUPPLY_LIMIT: usize = 32;
const DEVICE_LIMIT: usize = 256;

fn read(path: &Path) -> Option<String> {
    let mut value = String::new();
    File::open(path)
        .ok()?
        .take(128)
        .read_to_string(&mut value)
        .ok()?;
    (value.len() < 128).then(|| value.trim().to_owned())
}

fn number(path: &Path) -> Option<u64> {
    read(path)?.parse().ok()
}

fn signed(path: &Path) -> Option<i64> {
    read(path)?.parse().ok()
}

fn entries(path: &Path, limit: usize) -> Vec<PathBuf> {
    let mut entries = fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .take(limit)
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

fn scaled(data: &mut Telemetry, source: &Path, key: &str, scale: f64, unit: &str) {
    if let Some(value) = number(source) {
        data.gauge(key, value as f64 / scale, unit);
    }
}

// Avoid peripheral battery names which may embed Bluetooth hardware addresses,
// serials, etc. Restrict keys to common non-identifying slots and aliases.
// Raw serial/model attributes are not read.
fn supply_id(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "BATTERY" | "BAT" | "AC" | "ACAD" | "ACADAPTER" | "ADAPTER" | "MAINS" | "USB" | "CHARGER"
    ) || ["BAT", "BATT", "CMB", "AC", "ACAD", "ADP", "USB", "CHARGER"]
        .iter()
        .any(|prefix| {
            upper.strip_prefix(*prefix).is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix.len() <= 3
                    && suffix.bytes().all(|c| c.is_ascii_digit())
            })
        })
        || upper
            .strip_prefix("UCSI-SOURCE-PSY-USBC")
            .is_some_and(|suffix| {
                suffix.split_once(':').is_some_and(|(address, port)| {
                    address.len() == 3
                        && address.bytes().all(|c| c.is_ascii_hexdigit())
                        && port.len() == 3
                        && port.bytes().all(|c| c.is_ascii_digit())
                })
            })
}

fn battery(data: &mut Telemetry, path: &Path, prefix: &str) {
    if number(&path.join("present")) == Some(0) {
        return;
    }
    scaled(
        data,
        &path.join("voltage_now"),
        &format!("{prefix}.voltage"),
        1e6,
        "V",
    );
    // Drivers differ in whether they expose signed current while discharging.
    // Report magnitude explicitly; the base sample records charge status.
    if let Some(current) = signed(&path.join("current_now")) {
        data.gauge(
            format!("{prefix}.current_magnitude"),
            current.unsigned_abs() as f64 / 1e6,
            "A",
        );
    }
    if let Some(temp) = signed(&path.join("temp")).filter(|value| (-1000..=2000).contains(value)) {
        data.gauge(format!("{prefix}.temperature"), temp as f64 / 10.0, "degC");
    }
    // The power_supply ABI reserves zero cycle_count for unavailable data.
    if let Some(cycles) = number(&path.join("cycle_count")).filter(|value| *value > 0) {
        data.counter(format!("{prefix}.cycles"), cycles, "count");
    }
    for (file, key) in [
        ("charge_now", "charge"),
        ("charge_full", "full_charge"),
        ("charge_full_design", "design_charge"),
    ] {
        scaled(
            data,
            &path.join(file),
            &format!("{prefix}.{key}"),
            1e6,
            "Ah",
        );
    }
    for file in [
        "charge_control_start_threshold",
        "charge_control_end_threshold",
    ] {
        if let Some(value) = number(&path.join(file)).filter(|value| *value <= 100) {
            data.gauge(format!("{prefix}.{file}"), value as f64, "%");
        }
    }
    // Capacity relative to design is not necessarily the vendor health score.
    // Compare two readings from one measurement family, never Ah against Wh.
    for (full, design, basis) in [
        ("energy_full", "energy_full_design", "energy"),
        ("charge_full", "charge_full_design", "charge"),
    ] {
        let Some(full) = number(&path.join(full)).filter(|value| *value > 0) else {
            continue;
        };
        let Some(design) = number(&path.join(design)).filter(|value| *value > 0) else {
            continue;
        };
        data.gauge(
            format!("{prefix}.capacity_of_design_{basis}"),
            100.0 * full as f64 / design as f64,
            "%",
        );
        break;
    }
}

fn supplies(root: &Path, data: &mut Telemetry) {
    for path in entries(&root.join("sys/class/power_supply"), SUPPLY_LIMIT) {
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| supply_id(name))
        else {
            continue;
        };
        match read(&path.join("type")).as_deref() {
            Some("Battery") => battery(data, &path, &format!("power.battery.{id}")),
            Some(_) if number(&path.join("online")).is_some() => {
                // These are charger policy limits, not measured wall power.
                for (file, unit) in [
                    ("input_power_limit", "W"),
                    ("input_current_limit", "A"),
                    ("input_voltage_limit", "V"),
                ] {
                    scaled(
                        data,
                        &path.join(file),
                        &format!("power.external.{id}.{file}"),
                        1e6,
                        unit,
                    );
                }
            }
            _ => {}
        }
    }
}

fn sleep(root: &Path, data: &mut Telemetry) {
    let dir = root.join("sys/power/suspend_stats");
    for file in [
        "success",
        "fail",
        "failed_freeze",
        "failed_prepare",
        "failed_suspend",
        "failed_suspend_late",
        "failed_suspend_noirq",
        "failed_resume",
        "failed_resume_early",
        "failed_resume_noirq",
    ] {
        if let Some(value) = number(&dir.join(file)) {
            data.counter(format!("power.sleep.{file}"), value, "count");
        }
    }
    // ACPI LPIT residencies are cumulative microseconds (not instantaneous).
    let dir = root.join("sys/devices/system/cpu/cpuidle");
    for file in [
        "low_power_idle_cpu_residency_us",
        "low_power_idle_system_residency_us",
    ] {
        if let Some(value) = number(&dir.join(file)) {
            data.counter(format!("power.sleep.{file}"), value, "us");
        }
    }
}

fn device_id(bus: &str, id: &str) -> bool {
    if bus == "pci" {
        // PCI BDF is a bus address, not a device serial number.
        let Some((domain, suffix)) = id.split_once(':') else {
            return false;
        };
        let Some((bus, suffix)) = suffix.split_once(':') else {
            return false;
        };
        let Some((device, function)) = suffix.split_once('.') else {
            return false;
        };
        [(domain, 4), (bus, 2), (device, 2), (function, 1)]
            .iter()
            .all(|(part, len)| part.len() == *len && part.bytes().all(|c| c.is_ascii_hexdigit()))
    } else {
        let id = id.strip_prefix("usb").unwrap_or(id);
        // USB root/port addresses, excluding separately counted interfaces.
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|c| c.is_ascii_digit() || c == b'.' || c == b'-')
    }
}

fn devices(root: &Path, data: &mut Telemetry) {
    for bus in ["pci", "usb"] {
        for path in entries(&root.join(format!("sys/bus/{bus}/devices")), DEVICE_LIMIT) {
            let Some(id) = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| device_id(bus, name))
            else {
                continue;
            };
            let dir = path.join("power");
            let prefix = format!("power.device.{bus}.{id}");
            let runtime_supported = !matches!(
                read(&dir.join("runtime_status")).as_deref(),
                Some("unsupported" | "error")
            );
            for (file, unit) in [
                ("runtime_active_time", "ms"),
                ("runtime_suspended_time", "ms"),
                ("wakeup_count", "count"),
            ] {
                // Core PM accounting files do not invoke a device's own sensor code.
                if file != "wakeup_count" && !runtime_supported {
                    continue;
                }
                if let Some(value) = number(&dir.join(file)) {
                    data.counter(format!("{prefix}.{file}"), value, unit);
                }
            }
        }
    }
}

pub fn collect(root: &Path) -> Telemetry {
    let mut data = Telemetry::default();
    supplies(root, &mut data);
    sleep(root, &mut data);
    devices(root, &mut data);
    data
}

#[cfg(test)]
mod tests {
    use super::super::Metric;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "battery-doctor-power-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn file(&self, path: &str, value: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn gauge(data: &Telemetry, key: &str, value: f64, unit: &str) {
        assert_eq!(
            data.metrics.get(key),
            Some(&Metric::Gauge {
                value,
                unit: unit.into()
            })
        );
    }

    fn counter(data: &Telemetry, key: &str, value: u64, unit: &str) {
        assert_eq!(
            data.metrics.get(key),
            Some(&Metric::Counter {
                value,
                unit: unit.into()
            })
        );
    }

    #[test]
    fn battery_units_and_absent_attributes() {
        let fixture = Fixture::new();
        for (file, value) in [
            ("type", "Battery"),
            ("voltage_now", "12500000"),
            ("current_now", "-2000000"),
            ("temp", "-55"),
            ("cycle_count", "23"),
            ("charge_now", "3000000"),
            ("charge_full", "4800000"),
            ("charge_full_design", "6000000"),
            ("charge_control_start_threshold", "40"),
            ("charge_control_end_threshold", "80"),
            ("energy_full", "20000000"),
            ("serial_number", "PRIVATE"),
        ] {
            fixture.file(&format!("sys/class/power_supply/BAT0/{file}"), value);
        }
        for (file, value) in [
            ("type", "Battery"),
            ("present", "0"),
            ("voltage_now", "12500000"),
        ] {
            fixture.file(&format!("sys/class/power_supply/BAT1/{file}"), value);
        }
        fixture.file(
            "sys/class/power_supply/hid-11:22:33:44:55:66-battery/type",
            "Battery",
        );
        fixture.file(
            "sys/class/power_supply/hid-11:22:33:44:55:66-battery/temp",
            "200",
        );
        let data = collect(&fixture.0);
        gauge(&data, "power.battery.BAT0.voltage", 12.5, "V");
        gauge(&data, "power.battery.BAT0.current_magnitude", 2.0, "A");
        gauge(&data, "power.battery.BAT0.temperature", -5.5, "degC");
        counter(&data, "power.battery.BAT0.cycles", 23, "count");
        gauge(&data, "power.battery.BAT0.charge", 3.0, "Ah");
        gauge(&data, "power.battery.BAT0.full_charge", 4.8, "Ah");
        gauge(&data, "power.battery.BAT0.design_charge", 6.0, "Ah");
        gauge(
            &data,
            "power.battery.BAT0.capacity_of_design_charge",
            80.0,
            "%",
        );
        gauge(
            &data,
            "power.battery.BAT0.charge_control_start_threshold",
            40.0,
            "%",
        );
        gauge(
            &data,
            "power.battery.BAT0.charge_control_end_threshold",
            80.0,
            "%",
        );
        assert_eq!(data.metrics.len(), 10);
        assert!(!format!("{data:?}").contains("PRIVATE"));
    }

    #[test]
    fn charger_limits_and_missing_or_invalid_data() {
        let fixture = Fixture::new();
        fixture.file("sys/class/power_supply/AC/type", "Mains");
        fixture.file("sys/class/power_supply/AC/online", "1");
        fixture.file("sys/class/power_supply/AC/input_power_limit", "65000000");
        fixture.file("sys/class/power_supply/AC/input_current_limit", "bad");
        fixture.file("sys/class/power_supply/BAT0/type", "Battery");
        fixture.file("sys/class/power_supply/BAT0/cycle_count", "0");
        fixture.file(
            "sys/class/power_supply/BAT0/charge_control_end_threshold",
            "191",
        );
        fixture.file("sys/class/power_supply/BAT0/charge_now", "0");
        fixture.file("sys/class/power_supply/BAT0/energy_full", "10000000");
        fixture.file("sys/class/power_supply/BAT0/charge_full_design", "2000000");
        let data = collect(&fixture.0);
        gauge(&data, "power.external.AC.input_power_limit", 65.0, "W");
        gauge(&data, "power.battery.BAT0.charge", 0.0, "Ah");
        assert!(
            !data
                .metrics
                .contains_key("power.battery.BAT0.capacity_of_design_charge")
        );
        assert!(
            !data
                .metrics
                .contains_key("power.battery.BAT0.capacity_of_design_energy")
        );
        assert!(!data.metrics.contains_key("power.battery.BAT0.cycles"));
        assert!(
            !data
                .metrics
                .contains_key("power.battery.BAT0.charge_control_end_threshold")
        );
        assert!(
            !data
                .metrics
                .contains_key("power.external.AC.input_current_limit")
        );
    }

    #[test]
    fn sleep_and_runtime_pm_are_distinct_cumulative_metrics() {
        let fixture = Fixture::new();
        for (file, value) in [
            ("sys/power/suspend_stats/success", "101"),
            ("sys/power/suspend_stats/fail", "0"),
            ("sys/power/suspend_stats/failed_suspend", "4"),
            (
                "sys/devices/system/cpu/cpuidle/low_power_idle_system_residency_us",
                "7200",
            ),
            (
                "sys/bus/pci/devices/0000:01:00.0/power/runtime_status",
                "suspended",
            ),
            (
                "sys/bus/pci/devices/0000:01:00.0/power/runtime_active_time",
                "55",
            ),
            (
                "sys/bus/pci/devices/0000:01:00.0/power/runtime_suspended_time",
                "10",
            ),
            ("sys/bus/pci/devices/0000:01:00.0/power/wakeup_count", "0"),
            ("sys/bus/usb/devices/1-4.1/power/runtime_status", "active"),
            ("sys/bus/usb/devices/1-4.1/power/runtime_active_time", "12"),
            (
                "sys/bus/usb/devices/1-4.1/power/runtime_suspended_time",
                "-1",
            ),
            (
                "sys/bus/usb/devices/1-4.1:1.0/power/runtime_active_time",
                "12",
            ),
            (
                "sys/bus/pci/devices/0000:02:00.0/power/runtime_status",
                "unsupported",
            ),
            (
                "sys/bus/pci/devices/0000:02:00.0/power/runtime_active_time",
                "0",
            ),
        ] {
            fixture.file(file, value);
        }
        let data = collect(&fixture.0);
        counter(&data, "power.sleep.success", 101, "count");
        counter(&data, "power.sleep.fail", 0, "count");
        counter(&data, "power.sleep.failed_suspend", 4, "count");
        counter(
            &data,
            "power.sleep.low_power_idle_system_residency_us",
            7200,
            "us",
        );
        counter(
            &data,
            "power.device.pci.0000:01:00.0.runtime_active_time",
            55,
            "ms",
        );
        counter(
            &data,
            "power.device.pci.0000:01:00.0.runtime_suspended_time",
            10,
            "ms",
        );
        counter(
            &data,
            "power.device.pci.0000:01:00.0.wakeup_count",
            0,
            "count",
        );
        counter(
            &data,
            "power.device.usb.1-4.1.runtime_active_time",
            12,
            "ms",
        );
        assert_eq!(data.metrics.len(), 8);
    }
}
