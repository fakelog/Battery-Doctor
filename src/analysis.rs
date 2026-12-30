use crate::model::*;
use std::collections::BTreeMap;

#[derive(Debug, PartialEq)]
pub struct PowerResult {
    pub elapsed_s: f64,
    pub batteries: Vec<String>,
    pub valid_discharge: bool,
    pub watts: Option<f64>,
    pub method: &'static str,
    pub direct_watts: Option<f64>,
    pub energy_used_wh: Option<f64>,
    pub gauge_step_w: Option<f64>,
    pub note: &'static str,
}
pub fn duration(s: &Session) -> f64 {
    match (s.samples.first(), s.samples.last()) {
        (Some(a), Some(b)) => b.elapsed_ms.saturating_sub(a.elapsed_ms) as f64 / 1000.,
        _ => 0.,
    }
}
fn battery_ids(s: &Sample) -> Vec<String> {
    let mut ids = s.batteries.iter().map(|b| b.id.clone()).collect::<Vec<_>>();
    ids.sort();
    ids
}
fn energy(s: &Sample) -> Option<f64> {
    s.batteries
        .iter()
        .map(|b| b.energy_wh.filter(|v| v.is_finite() && *v >= 0.))
        .sum()
}
fn point_power(s: &Sample) -> Option<f64> {
    s.batteries
        .iter()
        .map(|b| b.power_w.filter(|v| v.is_finite() && *v > 0.))
        .sum()
}
pub fn power(s: &Session) -> PowerResult {
    let elapsed = duration(s);
    let ids = s.samples.first().map(battery_ids).unwrap_or_default();
    let valid = !ids.is_empty()
        && s.samples.iter().all(|x| {
            battery_ids(x) == ids
                && !x.external_online.values().any(|v| *v)
                && x.batteries
                    .iter()
                    .all(|b| b.status.as_deref() == Some("Discharging"))
        });
    let mut p = PowerResult {
        elapsed_s: elapsed,
        batteries: ids,
        valid_discharge: valid,
        watts: None,
        method: "unavailable",
        direct_watts: None,
        energy_used_wh: None,
        gauge_step_w: None,
        note: "",
    };
    if !valid {
        p.note = "Battery missing, charging/not discharging, unknown status, external power online or battery set changed.";
        return p;
    }
    if elapsed <= 0. {
        p.note = "Single snapshot; no measured interval energy.";
        p.direct_watts = s.samples.first().and_then(point_power);
        return p;
    }
    // Trapezoidal, time-weighted average of valid samples; missing samples
    // invalidate the average instead of assuming zero or filling gaps.
    let mut watt_seconds = 0.;
    let mut direct_ok = true;
    for w in s.samples.windows(2) {
        let dt = w[1].elapsed_ms.saturating_sub(w[0].elapsed_ms) as f64 / 1000.;
        match (point_power(&w[0]), point_power(&w[1])) {
            (Some(a), Some(b)) if dt > 0. => watt_seconds += (a + b) * 0.5 * dt,
            _ => direct_ok = false,
        }
    }
    if direct_ok && watt_seconds > 0. {
        p.direct_watts = Some(watt_seconds / elapsed);
    }
    // Use real energy counters, never derive changing energy from instantaneous
    // voltage and charge. A rising/flat gauge is not a 0 W measurement.
    let monotonic = s
        .samples
        .windows(2)
        .all(|w| match (energy(&w[0]), energy(&w[1])) {
            (Some(a), Some(b)) => b <= a,
            _ => false,
        });
    let gauge = s
        .samples
        .first()
        .and_then(energy)
        .zip(s.samples.last().and_then(energy));
    if monotonic {
        if let Some((first, last)) = gauge {
            let used = first - last;
            if used > 0. {
                p.energy_used_wh = Some(used);
                p.watts = Some(used * 3600. / elapsed);
                p.method = "energy_now delta";
                p.gauge_step_w = s
                    .samples
                    .windows(2)
                    .filter_map(|w| Some(energy(&w[0])? - energy(&w[1])?))
                    .filter(|d| *d > 1e-9)
                    .min_by(f64::total_cmp)
                    .map(|d| d * 3600. / elapsed);
                p.note = "Total battery power, not individual-process energy.";
                return p;
            }
        }
    }
    if let Some(w) = p.direct_watts {
        p.watts = Some(w);
        p.method = "sampled power/current estimate";
        p.note = "Energy gauge flat, nonmonotonic or unavailable; use sensor average cautiously.";
    } else {
        p.note = "No reliable falling energy gauge or complete positive power samples.";
    }
    p
}
fn f(v: Option<f64>, units: &str) -> String {
    v.map(|x| format!("{x:.2} {units}"))
        .unwrap_or_else(|| "unavailable".into())
}
fn fmt_w(p: &PowerResult) -> String {
    f(p.watts, "W")
}
fn process_cpu(s: &Session) -> Vec<(String, f64)> {
    let mut ticks: BTreeMap<String, u64> = BTreeMap::new();
    let mut total = 0u64;
    for w in s.samples.windows(2) {
        let (Some(a), Some(b)) = (w[0].cpu.total_ticks, w[1].cpu.total_ticks) else {
            continue;
        };
        let Some(dt) = b.checked_sub(a).filter(|x| *x > 0) else {
            continue;
        };
        total = total.saturating_add(dt);
        let old = w[0]
            .processes
            .iter()
            .map(|p| ((p.pid, p.start_ticks), p))
            .collect::<BTreeMap<_, _>>();
        for p in &w[1].processes {
            if let Some(prev) = old.get(&(p.pid, p.start_ticks)) {
                if let Some(d) = p.cpu_ticks.checked_sub(prev.cpu_ticks) {
                    *ticks.entry(p.comm.clone()).or_default() += d;
                }
            }
        }
    }
    let mut rows = ticks
        .into_iter()
        .filter(|(_, x)| *x > 0 && total > 0)
        .map(|(name, t)| (name, t as f64 / total as f64 * 100.))
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    rows
}
fn gpu_seconds(s: &Session) -> Vec<(String, String, f64)> {
    let mut sums: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut previous: BTreeMap<String, DrmClient> = BTreeMap::new();
    for sample in &s.samples {
        let mut next = BTreeMap::new();
        for c in &sample.drm_clients {
            let mut current = c.clone();
            if let Some(prev) = previous
                .get(&c.key)
                .filter(|p| p.owners == c.owners && p.driver == c.driver)
            {
                let owners = c.owners.join("+");
                for (engine, value) in &mut current.engines_ns {
                    if let Some(high) = prev.engines_ns.get(engine) {
                        let delta = value.saturating_sub(*high);
                        let total = sums.entry((owners.clone(), engine.clone())).or_default();
                        *total = total.saturating_add(delta);
                        *value = (*value).max(*high);
                    }
                }
            }
            next.insert(c.key.clone(), current);
        }
        previous = next;
    }
    let mut rows = sums
        .into_iter()
        .filter(|(_, v)| *v > 0)
        .map(|((app, e), ns)| (app, e, ns as f64 / 1e9))
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| b.2.total_cmp(&a.2));
    rows
}
fn delta_counter(a: u64, b: u64, max: Option<u64>) -> Option<u64> {
    if b >= a {
        return Some(b - a);
    }
    let max = max?;
    if max == 0 || a >= max || b >= max {
        return None;
    }
    max.checked_sub(a)?.checked_add(b)
}
fn zone_rates(s: &Session) -> Vec<(String, f64)> {
    let mut acc: BTreeMap<String, (u64, f64)> = BTreeMap::new();
    for w in s.samples.windows(2) {
        let dt = w[1].elapsed_ms.saturating_sub(w[0].elapsed_ms) as f64 / 1000.;
        if dt <= 0. {
            continue;
        }
        for z in &w[1].power_zones {
            if let Some(a) = w[0]
                .power_zones
                .iter()
                .find(|a| a.path == z.path && a.name == z.name)
            {
                if let Some(d) = delta_counter(a.energy_uj, z.energy_uj, z.max_energy_range_uj) {
                    let entry = acc.entry(format!("{} ({})", z.name, z.path)).or_default();
                    entry.0 += d;
                    entry.1 += dt;
                }
            }
        }
    }
    acc.into_iter()
        .filter_map(|(n, (e, t))| (t > 0.).then_some((n, e as f64 / 1e6 / t)))
        .collect()
}
fn idle(s: &Session) -> BTreeMap<String, f64> {
    let mut values: BTreeMap<String, u64> = BTreeMap::new();
    let mut total = 0u64;
    let (Some(first), Some(last)) = (s.samples.first(), s.samples.last()) else {
        return BTreeMap::new();
    };
    for (key, current) in &last.cpu.idle_state_us {
        if let Some(d) = first
            .cpu
            .idle_state_us
            .get(key)
            .and_then(|v| current.checked_sub(*v))
        {
            let name = key.split_once('/').map(|(_, x)| x).unwrap_or(key);
            *values.entry(name.to_owned()).or_default() += d;
            total += d;
        }
    }
    if total == 0 {
        return BTreeMap::new();
    }
    values
        .into_iter()
        .map(|(k, v)| (k, 100. * v as f64 / total as f64))
        .collect()
}
fn output_counters(s: &Session) -> Vec<(String, BTreeMap<String, f64>)> {
    let mut output: BTreeMap<String, BTreeMap<String, (u64, f64)>> = BTreeMap::new();
    for w in s.samples.windows(2) {
        let dt = w[1].elapsed_ms.saturating_sub(w[0].elapsed_ms) as f64 / 1000.;
        if dt <= 0. {
            continue;
        }
        for curr in &w[1].compositor {
            let Some(prev) = w[0].compositor.iter().find(|p| p.output == curr.output) else {
                continue;
            };
            // Restart/reset invalidates counter comparison for this interval.
            if curr
                .counters
                .get("duration-ms")
                .zip(prev.counters.get("duration-ms"))
                .is_some_and(|(c, p)| c < p)
            {
                continue;
            }
            for (key, c) in &curr.counters {
                if let Some(d) = prev.counters.get(key).and_then(|p| c.checked_sub(*p)) {
                    let entry = output
                        .entry(curr.output.clone())
                        .or_default()
                        .entry(key.clone())
                        .or_default();
                    entry.0 += d;
                    entry.1 += dt;
                }
            }
        }
    }
    output
        .into_iter()
        .map(|(name, c)| {
            (
                name,
                c.into_iter()
                    .filter_map(|(k, (n, t))| (t > 0.).then_some((k, n as f64 / t)))
                    .collect(),
            )
        })
        .collect()
}
fn configuration(s: &Session) -> (Vec<Backlight>, Vec<Connector>, Vec<(String, String)>) {
    let Some(last) = s.samples.last() else {
        return Default::default();
    };
    let mut b = last.backlights.clone();
    b.sort_by(|a, b| a.id.cmp(&b.id));
    let mut c = last.connectors.clone();
    c.sort_by(|a, b| a.id.cmp(&b.id));
    let mut hz = last
        .compositor
        .iter()
        .filter_map(|o| o.refresh_hz.map(|v| (o.output.clone(), format!("{v:.3}"))))
        .collect::<Vec<_>>();
    hz.sort();
    (b, c, hz)
}
pub fn report(s: &Session, tail: Option<u64>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let p = power(s);
    let _ = writeln!(
        out,
        "Battery Doctor | {} | {} samples | {:.1} s",
        s.label,
        s.samples.len(),
        p.elapsed_s
    );
    if let Some(seconds) = tail {
        let _ = writeln!(
            out,
            "All metrics selected from the final at most {seconds}s (profile metadata refers to the original run)."
        );
    }
    let _ = writeln!(out, "Battery discharge: {} [{}]", fmt_w(&p), p.method);
    let _ = writeln!(
        out,
        "Sensor average: {}; energy used: {}",
        f(p.direct_watts, "W"),
        f(p.energy_used_wh, "Wh")
    );
    let _ = writeln!(out, "{}", p.note);
    if let Some(step) = p.gauge_step_w {
        let _ = writeln!(
            out,
            "Smallest observed energy step, expressed over interval: {step:.3} W (conservative resolution proxy, not calibrated uncertainty)."
        );
    }
    let _ = writeln!(
        out,
        "Collector mode: {}",
        if s.battery_only_requested {
            "battery-only (no GPU/display scans)"
        } else if s.extended_requested {
            "extended"
        } else {
            "full"
        }
    );
    if s.samples.iter().all(|x| x.external_online.is_empty()) {
        let _ = writeln!(out, "External power-source telemetry unavailable.");
    }
    let _ = writeln!(
        out,
        "Power profile: {:?} -> {:?} (platform {:?})",
        s.power_profile_start, s.power_profile_end, s.platform_profile
    );
    if let Some(last) = s.samples.last() {
        for b in &last.batteries {
            let health = b
                .full_wh
                .zip(b.design_wh)
                .filter(|(_, design)| *design > 0.)
                .map(|(full, design)| full / design * 100.);
            let _ = writeln!(
                out,
                "  {} {:?}; charge {}; full {}; design {}; health {}",
                b.id,
                b.status,
                f(b.capacity_pct, "%"),
                f(b.full_wh, "Wh"),
                f(b.design_wh, "Wh"),
                f(health, "%")
            );
        }
        for b in &last.backlights {
            let pct = b
                .brightness
                .zip(b.max_brightness)
                .filter(|(_, m)| *m > 0)
                .map(|(v, m)| v as f64 / m as f64 * 100.);
            let _ = writeln!(out, "Backlight {} {}", b.id, f(pct, "%"));
        }
        for c in last
            .connectors
            .iter()
            .filter(|c| c.status.as_deref() == Some("connected"))
        {
            let _ = writeln!(out, "Display {} connected, enabled {:?}", c.id, c.enabled);
        }
        for g in &last.gpus {
            let _ = writeln!(
                out,
                "GPU {} {:?} runtime {:?}; busy {}; power {} ({:?}); GFX {:?}; memory {:?}",
                g.id,
                g.driver,
                g.runtime_status,
                f(g.busy_pct, "%"),
                f(g.power_w, "W"),
                g.power_label,
                g.sclk,
                g.mclk
            );
        }
        let collection = s.samples.iter().map(|s| s.collection_ms).sum::<u64>() as f64;
        let overhead = if p.elapsed_s > 0. {
            Some(100. * collection / (p.elapsed_s * 1000.))
        } else {
            None
        };
        let _ = writeln!(
            out,
            "Collector elapsed in reads/calls: {:.0} ms total ({} of wall time, NOT CPU usage).",
            collection,
            f(overhead, "%")
        );
        let _ = writeln!(
            out,
            "Process visibility: {}/{} read; missing {} at final sample.",
            last.process_coverage.read, last.process_coverage.seen, last.process_coverage.failed
        );
        if last.drm_coverage.enabled {
            let _ = writeln!(
                out,
                "DRM client scan: {} clients, {} FD examined, failures {}, budget exhausted {}.",
                last.drm_coverage.clients,
                last.drm_coverage.fds_examined,
                last.drm_coverage.failed,
                last.drm_coverage.budget_exhausted
            );
        }
    }
    if p.elapsed_s > 0. {
        let _ = writeln!(
            out,
            "\nProcess CPU share (% of all CPU time; sampled surviving identities):"
        );
        for (n, v) in process_cpu(s).iter().take(12) {
            let _ = writeln!(out, "  {:>7.2}% {}", v, n.escape_default());
        }
        if let (Some(a), Some(b)) = (s.samples.first(), s.samples.last()) {
            let rate = a
                .cpu
                .context_switches
                .zip(b.cpu.context_switches)
                .and_then(|(a, b)| b.checked_sub(a))
                .map(|v| v as f64 / p.elapsed_s);
            let _ = writeln!(out, "Context switches/s (not wakeups): {}", f(rate, "/s"));
        }
        for (name, pct) in idle(s) {
            let _ = writeln!(
                out,
                "CPU idle {}: {:.1}% of recorded idle-state residency",
                name, pct
            );
        }
        let gpu = gpu_seconds(s);
        if !gpu.is_empty() {
            let _ = writeln!(
                out,
                "\nDRM client engine seconds (shared clients counted once, not watts):"
            );
            for (owner, engine, sec) in gpu.iter().take(16) {
                let _ = writeln!(
                    out,
                    "  {:>8.3} s {} / {}",
                    sec,
                    owner.escape_default(),
                    engine
                );
            }
        }
        for (name, watts) in zone_rates(s) {
            let _ = writeln!(
                out,
                "Energy domain {}: {:.2} W (domains can overlap; do not sum)",
                name, watts
            );
        }
        for (name, c) in output_counters(s) {
            let get = |k: &str| f(c.get(k).copied(), "/s");
            let _ = writeln!(
                out,
                "Cutefish {}: renders {}, requests {}, skipped {}, KMS commits {}, scanout {}, overlay {}",
                name,
                get("renders"),
                get("requests"),
                get("skipped"),
                get("KMS-commits"),
                get("direct-scanout-frames"),
                get("overlay-frames")
            );
            let reason_names = ["startup", "resume", "scene", "surface", "decoration"];
            if reason_names
                .iter()
                .any(|r| c.contains_key(&format!("reason-{r}")))
            {
                let reason_rates = reason_names
                    .iter()
                    .map(|r| format!("{r} {}", get(&format!("reason-{r}"))))
                    .collect::<Vec<_>>();
                let _ = writeln!(
                    out,
                    "  repaint requests by reason: {}",
                    reason_rates.join(", ")
                );
            }
            if let Some(last) = s
                .samples
                .last()
                .and_then(|x| x.compositor.iter().find(|o| o.output == name))
            {
                let _ = writeln!(
                    out,
                    "  Native refresh {}; pacing {}",
                    f(last.refresh_hz, "Hz"),
                    f(last.pacing_hz, "Hz")
                );
            }
        }
    }
    if s.cutefish_requested && !s.samples.iter().any(|x| x.compositor_available) {
        let _ = writeln!(
            out,
            "Cutefish WindowDebug1 unavailable. No frame rate inferred."
        );
    }
    if let Some(last) = s.samples.last() {
        for output in &last.compositor {
            let mut state = output
                .states
                .iter()
                .map(|(key, value)| format!("{}={}", key.escape_default(), value.escape_default()))
                .collect::<Vec<_>>();
            for key in ["last-kernel-sequence", "last-kernel-time-ms"] {
                if let Some(value) = output.gauges.get(key) {
                    state.push(format!("{key}={value}"));
                }
            }
            if !state.is_empty() {
                let _ = writeln!(
                    out,
                    "Cutefish {} state: {}",
                    output.output.escape_default(),
                    state.join(", ")
                );
            }
        }
        let active = last
            .devices
            .iter()
            .filter(|d| d.runtime_status.as_deref() == Some("active"))
            .count();
        let _ = writeln!(
            out,
            "Runtime PM: {} active of {} visible PCI/USB device entries (not evidence of a power fault).",
            active,
            last.devices.len()
        );
    }
    crate::extended::report::report(&mut out, s, tail);
    out
}
pub fn compare(
    a: &Session,
    b: &Session,
    repeat: Option<&Session>,
    change: &str,
    tail: Option<u64>,
) -> String {
    let mut out = compare_power(a, b, repeat, change, tail);
    // Activity telemetry is useful even when battery power cannot be established.
    crate::extended::report::compare(&mut out, a, b, repeat, tail);
    out
}
fn compare_power(
    a: &Session,
    b: &Session,
    repeat: Option<&Session>,
    change: &str,
    tail: Option<u64>,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let (pa, pb) = (power(a), power(b));
    let _ = writeln!(
        out,
        "Comparison: {} -> {}\nIntervention: {}",
        a.label, b.label, change
    );
    let _ = writeln!(
        out,
        "A: {} [{}], {:.0}s\nB: {} [{}], {:.0}s",
        fmt_w(&pa),
        pa.method,
        pa.elapsed_s,
        fmt_w(&pb),
        pb.method,
        pb.elapsed_s
    );
    if let Some(seconds) = tail {
        let _ = writeln!(
            out,
            "All metrics selected from the final at most {seconds}s (profile metadata refers to the original runs)."
        );
    }
    let (Some(aw), Some(bw)) = (pa.watts, pb.watts) else {
        out.push_str(
            "INCONCLUSIVE: require two valid discharging intervals with usable sensors.\n",
        );
        return out;
    };
    if pa.batteries != pb.batteries {
        out.push_str("INCONCLUSIVE: battery identities differ.\n");
        return out;
    }
    let (base, drift, repeated, resolution, repeat_w, repeat_short) = if let Some(r) = repeat {
        let pr = power(r);
        let _ = writeln!(
            out,
            "A2: {} [{}], {:.0}s",
            fmt_w(&pr),
            pr.method,
            pr.elapsed_s
        );
        let Some(v) = pr.watts else {
            out.push_str("INCONCLUSIVE: repeat baseline has no valid battery-power result.\n");
            return out;
        };
        if pr.batteries != pa.batteries
            || pr.method != pa.method
            || configuration(a) != configuration(r)
            || a.battery_only_requested != r.battery_only_requested
            || a.drm_clients_requested != r.drm_clients_requested
            || a.cutefish_requested != r.cutefish_requested
            || a.extended_requested != r.extended_requested
            || a.power_profile_start != r.power_profile_start
            || a.platform_profile != r.platform_profile
            || a.power_profile_start != a.power_profile_end
            || r.power_profile_start != r.power_profile_end
        {
            out.push_str("INCONCLUSIVE: repeat baseline differs in battery, sensor method, visible configuration or profile.\n");
            return out;
        }
        if pr.elapsed_s < 120. && tail.is_none() {
            out.push_str("INCONCLUSIVE: repeat baseline too short; use at least 120 s.\n");
            return out;
        }
        (
            (aw + v) / 2.,
            (aw - v).abs(),
            true,
            pa.gauge_step_w
                .unwrap_or(0.)
                .max(pr.gauge_step_w.unwrap_or(0.))
                + pb.gauge_step_w.unwrap_or(0.),
            v,
            pr.elapsed_s < 120.,
        )
    } else {
        (aw, 0., false, 0., aw, false)
    };
    let difference = bw - base;
    let _ = writeln!(
        out,
        "Observed B minus baseline: {difference:+.2} W ({:+.1}%).",
        difference / base * 100.
    );
    if a.battery_only_requested != b.battery_only_requested
        || a.drm_clients_requested != b.drm_clients_requested
        || a.cutefish_requested != b.cutefish_requested
        || a.extended_requested != b.extended_requested
    {
        out.push_str("Collector mode differs: confirm that observer overhead is the intended intervention.\n");
    }
    if configuration(a) != configuration(b) {
        out.push_str("Display/backlight/connector metadata changed; confirm this was the intended intervention.\n");
    }
    if a.power_profile_start != b.power_profile_start || a.platform_profile != b.platform_profile {
        out.push_str("Power profile differs; confirm this was the intended intervention.\n");
    }
    if pa.method != pb.method
        || pa.elapsed_s < 120.
        || pb.elapsed_s < 120.
        || repeat_short
        || a.power_profile_start != a.power_profile_end
        || b.power_profile_start != b.power_profile_end
    {
        out.push_str("INCONCLUSIVE: mixed estimation methods, short interval (<120s), or power profile changed during a run.\n");
    } else if !repeated {
        out.push_str(
            "OBSERVED ONLY: repeat baseline (A2) after restoring conditions to estimate drift.\n",
        );
    } else if drift > 0.4_f64.max(base * 0.10) {
        let _ = writeln!(
            out,
            "INCONCLUSIVE: baseline drift {drift:.2} W too large. Re-run with stable load/temperature."
        );
    } else if (bw - aw).signum() != (bw - repeat_w).signum()
        || (bw - aw).abs().min((bw - repeat_w).abs())
            <= 0.3_f64.max(drift).max(base * 0.05).max(resolution)
    {
        let _ = writeln!(
            out,
            "INCONCLUSIVE: difference from both baselines must exceed conservative drift/noise and observed gauge-step threshold ({resolution:.3} W)."
        );
    } else {
        let _ = writeln!(
            out,
            "REPEATED BASELINE: difference exceeds measured baseline drift ({drift:.2} W) and conservative threshold."
        );
        out.push_str("Evidence consistent with the stated intervention, not exact attribution: verify all other conditions stayed unchanged.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(w: f64, status: &str, duration_ms: u64) -> Session {
        let start = 50.;

        let battery = |energy| Battery {
            id: "BAT0".into(),
            status: Some(status.into()),
            energy_wh: Some(energy),
            power_w: Some(w),
            ..Default::default()
        };
        Session {
            schema: 1,
            label: "fixture".into(),
            samples: (0..=duration_ms.div_ceil(5000))
                .map(|i| {
                    let elapsed_ms = (i * 5000).min(duration_ms);
                    Sample {
                        elapsed_ms,
                        batteries: vec![battery(start - w * elapsed_ms as f64 / 3_600_000.)],
                        ..Default::default()
                    }
                })
                .collect(),
            ..Default::default()
        }
    }
    #[test]
    fn real_energy_delta() {
        let s = fixture(8., "Discharging", 180000);
        let p = power(&s);
        assert!((p.watts.unwrap() - 8.).abs() < 1e-9);
        assert_eq!(p.method, "energy_now delta");
    }
    #[test]
    fn charging_rejected() {
        let s = fixture(8., "Charging", 180000);
        assert!(power(&s).watts.is_none());
    }
    #[test]
    fn disappeared_battery_not_zero() {
        let mut s = fixture(8., "Discharging", 180000);
        s.samples[1].batteries.clear();
        assert!(power(&s).watts.is_none());
    }
    #[test]
    fn flat_sensor_fallback() {
        let mut s = fixture(5., "Discharging", 120000);
        for sample in &mut s.samples {
            sample.batteries[0].energy_wh = Some(50.);
        }
        assert_eq!(power(&s).watts, Some(5.));
        assert_eq!(power(&s).method, "sampled power/current estimate");
    }
    #[test]
    fn compare_does_not_overpromise() {
        let a = fixture(8., "Discharging", 180000);
        let b = fixture(6., "Discharging", 180000);
        let a2 = fixture(8.1, "Discharging", 180000);
        assert!(compare(&a, &b, None, "refresh", None).contains("OBSERVED ONLY"));
        assert!(compare(&a, &b, Some(&a2), "refresh", None).contains("REPEATED BASELINE"));
        let drifting = fixture(10., "Discharging", 180000);
        assert!(compare(&a, &b, Some(&drifting), "refresh", None).contains("baseline drift"));
    }
    #[test]
    fn external_power_rejected() {
        let mut s = fixture(8., "Discharging", 180000);
        s.samples[1].external_online.insert("AC".into(), true);
        assert!(power(&s).watts.is_none());
    }
    #[test]
    fn coarse_gauge_not_proof() {
        let coarse = |w| {
            let mut s = fixture(w, "Discharging", 300000);
            for sample in &mut s.samples {
                let e = sample.batteries[0].energy_wh.unwrap();
                sample.batteries[0].energy_wh = Some((e * 10.).round() / 10.);
            }
            s
        };
        assert!(
            compare(&coarse(8.), &coarse(7.), Some(&coarse(8.)), "test", None)
                .contains("INCONCLUSIVE")
        );
    }
    #[test]
    fn nonmonotonic_drm_highwater() {
        let mut s = fixture(8., "Discharging", 10000);
        for (sample, n) in s.samples.iter_mut().zip([100, 90, 110]) {
            sample.drm_clients.push(DrmClient {
                key: "device:1".into(),
                driver: "amdgpu".into(),
                owners: vec!["test".into()],
                engines_ns: BTreeMap::from([("gfx".into(), n)]),
            });
        }
        assert_eq!(gpu_seconds(&s), vec![("test".into(), "gfx".into(), 10e-9)]);
        s.samples[1].drm_clients.clear();
        assert!(gpu_seconds(&s).is_empty());
    }
    #[test]
    fn zone_wrap() {
        assert_eq!(delta_counter(90, 10, Some(100)), Some(20));
        assert_eq!(delta_counter(90, 10, None), None);
    }
    #[test]
    fn process_pid_reuse() {
        let mut s = fixture(8., "Discharging", 1000);
        s.samples[0].cpu.total_ticks = Some(1000);
        s.samples[1].cpu.total_ticks = Some(1100);
        s.samples[0].processes = vec![Process {
            pid: 10,
            start_ticks: 1,
            comm: "old".into(),
            cpu_ticks: 4,
        }];
        s.samples[1].processes = vec![Process {
            pid: 10,
            start_ticks: 3,
            comm: "new".into(),
            cpu_ticks: 20,
        }];
        assert!(process_cpu(&s).is_empty());
    }
}
