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
pub(crate) fn synth_macho(words: &[u32]) -> Vec<u8> {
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
        // SAFETY: the loop-sum block contains no load/store instructions
        // (by construction in loop_words), so mem_base is never dereferenced.
        let r = unsafe { block.execute(&mut state, mem.as_mut_ptr()) };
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

    let engine_text = engine_section()?;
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
         {engine_text}\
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

fn movz64(rd: u32, val: u64, out: &mut Vec<u32>) {
    out.push(synth::movz(true, val as u16, 0, rd));
    out.push(synth::movk(true, (val >> 16) as u16, 1, rd));
    out.push(synth::movk(true, (val >> 32) as u16, 2, rd));
    out.push(synth::movk(true, (val >> 48) as u16, 3, rd));
}

fn multiblock_words() -> Vec<u32> {
    let mut w = vec![
        synth::movz(true, 0, 0, 0),
        synth::movz(true, 50, 0, 1),
        synth::add_shifted(true, false, false, 1, 0, 0),
    ];
    w.extend(std::iter::repeat_n(0xD503_201F, 70));
    w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1));
    w.push(synth::cbnz(true, -72, 1));
    w.push(synth::ret());
    w
}

/// Run one engine workload 5 times (fresh engine each), median cold time,
/// plus warm (second run on same engine) median. Returns report lines.
fn engine_measure(
    label: &str,
    words: &[u32],
    prefill: Option<(u64, Vec<u8>)>,
    chaining: bool,
    expect_x0: u64,
) -> Result<String, String> {
    use crate::translator::engine::{DynEngine, EngineOutcome};
    let mut cold_times = Vec::new();
    let mut warm_times = Vec::new();
    let mut last_stats = String::new();
    for _ in 0..5 {
        let macho =
            MachO::parse(synth_macho(words), "bench").map_err(|e| format!("synth macho: {e}"))?;
        let entry = macho.entry_point();
        let mut image =
            loader::load_images(&macho, "bench", &[]).map_err(|e| format!("synth load: {e}"))?;
        if let Some((off, bytes)) = &prefill {
            // Prefill via backing store (buffer is inside the RX segment).
            // Cycle 21: grant W on that page for the harness so the
            // sequential workload's store-back is legal (the buffer
            // page is harness scratch, not guest code).
            let base_va = image.memory.host_base().1;
            let poff = (BASE + off - base_va) as usize;
            image.memory.data[poff..poff + bytes.len()].copy_from_slice(bytes);
            image.memory.set_range_prot(
                BASE + (off & !0xFFF),
                BASE + (off & !0xFFF) + 0x1000,
                crate::loader::guest_memory::PROT_W,
                true,
            );
        }
        let mut engine = DynEngine::new(image).map_err(|e| e.to_string())?;
        engine.config.chaining = chaining;
        let mut st = GuestState::default();
        let t = Instant::now();
        let outcome = engine.run(entry, &mut st);
        cold_times.push(t.elapsed());
        if !matches!(outcome, EngineOutcome::MainReturned) {
            return Err(format!("{label}: outcome {outcome}"));
        }
        if st.x[0] != expect_x0 {
            return Err(format!("{label}: x0 {} != expected {expect_x0}", st.x[0]));
        }
        if let Some((off, bytes)) = &prefill {
            // Workloads may overwrite their input buffer; restore it so
            // the warm run executes the identical guest computation.
            let va = engine.ctx().mem_va() + off;
            let base_va = engine.ctx().mem_va();
            let poff = (va - base_va) as usize;
            engine.ctx_mut().image.memory.data[poff..poff + bytes.len()].copy_from_slice(bytes);
        }
        let mut st2 = GuestState::default();
        let t = Instant::now();
        let outcome2 = engine.run(entry, &mut st2);
        warm_times.push(t.elapsed());
        if !matches!(outcome2, EngineOutcome::MainReturned) || st2.x[0] != expect_x0 {
            return Err(format!("{label}: warm outcome {outcome2} x0={}", st2.x[0]));
        }
        if engine.stats.fallback_count != 0 {
            return Err(format!("{label}: interpreter fallback used"));
        }
        last_stats = format!(
            "blocks={} hits={} misses={} dispatcher={} entries={} callouts={}",
            engine.stats.blocks_compiled,
            engine.stats.cache_hits,
            engine.stats.cache_misses,
            engine.stats.dispatcher_entries,
            engine.stats.block_entries,
            engine.stats.callouts
        );
    }
    Ok(format!(
        "engine[{label} chaining={chaining}]: cold median {:.1}us warm median {:.1}us ({last_stats})\n",
        median_us(cold_times),
        median_us(warm_times),
    ))
}

/// Sequential data-memory workload on a separate RW stack buffer
/// (Cycle 21.1): sum 64 qwords at sp-0x800, storing the running
/// sum back into the same (non-executable) buffer. No code-page
/// stores, so the warm path must NOT pay cache flushes.
fn engine_measure_stack_seq() -> Result<String, String> {
    use crate::translator::engine::{DynEngine, EngineOutcome};
    let words = {
        let mut w = vec![
            synth::movz(true, 0, 0, 0),  // sum
            synth::movz(true, 64, 0, 1), // count
            // sub x2, sp, #0x800 (buffer at top of stack minus 2 KiB)
            synth::add_sub_imm(true, true, false, 0x800, false, 31, 2),
        ];
        let loop_idx = w.len();
        w.push(synth::ldst_unsigned(3, 1, 0, 2, 3)); // ldr x3,[x2]
        w.push(synth::add_shifted(true, false, false, 3, 0, 0)); // add sum
        w.push(synth::ldst_unsigned(3, 0, 0, 2, 0)); // str sum,[x2]
        w.push(synth::add_sub_imm(true, false, false, 8, false, 2, 2));
        w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1));
        let cbnz_idx = w.len();
        w.push(synth::cbnz(true, loop_idx as i32 - cbnz_idx as i32, 1));
        w.push(synth::ret());
        w
    };
    let mut buf = vec![0u8; 64 * 8];
    for i in 0..64u64 {
        buf[(i as usize) * 8..][..8].copy_from_slice(&(i + 1).to_le_bytes());
    }
    let expect: u64 = (1..=64u64).sum();
    let mut cold_times = Vec::new();
    let mut warm_times = Vec::new();
    let mut last_stats = String::new();
    for _ in 0..5 {
        let macho =
            MachO::parse(synth_macho(&words), "bench").map_err(|e| format!("synth macho: {e}"))?;
        let entry = macho.entry_point();
        let mut image =
            loader::load_images(&macho, "bench", &[]).map_err(|e| format!("synth load: {e}"))?;
        let buf_va = image.memory.stack_top() - 0x800;
        let base_va = image.memory.host_base().1;
        let poff = (buf_va - base_va) as usize;
        image.memory.data[poff..poff + buf.len()].copy_from_slice(&buf);
        let mut engine = DynEngine::new(image).map_err(|e| e.to_string())?;
        let mut st = GuestState::default();
        let t = Instant::now();
        let outcome = engine.run(entry, &mut st);
        cold_times.push(t.elapsed());
        if !matches!(outcome, EngineOutcome::MainReturned) || st.x[0] != expect {
            return Err(format!(
                "sequential-data: cold outcome {outcome} x0={}",
                st.x[0]
            ));
        }
        // Restore the buffer (store-back mutated it) for the warm run.
        let base_va = engine.ctx().mem_va();
        let poff = (buf_va - base_va) as usize;
        engine.ctx_mut().image.memory.data[poff..poff + buf.len()].copy_from_slice(&buf);
        let mut st2 = GuestState::default();
        let t = Instant::now();
        let outcome2 = engine.run(entry, &mut st2);
        warm_times.push(t.elapsed());
        if !matches!(outcome2, EngineOutcome::MainReturned) || st2.x[0] != expect {
            return Err(format!(
                "sequential-data: warm outcome {outcome2} x0={}",
                st2.x[0]
            ));
        }
        if engine.stats.fallback_count != 0 {
            return Err("sequential-data: interpreter fallback used".into());
        }
        last_stats = format!(
            "blocks={} hits={} misses={} dispatcher={} entries={} callouts={}",
            engine.stats.blocks_compiled,
            engine.stats.cache_hits,
            engine.stats.cache_misses,
            engine.stats.dispatcher_entries,
            engine.stats.block_entries,
            engine.stats.callouts
        );
    }
    Ok(format!(
        "engine[sequential-data chaining=true]: cold median {:.1}us warm median {:.1}us ({last_stats})\n",
        median_us(cold_times),
        median_us(warm_times),
    ))
}

/// Guest-heap allocator throughput (Cycle 21.1): repeated
/// malloc(64)/touch/free cycles on the free-list arena, median of
/// 5 timed trials; calloc zeroing and realloc growth verified.
fn allocator_measure() -> Result<String, String> {
    let words = [synth::ret()];
    let macho =
        MachO::parse(synth_macho(&words), "bench").map_err(|e| format!("synth macho: {e}"))?;
    let mut image =
        loader::load_images(&macho, "bench", &[]).map_err(|e| format!("synth load: {e}"))?;
    // calloc must zero-fill; realloc must preserve + grow.
    let c = image.guest_calloc(16, 8);
    if c == 0 || image.memory.read_u64(c).map_err(|_| "calloc read")? != 0 {
        return Err("allocator: calloc did not return zeroed memory".into());
    }
    image
        .memory
        .write_u64(c, 0xABCD)
        .map_err(|_| "calloc write")?;
    let r = image.guest_realloc(c, 4096);
    if r == 0 || image.memory.read_u64(r).map_err(|_| "realloc read")? != 0xABCD {
        return Err("allocator: realloc lost contents".into());
    }
    image.guest_free(r);
    const N: u64 = 100_000;
    let mut times = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        for _ in 0..N {
            let p = image.guest_malloc(64);
            if p == 0 || p % 16 != 0 {
                return Err(format!("allocator: bad malloc result {p:#x}"));
            }
            image
                .memory
                .write_u64(p, 0xDEAD_BEEF_CAFE_F00D)
                .map_err(|_| "allocator: touch write faulted")?;
            image.guest_free(p);
        }
        times.push(t.elapsed());
    }
    let med_us = median_us(times);
    let ops_per_sec = N as f64 / (med_us / 1e6);
    Ok(format!(
        "guest-heap allocator: {} malloc64+touch+free ops, median {:.1}us ({:.0} ops/s)\n",
        N, med_us, ops_per_sec
    ))
}

fn engine_section() -> Result<String, String> {
    let mut out =
        String::from("dynamic engine matrix (median of 5 fresh engines; outputs asserted):\n");
    // Multi-block chained loop.
    out.push_str(&engine_measure(
        "multiblock-loop",
        &multiblock_words(),
        None,
        true,
        1275,
    )?);
    out.push_str(&engine_measure(
        "multiblock-loop",
        &multiblock_words(),
        None,
        false,
        1275,
    )?);

    // Cycle 21.1 bench split: sequential DATA memory runs on a
    // separate RW stack buffer (no executable-page stores, so no
    // cache-flush artefact); the old store-into-code-page workload
    // is now the dedicated SMC/cache-invalidation bench below.
    let buf_off = 0x800u64;
    out.push_str(&engine_measure_stack_seq()?);

    // Self-modifying code: each iteration stores a patched
    // `add x0,x0,#5` word over the upcoming target instruction in
    // the executable (W-granted) code page, then branches to it
    // and loops back. Every iteration must dirty-flush and
    // recompile; x0 == 100 * 5 proves patched code ran each time.
    let smc_words = {
        let target_idx = 8i32;
        let mut w = vec![
            synth::movz(true, 0, 0, 0),      // x0 = sum
            synth::movz(true, 100, 0, 1),    // x1 = iterations
            synth::movz(true, 0x1400, 0, 3), // x3 = 0x9100_1400 lo
            synth::movk(true, 0x9100, 1, 3), // x3 = add x0,x0,#5
        ];
        let loop_idx = w.len() as i32;
        w.push(synth::adrp(2, 0)); // x2 = code page
        // x2 += 128 (code offset in synth_macho) + target_idx*4
        w.push(synth::add_sub_imm(
            true,
            false,
            false,
            128 + (target_idx as u32) * 4,
            false,
            2,
            2,
        ));
        // 32-bit patch store (a 64-bit store would zero the next word).
        w.push(synth::ldst_unsigned(2, 0, 0, 2, 3)); // str w3,[x2] (patch)
        w.push(synth::branch(false, target_idx - w.len() as i32)); // b target
        debug_assert_eq!(w.len() as i32, target_idx);
        w.push(synth::add_sub_imm(true, false, false, 1, false, 0, 0)); // target: add x0,#1 (patched to #5)
        w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1)); // sub x1
        let cbnz_idx = w.len() as i32;
        w.push(synth::cbnz(true, loop_idx - cbnz_idx, 1));
        w.push(synth::ret());
        w
    };
    out.push_str(&engine_measure(
        "smc-invalidate",
        &smc_words,
        Some((buf_off, vec![0u8; 8])),
        true,
        500,
    )?);

    // Random memory via LCG-indexed loads (madd + and-63 addressing).
    let rnd_words = {
        let mut w = vec![
            synth::movz(true, 0, 0, 0),  // sum
            synth::movz(true, 64, 0, 1), // count
            synth::adrp(2, 0),
            synth::add_sub_imm(true, false, false, 0x800, false, 2, 2), // x2=buf
            synth::movz(true, 8, 0, 8),                                 // x8 = 8 (scale)
        ];
        movz64(5, 6364136223846793005, &mut w); // LCG multiplier
        movz64(6, 1442695040888963407, &mut w); // LCG increment
        movz64(4, 0x1234_5678_9ABC_DEF0, &mut w); // LCG state
        let loop_idx = w.len();
        w.push(synth::multiply(0xD8, true, false, 5, 6, 4, 4)); // state = state*mul+inc
        w.push(synth::logical_imm_raw(true, 0, true, 0, 5, 4, 4)); // and #63 (N=1: 64-bit element)
        w.push(synth::multiply(0xD8, true, false, 8, 2, 4, 7)); // addr = idx*8+buf
        w.push(synth::ldst_unsigned(3, 1, 0, 7, 3)); // ldr x3,[addr]
        w.push(synth::add_shifted(true, false, false, 3, 0, 0));
        w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1));
        let cbnz_idx = w.len();
        w.push(synth::cbnz(true, loop_idx as i32 - cbnz_idx as i32, 1));
        w.push(synth::ret());
        w
    };
    let mut rbuf = vec![0u8; 64 * 8];
    for i in 0..64u64 {
        rbuf[(i as usize) * 8..][..8].copy_from_slice(&(i * 3 + 1).to_le_bytes());
    }
    let mut state: u64 = 0x1234_5678_9ABC_DEF0;
    let mut expect_rand: u64 = 0;
    for _ in 0..64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let idx = (state & 63) as usize;
        expect_rand += u64::from_le_bytes(rbuf[idx * 8..][..8].try_into().unwrap());
    }
    out.push_str(&engine_measure(
        "random-memory",
        &rnd_words,
        Some((buf_off, rbuf)),
        true,
        expect_rand,
    )?);

    // Indirect branch through a guest function-pointer slot.
    let ind_words = {
        let mut w = vec![
            synth::movz(true, 0, 0, 0),
            synth::movz(true, 10, 0, 1),
            synth::movz(true, 5, 0, 6),
            synth::adrp(2, 0),
            synth::add_sub_imm(true, false, false, 0x800, false, 2, 2),
        ];
        let loop_idx = w.len();
        w.push(synth::ldst_unsigned(3, 1, 0, 2, 3)); // ldr x3,[x2] (target)
        w.push(0xD61F_0060); // br x3
        let target_idx = w.len();
        w.push(synth::add_shifted(true, false, false, 6, 0, 0)); // add x0,#5
        w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1));
        let cbnz_idx = w.len();
        w.push(synth::cbnz(true, loop_idx as i32 - cbnz_idx as i32, 1));
        w.push(synth::ret());
        let target_pc = BASE + 128 + (target_idx as u64) * 4;
        let mut slot = vec![0u8; 8];
        slot.copy_from_slice(&target_pc.to_le_bytes());
        let _ = slot;
        w
    };
    // Prefill slot with the target block PC (recompute target index):
    // entry code is 128 bytes in synth_macho; target is guest instr idx 7.
    let target_pc = BASE + 128 + 7 * 4;
    out.push_str(&engine_measure(
        "indirect-branch",
        &ind_words,
        Some((buf_off, target_pc.to_le_bytes().to_vec())),
        true,
        50,
    )?);

    // Direct call/return loop.
    let call_words = {
        let mut w = vec![
            synth::mov_reg(19, 30), // save entry lr (0) like a real leaf frame
            synth::movz(true, 0, 0, 0),
            synth::movz(true, 100, 0, 1),
            synth::movz(true, 3, 0, 6),
        ];
        let loop_idx = w.len();
        // bl sub (patched below once sub index known)
        w.push(0);
        w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1));
        let cbnz_idx = w.len();
        w.push(synth::cbnz(true, loop_idx as i32 - cbnz_idx as i32, 1));
        w.push(synth::mov_reg(30, 19)); // restore lr before returning
        w.push(synth::ret());
        let sub_idx = w.len();
        w.push(synth::add_shifted(true, false, false, 6, 0, 0)); // add x0,x0,x6
        w.push(synth::ret());
        w[loop_idx] = synth::branch(true, sub_idx as i32 - loop_idx as i32);
        w
    };
    out.push_str(&engine_measure(
        "call-return-loop",
        &call_words,
        None,
        true,
        300,
    )?);
    out.push_str(&allocator_measure()?);
    Ok(out)
}
