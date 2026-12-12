// AUDIT HARNESS (development-only). Injected as a #[cfg(test)] child module
// of `cpu` in a throwaway worktree so it can set the interpreter's private
// architectural state. Never part of production code.
//
// Tests (all no-ops unless their env var is set):
//   audit_probe_interp        $AUDIT_IWORDS  -> interp_stop.tsv
//   audit_probe_differential  $AUDIT_DWORDS  -> differential.jsonl (+ summary)
//   audit_probe_replay        $AUDIT_REPLAY  -> replay.jsonl
//   audit_probe_golden        (always)       -> golden_observed.json
//   audit_crash_interp_word   $AUDIT_CRASH_WORD (one word, run in a subprocess)
//   audit_crash_legacy_block  $AUDIT_CRASH_WORD (one word, run in a subprocess)

use super::*;
use crate::translator::{GuestInstr, GuestState, translate_block};
use serde_json::{Value, json};

const RET: u32 = 0xD65F_03C0;
const LR_SENTINEL: u64 = 0xDEAD_0000;
const SP0: u64 = 0x2_0000_0800;

fn out_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(&std::env::var_os("AUDIT_OUT_DIR").expect("AUDIT_OUT_DIR")).join(name)
}

fn hex128(v: u128) -> String {
    format!("{v:#034x}")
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

fn state_json(x: &[u64; 31], sp: u64, nzcv: u32, v: &[u128; 32]) -> Value {
    json!({
        "x": x.iter().map(|r| format!("{r:#x}")).collect::<Vec<_>>(),
        "sp": format!("{sp:#x}"),
        "nzcv": nzcv,
        "v": v.iter().map(|r| hex128(*r)).collect::<Vec<_>>(),
    })
}

fn parse_state(s: &Value) -> ArchIn {
    let h = |t: &Value| u64::from_str_radix(t.as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
    let h128 = |t: &Value| u128::from_str_radix(t.as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
    let mut x = [0u64; 31];
    for (i, r) in s["x"].as_array().unwrap().iter().enumerate() {
        x[i] = h(r);
    }
    let mut v = [0u128; 32];
    for (i, r) in s["v"].as_array().unwrap().iter().enumerate() {
        v[i] = h128(r);
    }
    ArchIn { x, sp: h(&s["sp"]), nzcv: s["nzcv"].as_u64().unwrap() as u32, v }
}

/// Legacy translator block `[w, ret]` (unchecked memory: callers must only
/// pass non-memory instructions or run in a subprocess).
fn run_translator(w: u32, s: &ArchIn) -> Option<ArchOut> {
    let instrs = [
        GuestInstr { pc: 0x1_0000_0000, word: w },
        GuestInstr { pc: 0x1_0000_0004, word: RET },
    ];
    let b = translate_block(&instrs, 0x2_0000_0000).ok()?;
    let mut st = GuestState::default();
    st.x = s.x;
    st.x[30] = LR_SENTINEL;
    st.v = s.v;
    st.nzcv = s.nzcv;
    st.sp = s.sp;
    let mut mem = vec![0u8; 0x1000];
    b.execute(&mut st, mem.as_mut_ptr());
    Some(ArchOut { x: st.x, sp: st.sp, nzcv: st.nzcv, v: st.v })
}

fn new_interp(w: u32) -> Interpreter {
    let macho = crate::macho::MachO::parse(crate::translator::bench::synth_macho(&[w, RET]), "synth")
        .expect("synth macho");
    let entry = macho.entry_point();
    let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
    Interpreter::new(image, entry, None)
}

/// Interpreter, exactly one guest instruction. Err(stop) when it stopped for
/// another reason than the instruction limit.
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
    let nzcv = (u32::from(it.n) << 3) | (u32::from(it.z) << 2) | (u32::from(it.c) << 1) | u32::from(it.v);
    Ok(ArchOut { x: it.x, sp: it.sp, nzcv, v: it.vec_regs })
}

/// Dynamic engine (bounds-checked mode), `[w, ret]` from synth image.
fn run_engine(w: u32, s: &ArchIn) -> (String, ArchOut) {
    use crate::translator::engine::DynEngine;
    let macho = crate::macho::MachO::parse(crate::translator::bench::synth_macho(&[w, RET]), "synth")
        .expect("synth macho");
    let entry = macho.entry_point();
    let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
    let mut eng = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x = s.x;
    st.x[30] = 0; // engine run sentinel: ret to 0 = MainReturned
    st.v = s.v;
    st.nzcv = s.nzcv;
    st.sp = eng.ctx().image.memory.stack_top();
    let o = eng.run(entry, &mut st);
    (o.to_string(), ArchOut { x: st.x, sp: st.sp, nzcv: st.nzcv, v: st.v })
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

#[test]
fn audit_probe_interp() {
    let Some(path) = std::env::var_os("AUDIT_IWORDS") else { return };
    let text = std::fs::read_to_string(path).unwrap();
    let mut out = String::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let w = u32::from_str_radix(line, 16).unwrap();
        let mut it = new_interp(w);
        it.set_instruction_limit(4);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| it.run_trace(4).stop_reason.as_str()));
        out.push_str(&format!("{w:08x}\t{}\n", r.unwrap_or("PANIC")));
    }
    let name = std::env::var("AUDIT_INTERP_NAME").unwrap_or_else(|_| "interp_stop.tsv".into());
    std::fs::write(out_path(&name), out).unwrap();
}

/// Exactly the RNG/seed schedule of the original audit run, so the corpus is
/// reproduced bit-for-bit; every record carries its full initial state, so
/// records are also replayable individually (audit_probe_replay).
#[test]
fn audit_probe_differential() {
    let Some(path) = std::env::var_os("AUDIT_DWORDS") else { return };
    let text = std::fs::read_to_string(path).unwrap();
    let mut out = String::new();
    let mut rng: u64 = 0x1234_5678_9ABC_DEF1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let (mut n_diff, mut n_terr, mut n_panic, mut n_stop, mut n_same) = (0, 0, 0, 0, 0);
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let w = u32::from_str_radix(line, 16).unwrap();
        let mut verdict = "SAME";
        for trial in 0..3 {
            let mut xs = [0u64; 31];
            for (i, x) in xs.iter_mut().enumerate() {
                *x = match (trial, i % 4) {
                    (0, _) => next(),
                    (1, 0) => 0,
                    (1, 1) => u64::MAX,
                    (1, 2) => 0x8000_0000_0000_0000,
                    (1, _) => 0x7FFF_FFFF,
                    _ => next() & 0xFF,
                };
            }
            let mut vs = [0u128; 32];
            for v in vs.iter_mut() {
                *v = (u128::from(next()) << 64) | u128::from(next());
                if trial == 2 {
                    *v &= 0x3FF0_0000_0000_0000_4000_0000_3F80_0000;
                }
            }
            let nzcv = (next() & 0xF) as u32;
            let input = ArchIn { x: xs, sp: SP0, nzcv, v: vs };
            let t = run_translator(w, &input);
            let i = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_interp(w, &input)));
            let mut rec = json!({"word": format!("{w:08x}"), "trial": trial,
                "initial": state_json(&{let mut x = xs; x[30] = LR_SENTINEL; x}, SP0, nzcv, &vs)});
            let Some(t) = t else {
                rec["kind"] = json!("TRANSLATE-ERR");
                out.push_str(&format!("{rec}\n"));
                verdict = "TRANSLATE-ERR";
                n_terr += 1;
                break;
            };
            let i = match i {
                Err(p) => {
                    let msg = p.downcast_ref::<String>().cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default();
                    rec["kind"] = json!("INTERP-PANIC");
                    rec["panic"] = json!(msg);
                    out.push_str(&format!("{rec}\n"));
                    verdict = "INTERP-PANIC";
                    n_panic += 1;
                    break;
                }
                Ok(Err(stop)) => {
                    rec["kind"] = json!("INTERP-STOP");
                    rec["stop"] = json!(stop);
                    out.push_str(&format!("{rec}\n"));
                    verdict = "INTERP-STOP";
                    n_stop += 1;
                    break;
                }
                Ok(Ok(i)) => i,
            };
            let d = diff_list(&t, &i);
            if !d.is_empty() {
                rec["kind"] = json!("DIFF");
                rec["differs"] = json!(d);
                rec["translator"] = state_json(&t.x, t.sp, t.nzcv, &t.v);
                rec["interpreter"] = state_json(&i.x, i.sp, i.nzcv, &i.v);
                out.push_str(&format!("{rec}\n"));
                verdict = "DIFF";
                n_diff += 1;
                break;
            }
        }
        if verdict == "SAME" {
            n_same += 1;
        }
    }
    std::fs::write(out_path("differential.jsonl"), out).unwrap();
    std::fs::write(
        out_path("differential_summary.json"),
        json!({"DIFF": n_diff, "TRANSLATE-ERR": n_terr, "INTERP-PANIC": n_panic,
               "INTERP-STOP": n_stop, "SAME": n_same}).to_string(),
    ).unwrap();
}

/// Replays recorded initial states (any JSONL with "word" and "initial") and
/// records current translator / interpreter / engine results.
#[test]
fn audit_probe_replay() {
    let Some(path) = std::env::var_os("AUDIT_REPLAY") else { return };
    let mut out = String::new();
    for line in std::fs::read_to_string(path).unwrap().lines().filter(|l| !l.trim().is_empty()) {
        let rec: Value = serde_json::from_str(line).unwrap();
        let w = u32::from_str_radix(rec["word"].as_str().unwrap(), 16).unwrap();
        let s = parse_state(&rec["initial"]);
        let t = run_translator(w, &s);
        let i = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_interp(w, &s)));
        let mut r = json!({"word": rec["word"], "trial": rec["trial"]});
        r["translator"] = match &t { Some(t) => state_json(&t.x, t.sp, t.nzcv, &t.v), None => json!("TRANSLATE-ERR") };
        r["interpreter"] = match &i {
            Ok(Ok(i)) => state_json(&i.x, i.sp, i.nzcv, &i.v),
            Ok(Err(stop)) => json!(format!("STOP:{stop}")),
            Err(_) => json!("PANIC"),
        };
        r["kind"] = json!(match (&t, &i) {
            (None, _) => "TRANSLATE-ERR".to_string(),
            (_, Err(_)) => "INTERP-PANIC".to_string(),
            (_, Ok(Err(_))) => "INTERP-STOP".to_string(),
            (Some(t), Ok(Ok(i))) => if diff_list(t, i).is_empty() { "SAME".into() } else { "DIFF".into() },
        });
        out.push_str(&format!("{r}\n"));
    }
    std::fs::write(out_path("replay.jsonl"), out).unwrap();
}

/// Golden cases: fixed inputs; all three execution paths recorded. The
/// expected (architectural) values live OUTSIDE Rust, in
/// conformance/golden_cases.json, computed by harness/py/ref_model.py.
#[test]
fn audit_probe_golden() {
    let Some(cases) = std::env::var_os("AUDIT_GOLDEN") else { return };
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(cases).unwrap()).unwrap();
    let mut results = Vec::new();
    for c in cases.as_array().unwrap() {
        let w = u32::from_str_radix(c["word"].as_str().unwrap(), 16).unwrap();
        let s = parse_state(&c["initial"]);
        let reg = c["check_reg"].as_str().unwrap().to_string();
        let pick = |o: &ArchOut| -> String {
            if let Some(n) = reg.strip_prefix('v') { hex128(o.v[n.parse::<usize>().unwrap()]) }
            else { format!("{:#x}", o.x[reg[1..].parse::<usize>().unwrap()]) }
        };
        let t = run_translator(w, &s).map(|o| pick(&o)).unwrap_or_else(|| "TRANSLATE-ERR".into());
        let i = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_interp(w, &s))) {
            Ok(Ok(o)) => pick(&o),
            Ok(Err(stop)) => format!("STOP:{stop}"),
            Err(_) => "PANIC".into(),
        };
        let (eo, e) = run_engine(w, &s);
        results.push(json!({"id": c["id"], "word": c["word"], "translator": t, "interpreter": i,
                            "engine": pick(&e), "engine_outcome": eo}));
    }
    std::fs::write(out_path("golden_observed.json"), serde_json::to_string_pretty(&results).unwrap()).unwrap();
}

/// Single word through the interpreter with the random-state schedule's first
/// draw; used by the crash runner (subprocess per word).
#[test]
fn audit_crash_interp_word() {
    let Some(w) = std::env::var_os("AUDIT_CRASH_WORD") else { return };
    let w = u32::from_str_radix(w.to_str().unwrap(), 16).unwrap();
    let s = crash_state();
    let r = run_interp(w, &s);
    println!("AUDIT interp result ok={}", r.is_ok());
}

#[test]
fn audit_crash_legacy_block() {
    let Some(w) = std::env::var_os("AUDIT_CRASH_WORD") else { return };
    let w = u32::from_str_radix(w.to_str().unwrap(), 16).unwrap();
    let s = crash_state();
    let r = run_translator(w, &s);
    println!("AUDIT legacy block returned some={}", r.is_some());
}

/// Deterministic "random" register file used by crash reproductions.
fn crash_state() -> ArchIn {
    let mut rng: u64 = 0x1234_5678_9ABC_DEF1;
    let mut next = move || { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng };
    let mut x = [0u64; 31];
    for r in x.iter_mut() { *r = next(); }
    let mut v = [0u128; 32];
    for r in v.iter_mut() { *r = (u128::from(next()) << 64) | u128::from(next()); }
    ArchIn { x, sp: SP0, nzcv: 0, v }
}
