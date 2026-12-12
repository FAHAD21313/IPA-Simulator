//! Permanent shim conformance runner (Cycle 23 Phase A), adapted
//! from the audit harness probe_loader. Expectations come from
//! `shim_cases.json` (independent Darwin/libc oracle data);
//! known failures are tracked by finding ID in
//! `expected_failures.json` (both unexpected failures and
//! unexpected passes fail this suite).

use super::*;
use serde_json::Value;

const SHIMS: &str = include_str!("../../tests/conformance/shim_cases.json");
const REGISTRY: &str = include_str!("../../tests/conformance/expected_failures.json");

fn image() -> LoadedImage {
    let macho = crate::macho::MachO::parse(
        crate::translator::bench::synth_macho(&[0xD65F_03C0]),
        "synth",
    )
    .expect("synth macho");
    load_images(&macho, "synth", &[]).expect("load synth")
}

fn cstr(img: &LoadedImage, va: u64) -> String {
    img.cstring_bytes(va).iter().map(|&b| b as char).collect()
}

/// Runs every shim case and returns (observed-as-JSON-comparable
/// string, passes_expectation) per case id in file order.
fn run_shim_cases() -> Vec<(String, String, bool)> {
    let cases: Vec<Value> = serde_json::from_str::<Value>(SHIMS)
        .expect("shim_cases.json parses")
        .as_array()
        .expect("shim array")
        .clone();
    let mut out: Vec<(String, String, bool)> = Vec::new();
    let no_str = |_p: u64| Vec::new();
    let mut img = image();
    for c in &cases {
        let id = c["id"].as_str().unwrap().to_string();
        let expect = &c["expect"];
        let (observed, passes): (String, bool) = match id.as_str() {
            "printf_e" | "printf_g_small" | "printf_g_nan" | "printf_p_null"
            | "printf_n_consumes" => {
                let (fmt, ints, fps): (&[u8], Vec<u64>, Vec<f64>) = match id.as_str() {
                    "printf_e" => (b"%e", vec![], vec![1.5f64]),
                    "printf_g_small" => (b"%g", vec![], vec![0.00001]),
                    "printf_g_nan" => (b"%g", vec![], vec![f64::NAN]),
                    "printf_p_null" => (b"%p", vec![0u64], vec![]),
                    _ => (b"%n|%d", vec![0x1000u64, 77], vec![]),
                };
                let got = format_guest_printf(fmt, &ints, &fps, &no_str);
                let s = String::from_utf8_lossy(&got).to_string();
                let p = expect.as_str().is_some_and(|e| e == s);
                (s, p)
            }
            "utf8_repair_truncated" => {
                let (rep, _) = repair_utf8(&[0xE2, 0x82]);
                let s = format!("{rep:02x?}");
                let p = expect.as_str().is_some_and(|e| e == s);
                (s, p)
            }
            "sscanf_hd_width" => {
                let buf = img.guest_malloc(32);
                img.memory.write_bytes(buf, &[0x11; 32]).unwrap();
                let input = img.guest_malloc(16);
                img.memory.write_bytes(input, b"7\0").unwrap();
                let fmt = img.guest_malloc(16);
                img.memory.write_bytes(fmt, b"%hd\0").unwrap();
                img.guest_sscanf(input, fmt, &[buf]);
                let s = format!("{:02x?}", img.memory.read_bytes(buf, 10).unwrap());
                let p = expect.as_str().is_some_and(|e| e == s);
                (s, p)
            }
            "strerror_35" | "strerror_11" | "strerror_62" | "strerror_66" => {
                let errnum: u64 = id.rsplit('_').next().unwrap().parse().unwrap();
                let b = img.guest_malloc(128);
                img.strerror_r(errnum, b, 128);
                let s = cstr(&img, b);
                let p = expect.as_str().is_some_and(|e| e == s);
                (s, p)
            }
            "strerror_unknown_ret" => {
                let b = img.guest_malloc(128);
                let r = img.strerror_r(9999, b, 128);
                (r.to_string(), expect.as_u64() == Some(r))
            }
            "posix_memalign_realloc_preserves" => {
                let pp = img.guest_malloc(8);
                img.posix_memalign(pp, 64, 32);
                let p = img.memory.read_u64(pp).unwrap();
                img.memory.write_bytes(p, &[0xAB; 32]).unwrap();
                let q = img.guest_realloc(p, 64);
                let kept = q != 0
                    && img
                        .memory
                        .read_bytes(q, 32)
                        .map(|v| v.iter().all(|&x| x == 0xAB))
                        .unwrap_or(false);
                (kept.to_string(), Some(kept) == expect.as_bool())
            }
            "posix_memalign_malloc_size" => {
                let pp = img.guest_malloc(8);
                img.posix_memalign(pp, 64, 32);
                let p = img.memory.read_u64(pp).unwrap();
                let sz = img.malloc_size(p);
                let min = c["expect_min"].as_u64().unwrap();
                (sz.to_string(), sz >= min)
            }
            id if id.starts_with("half_to_f64_") => {
                let h = u16::from_str_radix(&id["half_to_f64_".len()..], 16).unwrap();
                let s = format!("{:e}", crate::isa::half_to_f64(h));
                let p = expect.as_str().is_some_and(|e| e == s);
                (s, p)
            }
            id if id.starts_with("f64_to_half_") => {
                let v: f64 = id["f64_to_half_".len()..].parse().unwrap();
                let r = std::panic::catch_unwind(|| crate::isa::f64_to_half(v));
                let s = match r {
                    Ok(h) => format!("{h:#06x}"),
                    Err(_) => "PANIC".into(),
                };
                let p = expect.as_str().is_some_and(|e| e == s);
                (s, p)
            }
            "mem_read_across_guard_faults" => {
                let img2 = image();
                let main_bottom = img2.memory.stack_top() - (64 << 20);
                let observed = img2.memory.read_bytes(main_bottom - 4096 - 8, 16).is_err();
                (observed.to_string(), Some(observed) == expect.as_bool())
            }
            "mmap_occupied_hint_falls_back" => {
                let mut img3 = image();
                let first = img3.memory.guest_mmap(0, 0x4000, 3, 0x1002, -1);
                let again = first.map(|a| img3.memory.guest_mmap(a, 0x4000, 3, 0x1002, -1));
                let observed = matches!((first, again), (Ok(a), Ok(Ok(b))) if a != b);
                (observed.to_string(), Some(observed) == expect.as_bool())
            }
            "mmap_out_of_window_hint_falls_back" => {
                let mut img3 = image();
                let observed = img3
                    .memory
                    .guest_mmap(0x1000_0000, 0x4000, 3, 0x1002, -1)
                    .is_ok();
                (observed.to_string(), Some(observed) == expect.as_bool())
            }
            other => panic!("conformance: unhandled shim case {other}"),
        };
        out.push((id, observed, passes));
    }
    out
}

#[test]
fn conformance_shim_cases() {
    let reg: Value = serde_json::from_str(REGISTRY).expect("registry parses");
    let known = &reg["shim_expected_failures"];
    let mut mismatches = Vec::new();
    for (id, observed, passes) in run_shim_cases() {
        // QA-07: the audit baseline was recorded in a debug build,
        // where f64_to_half(smallest subnormal) panics on subtract
        // overflow; release arithmetic wraps to the correct 0x0001.
        // The registry entry is therefore debug-only until ISA-07
        // fixes the conversion for both profiles.
        let known_fail = known.get(&id).is_some()
            && !(id == "f64_to_half_5.960464477539063e-8" && !cfg!(debug_assertions));
        if passes == known_fail {
            mismatches.push(format!(
                "shim/{id}: pass={passes} known_fail={known_fail} observed={observed} — update expected_failures.json"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "shim registry mismatches:\n{}",
        mismatches.join("\n")
    );
}

/// Host-crash probe (subprocess-isolated by run_crashes.py).
/// No-op PASS when AUDIT_CRASH_CASE is unset (normal cargo test).
#[test]
fn conformance_crash_loader_case() {
    let Some(case) = std::env::var_os("AUDIT_CRASH_CASE") else {
        return;
    };
    let mut img = image();
    match case.to_str().unwrap() {
        "string_erase_npos" => {
            let s = img.guest_malloc(64);
            img.cpp_string_write(s, b"hello world");
            let r = img.cpp_string_call(
                "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE5eraseEmm",
                &[s, 5, u64::MAX, 0, 0, 0, 0, 0],
                0,
            );
            println!(
                "AUDIT erase returned {r:?} -> {:?}",
                String::from_utf8_lossy(&img.cpp_string_read(s))
            );
        }
        "malloc_size_overflow" => {
            let p = img.guest_malloc(u64::MAX - 8);
            println!(
                "AUDIT malloc(SIZE_MAX-8) = {p:#x} usable={:?}",
                img.guest_malloc_size(p)
            );
        }
        "realloc_size_overflow" => {
            let p = img.guest_malloc(32);
            let q = img.guest_realloc(p, u64::MAX - 8);
            println!(
                "AUDIT realloc(p, SIZE_MAX-8) = {q:#x} usable={:?}",
                img.guest_malloc_size(q)
            );
        }
        "printf_huge_width" => {
            let out = format_guest_printf(b"%*d", &[1u64 << 40, 1], &[], &|_| Vec::new());
            println!("AUDIT printf produced {} bytes", out.len());
        }
        other => panic!("unknown crash case {other}"),
    }
}
