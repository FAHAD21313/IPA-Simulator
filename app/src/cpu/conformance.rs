//! Permanent conformance runners (Cycle 23 Phase A), adapted from
//! the independent audit harness (`app/tests/conformance/harness/`).
//! Golden expectations are specification-derived oracles from
//! `golden_cases.json` (never edited to match implementation
//! output); interpreter parity is never used as an oracle.
//! Known failures are tracked BY FINDING ID in
//! `expected_failures.json`: a registered case must still fail and
//! an unregistered case must pass - both directions fail this
//! suite, so fixes and regressions cannot pass silently.

use super::*;
use crate::translator::{GuestInstr, GuestState, translate_block};
use serde_json::Value;

const RET: u32 = 0xD65F_03C0;
const LR_SENTINEL: u64 = 0xDEAD_0000;
const SP0: u64 = 0x2_0000_0800;

const GOLDEN: &str = include_str!("../../tests/conformance/golden_cases.json");
const REGISTRY: &str = include_str!("../../tests/conformance/expected_failures.json");
const DIVERGENCES: &str = include_str!("../../tests/conformance/divergences_corpus.jsonl");
const UNALLOCATED: &str = include_str!("../../tests/conformance/unallocated_all.txt");

fn registry() -> Value {
    serde_json::from_str(REGISTRY).expect("expected_failures.json parses")
}

#[derive(Clone)]
struct ArchIn {
    x: [u64; 31],
    sp: u64,
    nzcv: u32,
    v: [u128; 32],
}

struct ArchOut {
    x: [u64; 31],
    sp: u64,
    nzcv: u32,
    v: [u128; 32],
}

fn parse_hex(s: &Value) -> u64 {
    u64::from_str_radix(s.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}
fn parse_hex128(s: &Value) -> u128 {
    u128::from_str_radix(s.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

fn parse_state(s: &Value) -> ArchIn {
    let mut x = [0u64; 31];
    for (i, r) in s["x"].as_array().unwrap().iter().enumerate() {
        x[i] = parse_hex(r);
    }
    let mut v = [0u128; 32];
    for (i, r) in s["v"].as_array().unwrap().iter().enumerate() {
        v[i] = parse_hex128(r);
    }
    ArchIn {
        x,
        sp: parse_hex(&s["sp"]),
        nzcv: s["nzcv"].as_u64().unwrap() as u32,
        v,
    }
}

/// Legacy translator block `[w, ret]` (unchecked memory contract:
/// golden/crash words here are register-only, except the dedicated
/// subprocess crash probes).
fn run_translator(w: u32, s: &ArchIn) -> Option<ArchOut> {
    let instrs = [
        GuestInstr {
            pc: 0x1_0000_0000,
            word: w,
        },
        GuestInstr {
            pc: 0x1_0000_0004,
            word: RET,
        },
    ];
    let b = translate_block(&instrs, 0x2_0000_0000).ok()?;
    let mut x = s.x;
    x[30] = LR_SENTINEL;
    let mut st = GuestState {
        x,
        v: s.v,
        nzcv: s.nzcv,
        sp: s.sp,
        ..GuestState::default()
    };
    let mut mem = vec![0u8; 0x1000];
    // SAFETY: golden/divergence corpora words are register-only
    // data-processing/SIMD instructions (no load/store forms in
    // golden_cases.json; divergence words are DP words with the
    // synthetic stack VA inside this buffer). The dedicated legacy
    // crash probes deliberately violate this contract inside
    // subprocesses only (JIT-01 unsafe-contract demonstration).
    unsafe { b.execute(&mut st, mem.as_mut_ptr()) };
    Some(ArchOut {
        x: st.x,
        sp: st.sp,
        nzcv: st.nzcv,
        v: st.v,
    })
}

fn new_interp(w: u32) -> Interpreter {
    let macho =
        crate::macho::MachO::parse(crate::translator::bench::synth_macho(&[w, RET]), "synth")
            .expect("synth macho");
    let entry = macho.entry_point();
    let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
    Interpreter::new(image, entry, None)
}

/// Interpreter, exactly one guest instruction. Err(stop) when it
/// stopped for another reason than the instruction limit.
fn run_interp(w: u32, s: &ArchIn) -> Result<ArchOut, String> {
    let mut it = new_interp(w);
    it.x = s.x;
    it.x[30] = LR_SENTINEL;
    it.vec_regs = s.v;
    it.sp = s.sp;
    it.n = s.nzcv & 8 != 0;
    it.z = s.nzcv & 4 != 0;
    it.c = s.nzcv & 2 != 0;
    it.v = s.nzcv & 1 != 0;
    it.set_instruction_limit(1);
    let o = it.run_trace(4);
    if o.stop_reason != TraceStop::InstructionLimit {
        return Err(o.stop_reason.as_str().to_string());
    }
    let nzcv =
        (u32::from(it.n) << 3) | (u32::from(it.z) << 2) | (u32::from(it.c) << 1) | u32::from(it.v);
    Ok(ArchOut {
        x: it.x,
        sp: it.sp,
        nzcv,
        v: it.vec_regs,
    })
}

/// Dynamic engine (bounds-checked mode), `[w, ret]` from synth image.
fn run_engine(w: u32, s: &ArchIn) -> (String, ArchOut) {
    use crate::translator::engine::DynEngine;
    let macho =
        crate::macho::MachO::parse(crate::translator::bench::synth_macho(&[w, RET]), "synth")
            .expect("synth macho");
    let entry = macho.entry_point();
    let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
    let mut eng = DynEngine::new(image).expect("engine");
    let mut x = s.x;
    x[30] = 0; // engine run sentinel: ret to 0 = MainReturned
    let mut st = GuestState {
        x,
        v: s.v,
        nzcv: s.nzcv,
        sp: eng.ctx().image.memory.stack_top(),
        ..GuestState::default()
    };
    let o = eng.run(entry, &mut st);
    (
        o.to_string(),
        ArchOut {
            x: st.x,
            sp: st.sp,
            nzcv: st.nzcv,
            v: st.v,
        },
    )
}

fn diff_list(t: &ArchOut, i: &ArchOut) -> Vec<String> {
    let mut d = Vec::new();
    for r in 0..30 {
        if t.x[r] != i.x[r] {
            d.push(format!("x{r}"));
        }
    }
    if t.sp != i.sp {
        d.push("sp".into());
    }
    if t.nzcv != i.nzcv {
        d.push("nzcv".into());
    }
    for r in 0..32 {
        if t.v[r] != i.v[r] {
            d.push(format!("v{r}"));
        }
    }
    d
}

fn pick(o: &ArchOut, reg: &str) -> String {
    if let Some(n) = reg.strip_prefix('v') {
        format!("{:#034x}", o.v[n.parse::<usize>().unwrap()])
    } else {
        format!("{:#x}", o.x[reg[1..].parse::<usize>().unwrap()])
    }
}

fn check_golden(backend: &str, observed: &dyn Fn(&Value) -> String) {
    let reg = registry();
    let expected_failures = &reg["golden_expected_failures"][backend];
    let cases: Vec<Value> = serde_json::from_str::<Value>(GOLDEN)
        .expect("golden_cases.json parses")
        .as_array()
        .expect("golden array")
        .clone();
    let mut mismatches: Vec<String> = Vec::new();
    for c in &cases {
        let id = c["id"].as_str().unwrap();
        let finding = c["finding"].as_str().unwrap_or("?");
        let expected = c["expected"].as_str().unwrap();
        let obs = observed(c);
        if std::env::var_os("CONFORMANCE_DEBUG").is_some() {
            eprintln!("golden/{backend}/{id}: observed={obs} expected={expected}");
        }
        let pass = obs == expected;
        let known_fail = expected_failures.get(id).is_some();
        if pass == known_fail {
            mismatches.push(format!(
                "{id} ({finding}, {}): pass={pass} known_fail={known_fail} expected={expected} observed={obs} — update expected_failures.json",
                c["asm"].as_str().unwrap_or("?")
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "golden/{backend} registry mismatches:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn conformance_golden_interpreter() {
    check_golden("interpreter", &|c: &Value| {
        let w = u32::from_str_radix(c["word"].as_str().unwrap(), 16).unwrap();
        let s = parse_state(&c["initial"]);
        let reg = c["check_reg"].as_str().unwrap();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_interp(w, &s))) {
            Ok(Ok(o)) => pick(&o, reg),
            Ok(Err(stop)) => format!("STOP:{stop}"),
            Err(_) => "PANIC".into(),
        }
    });
}

#[test]
fn conformance_golden_translator() {
    check_golden("translator", &|c: &Value| {
        let w = u32::from_str_radix(c["word"].as_str().unwrap(), 16).unwrap();
        let s = parse_state(&c["initial"]);
        let reg = c["check_reg"].as_str().unwrap();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_translator(w, &s))) {
            Ok(Some(o)) => pick(&o, reg),
            Ok(None) => "TRANSLATE-ERR".into(),
            Err(_) => "PANIC".into(),
        }
    });
}

#[test]
fn conformance_golden_engine() {
    check_golden("engine", &|c: &Value| {
        let w = u32::from_str_radix(c["word"].as_str().unwrap(), 16).unwrap();
        let s = parse_state(&c["initial"]);
        let reg = c["check_reg"].as_str().unwrap();
        let (outcome, o) = run_engine(w, &s);
        if outcome.contains("main returned") {
            pick(&o, reg)
        } else {
            format!("OUTCOME:{outcome}")
        }
    });
}

/// Replay every recorded divergence initial state through both
/// backends; the divergent key set must match the registry exactly
/// (QA-02 / INT-03). This is a PARITY tracker, not an oracle:
/// agreement can still be jointly wrong (see golden suites).
#[test]
fn conformance_divergences_replay() {
    let reg = registry();
    let baseline: std::collections::HashSet<String> = reg["divergences_baseline_keys"]
        .as_array()
        .expect("registry keys")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let mut divergent: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut panics: Vec<String> = Vec::new();
    for line in DIVERGENCES.lines().filter(|l| !l.trim().is_empty()) {
        let rec: Value = serde_json::from_str(line).expect("divergence record parses");
        let w = u32::from_str_radix(rec["word"].as_str().unwrap(), 16).unwrap();
        let trial = rec["trial"].as_u64().unwrap();
        let s = parse_state(&rec["initial"]);
        let t = run_translator(w, &s);
        let i = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_interp(w, &s)));
        let kind = match (&t, &i) {
            (None, _) => "TRANSLATE-ERR",
            (_, Err(_)) => "INTERP-PANIC",
            (_, Ok(Err(_))) => "INTERP-STOP",
            (Some(t), Ok(Ok(i))) => {
                if diff_list(t, i).is_empty() {
                    "SAME"
                } else {
                    "DIFF"
                }
            }
        };
        if kind == "INTERP-PANIC" {
            panics.push(format!("{w:08x}"));
        }
        if kind != "SAME" {
            divergent.insert(format!("{w:08x}:{trial}"));
        }
    }
    if std::env::var_os("CONFORMANCE_UPDATE_REGISTRY").is_some() {
        // Development maintenance mode: rewrite the baseline keys
        // and panic-word list in expected_failures.json from this
        // replay. Never set in CI.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/conformance/expected_failures.json");
        let mut reg: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut keys: Vec<String> = divergent.into_iter().collect();
        keys.sort();
        reg["divergences_baseline_keys"] = serde_json::json!(keys);
        panics.sort();
        reg["divergences_interp_panic_words"] = serde_json::json!(panics);
        std::fs::write(&path, serde_json::to_string_pretty(&reg).unwrap() + "\n").unwrap();
        eprintln!("registry divergences updated: {} keys", keys.len());
        return;
    }
    assert_eq!(
        divergent,
        baseline,
        "divergence set drifted from registry: added={:?} resolved={:?} — update expected_failures.json divergences_baseline_keys",
        divergent.difference(&baseline).collect::<Vec<_>>(),
        baseline.difference(&divergent).collect::<Vec<_>>()
    );
}

/// INT-02 full-corpus interpreter validity: 34,033 unallocated
/// words through fresh interpreters. Driver-tracked (slow: one
/// synth image load per word); run via run_crashes.py
/// --interp-unallocated or `cargo test -- --ignored`.
#[test]
#[ignore = "INT-02 driver-tracked slow corpus (run_crashes.py --interp-unallocated)"]
fn conformance_interp_unallocated_tracked() {
    let reg = registry();
    let baseline = reg["interp_unallocated_executed_baseline"]
        .as_u64()
        .expect("registry count");
    let mut executed: Vec<String> = Vec::new();
    for line in UNALLOCATED.lines().filter(|l| !l.trim().is_empty()) {
        let w = u32::from_str_radix(line.trim(), 16).unwrap();
        let mut it = new_interp(w);
        it.set_instruction_limit(4);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            it.run_trace(4).stop_reason.as_str().to_string()
        }));
        let stop = r.unwrap_or_else(|_| "PANIC".into());
        if stop != "unsupported-instruction" {
            executed.push(format!("{w:08x}"));
        }
    }
    assert_eq!(
        executed.len() as u64,
        baseline,
        "INT-02 executed-unallocated count drifted ({} now, baseline {baseline}): {:?}",
        executed.len(),
        &executed[..executed.len().min(10)]
    );
}

/// Crash probe (subprocess-isolated by run_crashes.py): one word
/// through the interpreter with the audit crash-state schedule.
/// No-op PASS when AUDIT_CRASH_WORD is unset (normal cargo test).
#[test]
fn conformance_crash_interp_word() {
    let Some(w) = std::env::var_os("AUDIT_CRASH_WORD") else {
        return;
    };
    let w = u32::from_str_radix(w.to_str().unwrap(), 16).unwrap();
    let s = crash_state();
    let r = run_interp(w, &s);
    println!("AUDIT interp result ok={}", r.is_ok());
}

/// Crash probe (subprocess-isolated): legacy translator block for
/// one word. JIT-01: the legacy execute API is the unsafe contract
/// under test; see run_crashes.py unsafe-contract classification.
#[test]
fn conformance_crash_legacy_block() {
    let Some(w) = std::env::var_os("AUDIT_CRASH_WORD") else {
        return;
    };
    let w = u32::from_str_radix(w.to_str().unwrap(), 16).unwrap();
    let s = crash_state();
    let r = run_translator(w, &s);
    println!("AUDIT legacy block returned some={}", r.is_some());
}

/// Deterministic xorshift64 crash-state schedule (audit harness).
fn crash_state() -> ArchIn {
    let mut rng: u64 = 0x1234_5678_9ABC_DEF1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut x = [0u64; 31];
    for v in &mut x {
        *v = next();
    }
    let mut v = [0u128; 32];
    for r in &mut v {
        *r = (u128::from(next()) << 64) | u128::from(next());
    }
    ArchIn {
        x,
        sp: SP0,
        nzcv: 0,
        v,
    }
}
