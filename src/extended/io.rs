use super::Telemetry;
use std::{fs::File, io::Read, path::Path};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_LINE_BYTES: usize = 4096;
const MAX_LINES: usize = 2048;

fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_FILE_BYTES).then_some(bytes)
}

fn lines(bytes: &[u8]) -> impl Iterator<Item = &str> {
    bytes
        .split(|&byte| byte == b'\n')
        .take(MAX_LINES)
        .filter(|line| line.len() <= MAX_LINE_BYTES)
        .filter_map(|line| std::str::from_utf8(line).ok())
}

fn valid_name(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

// /proc/diskstats always uses 512-byte sectors, regardless of logical or
// physical block size. Keep the native device rows separate; a partition and
// its containing disk, or a stacked device and its backing disk, overlap.
fn diskstats(bytes: &[u8], result: &mut Telemetry) {
    for line in lines(bytes) {
        let fields: Vec<_> = line.split_ascii_whitespace().take(20).collect();
        if fields.len() < 14 || !valid_name(fields[2], 128) {
            continue;
        }
        let (Ok(major), Ok(minor)) = (fields[0].parse::<u32>(), fields[1].parse::<u32>()) else {
            continue;
        };
        let key = format!("io.disk.{major}:{minor}.{}", fields[2]);
        for (index, metric, unit, scale) in [
            (3, "read_ops", "count", 1),
            (4, "read_merged", "count", 1),
            (5, "read_bytes", "bytes", 512),
            (6, "read_time", "ms", 1),
            (7, "write_ops", "count", 1),
            (8, "write_merged", "count", 1),
            (9, "write_bytes", "bytes", 512),
            (10, "write_time", "ms", 1),
            (12, "io_time", "ms", 1),
            (13, "weighted_io_time", "ms", 1),
            (14, "discard_ops", "count", 1),
            (15, "discard_merged", "count", 1),
            (16, "discard_bytes", "bytes", 512),
            (17, "discard_time", "ms", 1),
            (18, "flush_ops", "count", 1),
            (19, "flush_time", "ms", 1),
        ] {
            if let Some(value) = fields
                .get(index)
                .and_then(|s| s.parse::<u64>().ok())
                .and_then(|value| value.checked_mul(scale))
            {
                result.counter(format!("{key}.{metric}"), value, unit);
            }
        }
        if let Ok(in_flight) = fields[11].parse::<u64>() {
            result.gauge(format!("{key}.in_flight"), in_flight as f64, "count");
        }
    }
}

fn netdev(bytes: &[u8], result: &mut Telemetry) {
    const METRICS: [(&str, &str); 16] = [
        ("rx_bytes", "bytes"),
        ("rx_packets", "count"),
        ("rx_errors", "count"),
        ("rx_dropped", "count"),
        ("rx_fifo", "count"),
        ("rx_frame", "count"),
        ("rx_compressed", "count"),
        ("rx_multicast", "count"),
        ("tx_bytes", "bytes"),
        ("tx_packets", "count"),
        ("tx_errors", "count"),
        ("tx_dropped", "count"),
        ("tx_fifo", "count"),
        ("tx_collisions", "count"),
        ("tx_carrier", "count"),
        ("tx_compressed", "count"),
    ];
    for line in lines(bytes) {
        let Some((name, stats)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if !valid_name(name, 15) {
            continue;
        }
        let key = format!("io.net.{name}");
        for ((metric, unit), field) in METRICS.iter().zip(stats.split_ascii_whitespace()) {
            if let Ok(value) = field.parse::<u64>() {
                result.counter(format!("{key}.{metric}"), value, unit);
            }
        }
    }
}

pub fn collect(root: &Path) -> Telemetry {
    let mut result = Telemetry::default();
    if let Some(bytes) = read_bounded(&root.join("proc/diskstats")) {
        diskstats(&bytes, &mut result);
    }
    if let Some(bytes) = read_bounded(&root.join("proc/net/dev")) {
        netdev(&bytes, &mut result);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extended::Metric;

    fn counter(result: &Telemetry, key: &str, expected: u64, unit: &str) {
        assert_eq!(
            result.metrics.get(key),
            Some(&Metric::Counter {
                value: expected,
                unit: unit.into(),
            }),
        );
    }

    #[test]
    fn diskstats_keeps_disk_partition_and_optional_fields_separate() {
        let mut result = Telemetry::default();
        diskstats(
            b"259 0 nvme0n1 42 3 1024 11 9 0 8 15 2 21 26 1 0 4 6 7 8\n\
              259 1 nvme0n1p1 12 0 64 2 0 0 0 0 0 1 2\n",
            &mut result,
        );
        counter(&result, "io.disk.259:0.nvme0n1.read_bytes", 524288, "bytes");
        counter(&result, "io.disk.259:0.nvme0n1.write_bytes", 4096, "bytes");
        counter(&result, "io.disk.259:0.nvme0n1.weighted_io_time", 26, "ms");
        counter(
            &result,
            "io.disk.259:0.nvme0n1.discard_bytes",
            2048,
            "bytes",
        );
        counter(&result, "io.disk.259:0.nvme0n1.flush_ops", 7, "count");
        counter(
            &result,
            "io.disk.259:1.nvme0n1p1.read_bytes",
            32768,
            "bytes",
        );
        counter(&result, "io.disk.259:1.nvme0n1p1.write_bytes", 0, "bytes");
        assert!(
            !result
                .metrics
                .contains_key("io.disk.259:1.nvme0n1p1.flush_ops")
        );
        assert_eq!(
            result.metrics.get("io.disk.259:0.nvme0n1.in_flight"),
            Some(&Metric::Gauge {
                value: 2.0,
                unit: "count".into()
            }),
        );
        assert_eq!(result.metrics.len(), 28); // No overlapping aggregate.
    }

    #[test]
    fn diskstats_omits_overflowing_and_malformed_fields_without_shifting() {
        let mut result = Telemetry::default();
        diskstats(
            b"7 0 loop0 1 2 18446744073709551615 3 4 5 6 7 invalid 8 9\n\
              7 1 loop1 1 2\n\
              bad 2 loop2 0 0 0 0 0 0 0 0 0 0 0\n",
            &mut result,
        );
        assert!(!result.metrics.contains_key("io.disk.7:0.loop0.read_bytes"));
        assert!(!result.metrics.contains_key("io.disk.7:0.loop0.in_flight"));
        counter(&result, "io.disk.7:0.loop0.read_time", 3, "ms");
        counter(&result, "io.disk.7:0.loop0.write_bytes", 3072, "bytes");
        assert_eq!(result.metrics.len(), 9);
    }

    #[test]
    fn netdev_preserves_rx_tx_and_zero_drops_per_interface() {
        let mut result = Telemetry::default();
        netdev(
            b"Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n\
              wlan0: 999 10 2 0 1 0 0 7 888 12 3 4 0 0 5 6\n\
              enp2s0.1: 99 bad 0 3 0 0 0 0 88 4 0 0 0 0 0 0\n",
            &mut result,
        );
        counter(&result, "io.net.wlan0.rx_bytes", 999, "bytes");
        counter(&result, "io.net.wlan0.rx_dropped", 0, "count");
        counter(&result, "io.net.wlan0.tx_bytes", 888, "bytes");
        counter(&result, "io.net.wlan0.tx_dropped", 4, "count");
        counter(&result, "io.net.enp2s0.1.rx_dropped", 3, "count");
        counter(&result, "io.net.enp2s0.1.tx_packets", 4, "count");
        assert!(!result.metrics.contains_key("io.net.enp2s0.1.rx_packets"));
        assert_eq!(result.metrics.len(), 31);
    }

    #[test]
    fn oversized_lines_and_excess_rows_are_not_parsed() {
        let mut data = vec![b'x'; MAX_LINE_BYTES + 1];
        data.push(b'\n');
        data.extend(std::iter::repeat_n(b'\n', MAX_LINES - 1));
        data.extend_from_slice(b"wlan0: 1 2 3 4\n");
        let mut result = Telemetry::default();
        netdev(&data, &mut result);
        assert!(result.metrics.is_empty());
    }
}
