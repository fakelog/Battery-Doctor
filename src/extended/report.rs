use super::Metric;
use crate::model::{Sample, Session};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

const DEFAULT_TAIL_MS: u64 = 60_000;

struct Summary {
    span_ms: u64,
    metrics: BTreeMap<String, Aggregate>,
    omitted: usize,
}

struct Aggregate {
    unit: String,
    counter: bool,
    consistent: bool,
    integral: f64,
    covered_ms: u64,
    last: Metric,
}

fn descriptor(metric: &Metric) -> (&str, bool) {
    match metric {
        Metric::Gauge { unit, .. } => (unit, false),
        Metric::Counter { unit, .. } => (unit, true),
    }
}

impl Aggregate {
    fn new(metric: &Metric) -> Self {
        let (unit, counter) = descriptor(metric);
        Self {
            unit: unit.into(),
            counter,
            consistent: true,
            integral: 0.,
            covered_ms: 0,
            last: metric.clone(),
        }
    }

    fn value(&self) -> Option<f64> {
        if !self.consistent || self.covered_ms == 0 {
            return None;
        }
        // Gauges integrate over milliseconds; counters integrate exact
        // non-negative increments and are converted to units per second.
        let value = self.integral / self.covered_ms as f64 * if self.counter { 1000. } else { 1. };
        value.is_finite().then_some(value)
    }

    fn complete(&self, span_ms: u64) -> bool {
        span_ms > 0 && self.covered_ms == span_ms && self.value().is_some()
    }

    fn rate_unit(&self) -> String {
        format!(
            "{}{}",
            self.unit.escape_default(),
            if self.counter { "/s" } else { "" }
        )
    }
}

fn sample_metrics(s: &Sample) -> BTreeMap<String, Metric> {
    let mut metrics = s
        .extended
        .as_ref()
        .map(|t| t.metrics.clone())
        .unwrap_or_default();
    // Existing power, GPU and display observations remain available to tail
    // comparisons without collecting them a second time.
    for gpu in &s.gpus {
        let prefix = format!(
            "base.gpu.{}.{}",
            gpu.id,
            gpu.driver.as_deref().unwrap_or("unknown")
        );
        for (key, value) in [("busy", gpu.busy_pct), ("memory_busy", gpu.memory_busy_pct)] {
            if let Some(value) = value {
                metrics.insert(
                    format!("{prefix}.{key}"),
                    Metric::Gauge {
                        value,
                        unit: "%".into(),
                    },
                );
            }
        }
        if let Some(value) = gpu.power_w {
            // Do not combine power sensors on different domains, even on the same card.
            let domain = gpu.power_label.as_deref().unwrap_or("unknown-domain");
            metrics.insert(
                format!("{prefix}.power.{domain}"),
                Metric::Gauge {
                    value,
                    unit: "W".into(),
                },
            );
        }
    }
    for (policy, frequency) in &s.cpu.cpufreq_khz {
        metrics.insert(
            format!("base.cpu.{policy}.frequency"),
            Metric::Gauge {
                value: *frequency as f64,
                unit: "kHz".into(),
            },
        );
    }
    for backlight in &s.backlights {
        if let Some((brightness, max)) = backlight
            .brightness
            .zip(backlight.max_brightness)
            .filter(|(_, m)| *m > 0)
        {
            metrics.insert(
                format!("base.backlight.{}.brightness", backlight.id),
                Metric::Gauge {
                    value: brightness as f64 / max as f64 * 100.,
                    unit: "%".into(),
                },
            );
        }
    }
    for output in &s.compositor {
        let prefix = format!("cutefish.{}", output.output);
        for (key, value) in &output.counters {
            // Route age is an identity check rather than an activity rate.
            // The newer overlay counter is an alias of the older one.
            if key == "duration-ms"
                || key == "process-CPU-ms"
                || (key == "overlay-frames"
                    && output.counters.contains_key("accepted-overlay-frames"))
            {
                continue;
            }
            metrics.insert(
                format!("{prefix}.{key}"),
                Metric::Counter {
                    value: *value,
                    unit: "events".into(),
                },
            );
        }
        let cpu_ms = output
            .process_cpu_ms
            .or_else(|| output.counters.get("process-CPU-ms").map(|n| *n as f64));
        if let Some(cpu_ms) =
            cpu_ms.filter(|v| v.is_finite() && *v >= 0. && *v < u64::MAX as f64 / 1000.)
        {
            metrics.insert(
                format!("{prefix}.process-cpu-us"),
                Metric::Counter {
                    value: (cpu_ms * 1000.).round() as u64,
                    unit: "us".into(),
                },
            );
        }
        // Temporal statistics from the compositor are gauges, not totals.
        for (key, value) in &output.gauges {
            if ["last-kernel-sequence", "last-kernel-time-ms"].contains(&key.as_str()) {
                continue; // absolute identity/timestamp, not comparable activity
            }
            let unit = if key.ends_with("-ms") {
                "ms"
            } else if key.ends_with("-ns") {
                "ns"
            } else {
                "count"
            };
            metrics.insert(
                format!("{prefix}.{key}"),
                Metric::Gauge {
                    value: *value,
                    unit: unit.into(),
                },
            );
        }
        for (key, value) in [
            ("refresh-Hz", output.refresh_hz),
            ("pacing-Hz", output.pacing_hz),
        ] {
            if let Some(value) = value {
                metrics.insert(
                    format!("{prefix}.{key}"),
                    Metric::Gauge {
                        value,
                        unit: "Hz".into(),
                    },
                );
            }
        }
    }
    metrics
}

fn window(s: &Session, explicit_tail: Option<u64>) -> &[Sample] {
    if explicit_tail.is_some() {
        // Explicit tail is already selected by the CLI for all analyses.
        return &s.samples;
    }
    let Some(last) = s.samples.last() else {
        return &s.samples;
    };
    let start = last.elapsed_ms.saturating_sub(DEFAULT_TAIL_MS);
    &s.samples[s
        .samples
        .partition_point(|sample| sample.elapsed_ms < start)..]
}

fn summaries(samples: &[Sample], interval_ms: u64) -> Summary {
    let span_ms = samples
        .first()
        .zip(samples.last())
        .map_or(0, |(a, b)| b.elapsed_ms.saturating_sub(a.elapsed_ms));
    let mut metrics: BTreeMap<String, Aggregate> = BTreeMap::new();
    let mut previous: Option<(&Sample, BTreeMap<String, Metric>)> = None;
    let mut omitted = 0usize;
    for sample in samples {
        let current = sample_metrics(sample);
        omitted = omitted.saturating_add(sample.extended.as_ref().map_or(0, |m| m.omitted));
        let invalid_routes: Vec<String> = previous
            .as_ref()
            .map(|(old, _)| {
                sample
                    .compositor
                    .iter()
                    .filter_map(|out| {
                        let prior = old.compositor.iter().find(|p| p.output == out.output)?;
                        let a = prior.counters.get("duration-ms")?;
                        let b = out.counters.get("duration-ms")?;
                        (b < a).then(|| format!("cutefish.{}.", out.output))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (key, metric) in &current {
            let stat = metrics
                .entry(key.clone())
                .or_insert_with(|| Aggregate::new(metric));
            stat.last = metric.clone();
            if descriptor(metric) != (stat.unit.as_str(), stat.counter) {
                stat.consistent = false;
                continue;
            }
            let Some((prior, old)) = &previous else {
                continue;
            };
            let dt = sample.elapsed_ms.saturating_sub(prior.elapsed_ms);
            if dt == 0
                || (interval_ms > 0 && dt > interval_ms.saturating_mul(2))
                || invalid_routes.iter().any(|prefix| key.starts_with(prefix))
            {
                continue;
            }
            let Some(old) = old.get(key) else {
                continue;
            };
            if descriptor(old) != descriptor(metric) {
                continue;
            }
            let value = match (old, metric) {
                (Metric::Gauge { value: a, .. }, Metric::Gauge { value: b, .. }) => {
                    ((*a + *b) * 0.5 * dt as f64)
                        .is_finite()
                        .then_some((*a + *b) * 0.5 * dt as f64)
                }
                (Metric::Counter { value: a, .. }, Metric::Counter { value: b, .. }) => {
                    b.checked_sub(*a).map(|v| v as f64)
                }
                _ => None,
            };
            if let Some(value) = value {
                stat.integral += value;
                stat.covered_ms += dt;
            }
        }
        previous = Some((sample, current));
    }
    Summary {
        span_ms,
        metrics,
        omitted,
    }
}

fn format_metric(summary: &Summary, stat: Option<&Aggregate>) -> String {
    let Some(stat) = stat else {
        return "unavailable (0% coverage)".into();
    };
    if summary.span_ms == 0 {
        let (raw, label) = match &stat.last {
            Metric::Gauge { value, .. } => (format!("{value:.3}"), "snapshot"),
            Metric::Counter { value, .. } => (value.to_string(), "cumulative snapshot, no rate"),
        };
        return format!("{raw} {} ({label})", stat.unit.escape_default());
    }
    let coverage = 100. * stat.covered_ms as f64 / summary.span_ms as f64;
    let value = stat
        .value()
        .map(|v| format!("{v:.3} {}", stat.rate_unit()))
        .unwrap_or_else(|| "unavailable".into());
    format!(
        "{value} ({coverage:.1}% coverage, {:.1}/{:.1}s)",
        stat.covered_ms as f64 / 1000.,
        summary.span_ms as f64 / 1000.
    )
}

fn present(s: &Session) -> bool {
    s.extended_requested
        || s.samples
            .iter()
            .any(|x| x.extended.is_some() || !x.compositor.is_empty())
}

pub fn report(out: &mut String, s: &Session, explicit_tail: Option<u64>) {
    if !present(s) && explicit_tail.is_none() {
        return;
    }
    let stats = summaries(window(s, explicit_tail), s.requested_interval_ms);
    let _ = writeln!(
        out,
        "\nExtended / compositor activity (final at most {}s; {:.1}s sampled):",
        explicit_tail.unwrap_or(DEFAULT_TAIL_MS / 1000),
        stats.span_ms as f64 / 1000.
    );
    if stats.metrics.is_empty() {
        let _ = writeln!(out, "  No readable telemetry.");
    }
    for (key, stat) in &stats.metrics {
        let _ = writeln!(
            out,
            "  {}: {}",
            key.escape_default(),
            format_metric(&stats, Some(stat))
        );
    }
    if stats.omitted > 0 {
        let _ = writeln!(
            out,
            "  {} metric observations omitted by collector limit.",
            stats.omitted
        );
    }
    out.push_str("Adjacent present samples only; resets/gaps omitted, no domain totals. Cutefish process CPU is process-wide (1,000,000 us/s = one core), not additive across outputs. Draw p50/p95 are sampled rolling statistics, not full-window percentiles.\n");
}

pub fn compare(
    out: &mut String,
    a: &Session,
    b: &Session,
    repeat: Option<&Session>,
    explicit_tail: Option<u64>,
) {
    if !present(a) && !present(b) && !repeat.is_some_and(present) && explicit_tail.is_none() {
        return;
    }
    let sa = summaries(window(a, explicit_tail), a.requested_interval_ms);
    let sb = summaries(window(b, explicit_tail), b.requested_interval_ms);
    let sr = repeat.map(|r| summaries(window(r, explicit_tail), r.requested_interval_ms));
    let mut keys: BTreeSet<&String> = sa.metrics.keys().chain(sb.metrics.keys()).collect();
    if let Some(sr) = &sr {
        keys.extend(sr.metrics.keys());
    }
    let _ = writeln!(
        out,
        "\nExtended / compositor comparison (final at most {}s; A {:.1}s, B {:.1}s{}):",
        explicit_tail.unwrap_or(DEFAULT_TAIL_MS / 1000),
        sa.span_ms as f64 / 1000.,
        sb.span_ms as f64 / 1000.,
        sr.as_ref()
            .map(|r| format!(", A2 {:.1}s", r.span_ms as f64 / 1000.))
            .unwrap_or_default()
    );
    if keys.is_empty() {
        let _ = writeln!(out, "  No readable telemetry.");
    }
    for key in keys {
        let (ma, mb) = (sa.metrics.get(key), sb.metrics.get(key));
        let mr = sr.as_ref().and_then(|r| r.metrics.get(key));
        let _ = write!(
            out,
            "  {}: A {} | B {}",
            key.escape_default(),
            format_metric(&sa, ma),
            format_metric(&sb, mb)
        );
        if let Some(sr) = &sr {
            let _ = write!(out, " | A2 {}", format_metric(sr, mr));
        }
        let comparable = |x: &Aggregate, y: &Aggregate| x.unit == y.unit && x.counter == y.counter;
        let similar_duration =
            |x: u64, y: u64| x > 0 && y > 0 && x.abs_diff(y) <= 1000.max(x.max(y) / 10);
        if let (Some(ma), Some(mb)) = (ma, mb) {
            if ma.complete(sa.span_ms)
                && mb.complete(sb.span_ms)
                && comparable(ma, mb)
                && similar_duration(sa.span_ms, sb.span_ms)
            {
                let base = match &sr {
                    None => ma.value(),
                    Some(sr) => mr
                        .filter(|r| {
                            r.complete(sr.span_ms)
                                && comparable(ma, r)
                                && similar_duration(sa.span_ms, sr.span_ms)
                                && similar_duration(sb.span_ms, sr.span_ms)
                        })
                        .and_then(|r| Some((ma.value()? + r.value()?) * 0.5)),
                };
                if let Some(delta) = base
                    .zip(mb.value())
                    .map(|(a, b)| b - a)
                    .filter(|v| v.is_finite())
                {
                    let _ = write!(out, " | delta {delta:+.3} {}", ma.rate_unit());
                }
            }
        }
        out.push('\n');
    }
    if sa.omitted > 0 || sb.omitted > 0 || sr.as_ref().is_some_and(|r| r.omitted > 0) {
        out.push_str("Metric observations omitted by collector limit in at least one run.\n");
    }
    out.push_str("Delta only with complete matching units/kinds and comparable sampled spans; these are activity observations, not energy attribution.\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{extended::Telemetry, model::Gpu};

    fn sample(ms: u64, gauge: Option<f64>, counter: u64) -> Sample {
        let mut telemetry = Telemetry::default();
        if let Some(value) = gauge {
            telemetry.gauge("g", value, "W");
        }
        telemetry.counter("c", counter, "bytes");
        Sample {
            elapsed_ms: ms,
            extended: Some(telemetry),
            ..Default::default()
        }
    }

    #[test]
    fn gauges_integrate_over_observed_intervals_and_counters_skip_reset() {
        let samples = [
            sample(0, Some(10.), 100),
            sample(1000, Some(20.), 150),
            sample(2000, None, 5),
            sample(4000, Some(50.), 35),
        ];
        let stats = summaries(&samples, 1000);
        let gauge = &stats.metrics["g"];
        assert_eq!(gauge.value(), Some(15.));
        assert_eq!(gauge.covered_ms, 1000);
        let counter = &stats.metrics["c"];
        assert_eq!(counter.covered_ms, 3000);
        assert!((counter.value().unwrap() - 80. / 3.).abs() < 1e-12);
        assert!(!counter.complete(stats.span_ms));
    }

    #[test]
    fn long_sampling_gap_does_not_imply_complete_coverage() {
        let samples = [sample(0, Some(10.), 100), sample(4000, Some(20.), 150)];
        let stats = summaries(&samples, 1000);
        assert_eq!(stats.metrics["g"].value(), None);
        assert_eq!(stats.metrics["c"].value(), None);
    }

    #[test]
    fn final_window_keeps_base_gpu_sensor_domain_and_excludes_early_spike() {
        let mk = |ms, power| Sample {
            elapsed_ms: ms,
            gpus: vec![Gpu {
                id: "card0".into(),
                driver: Some("amdgpu".into()),
                power_w: Some(power),
                power_label: Some("APU PPT".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let s = Session {
            samples: vec![
                mk(0, 90.),
                mk(60_000, 30.),
                mk(120_000, 6.),
                mk(180_000, 8.),
            ],
            ..Default::default()
        };
        let stats = summaries(window(&s, None), 60_000);
        let power = &stats.metrics["base.gpu.card0.amdgpu.power.APU PPT"];
        assert_eq!(stats.span_ms, 60_000);
        assert_eq!(power.value(), Some(7.));
        assert!(power.complete(stats.span_ms));
    }

    #[test]
    fn comparison_requires_complete_identical_units_and_repeat_coverage() {
        let mk = |g| Session {
            extended_requested: true,
            samples: vec![sample(0, Some(g), 1), sample(1000, Some(g), 2)],
            ..Default::default()
        };
        let a = mk(10.);
        let b = mk(5.);
        let mut out = String::new();
        compare(&mut out, &a, &b, None, None);
        assert!(
            out.lines()
                .any(|line| line.contains("g:") && line.contains("delta -5.000 W"))
        );
        let mut r = mk(10.);
        r.samples[1].extended.as_mut().unwrap().metrics.remove("g");
        out.clear();
        compare(&mut out, &a, &b, Some(&r), None);
        assert!(
            out.lines()
                .filter(|line| line.contains("g:"))
                .all(|line| !line.contains("delta"))
        );
        r = mk(10.);
        for sample in &mut r.samples {
            sample.extended.as_mut().unwrap().metrics.insert(
                "g".into(),
                Metric::Gauge {
                    value: 10.,
                    unit: "mW".into(),
                },
            );
        }
        out.clear();
        compare(&mut out, &a, &b, Some(&r), None);
        assert!(
            out.lines()
                .filter(|line| line.contains("g:"))
                .all(|line| !line.contains("delta"))
        );
    }
}
