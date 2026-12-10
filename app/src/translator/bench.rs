//! `bench-native` harness: measures the baseline translator against the
//! reference interpreter and an equivalent compiled-Rust loop on identical
//! guest code, with architectural-output equality asserted. Rust-only, no
//! external harness (directive §22). Trace formatting is never included:
//! the interpreter is timed inside `run_trace` with output collection but a
//! single forced fault-exit and no formatting (formatting happens only in
//! `report`, after timing).

use std::time::{Duration, Instant};

use crate::arm64::synth;
use crate::cpu::{CpuBackend, Interpreter};
use crate::loader;
use crate::macho::MachO;
use crate::translator::{GuestInstr, GuestState, translate_block};

const BASE: u64 = 0x1_0000_0000;
const LOOP_N: u64 = 200;
/// movz; movz; (add; sub; cbnz) * LOOP_N; ret
const LOOP_INSTRS: u64 = 2 + 3 * LOOP_N + 1;

fn loop_words() -> Vec<u32> {
    vec![
        synth::movz(true, 0, 0, 0),
        synth::movz(true, LOOP_N as u16, 0, 1),
        synth::add_shifted(true, false, false, 1, 0, 0),
        synth::add_sub_imm(true, true, false, 1, false, 1, 1),
        synth::cbnz(true, -2, 1),
        synth::ret(),
    ]
}

fn guest_instrs(words: &[u32]) -> Vec<GuestInstr> {
    words
        .iter()
        .enumerate()
        .map(|(i, w)| GuestInstr {
            pc: BASE + (i as u64) * 4,
            word: *w,
        })
        .collect()
}

/// Minimal synthetic thin Mach-O: __TEXT (r-x) + LC_MAIN at offset 128.
fn synth_macho(words: &[u32]) -> Vec<u8> {
    let code_off = 128usize;
    let total = code_off + words.len() * 4;
    let mut b = vec![0u8; total];
    fn put32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    put32(&mut b, 0, 0xFEED_FACF);
    put32(&mut b, 4, 0x0100_000C);
    put32(&mut b, 12, 2); // MH_EXECUTE
    put32(&mut b, 16, 2); // ncmds
    put32(&mut b, 20, 72 + 24); // sizeofcmds
    // LC_SEGMENT_64 at 32
    put32(&mut b, 32, 0x19);
    put32(&mut b, 36, 72);
    b[40..46].copy_from_slice(b"__TEXT");
    put64(&mut b, 32 + 24, BASE);
    put64(&mut b, 32 + 32, 0x1000);
    put64(&mut b, 32 + 40, 0);
    put64(&mut b, 32 + 48, total as u64);
    put32(&mut b, 32 + 56, 7);
    put32(&mut b, 32 + 60, 5);
    // LC_MAIN at 32+72=104
    put32(&mut b, 104, 0x8000_0028);
    put32(&mut b, 108, 24);
    put64(&mut b, 104 + 8, code_off as u64);
    for (i, w) in words.iter().enumerate() {
        put32(&mut b, code_off + i * 4, *w);
    }
    b
}

fn cpu_model() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(info) = std::fs::read_to_string("/proc/cpuinfo") {
            for line in info.lines() {
                if let Some(v) = line.strip_prefix("model name")
                    && let Some(v) = v.split(':').nth(1)
                {
                    return v.trim().to_string();
                }
            }
        }
        "unknown (linux)".into()
    }
    #[cfg(not(target_os = "linux"))]
    {
        "unknown".into()
    }
}

fn median_us(mut ds: Vec<Duration>) -> f64 {
    ds.sort();
    ds[ds.len() / 2].as_secs_f64() * 1e6
}

/// Run the bench suite. Returns the formatted report; errors are loud.
pub fn run_bench_native() -> Result<String, String> {
    let words = loop_words();
    let expected: u64 = (1..=LOOP_N).sum();
    let instrs = guest_instrs(&words);

    // --- translation timing (median of 50, incl. page publish) ---
    let mut trans_times = Vec::new();
    let mut code_size = 0usize;
    for _ in 0..50 {
        let t = Instant::now();
        let block = translate_block(&instrs, BASE).map_err(|e| e.to_string())?;
        trans_times.push(t.elapsed());
        code_size = block.code_len();
    }
    let block = translate_block(&instrs, BASE).map_err(|e| e.to_string())?;

    // --- native execution (single timed block, verified every call) ---
    let mut mem = vec![0u8; 0x1000];
    let native_calls: u64 = 1_000_000;
    let mut state;
    let t = Instant::now();
    for _ in 0..native_calls {
        state = GuestState::default();
        let r = block.execute(&mut state, mem.as_mut_ptr());
        if r != expected || state.x[0] != expected || state.x[1] != 0 {
            return Err(format!(
                "native result mismatch: got x0={} x1={} ret={} expected {expected}",
                state.x[0], state.x[1], r
            ));
        }
    }
    let native_elapsed = t.elapsed();
    let native_instr_per_sec =
        native_calls as f64 * LOOP_INSTRS as f64 / native_elapsed.as_secs_f64();

    // --- reference interpreter on identical guest bytes (run_trace only) ---
    let macho_bytes = synth_macho(&words);
    let interp_runs: u64 = 2_000;
    let mut interp_elapsed = Duration::ZERO;
    for _ in 0..interp_runs {
        let macho = MachO::parse(macho_bytes.clone(), "bench")
            .map_err(|e| format!("synth macho parse: {e}"))?;
        let entry = macho.entry_point();
        let image =
            loader::load_images(&macho, "bench", &[]).map_err(|e| format!("synth load: {e}"))?;
        let mut interp = Interpreter::new(image, entry, None);
        let t = Instant::now();
        let outcome = interp.run_trace(1);
        interp_elapsed += t.elapsed();
        if outcome.instructions_executed != LOOP_INSTRS {
            return Err(format!(
                "interpreter instruction count mismatch: got {} expected {LOOP_INSTRS}",
                outcome.instructions_executed
            ));
        }
    }
    let interp_instr_per_sec =
        interp_runs as f64 * LOOP_INSTRS as f64 / interp_elapsed.as_secs_f64();

    // --- equivalent compiled-Rust loop ---
    let t = Instant::now();
    let mut acc: u64 = 0;
    for _ in 0..native_calls {
        let mut a: u64 = 0;
        // black_box on the bound keeps LLVM from closing the loop into a
        // constant-time formula (which would measure nothing).
        let mut b: u64 = std::hint::black_box(LOOP_N);
        while b > 0 {
            a += b;
            b -= 1;
            a = std::hint::black_box(a);
        }
        acc = acc.wrapping_add(a);
    }
    let rust_elapsed = t.elapsed();
    if acc != expected.wrapping_mul(native_calls) {
        return Err("rust equivalent result mismatch".into());
    }
    let rust_calls_per_sec = native_calls as f64 / rust_elapsed.as_secs_f64();

    let speedup = native_instr_per_sec / interp_instr_per_sec;
    let code_hex = block
        .code_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Ok(format!(
        "bench-native (baseline translator vertical slice)\n\
         host: {} {} ({})\n\
         guest workload: loop-sum-{LOOP_N} ({LOOP_INSTRS} guest instructions/call, x0 result {expected})\n\
         translated code size: {code_size} bytes\n\
         translation+publish (median of 50): {:.1} us\n\
         native translated: {:.0} guest instr/s ({native_calls} calls in {:.3}s)\n\
         reference interpreter: {:.0} guest instr/s ({interp_runs} run_trace calls, load excluded)\n\
         compiled-rust equivalent: {:.0} calls/s\n\
         native/interpreter speedup on this workload: {speedup:.1}x\n\
         verification: PASS (native, interpreter counts and rust equivalent all agree)\n\
         translated code hex: {code_hex}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        cpu_model(),
        median_us(trans_times),
        native_instr_per_sec,
        native_elapsed.as_secs_f64(),
        interp_instr_per_sec,
        rust_calls_per_sec,
    ))
}
