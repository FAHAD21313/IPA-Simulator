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
mod report;
mod translator;
mod x86_64;
// The Win32/GDI window is Windows-only; every other platform gets the
// no-window stub with the identical API (see window_stub.rs). This keeps
// the crate building, testing, and benchmarking natively on Linux.
#[cfg(not(target_os = "windows"))]
mod window_stub;
#[cfg(not(target_os = "windows"))]
use window_stub as window;
#[cfg(target_os = "windows")]
mod window;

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
            let image = loader::load_images(&macho, &exe, &frameworks)?;
            let window_config = if cli.gui {
                Some(window::WindowConfig {
                    title: pkg.executable.clone(),
                    subtitle: format!(
                        "{} \u{00B7} v{} ({})",
                        pkg.bundle_id, pkg.version, pkg.build
                    ),
                    smoke: cli.window_smoke,
                })
            } else {
                None
            };
            let mut interpreter = Interpreter::new(image, entry, window_config);
            if cli.trace {
                let outcome = interpreter.run_trace(cli.max_calls);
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
                path,
            })
        }
        "run" => {
            let mut json = false;
            let mut trace = false;
            let mut gui = false;
            let mut window_smoke = false;
            let mut max_calls: Option<usize> = None;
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
            if gui && !trace {
                return Err(AppError::Usage);
            }
            if window_smoke && !gui {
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
