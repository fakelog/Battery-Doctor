# Battery Doctor

[Русский](README.ru.md)

A lightweight, read-only Linux energy diagnostics CLI written in Rust. Battery Doctor records battery discharge alongside CPU, GPU, display and compositor activity so you can compare workloads and investigate power regressions. It is desktop-independent; Cutefish diagnostics are optional.

This is an experimental collector (0.2.0), not a calibrated per-application power meter.

## Build and run

Requires Rust 1.85 or newer and Linux.

```sh
cargo build --release --locked
./target/release/battery-doctor --version
./target/release/battery-doctor snapshot
```

A static x86_64 Linux build is also produced by the CI workflow. Download the artifact from a successful run in GitHub Actions.

## Reproduce a power comparison

Unplug AC power. Keep brightness, workload and other settings fixed. Allow the system to stabilize after each change. Example: compare the same active workspace at 120 Hz and 60 Hz, then restore 120 Hz.

```sh
battery-doctor diagnose --change "120 Hz to 60 Hz" \
  --output-dir measurements --duration 180 --interval 5 --settle 60 \
  --drm-clients --cutefish
```

Use the full path to the built binary if it is not on PATH. The interactive workflow asks you to make and reverse the change manually; it never changes system settings. It records A, B and A2, and writes a comparison.

Alternatively, collect individual readings:

```sh
battery-doctor record --label "Active workspace at 120 Hz" --duration 180 \
  --interval 5 --drm-clients --cutefish --output baseline.json
battery-doctor report baseline.json
battery-doctor compare baseline.json changed.json --repeat-baseline restored.json \
  --change "Refresh rate"
```

The optional `--cutefish` flag uses the compositor's existing read-only `org.cutefish.WindowDebug1.OutputStats` via `busctl`. If unavailable, the report explicitly says so. The optional `--drm-clients` flag samples visible DRM fdinfo counters with bounded work; permission errors and incomplete coverage are reported. Omit both flags for general Linux diagnostics. Use `--battery-only` as an observer-overhead control; it is incompatible with `--drm-clients`, `--cutefish` and `--extended`.

## Extended measurements

```sh
battery-doctor record --extended --cutefish --drm-clients --label idle --duration 180 --interval 5 --output A.json
battery-doctor report A.json --tail 60
battery-doctor compare A.json B.json --repeat-baseline A2.json --tail 60
```

`--extended` adds optional per-CPU activity counters, memory/swap/pressure, block I/O and network counters, GPU VRAM/GTT and clocks, thermal/fan sensors, battery electrical/charge details, runtime power-management residency and suspend counters. Unsupported or unreadable metrics are omitted. Hardware reads are bounded; the mode is intentionally more expensive than battery-only. Dynamic GPU sensors are not read when runtime power state is inactive or unknown.

The extended report and comparison default to the final at most 60 seconds; `--tail N` selects the same final window for all statistics. Rates are differences over valid adjacent intervals; gauges are time-weighted, missing/reset intervals reduce coverage rather than becoming zero. A delta is shown only for matching units and complete coverage. The original full-session power calculation remains the default; short selected windows are exploratory, not proof of repeated effects.

Cutefish diagnostics additionally expose accepted/native presentation events, rendering attempts/swaps, callback-only work, VRR states, and rolling draw timing. Process CPU time in output stats is global and must not be summed between monitors; reported rolling p50/p95 are not percentiles of the whole recording.

## Interpretation

- Battery power is whole-machine discharge: use the energy counter when available, or estimate from sampled power/current × voltage. Reject charging or externally powered intervals.
- CPU time and DRM client engine time indicate activity, not watts attributable to applications. Shared DRM clients are counted once; missing counters are not assumed to be zero.
- AMDGPU PPT and RAPL domains may overlap (APU PPT can include CPU); do not add them together.
- Compositor statistics are rates calculated from cumulative counters. A high repaint rate or zero direct-scanout frames is not itself proof of a bug.
- A/B/A comparisons check drift and the observed gauge step before calling an effect repeatable. Reproduction on a particular compositor requires testing that exact build.

## Privacy

No root privileges, daemon installation, application control or setting changes. The collector records process names and identifiers but not command lines, window titles, browser URLs or files. JSON contains local hardware and process telemetry: inspect and redact it before posting publicly. The CLI writes new measurement files with restricted permissions and refuses to overwrite an existing file.

## Tests

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

MIT licensed. See [LICENSE](LICENSE).
