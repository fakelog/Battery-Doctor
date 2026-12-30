mod analysis;
mod collect;
mod extended;
mod model;
use model::Session;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HELP: &str = "Battery Doctor 0.2.0 — read-only Linux diagnostics\n\
Usage:\n  battery-doctor snapshot [--battery-only | --drm-clients] [--cutefish] [--extended]\n\
  battery-doctor record --label NAME --output FILE [--duration SECONDS] [--interval SECONDS] [--battery-only | --drm-clients] [--cutefish] [--extended]\n\
  battery-doctor diagnose --change TEXT --output-dir NEW_DIR [--duration SECONDS] [--interval SECONDS] [--settle SECONDS] [--battery-only | --drm-clients] [--cutefish] [--extended]\n  battery-doctor report FILE [--tail SECONDS]\n  battery-doctor compare A.json B.json [--repeat-baseline A2.json] [--change TEXT] [--tail SECONDS]\n\
No root required. Records no command lines, files, browser URLs or window titles.\n\
Record on battery for >=120 seconds per scenario; keep all other conditions constant.\n\
--drm-clients adds bounded per-client fdinfo sampling; --cutefish queries existing WindowDebug1.\n\
--extended adds optional CPU/memory, pressure, I/O, power and thermal telemetry.\n\
--tail selects a final sample window for all reported/comparison metrics.\n";

fn fail(s: impl Into<String>) -> Result<(), String> {
    Err(s.into())
}
fn take_value(args: &[String], i: &mut usize, key: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("Missing value for {key}"))
}
fn positive(s: &str, key: &str, min: u64, max: u64) -> Result<u64, String> {
    let n = s
        .parse::<u64>()
        .map_err(|_| format!("{key} must be an integer"))?;
    if n < min || n > max {
        return Err(format!("{key} must be {min}..={max} seconds"));
    }
    Ok(n)
}
fn load(path: &str) -> Result<Session, String> {
    let f = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let s: Session = serde_json::from_reader(f).map_err(|e| format!("{path}: {e}"))?;
    if s.schema != 1
        || s.samples.is_empty()
        || s.samples
            .windows(2)
            .any(|w| w[1].elapsed_ms <= w[0].elapsed_ms)
    {
        return Err(format!("{path}: unsupported or invalid session"));
    }
    Ok(s)
}
fn save(path: &Path, s: &Session) -> Result<(), String> {
    // Create and fill a sibling temporary file, then use a no-overwrite hard
    // link for publication. Never truncate an existing measurement.
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    let parent = path
        .parent()
        .filter(|x| !x.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = parent.join(format!(
        ".battery-doctor-{}-{}.tmp",
        std::process::id(),
        s.started_unix_s
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .map_err(|e| format!("temporary output: {e}"))?;
    let result = (|| -> Result<(), String> {
        serde_json::to_writer(&mut file, s).map_err(|e| e.to_string())?;
        file.write_all(b"\n").map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        fs::hard_link(&temp, path).map_err(|e| format!("publish {}: {e}", path.display()))?;
        Ok(())
    })();
    let _ = fs::remove_file(&temp);
    result
}
#[derive(Clone, Copy)]
struct CaptureMode {
    drm: bool,
    cutefish: bool,
    battery_only: bool,
    extended: bool,
}

fn capture(
    label: String,
    duration: u64,
    interval: u64,
    snapshot: bool,
    mode: CaptureMode,
) -> Result<Session, String> {
    let CaptureMode {
        drm,
        cutefish,
        battery_only,
        extended,
    } = mode;
    let root = Path::new("/");
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut session = Session {
        schema: 1,
        label,
        started_unix_s: started,
        requested_interval_ms: interval * 1000,
        power_profile_start: collect::power_profile(),
        power_profile_end: None,
        platform_profile: collect::platform_profile(root),
        cutefish_requested: cutefish,
        drm_clients_requested: drm,
        battery_only_requested: battery_only,
        extended_requested: extended,
        samples: Vec::new(),
    };
    let start = Instant::now();
    if !snapshot {
        eprintln!(
            "Recording {} for {} s (read-only). Leave the workload unchanged.",
            session.label, duration
        );
    }
    let mut target = 0u64;
    loop {
        let elapsed = start.elapsed().as_millis() as u64;
        session.samples.push(collect::collect_mode(
            root,
            elapsed,
            drm,
            cutefish,
            battery_only,
            extended,
        ));
        if snapshot || elapsed >= duration * 1000 {
            break;
        }
        // Sleep against a monotonic schedule, skip missed periods instead
        // of issuing bursts when collection overruns.
        target = (target + interval * 1000).min(duration * 1000);
        let spent = start.elapsed().as_millis() as u64;
        while target < spent && target < duration * 1000 {
            target = (target + interval * 1000).min(duration * 1000);
        }
        if spent < target {
            thread::sleep(Duration::from_millis(target - spent));
        }
        if session.samples.len() > 3602 {
            return Err("Sample limit exceeded.".into());
        }
    }
    session.power_profile_end = collect::power_profile();
    Ok(session)
}

fn validate_mode(
    battery_only: bool,
    drm: bool,
    cutefish: bool,
    extended: bool,
) -> Result<(), String> {
    if battery_only && (drm || cutefish || extended) {
        return fail(
            "--battery-only cannot be combined with --drm-clients, --cutefish or --extended",
        );
    }
    Ok(())
}

fn select_tail(session: &mut Session, seconds: u64) {
    if let Some(last) = session.samples.last() {
        let first_ms = last.elapsed_ms.saturating_sub(seconds * 1000);
        let first = session.samples.partition_point(|s| s.elapsed_ms < first_ms);
        session.samples.drain(..first);
    }
}

fn prompt(text: &str) -> Result<(), String> {
    eprintln!("{text} Press Enter when ready (Ctrl+C to cancel).");
    let mut line = String::new();
    if io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?
        == 0
    {
        return Err("Input closed; diagnosis stopped.".into());
    }
    Ok(())
}

fn diagnose(args: &[String]) -> Result<(), String> {
    let mut change = None;
    let mut dir = None;
    let mut duration = 180;
    let mut interval = 5;
    let mut settle = 20;
    let mut drm = false;
    let mut cutefish = false;
    let mut battery_only = false;
    let mut extended = false;
    let mut i = 1;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--change" => change = Some(take_value(args, &mut i, arg)?),
            "--output-dir" => dir = Some(PathBuf::from(take_value(args, &mut i, arg)?)),
            "--duration" => duration = positive(&take_value(args, &mut i, arg)?, arg, 120, 3600)?,
            "--interval" => interval = positive(&take_value(args, &mut i, arg)?, arg, 2, 60)?,
            "--settle" => settle = positive(&take_value(args, &mut i, arg)?, arg, 0, 120)?,
            "--drm-clients" => drm = true,
            "--cutefish" => cutefish = true,
            "--battery-only" => battery_only = true,
            "--extended" => extended = true,
            _ => return fail(format!("Unknown diagnose argument: {arg}")),
        }
        i += 1;
    }
    validate_mode(battery_only, drm, cutefish, extended)?;
    if !io::stdin().is_terminal() {
        return fail("diagnose requires an interactive terminal; use record/compare for scripts.");
    }
    let change = change.ok_or("diagnose requires --change TEXT")?;
    let dir = dir.ok_or("diagnose requires --output-dir NEW_DIR")?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|e| format!("Create new directory {}: {e}", dir.display()))?;
    let mut sessions = Vec::new();
    let prompts = [
        "A: unplug AC, use the original condition and keep the workload steady.".to_string(),
        format!(
            "B: make only this change yourself: {change}. Keep everything else exactly the same."
        ),
        "A2: restore the original condition, repeating the same workload.".to_string(),
    ];
    for (i, message) in prompts.iter().enumerate() {
        prompt(message)?;
        if settle > 0 {
            eprintln!("Settling {settle}s...");
            thread::sleep(Duration::from_secs(settle));
        }
        let check = collect::collect_mode(Path::new("/"), 0, false, false, true, false);
        if check.batteries.is_empty()
            || check.external_online.values().any(|v| *v)
            || check
                .batteries
                .iter()
                .any(|b| b.status.as_deref() != Some("Discharging"))
        {
            return fail(
                "Battery must be discharging for each stage; earlier measurements (if any) are retained.",
            );
        }
        let label = ["A", "B", "A2"][i];
        let session = capture(
            label.into(),
            duration,
            interval,
            false,
            CaptureMode {
                drm,
                cutefish,
                battery_only,
                extended,
            },
        )?;
        save(&dir.join(format!("{label}.json")), &session)?;
        let result = analysis::power(&session);
        eprintln!("Saved {label}: {:?}", result.watts);
        if result.watts.is_none() {
            return fail(
                "No valid battery power measurement; the raw session is saved for inspection.",
            );
        }
        sessions.push(session);
    }
    let result = analysis::compare(
        &sessions[0],
        &sessions[1],
        Some(&sessions[2]),
        &change,
        None,
    );
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(dir.join("comparison.txt"))
        .map_err(|e| e.to_string())?;
    file.write_all(result.as_bytes())
        .map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    print!("{result}");
    Ok(())
}

fn run() -> Result<(), String> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let Some(command) = args.first().map(String::as_str) else {
        print!("{HELP}");
        return Ok(());
    };
    match command {
        "--help" | "-h" | "help" => {
            print!("{HELP}");
            Ok(())
        }
        "--version" | "-V" => {
            println!("battery-doctor {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "snapshot" | "record" => {
            let mut drm = false;
            let mut cutefish = false;
            let mut battery_only = false;
            let mut extended = false;
            let mut label = "snapshot".to_owned();
            let mut output = None;
            let mut duration = 180u64;
            let mut interval = 5u64;
            let mut i = 1;
            while let Some(arg) = args.get(i) {
                match arg.as_str() {
                    "--drm-clients" => drm = true,
                    "--cutefish" => cutefish = true,
                    "--battery-only" => battery_only = true,
                    "--extended" => extended = true,
                    "--label" if command == "record" => label = take_value(&args, &mut i, arg)?,
                    "--output" if command == "record" => {
                        output = Some(PathBuf::from(take_value(&args, &mut i, arg)?))
                    }
                    "--duration" if command == "record" => {
                        duration = positive(&take_value(&args, &mut i, arg)?, arg, 2, 3600)?
                    }
                    "--interval" if command == "record" => {
                        interval = positive(&take_value(&args, &mut i, arg)?, arg, 1, 60)?
                    }
                    _ => return fail(format!("Unknown argument: {arg}")),
                }
                i += 1;
            }
            validate_mode(battery_only, drm, cutefish, extended)?;
            let output = if command == "record" {
                Some(output.ok_or("record requires --output FILE")?)
            } else {
                None
            };
            if output.as_ref().is_some_and(|p| p.exists()) {
                return fail("Output already exists; choose another filename.");
            }
            let session = capture(
                label,
                duration,
                interval,
                command == "snapshot",
                CaptureMode {
                    drm,
                    cutefish,
                    battery_only,
                    extended,
                },
            )?;
            if let Some(path) = output {
                save(&path, &session)?;
                print!("{}", analysis::report(&session, None));
                eprintln!("Saved {}", path.display());
            } else {
                serde_json::to_writer_pretty(io::stdout(), &session).map_err(|e| e.to_string())?;
                println!();
            }
            Ok(())
        }
        "diagnose" => diagnose(&args),
        "report" => {
            let path = args.get(1).ok_or("report requires a session filename")?;
            let tail = match args.len() {
                2 => None,
                4 if args[2] == "--tail" => Some(positive(&args[3], "--tail", 1, 3600)?),
                _ => {
                    return fail(
                        "report requires one session filename and optional --tail SECONDS",
                    );
                }
            };
            let mut session = load(path)?;
            if let Some(seconds) = tail {
                select_tail(&mut session, seconds);
            }
            print!("{}", analysis::report(&session, tail));
            Ok(())
        }
        "compare" => {
            if args.len() < 3 {
                return fail("compare requires A.json and B.json");
            }
            let mut a = load(&args[1])?;
            let mut b = load(&args[2])?;
            let mut repeat = None;
            let mut change = "unspecified".to_owned();
            let mut tail = None;
            let mut i = 3;
            while let Some(arg) = args.get(i) {
                match arg.as_str() {
                    "--repeat-baseline" => repeat = Some(load(&take_value(&args, &mut i, arg)?)?),
                    "--change" => change = take_value(&args, &mut i, arg)?,
                    "--tail" => {
                        tail = Some(positive(&take_value(&args, &mut i, arg)?, arg, 1, 3600)?)
                    }
                    _ => return fail(format!("Unknown compare argument: {arg}")),
                }
                i += 1;
            }
            if let Some(seconds) = tail {
                select_tail(&mut a, seconds);
                select_tail(&mut b, seconds);
                if let Some(r) = &mut repeat {
                    select_tail(r, seconds);
                }
            }
            print!(
                "{}",
                analysis::compare(&a, &b, repeat.as_ref(), &change, tail)
            );
            Ok(())
        }
        _ => fail(format!("Unknown command: {command}\n{HELP}")),
    }
}
fn main() {
    if let Err(e) = run() {
        eprintln!("battery-doctor: {e}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use crate::model::Sample;

    #[test]
    fn tail_uses_only_actual_samples_at_or_after_cutoff() {
        let mut s = Session {
            samples: [0, 60_000, 119_999, 120_001, 180_000]
                .into_iter()
                .map(|elapsed_ms| Sample {
                    elapsed_ms,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        select_tail(&mut s, 60);
        assert_eq!(s.samples[0].elapsed_ms, 120_001);
        assert_eq!(s.samples.len(), 2);
    }

    #[test]
    fn old_schema_does_not_require_extended_fields() {
        let s = Session {
            schema: 1,
            samples: vec![Sample::default()],
            ..Default::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("\"extended\""));
        assert!(!json.contains("extended_requested"));
        let old: Session = serde_json::from_str(&json).unwrap();
        assert!(!old.extended_requested);
        assert!(old.samples[0].extended.is_none());
    }

    #[test]
    fn lightweight_mode_rejects_detailed_observers() {
        assert!(validate_mode(true, false, false, true).is_err());
        assert!(validate_mode(true, true, false, false).is_err());
        assert!(validate_mode(true, false, true, false).is_err());
        assert!(validate_mode(true, false, false, false).is_ok());
    }
}
