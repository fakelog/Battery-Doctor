use super::Telemetry;
use std::{fs::File, io::Read, path::Path};

const STAT_LIMIT: usize = 512 * 1024;
const SMALL_LIMIT: usize = 128 * 1024;
const CORE_LIMIT: usize = 256;

fn read_bounded(root: &Path, path: &str, limit: usize) -> Option<String> {
    let mut data = Vec::new();
    File::open(root.join(path))
        .ok()?
        .take((limit + 1) as u64)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > limit {
        return None;
    }
    String::from_utf8(data).ok()
}

fn parse_stat(text: &str, out: &mut Telemetry) {
    const MODES: [&str; 8] = [
        "user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal",
    ];
    let mut cores = 0;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else {
            continue;
        };
        if name == "procs_running" || name == "procs_blocked" {
            if let Some(value) = fields.next().and_then(|x| x.parse::<u64>().ok()) {
                out.gauge(format!("cpu.{name}"), value as f64, "count");
            }
            continue;
        }
        if name == "processes" || name == "softirq" {
            if let Some(value) = fields.next().and_then(|x| x.parse::<u64>().ok()) {
                let key = if name == "processes" {
                    "cpu.forks"
                } else {
                    "cpu.softirqs"
                };
                out.counter(key, value, "count");
            }
            continue;
        }
        let aggregate = name == "cpu";
        if !aggregate
            && (cores >= CORE_LIMIT
                || !name.strip_prefix("cpu").is_some_and(|id| {
                    !id.is_empty()
                        && id.bytes().all(|ch| ch.is_ascii_digit())
                        && id.parse::<u32>().is_ok()
                }))
        {
            continue;
        }
        // Guest times are already included in user/nice. Do not count them twice.
        let Ok(values) = fields
            .take(MODES.len())
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        if values.len() < 4 {
            continue;
        }
        let Some(total) = values.iter().try_fold(0u64, |sum, v| sum.checked_add(*v)) else {
            continue;
        };
        if aggregate {
            // Aggregate total/idle and context switches already exist in the base Cpu sample.
            for (&mode, &value) in MODES.iter().zip(&values) {
                if mode == "idle" {
                    continue;
                }
                out.counter(format!("cpu.all.{mode}_ticks"), value, "ticks");
            }
        } else {
            cores += 1;
            // Raw deltas are in USER_HZ ticks, not CPU percent. Derive percent from matched counter intervals.
            out.counter(format!("cpu.{name}.total_ticks"), total, "ticks");
            for index in [3, 4, 7] {
                if let Some(&value) = values.get(index) {
                    out.counter(format!("cpu.{name}.{}_ticks", MODES[index]), value, "ticks");
                }
            }
        }
    }
    if cores > 0 {
        out.gauge("cpu.per_core_reported", cores as f64, "count");
    }
}

fn mem_name(field: &str) -> Option<&'static str> {
    Some(match field {
        "MemTotal" => "total",
        "MemAvailable" => "available",
        "MemFree" => "free",
        "Buffers" => "buffers",
        "Cached" => "cached",
        "SwapCached" => "swap_cached",
        "Active" => "active",
        "Inactive" => "inactive",
        "AnonPages" => "anon_pages",
        "Mapped" => "mapped",
        "Shmem" => "shmem",
        "Slab" => "slab",
        "SReclaimable" => "slab_reclaimable",
        "SUnreclaim" => "slab_unreclaimable",
        "KernelStack" => "kernel_stack",
        "PageTables" => "page_tables",
        "SwapTotal" => "swap_total",
        "SwapFree" => "swap_free",
        "Dirty" => "dirty",
        "Writeback" => "writeback",
        _ => return None,
    })
}

fn meminfo_values(text: &str) -> Vec<(&'static str, u64)> {
    text.lines()
        .filter_map(|line| {
            let (field, rest) = line.split_once(':')?;
            let name = mem_name(field)?;
            let mut fields = rest.split_whitespace();
            let value = fields.next()?.parse::<u64>().ok()?;
            if fields.next()? != "kB" || fields.next().is_some() {
                return None;
            }
            Some((name, value.checked_mul(1024)?))
        })
        .collect()
}

fn parse_meminfo(text: &str, out: &mut Telemetry) {
    let values = meminfo_values(text);
    for (name, value) in &values {
        out.gauge(format!("memory.{name}_bytes"), *value as f64, "bytes");
    }
    let get = |name: &str| {
        values
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    };
    for (total, free, used) in [
        ("total", "available", "used"),
        ("swap_total", "swap_free", "swap_used"),
    ] {
        if let Some(value) = get(total)
            .zip(get(free))
            .and_then(|(a, b)| a.checked_sub(b))
        {
            out.gauge(format!("memory.{used}_bytes"), value as f64, "bytes");
        }
    }
}

fn vmstat_value(line: &str) -> Option<(&str, u64, &'static str)> {
    let mut fields = line.split_whitespace();
    let key = fields.next()?;
    let unit = match key {
        "pgpgin" | "pgpgout" => "KiB",
        "pswpin" | "pswpout" | "pgfree" | "pgactivate" | "pgdeactivate" | "pgscan_kswapd"
        | "pgscan_direct" | "pgsteal_kswapd" | "pgsteal_direct" => "pages",
        "pgfault" | "pgmajfault" | "oom_kill" | "compact_stall" | "compact_fail"
        | "compact_success" => "count",
        _ => return None,
    };
    let value = fields.next()?.parse().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((key, value, unit))
}

fn parse_vmstat(text: &str, out: &mut Telemetry) {
    for line in text.lines() {
        if let Some((key, value, unit)) = vmstat_value(line) {
            out.counter(format!("memory.vmstat.{key}"), value, unit);
        }
    }
}

struct Pressure<'a> {
    kind: &'a str,
    averages: Vec<(&'a str, f64)>,
    total: Option<u64>,
}

fn psi_values(line: &str) -> Option<Pressure<'_>> {
    let mut fields = line.split_whitespace();
    let kind = fields.next()?;
    if kind != "some" && kind != "full" {
        return None;
    }
    let mut averages = Vec::new();
    let mut total = None;
    for pair in fields {
        let Some((key, raw)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "avg10" | "avg60" | "avg300" => {
                if let Ok(value) = raw.parse::<f64>() {
                    if (0.0..=100.0).contains(&value) {
                        averages.push((key, value));
                    }
                }
            }
            "total" => total = raw.parse().ok(),
            _ => (),
        }
    }
    Some(Pressure {
        kind,
        averages,
        total,
    })
}

fn parse_psi(resource: &str, text: &str, out: &mut Telemetry) {
    for line in text.lines() {
        let Some(Pressure {
            kind,
            averages,
            total,
        }) = psi_values(line)
        else {
            continue;
        };
        for (key, value) in averages {
            out.gauge(format!("pressure.{resource}.{kind}.{key}_pct"), value, "%");
        }
        if let Some(value) = total {
            out.counter(format!("pressure.{resource}.{kind}.total_us"), value, "us");
        }
    }
}

pub fn collect(root: &Path) -> Telemetry {
    let mut out = Telemetry::default();
    if let Some(text) = read_bounded(root, "proc/stat", STAT_LIMIT) {
        parse_stat(&text, &mut out);
    }
    if let Some(text) = read_bounded(root, "proc/meminfo", SMALL_LIMIT) {
        parse_meminfo(&text, &mut out);
    }
    if let Some(text) = read_bounded(root, "proc/vmstat", SMALL_LIMIT) {
        parse_vmstat(&text, &mut out);
    }
    for resource in ["cpu", "memory", "io"] {
        if let Some(text) = read_bounded(root, &format!("proc/pressure/{resource}"), SMALL_LIMIT) {
            parse_psi(resource, &text, &mut out);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::Metric;
    use super::*;

    #[test]
    fn cpu_ticks_do_not_double_count_guests_or_accept_bad_rows() {
        let mut out = Telemetry::default();
        parse_stat(
            "cpu 10 2 3 80 4 1 1 2 6 2\ncpu1 10 2 3 80 4 1 1 2 6 2\ncpu2 10 x 3 80 4 1 1 2\ncpuX 10 2 3 80 4 1 1 2\nprocs_running 3\nprocesses 200\n",
            &mut out,
        );
        assert_eq!(
            out.metrics.get("cpu.cpu1.total_ticks"),
            Some(&Metric::Counter {
                value: 103,
                unit: "ticks".into()
            })
        );
        assert_eq!(
            out.metrics.get("cpu.cpu1.iowait_ticks"),
            Some(&Metric::Counter {
                value: 4,
                unit: "ticks".into()
            })
        );
        assert_eq!(
            out.metrics.get("cpu.procs_running"),
            Some(&Metric::Gauge {
                value: 3.0,
                unit: "count".into()
            })
        );
        assert_eq!(
            out.metrics.get("cpu.forks"),
            Some(&Metric::Counter {
                value: 200,
                unit: "count".into()
            })
        );
        assert!(
            !out.metrics
                .keys()
                .any(|key| key.starts_with("cpu.cpu2.") || key.starts_with("cpu.cpuX."))
        );
        assert!(!out.metrics.contains_key("cpu.all.total_ticks"));
    }

    #[test]
    fn per_core_collection_is_bounded() {
        let mut out = Telemetry::default();
        let rows: String = (0..=CORE_LIMIT)
            .map(|i| format!("cpu{i} 1 1 1 100 1 1 1 1\n"))
            .collect();
        parse_stat(&rows, &mut out);
        assert_eq!(
            out.metrics.get("cpu.per_core_reported"),
            Some(&Metric::Gauge {
                value: CORE_LIMIT as f64,
                unit: "count".into()
            })
        );
        assert!(
            !out.metrics
                .contains_key(&format!("cpu.cpu{CORE_LIMIT}.total_ticks"))
        );
    }

    #[test]
    fn meminfo_converts_kib_and_omits_malformed_or_overflowing_rows() {
        let values = meminfo_values(
            "MemTotal: 4096 kB\nMemAvailable: 1000 kB\nDirty: 2 B\nShmem: 18446744073709551615 kB\nUnrelated: 42 kB\n",
        );
        assert_eq!(values, vec![("total", 4_194_304), ("available", 1_024_000)]);
    }

    #[test]
    fn vmstat_does_not_mix_kib_pages_and_event_counts() {
        assert_eq!(vmstat_value("pgpgout 8192"), Some(("pgpgout", 8192, "KiB")));
        assert_eq!(vmstat_value("pswpout 11"), Some(("pswpout", 11, "pages")));
        assert_eq!(
            vmstat_value("pgmajfault 42"),
            Some(("pgmajfault", 42, "count"))
        );
        assert_eq!(vmstat_value("pgfault nope"), None);
        assert_eq!(vmstat_value("nr_free_pages 10"), None); // A gauge, not an event counter.
    }

    #[test]
    fn psi_preserves_raw_time_and_rejects_invalid_averages() {
        let Pressure {
            kind,
            averages: avgs,
            total,
        } = psi_values("some avg10=0.25 avg60=NaN avg300=101 total=123456789").unwrap();
        assert_eq!(kind, "some");
        assert_eq!(avgs, vec![("avg10", 0.25)]);
        assert_eq!(total, Some(123456789));
        assert!(psi_values("invalid avg10=10 total=100").is_none());
    }
}
