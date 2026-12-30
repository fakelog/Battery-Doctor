use crate::model::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const TEXT_LIMIT: u64 = 128 * 1024;
const FD_CAP: usize = 20_000;
const FD_BUDGET: Duration = Duration::from_millis(300);

pub fn read_text(path: impl AsRef<Path>) -> Option<String> {
    let mut s = String::new();
    File::open(path)
        .ok()?
        .take(TEXT_LIMIT)
        .read_to_string(&mut s)
        .ok()?;
    Some(s.trim().to_owned())
}
fn n(path: impl AsRef<Path>) -> Option<u64> {
    read_text(path)?.parse().ok()
}
fn signed(path: impl AsRef<Path>) -> Option<i64> {
    read_text(path)?.parse().ok()
}
fn entries(path: impl AsRef<Path>) -> Vec<PathBuf> {
    let mut v: Vec<_> = fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}
fn id(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn percent_file(path: impl AsRef<Path>) -> Option<f64> {
    let x: f64 = read_text(path)?.parse().ok()?;
    (x.is_finite() && (0.0..=100.0).contains(&x)).then_some(x)
}
fn battery(path: &Path) -> Option<Battery> {
    if read_text(path.join("type")).as_deref() != Some("Battery") {
        return None;
    }
    if n(path.join("present")) == Some(0) {
        return None;
    }
    let power = signed(path.join("power_now"))
        .filter(|v| *v != 0)
        .map(|v| (v.unsigned_abs() as f64 / 1e6, "power_now".to_owned()))
        .or_else(|| {
            let a = signed(path.join("current_now"))?.unsigned_abs();
            let uv = n(path.join("voltage_now"))?;
            (uv > 0).then(|| {
                (
                    (a as f64 * uv as f64) / 1e12,
                    "current_now*voltage_now (estimate)".to_owned(),
                )
            })
        });
    Some(Battery {
        id: id(path),
        status: read_text(path.join("status")),
        power_w: power.as_ref().map(|p| p.0),
        power_source: power.map(|p| p.1),
        energy_wh: n(path.join("energy_now")).map(|v| v as f64 / 1e6),
        full_wh: n(path.join("energy_full")).map(|v| v as f64 / 1e6),
        design_wh: n(path.join("energy_full_design")).map(|v| v as f64 / 1e6),
        capacity_pct: percent_file(path.join("capacity")),
    })
}
fn cpu(root: &Path, detailed: bool) -> Cpu {
    let mut c = Cpu::default();
    if let Some(s) = read_text(root.join("proc/stat")) {
        for line in s.lines() {
            let mut fields = line.split_whitespace();
            match fields.next().unwrap_or("") {
                "cpu" => {
                    let v: Vec<_> = fields
                        .take(8)
                        .filter_map(|s| s.parse::<u64>().ok())
                        .collect();
                    if v.len() >= 4 {
                        c.total_ticks = Some(v.iter().sum());
                        c.idle_ticks = Some(v[3].saturating_add(*v.get(4).unwrap_or(&0)));
                    }
                }
                "ctxt" => c.context_switches = fields.next().and_then(|s| s.parse().ok()),
                "intr" => c.interrupts = fields.next().and_then(|s| s.parse().ok()),
                x if x.starts_with("cpu") && x[3..].parse::<u32>().is_ok() => c.logical_cpus += 1,
                _ => {}
            }
        }
    }
    if !detailed {
        return c;
    }
    for path in entries(root.join("sys/devices/system/cpu")) {
        let name = id(&path);
        if !name.starts_with("cpu") || name[3..].parse::<u32>().is_err() {
            continue;
        }
        for st in entries(path.join("cpuidle")) {
            if let (Some(state), Some(time)) = (read_text(st.join("name")), n(st.join("time"))) {
                let key = format!("{name}/{state}");
                c.idle_state_us.insert(key, time);
            }
        }
    }
    for path in entries(root.join("sys/devices/system/cpu/cpufreq")) {
        if let Some(freq) = n(path.join("scaling_cur_freq")) {
            c.cpufreq_khz.insert(id(&path), freq);
        }
    }
    c
}
pub(crate) fn parse_proc_stat(pid: u32, line: &str) -> Option<Process> {
    // comm is enclosed in parentheses and may itself contain spaces or ')'.
    let start = line.find('(')?;
    let end = line.rfind(')')?;
    if end <= start {
        return None;
    }
    let suffix = line.get(end + 1..)?.split_whitespace().collect::<Vec<_>>();
    // suffix[0] is field 3 (state); utime=14, stime=15, starttime=22.
    let user: u64 = suffix.get(11)?.parse().ok()?;
    let system: u64 = suffix.get(12)?.parse().ok()?;
    Some(Process {
        pid,
        comm: line[start + 1..end].to_owned(),
        cpu_ticks: user.checked_add(system)?,
        start_ticks: suffix.get(19)?.parse().ok()?,
    })
}
fn processes(root: &Path) -> (Vec<Process>, ProcessCoverage) {
    let mut found = Vec::new();
    let mut coverage = ProcessCoverage::default();
    for path in entries(root.join("proc")) {
        let Ok(pid) = id(&path).parse::<u32>() else {
            continue;
        };
        coverage.seen += 1;
        if let Some(p) = read_text(path.join("stat")).and_then(|s| parse_proc_stat(pid, &s)) {
            found.push(p);
            coverage.read += 1;
        } else {
            coverage.failed += 1;
        }
    }
    (found, coverage)
}
fn selected_speed(path: impl AsRef<Path>) -> Option<String> {
    read_text(path)?
        .lines()
        .find(|s| s.contains('*'))
        .map(|s| s.trim().to_owned())
}
fn graphics(root: &Path, strict_runtime: bool) -> Vec<Gpu> {
    let mut out = Vec::new();
    for card in entries(root.join("sys/class/drm")) {
        let name = id(&card);
        if !name.starts_with("card") || name[4..].parse::<u32>().is_err() {
            continue;
        }
        let dev = card.join("device");
        let runtime = read_text(dev.join("power/runtime_status"));
        let driver = fs::read_link(dev.join("driver")).ok().map(|p| id(&p));
        let mut g = Gpu {
            id: name,
            driver,
            runtime_status: runtime,
            ..Default::default()
        };
        // Reading clocks/busy sensors can wake a runtime-suspended discrete GPU.
        if matches!(
            g.runtime_status.as_deref(),
            Some("suspended" | "suspending")
        ) || (strict_runtime
            && !matches!(g.runtime_status.as_deref(), Some("active" | "unsupported")))
        {
            out.push(g);
            continue;
        }
        g.busy_pct = percent_file(dev.join("gpu_busy_percent"));
        g.memory_busy_pct = percent_file(dev.join("mem_busy_percent"));
        for hw in entries(dev.join("hwmon")) {
            if let Some(p) = n(hw.join("power1_average")).or_else(|| n(hw.join("power1_input"))) {
                g.power_w = Some(p as f64 / 1e6);
                g.power_label = read_text(hw.join("power1_label"))
                    .or(Some("hwmon power1 (driver-specific domain)".into()));
                if g.driver.as_deref() == Some("amdgpu") {
                    let prior = g.power_label.take().unwrap_or_else(|| "power1".into());
                    g.power_label = Some(format!(
                        "{prior}: AMDGPU device/SoC domain (APU includes CPU)"
                    ));
                }
                break;
            }
        }
        g.sclk = selected_speed(dev.join("pp_dpm_sclk"));
        g.mclk = selected_speed(dev.join("pp_dpm_mclk"));
        out.push(g);
    }
    out
}
pub(crate) fn parse_fdinfo(text: &str) -> Option<(String, String, BTreeMap<String, u64>)> {
    let mut driver = None;
    let mut client = None;
    let mut device = None;
    let mut engines = BTreeMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "drm-driver" => driver = Some(value.to_owned()),
            "drm-client-id" => client = Some(value.parse::<u64>().ok()?.to_string()),
            "drm-pdev" => device = Some(value.to_owned()),
            x if x.starts_with("drm-engine-") => {
                let f: Vec<_> = value.split_whitespace().collect();
                if f.len() == 2 && f[1] == "ns" {
                    if let Ok(ns) = f[0].parse() {
                        engines.insert(x.trim_start_matches("drm-engine-").to_owned(), ns);
                    }
                }
            }
            _ => {}
        }
    }
    // The same client id is only unique within a device. Require explicit
    // identity rather than accidentally deduplicating clients of two devices.
    let key = format!("{}:{}", device?, client?);
    Some((key, driver?, engines))
}
fn drm_clients(root: &Path, procs: &[Process], enabled: bool) -> (Vec<DrmClient>, DrmCoverage) {
    let mut coverage = DrmCoverage {
        enabled,
        ..Default::default()
    };
    if !enabled {
        return (Vec::new(), coverage);
    }
    let start = Instant::now();
    let mut clients: BTreeMap<String, DrmClient> = BTreeMap::new();
    'outer: for p in procs {
        let dir = root.join(format!("proc/{}/fd", p.pid));
        let Ok(fds) = fs::read_dir(&dir) else {
            coverage.failed += 1;
            continue;
        };
        for f in fds {
            if coverage.fds_examined >= FD_CAP || start.elapsed() >= FD_BUDGET {
                coverage.budget_exhausted = true;
                break 'outer;
            }
            let Ok(f) = f else {
                coverage.failed += 1;
                continue;
            };
            coverage.fds_examined += 1;
            let Ok(target) = fs::read_link(f.path()) else {
                coverage.failed += 1;
                continue;
            };
            if !target.starts_with("/dev/dri") {
                continue;
            }
            let path = root.join(format!(
                "proc/{}/fdinfo/{}",
                p.pid,
                f.file_name().to_string_lossy()
            ));
            let Some((key, driver, engines)) = read_text(path).and_then(|s| parse_fdinfo(&s))
            else {
                coverage.failed += 1;
                continue;
            };
            let c = clients.entry(key.clone()).or_insert_with(|| DrmClient {
                key,
                driver,
                owners: Vec::new(),
                engines_ns: BTreeMap::new(),
            });
            // A shared client may show up in several file tables. Charge it
            // once, retain all owners instead of assigning its time twice.
            if !c.owners.contains(&p.comm) {
                c.owners.push(p.comm.clone());
                c.owners.sort();
            }
            for (engine, value) in engines {
                let v = c.engines_ns.entry(engine).or_default();
                *v = (*v).max(value);
            }
        }
    }
    coverage.clients = clients.len();
    (clients.into_values().collect(), coverage)
}
fn power_zones(root: &Path) -> Vec<PowerZone> {
    fn walk(
        path: &Path,
        relative: &str,
        depth: usize,
        seen: &mut BTreeSet<PathBuf>,
        out: &mut Vec<PowerZone>,
    ) {
        if depth > 4 {
            return;
        }
        let Ok(canonical) = fs::canonicalize(path) else {
            return;
        };
        if !seen.insert(canonical) {
            return;
        }
        if let Some(energy) = n(path.join("energy_uj")) {
            out.push(PowerZone {
                path: relative.to_owned(),
                name: read_text(path.join("name")).unwrap_or_else(|| id(path)),
                energy_uj: energy,
                max_energy_range_uj: n(path.join("max_energy_range_uj")),
            });
        }
        for p in entries(path) {
            let child = id(&p);
            if child.contains("rapl") || child.starts_with("powercap") || child.starts_with("amd") {
                walk(&p, &format!("{relative}/{child}"), depth + 1, seen, out);
            }
        }
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for p in entries(root.join("sys/class/powercap")) {
        walk(&p, &id(&p), 0, &mut seen, &mut out);
    }
    out
}
fn backlights(root: &Path) -> Vec<Backlight> {
    entries(root.join("sys/class/backlight"))
        .iter()
        .map(|p| Backlight {
            id: id(p),
            brightness: n(p.join("actual_brightness")).or_else(|| n(p.join("brightness"))),
            max_brightness: n(p.join("max_brightness")),
        })
        .collect()
}
fn connectors(root: &Path) -> Vec<Connector> {
    entries(root.join("sys/class/drm"))
        .iter()
        .filter_map(|p| {
            let status = read_text(p.join("status"))?;
            Some(Connector {
                id: id(p),
                status: Some(status),
                enabled: read_text(p.join("enabled")),
            })
        })
        .collect()
}
fn devices(root: &Path) -> Vec<Device> {
    let mut out = Vec::new();
    for bus in ["pci", "usb"] {
        for p in entries(root.join(format!("sys/bus/{bus}/devices"))) {
            let runtime = read_text(p.join("power/runtime_status"));
            if runtime.is_none() {
                continue;
            }
            out.push(Device {
                bus: bus.into(),
                id: id(&p),
                runtime_status: runtime,
                control: read_text(p.join("power/control")),
            });
        }
    }
    out
}
fn bounded_command(program: &str, args: &[&str]) -> Option<String> {
    if !Path::new(program).exists() {
        return None;
    }
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout
            .by_ref()
            .take(TEXT_LIMIT)
            .read_to_end(&mut buf)
            .ok()?;
        String::from_utf8(buf).ok()
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                return if s.success() {
                    reader.join().ok().flatten()
                } else {
                    None
                };
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}
pub fn power_profile() -> Option<String> {
    bounded_command("/usr/bin/powerprofilesctl", &["get"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}
pub fn platform_profile(root: &Path) -> Option<String> {
    read_text(root.join("sys/firmware/acpi/platform_profile"))
}
pub(crate) fn parse_output_stats(line: &str) -> Option<OutputStats> {
    let after = line.strip_prefix("Output scheduling ")?;
    let name = after.strip_prefix('"')?;
    let (output, rest) = name.split_once('"')?;
    let mut stats = OutputStats {
        output: output.into(),
        ..Default::default()
    };
    let fields = rest.split_whitespace().collect::<Vec<_>>();
    const COUNTERS: &[&str] = &[
        "duration-ms",
        "process-CPU-ms",
        "renders",
        "KMS-commits",
        "normal-commits",
        "unique-completions",
        "missed-slots",
        "late-demand",
        "requests",
        "coalesced",
        "failures",
        "skipped",
        "direct-scanout-frames",
        "overlay-frames",
        "plane-test-failures",
        "scanout-import-failures",
        "render-attempts",
        "gpu-output-begins",
        "gpu-render-passes",
        "gpu-swaps",
        "accepted-composited-frames",
        "accepted-direct-frames",
        "accepted-overlay-frames",
        "accepted-cursor-only-commits",
        "kernel-composited-events",
        "kernel-direct-events",
        "kernel-overlay-events",
        "kernel-cursor-only-events",
        "kernel-unclassified-events",
        "flip-timeouts",
        "stale-completions",
        "callbacks-only-skips",
        "interactive-animation-requests",
    ];
    const GAUGES: &[&str] = &[
        "period-ns",
        "last-kernel-sequence",
        "last-kernel-time-ms",
        "draw-budget-ms",
        "slowest-draw-ms",
        "draw-completion-samples",
        "draw-completion-p50-ms",
        "draw-completion-p95-ms",
        "experimental-vrr-qualified-flips",
    ];
    const FLAGS: &[&str] = &[
        "hardware-cursor",
        "vrr-kms-capable",
        "experimental-vrr-private",
        "experimental-vrr-cursor-clear-known",
        "experimental-vrr-inhibited",
        "experimental-vrr-lifetime-fault",
        "experimental-vrr-timing-fault",
        "experimental-vrr-device-authority-fault",
        "experimental-vrr-local-resume-pending",
        "experimental-vrr-local-resume-failed",
        "experimental-vrr-recovery",
    ];
    for pair in fields.windows(2) {
        if COUNTERS.contains(&pair[0]) {
            if let Ok(n) = pair[1].parse() {
                stats.counters.insert(pair[0].into(), n);
            }
        }
        let numeric = || {
            pair[1]
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.)
        };
        match pair[0] {
            "process-CPU-ms" => stats.process_cpu_ms = numeric(),
            "refresh-Hz" => stats.refresh_hz = numeric(),
            "pacing-Hz" => stats.pacing_hz = numeric(),
            "vrr-last-accepted-hint" if ["enabled", "disabled", "unknown"].contains(&pair[1]) => {
                stats.states.insert(pair[0].into(), pair[1].into());
            }
            key if FLAGS.contains(&key) && ["true", "false"].contains(&pair[1]) => {
                stats.states.insert(key.into(), pair[1].into());
            }
            key if GAUGES.contains(&key) => {
                if let Some(value) = numeric() {
                    stats.gauges.insert(key.into(), value);
                }
            }
            _ => {}
        }
    }
    // The existing debugger appends "reasons startup/resume/scene/surface/decoration N ...".
    if let Some(index) = fields.iter().position(|x| *x == "reasons") {
        if let Some(names) = fields.get(index + 1) {
            let allowed = ["startup", "resume", "scene", "surface", "decoration"];
            for (offset, name) in names.split('/').enumerate() {
                if allowed.contains(&name) {
                    if let Some(n) = fields.get(index + 2 + offset).and_then(|s| s.parse().ok()) {
                        stats.counters.insert(format!("reason-{name}"), n);
                    }
                }
            }
        }
    }
    stats.counters.contains_key("renders").then_some(stats)
}
fn strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(v) => {
            for x in v {
                strings(x, out);
            }
        }
        serde_json::Value::Object(x) => {
            if let Some(v) = x.get("data") {
                strings(v, out);
            }
        }
        _ => {}
    }
}
fn compositor() -> (Vec<OutputStats>, bool) {
    // Native user-session D-Bus query only, no root or settings writes.
    let Some(s) = bounded_command(
        "/usr/bin/busctl",
        &[
            "--user",
            "--timeout=1s",
            "--json=short",
            "call",
            "org.cutefish.WindowDebug1",
            "/org/cutefish/WindowDebug1",
            "org.cutefish.WindowDebug1",
            "OutputStats",
        ],
    ) else {
        return (Vec::new(), false);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) else {
        return (Vec::new(), false);
    };
    let mut lines = Vec::new();
    strings(&v, &mut lines);
    let stats = lines
        .iter()
        .filter_map(|s| parse_output_stats(s))
        .collect::<Vec<_>>();
    let available = !stats.is_empty();
    (stats, available)
}
#[cfg(test)]
pub fn collect(root: &Path, elapsed_ms: u64, drm: bool, cutefish: bool) -> Sample {
    collect_mode(root, elapsed_ms, drm, cutefish, false, false)
}
pub fn collect_mode(
    root: &Path,
    elapsed_ms: u64,
    drm: bool,
    cutefish: bool,
    battery_only: bool,
    extended: bool,
) -> Sample {
    let begin = Instant::now();
    let batteries = entries(root.join("sys/class/power_supply"))
        .iter()
        .filter_map(|p| battery(p))
        .collect();
    let external_online = entries(root.join("sys/class/power_supply"))
        .iter()
        .filter(|p| read_text(p.join("type")).as_deref() != Some("Battery"))
        .filter_map(|p| n(p.join("online")).map(|v| (id(p), v != 0)))
        .collect();
    let cpu = cpu(root, !battery_only);
    if battery_only {
        // Battery-only control: no GPU, fd, CPUIdle, or device scanning.
        // Read the collector's own stat for a lightweight observer CPU check.
        let processes = read_text(root.join("proc/self/stat"))
            .and_then(|s| parse_proc_stat(std::process::id(), &s))
            .into_iter()
            .collect::<Vec<_>>();
        let process_coverage = ProcessCoverage {
            seen: 1,
            read: processes.len(),
            failed: usize::from(processes.is_empty()),
        };
        return Sample {
            elapsed_ms,
            collection_ms: begin.elapsed().as_millis() as u64,
            batteries,
            external_online,
            cpu,
            processes,
            process_coverage,
            ..Default::default()
        };
    }
    let (processes, process_coverage) = processes(root);
    let gpus = graphics(root, extended);
    let (drm_clients, drm_coverage) = drm_clients(root, &processes, drm);
    let power_zones = power_zones(root);
    let backlights = backlights(root);
    let connectors = connectors(root);
    let devices = devices(root);
    let (compositor, compositor_available) = if cutefish {
        compositor()
    } else {
        (Vec::new(), false)
    };
    let extended = extended.then(|| crate::extended::collect(root));
    Sample {
        elapsed_ms,
        collection_ms: begin.elapsed().as_millis() as u64,
        batteries,
        external_online,
        cpu,
        processes,
        process_coverage,
        gpus,
        drm_clients,
        drm_coverage,
        power_zones,
        backlights,
        connectors,
        devices,
        compositor,
        compositor_available,
        extended,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stat_handles_parentheses() {
        let suffix = [
            "S", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0", "51", "7", "0", "0", "0", "0",
            "0", "0", "123", "0",
        ];
        let line = format!("12 (Firefox ) helper) {}", suffix.join(" "));
        let p = parse_proc_stat(12, &line).unwrap();
        assert_eq!(p.comm, "Firefox ) helper");
        assert_eq!(p.cpu_ticks, 58);
        assert_eq!(p.start_ticks, 123);
    }
    #[test]
    fn fdinfo_uses_device_and_client() {
        let p=parse_fdinfo("drm-driver:\tamdgpu\ndrm-pdev:\t0000:63:00.0\ndrm-client-id:\t7\ndrm-engine-gfx:\t210 ns\ndrm-engine-dec:\t4 ns").unwrap();
        assert_eq!(p.0, "0000:63:00.0:7");
        assert_eq!(p.2["gfx"], 210);
        assert!(parse_fdinfo("drm-client-id:7\ndrm-driver:amdgpu").is_none());
    }
    #[test]
    fn output_parser() {
        let p=parse_output_stats("Output scheduling \"eDP-1\" duration-ms 4283814 refresh-Hz 120 pacing-Hz 120 renders 445079 KMS-commits 445079 skipped 304").unwrap();
        assert_eq!(p.output, "eDP-1");
        assert_eq!(p.refresh_hz, Some(120.));
        assert_eq!(p.counters["renders"], 445079);
    }
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "battery-doctor-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
        fn put(&self, path: &str, data: &str) {
            let file = self.0.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, data).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn synthetic_sysfs_reports_units_and_skips_suspended_gpu() {
        let f = Fixture::new();
        for (name, value) in [
            ("sys/class/power_supply/BAT0/type", "Battery"),
            ("sys/class/power_supply/BAT0/status", "Discharging"),
            ("sys/class/power_supply/BAT0/energy_now", "42000000"),
            ("sys/class/power_supply/BAT0/current_now", "1000000"),
            ("sys/class/power_supply/BAT0/voltage_now", "12500000"),
            ("sys/class/power_supply/BAT0/power_now", "0"),
            ("sys/class/power_supply/BAT0/energy_full", "60000000"),
            ("sys/class/power_supply/BAT0/energy_full_design", "75000000"),
            (
                "sys/class/drm/card1/device/power/runtime_status",
                "suspended",
            ),
            ("sys/class/drm/card1/device/gpu_busy_percent", "99"),
            ("sys/class/drm/card2/device/power/runtime_status", "active"),
            ("sys/class/drm/card2/device/gpu_busy_percent", "15"),
            (
                "proc/stat",
                "cpu 1 2 3 100 4 0 0 0\ncpu0 1 2 3 100 4 0 0 0\nctxt 1234\nintr 1235",
            ),
        ] {
            f.put(name, value);
        }
        let sample = collect(&f.0, 0, false, false);
        assert_eq!(sample.batteries[0].power_w, Some(12.5));
        assert_eq!(sample.batteries[0].energy_wh, Some(42.));
        assert_eq!(sample.cpu.total_ticks, Some(110));
        assert_eq!(sample.cpu.context_switches, Some(1234));
        assert_eq!(sample.gpus[0].busy_pct, None);
        assert_eq!(sample.gpus[1].busy_pct, Some(15.));
    }
    #[test]
    fn shared_drm_client_not_double_counted() {
        let f = Fixture::new();
        let mut processes = Vec::new();
        for (pid, comm) in [(11, "Browser"), (12, "Helper")] {
            let path = f.0.join(format!("proc/{pid}/fd"));
            fs::create_dir_all(&path).unwrap();
            std::os::unix::fs::symlink("/dev/dri/renderD128", path.join("5")).unwrap();
            f.put(&format!("proc/{pid}/fdinfo/5"),"drm-driver: amdgpu\ndrm-client-id: 7\ndrm-pdev: 0000:63:00.0\ndrm-engine-gfx: 42 ns");
            processes.push(Process {
                pid,
                start_ticks: 1,
                comm: comm.into(),
                cpu_ticks: 0,
            });
        }
        let (clients, coverage) = drm_clients(&f.0, &processes, true);
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].engines_ns["gfx"], 42);
        assert_eq!(clients[0].owners, vec!["Browser", "Helper"]);
        assert!(!coverage.budget_exhausted);
    }
    #[test]
    fn current_compositor_stats_keep_rates_and_gauges_distinct() {
        let p = parse_output_stats("Output scheduling \"eDP-1\" duration-ms 5000 process-CPU-ms 32.125 refresh-Hz 120 pacing-Hz 60 vrr-last-accepted-hint enabled experimental-vrr-private true experimental-vrr-qualified-flips 3 period-ns 8333333 renders 45 gpu-swaps 42 accepted-overlay-frames 3 kernel-cursor-only-events 8 flip-timeouts 0 hardware-cursor true draw-budget-ms 2.75 draw-completion-samples 60 draw-completion-p95-ms unavailable interactive-animation-requests 3").unwrap();
        assert_eq!(p.process_cpu_ms, Some(32.125));
        assert_eq!(p.counters["gpu-swaps"], 42);
        assert_eq!(p.counters["kernel-cursor-only-events"], 8);
        assert_eq!(p.counters["flip-timeouts"], 0);
        assert_eq!(p.gauges["experimental-vrr-qualified-flips"], 3.);
        assert_eq!(p.gauges["draw-budget-ms"], 2.75);
        assert!(!p.gauges.contains_key("draw-completion-p95-ms"));
        assert!(!p.counters.contains_key("draw-completion-samples"));
        assert_eq!(p.states["vrr-last-accepted-hint"], "enabled");
        assert_eq!(p.states["hardware-cursor"], "true");
    }
    #[test]
    fn compositor_reason_counts() {
        let p=parse_output_stats("Output scheduling \"eDP-1\" renders 100 reasons startup/resume/scene/surface/decoration 1 2 3 4 5").unwrap();
        assert_eq!(p.counters["reason-decoration"], 5);
        assert_eq!(p.counters["reason-surface"], 4);
    }
}
