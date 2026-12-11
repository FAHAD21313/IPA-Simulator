mod arm64;
mod cpu;
mod error;
// Font rasterization is consumed by the Win32 window; on other platforms
// the stub window does not paint, so font helpers are legitimately unused.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod font;
mod isa;
mod isa_tables;
mod loader;
mod macho;
mod package;
mod profile;
mod report;
mod translator;
mod x86_64;
// Host window backends share one API: Win32/GDI on Windows, X11 on
// Linux, and a no-window stub everywhere else.
#[cfg(target_os = "windows")]
mod window;
#[cfg(target_os = "linux")]
#[path = "window_x11.rs"]
mod window_impl;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
#[path = "window_stub.rs"]
mod window_impl;
#[cfg(not(target_os = "windows"))]
use window_impl as window;

use std::io::Write;

use cpu::{CpuBackend, Interpreter};
use error::{AppError, AppResult};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Inspect,
    Run,
    BenchNative,
}

struct Cli {
    mode: Mode,
    json: bool,
    trace: bool,
    max_calls: usize,
    gui: bool,
    window_smoke: bool,
    native: bool,
    max_instructions: Option<u64>,
    device_profile: String,
    path: String,
}

/// Returns the output to print, any error to report after printing it (the
/// collected trace is still printed), and a guest `_exit` host exit code.
fn real_main() -> AppResult<(String, Option<AppError>, Option<i32>)> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = parse_args(&args)?;
    if cli.mode == Mode::BenchNative {
        let text = translator::bench::run_bench_native().map_err(AppError::execution)?;
        return Ok((text, None, None));
    }
    let pkg = package::load_package(&cli.path)?;
    let exe = pkg.executable.clone();
    let macho = macho::MachO::parse(pkg.executable_bytes.clone(), &exe)?;
    let output = match cli.mode {
        // Handled before package loading; unreachable here by construction.
        Mode::BenchNative => return Err(AppError::Usage),
        Mode::Inspect => {
            if cli.json {
                report::inspect_json(&pkg, &macho)
            } else {
                report::inspect_text(&pkg, &macho)
            }
        }
        Mode::Run => {
            let entry = macho.entry_point();
            let frameworks: Vec<(String, macho::MachO)> = pkg
                .framework_binaries
                .iter()
                .map(|(name, bytes)| Ok((name.clone(), macho::MachO::parse(bytes.clone(), name)?)))
                .collect::<AppResult<_>>()?;
            let mut image = loader::load_images(&macho, &exe, &frameworks)?;
            let device_profile =
                profile::DeviceProfile::by_name(&cli.device_profile).ok_or(AppError::Usage)?;
            image.profile = device_profile.clone();
            image.set_has_scene_configurations(pkg.has_scene_configurations);
            image.set_scene_delegate_class_name(pkg.scene_delegate_class.clone());
            image.set_assets_car(pkg.assets_car_bytes.clone());
            if cli.native {
                let native_window = cli.gui.then(|| window::WindowConfig {
                    title: pkg.executable.clone(),
                    subtitle: format!(
                        "{} \u{00B7} v{} ({})",
                        pkg.bundle_id, pkg.version, pkg.build
                    ),
                    smoke: cli.window_smoke,
                    profile: device_profile.clone(),
                });
                return run_native(
                    image,
                    entry,
                    cli.max_instructions,
                    native_window,
                    cli.window_smoke,
                );
            }
            let window_config = if cli.gui {
                Some(window::WindowConfig {
                    title: pkg.executable.clone(),
                    subtitle: format!(
                        "{} \u{00B7} v{} ({})",
                        pkg.bundle_id, pkg.version, pkg.build
                    ),
                    smoke: cli.window_smoke,
                    profile: device_profile.clone(),
                })
            } else {
                None
            };
            let mut interpreter = Interpreter::new(image, entry, window_config);
            if let Some(limit) = cli.max_instructions {
                interpreter.set_instruction_limit(limit);
            }
            if cli.trace {
                let outcome = interpreter.run_trace(cli.max_calls);
                for line in interpreter.histogram_lines() {
                    eprintln!("histogram: {line}");
                }
                if outcome.error.is_some() {
                    let lines = interpreter.guest_trace_lines();
                    if !lines.is_empty() {
                        eprintln!("guest trace (last {} instructions):", lines.len());
                        for line in &lines {
                            eprintln!("  {line}");
                        }
                    }
                }
                let text = if cli.json {
                    report::trace_json(
                        &outcome.events,
                        outcome.stop_reason,
                        outcome.instructions_executed,
                    )
                } else {
                    report::trace_text(
                        &outcome.events,
                        outcome.stop_reason,
                        outcome.instructions_executed,
                    )
                };
                return Ok((text, outcome.error, outcome.exit_code));
            }
            let first = interpreter.run_to_first_external()?;
            if cli.json {
                report::run_json(&first)
            } else {
                report::run_text(&first)
            }
        }
    };
    Ok((output, None, None))
}

/// Drive the loaded image through the dynamic native engine
/// (initializers first, then LC_MAIN), reporting engine statistics.
fn run_native(
    image: loader::LoadedImage,
    entry: u64,
    max_instructions: Option<u64>,
    window_config: Option<window::WindowConfig>,
    window_smoke: bool,
) -> AppResult<(String, Option<AppError>, Option<i32>)> {
    // Show the host window BEFORE any guest code runs so it is
    // visible (and responsive, via the engine pump hook) from the
    // first initializer, even before any guest frame exists.
    let gui = window_config.is_some();
    if let Some(cfg) = &window_config
        && !window::show_window(cfg)
    {
        return Err(AppError::execution("failed to create host window"));
    }
    let result = run_native_inner(image, entry, max_instructions, gui, window_smoke);
    if gui {
        window::destroy_window();
    }
    result
}

fn run_native_inner(
    image: loader::LoadedImage,
    entry: u64,
    max_instructions: Option<u64>,
    gui: bool,
    window_smoke: bool,
) -> AppResult<(String, Option<AppError>, Option<i32>)> {
    use translator::engine::{DynEngine, EngineConfig, EngineOutcome};
    let mut engine = DynEngine::new(image).map_err(|e| AppError::execution(e.to_string()))?;
    if let Some(n) = max_instructions {
        // Enforced by the generated block-entry gate (chained loops
        // included), not merely counted at dispatcher entries.
        engine.config = EngineConfig {
            max_instructions: n,
            ..EngineConfig::default()
        };
    }
    if gui {
        engine.config.pump = Some(window::pump_nonblocking);
        // Interactive GUI runs stay in the modelled UIApplicationMain
        // run loop until the window closes; smoke/deterministic
        // runs drain virtual-clock work and return.
        engine.config.ui_persistent = !window_smoke;
    }
    let mut state = translator::GuestState {
        sp: engine.ctx().image.memory.stack_top(),
        ..Default::default()
    };
    let report = |engine: &DynEngine, outcome: &EngineOutcome| {
        let s = &engine.stats;
        format!(
            "native execution report:\n\
             outcome: {outcome}\n\
             blocks_compiled: {}\n\
             cache_hits: {}\n\
             cache_misses: {}\n\
             dispatcher_entries: {}\n\
             block_entries: {}\n\
             callouts: {}\n\
             fallback_count: {}\n\
             instructions_weighted: {}\n",
            s.blocks_compiled,
            s.cache_hits,
            s.cache_misses,
            s.dispatcher_entries,
            s.block_entries,
            s.callouts,
            s.fallback_count,
            s.instructions_weighted,
        )
    };
    let initializers = engine.ctx().image.initializers.clone();
    for init in initializers {
        if gui {
            window::pump_nonblocking();
        }
        let saved = state.clone();
        state.x[30] = 0;
        match engine.run(init, &mut state) {
            EngineOutcome::MainReturned => {
                state = saved;
            }
            other => {
                let text = report(&engine, &other);
                return Ok((text, Some(AppError::execution(other.to_string())), None));
            }
        }
    }
    let outcome = engine.run(entry, &mut state);
    if gui && window_smoke {
        // Smoke mode: keep the window alive briefly after the run so
        // a human can confirm it stayed responsive.
        for _ in 0..30 {
            if window::pump_slice(0.05) {
                break;
            }
        }
    }
    let text = report(&engine, &outcome);
    Ok(match outcome {
        EngineOutcome::GuestExit(code) => (text, None, Some(code)),
        EngineOutcome::MainReturned => (text, None, None),
        other => (text, Some(AppError::execution(other.to_string())), None),
    })
}

fn parse_args(args: &[String]) -> AppResult<Cli> {
    let Some((first, rest)) = args.split_first() else {
        return Err(AppError::Usage);
    };
    match first.as_str() {
        "inspect" => {
            let (json, path) = match rest {
                [path] => (false, path.clone()),
                [flag, path] if flag == "--json" => (true, path.clone()),
                _ => return Err(AppError::Usage),
            };
            Ok(Cli {
                mode: Mode::Inspect,
                json,
                trace: false,
                max_calls: 100,
                gui: false,
                window_smoke: false,
                native: false,
                max_instructions: None,
                device_profile: String::new(),
                path,
            })
        }
        "run" => {
            let mut json = false;
            let mut trace = false;
            let mut gui = false;
            let mut window_smoke = false;
            let mut native = false;
            let mut max_instructions: Option<u64> = None;
            let mut max_calls: Option<usize> = None;
            let mut device_profile_name: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {
                        if json {
                            return Err(AppError::Usage);
                        }
                        json = true;
                        i += 1;
                    }
                    "--trace" => {
                        if trace {
                            return Err(AppError::Usage);
                        }
                        trace = true;
                        i += 1;
                    }
                    "--gui" => {
                        if gui {
                            return Err(AppError::Usage);
                        }
                        gui = true;
                        i += 1;
                    }
                    "--window-smoke" => {
                        if window_smoke {
                            return Err(AppError::Usage);
                        }
                        window_smoke = true;
                        i += 1;
                    }
                    "--native" => {
                        if native {
                            return Err(AppError::Usage);
                        }
                        native = true;
                        i += 1;
                    }
                    "--max-instructions" => {
                        if max_instructions.is_some() {
                            return Err(AppError::Usage);
                        }
                        let Some(value) = rest.get(i + 1) else {
                            return Err(AppError::Usage);
                        };
                        let parsed: u64 = value.parse().map_err(|_| AppError::Usage)?;
                        if parsed == 0 {
                            return Err(AppError::Usage);
                        }
                        max_instructions = Some(parsed);
                        i += 2;
                    }
                    "--device-profile" => {
                        if device_profile_name.is_some() {
                            return Err(AppError::Usage);
                        }
                        let Some(value) = rest.get(i + 1) else {
                            return Err(AppError::Usage);
                        };
                        device_profile_name = Some(value.clone());
                        i += 2;
                    }
                    "--max-calls" => {
                        if max_calls.is_some() {
                            return Err(AppError::Usage);
                        }
                        let Some(value) = rest.get(i + 1) else {
                            return Err(AppError::Usage);
                        };
                        let parsed: usize = value.parse().map_err(|_| AppError::Usage)?;
                        if parsed == 0 {
                            return Err(AppError::Usage);
                        }
                        max_calls = Some(parsed);
                        i += 2;
                    }
                    _ => break,
                }
            }
            if max_calls.is_some() && !trace {
                return Err(AppError::Usage);
            }
            if gui && !trace && !native {
                return Err(AppError::Usage);
            }
            if window_smoke && !gui {
                return Err(AppError::Usage);
            }
            if native && (trace || max_calls.is_some() || json) {
                return Err(AppError::Usage);
            }
            let remaining = &rest[i..];
            let [path] = remaining else {
                return Err(AppError::Usage);
            };
            Ok(Cli {
                mode: Mode::Run,
                json,
                trace,
                max_calls: max_calls.unwrap_or(100),
                gui,
                window_smoke,
                native,
                max_instructions,
                device_profile: device_profile_name.unwrap_or_else(|| "iphone18promax".to_string()),
                path: path.clone(),
            })
        }
        "bench-native" if rest.is_empty() => Ok(Cli {
            mode: Mode::BenchNative,
            json: false,
            trace: false,
            max_calls: 100,
            gui: false,
            window_smoke: false,
            native: false,
            max_instructions: None,
            device_profile: String::new(),
            path: String::new(),
        }),
        _ => Err(AppError::Usage),
    }
}

fn flush_stdout() {
    let _result = std::io::stdout().flush();
}

fn main() {
    match real_main() {
        Ok((output, None, None)) => print!("{output}"),
        Ok((output, None, Some(code))) => {
            print!("{output}");
            flush_stdout();
            std::process::exit(code);
        }
        Ok((output, Some(e), _)) => {
            print!("{output}");
            flush_stdout();
            eprintln!("{e}");
            std::process::exit(e.exit_code());
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(e.exit_code());
        }
    }
}
