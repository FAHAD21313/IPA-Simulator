// AUDIT HARNESS (development-only). Injected as a #[cfg(test)] child module
// of `loader` in a throwaway worktree. Never part of production code.
//
// Each probe records OBSERVED behaviour as JSON; expectations (Darwin/libc++
// semantics) live in conformance/shim_cases.json and are compared by
// harness/py/evaluate.py. Probes that crash the host are isolated: they run
// only when $AUDIT_CRASH_CASE names them (one subprocess per case).

use serde_json::{Value, json};

fn out_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(&std::env::var_os("AUDIT_OUT_DIR").expect("AUDIT_OUT_DIR")).join(name)
}

fn image() -> super::LoadedImage {
    let macho = crate::macho::MachO::parse(crate::translator::bench::synth_macho(&[0xD65F_03C0]), "synth")
        .expect("synth macho");
    super::load_images(&macho, "synth", &[]).expect("load synth")
}

fn cstr(img: &super::LoadedImage, va: u64) -> String {
    img.cstring_bytes(va).iter().map(|&b| b as char).collect()
}

#[test]
fn audit_probe_shims() {
    if std::env::var_os("AUDIT_OUT_DIR").is_none() || std::env::var_os("AUDIT_SHIMS").is_none() {
        return;
    }
    let mut obs: Vec<Value> = Vec::new();
    let no_str = |_p: u64| Vec::new();
    for (id, fmt, ints, fps) in [
        ("printf_e", "%e", vec![], vec![1.5f64]),
        ("printf_g_small", "%g", vec![], vec![0.00001]),
        ("printf_g_nan", "%g", vec![], vec![f64::NAN]),
        ("printf_p_null", "%p", vec![0u64], vec![]),
        ("printf_n_consumes", "%n|%d", vec![0x1000u64, 77], vec![]),
    ] {
        let out = super::format_guest_printf(fmt.as_bytes(), &ints, &fps, &no_str);
        obs.push(json!({"id": id, "observed": String::from_utf8_lossy(&out)}));
    }
    // UTF-8 repair of a truncated 3-byte sequence.
    let (rep, _) = super::repair_utf8(&[0xE2, 0x82]);
    obs.push(json!({"id": "utf8_repair_truncated", "observed": format!("{rep:02x?}")}));

    let mut img = image();
    let buf = img.guest_malloc(32);
    img.memory.write_bytes(buf, &[0x11; 32]).unwrap();
    let input = img.guest_malloc(16);
    img.memory.write_bytes(input, b"7\0").unwrap();
    let fmt = img.guest_malloc(16);
    img.memory.write_bytes(fmt, b"%hd\0").unwrap();
    img.guest_sscanf(input, fmt, &[buf]);
    obs.push(json!({"id": "sscanf_hd_width", "observed": format!("{:02x?}", img.memory.read_bytes(buf, 10).unwrap())}));

    for (id, errno) in [("strerror_35", 35u64), ("strerror_11", 11), ("strerror_62", 62), ("strerror_66", 66)] {
        let b = img.guest_malloc(128);
        let r = img.strerror_r(errno, b, 128);
        obs.push(json!({"id": id, "observed": cstr(&img, b), "ret": r}));
    }
    let b = img.guest_malloc(128);
    let r = img.strerror_r(9999, b, 128);
    obs.push(json!({"id": "strerror_unknown_ret", "observed": r}));

    // posix_memalign -> realloc must preserve contents.
    let pp = img.guest_malloc(8);
    let rc = img.posix_memalign(pp, 64, 32);
    let p = img.memory.read_u64(pp).unwrap();
    img.memory.write_bytes(p, &[0xAB; 32]).unwrap();
    let q = img.guest_realloc(p, 64);
    let kept = q != 0 && img.memory.read_bytes(q, 32).map(|v| v.iter().all(|&x| x == 0xAB)).unwrap_or(false);
    obs.push(json!({"id": "posix_memalign_realloc_preserves", "observed": kept, "rc": rc}));
    obs.push(json!({"id": "posix_memalign_malloc_size", "observed": img.malloc_size(p)}));

    // MEM-03: an 16-byte read straddling the main-stack bottom guard page
    // (unmapped since cycle 21) must fault.
    let img2 = image();
    let main_bottom = img2.memory.stack_top() - (64 << 20);
    let guard_lo = main_bottom - 4096;
    obs.push(json!({"id": "mem_read_across_guard_faults",
                    "observed": img2.memory.read_bytes(guard_lo - 8, 16).is_err()}));
    // MEM-04: non-MAP_FIXED mmap whose hint is occupied must fall back to
    // another address (POSIX/Darwin hint semantics), not fail with ENOMEM.
    let mut img3 = image();
    let first = img3.memory.guest_mmap(0, 0x4000, 3, 0x1002, -1);
    let again = first.map(|a| img3.memory.guest_mmap(a, 0x4000, 3, 0x1002, -1));
    obs.push(json!({"id": "mmap_occupied_hint_falls_back",
                    "observed": matches!((first, again), (Ok(a), Ok(Ok(b))) if a != b)}));
    // MEM-04: a hint outside the mmap window is also only a hint.
    let low = img3.memory.guest_mmap(0x1000_0000, 0x4000, 3, 0x1002, -1);
    obs.push(json!({"id": "mmap_out_of_window_hint_falls_back", "observed": low.is_ok()}));
    std::fs::write(out_path("shims_observed.json"), serde_json::to_string_pretty(&obs).unwrap()).unwrap();
}

/// Host-crash reproductions, one per subprocess ($AUDIT_CRASH_CASE).
#[test]
fn audit_crash_loader_case() {
    let Some(case) = std::env::var_os("AUDIT_CRASH_CASE") else { return };
    let mut img = image();
    match case.to_str().unwrap() {
        "string_erase_npos" => {
            let s = img.guest_malloc(64);
            img.cpp_string_write(s, b"hello world");
            let r = img.cpp_string_call(
                "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE5eraseEmm",
                &[s, 5, u64::MAX, 0, 0, 0, 0, 0], 0);
            println!("AUDIT erase returned {r:?} -> {:?}", String::from_utf8_lossy(&img.cpp_string_read(s)));
        }
        "malloc_size_overflow" => {
            let p = img.guest_malloc(u64::MAX - 8);
            println!("AUDIT malloc(SIZE_MAX-8) = {p:#x} usable={:?}", img.guest_malloc_size(p));
        }
        "realloc_size_overflow" => {
            let p = img.guest_malloc(32);
            let q = img.guest_realloc(p, u64::MAX - 8);
            println!("AUDIT realloc(p, SIZE_MAX-8) = {q:#x} usable={:?}", img.guest_malloc_size(q));
        }
        "printf_huge_width" => {
            // Bounded variant: 2^40 columns would need ~1 TiB of host memory.
            let out = super::format_guest_printf(b"%*d", &[1u64 << 40, 1], &[], &|_| Vec::new());
            println!("AUDIT printf produced {} bytes", out.len());
        }
        other => panic!("unknown crash case {other}"),
    }
}
