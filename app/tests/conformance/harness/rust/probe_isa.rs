// AUDIT HARNESS (development-only). Injected as a #[cfg(test)] child module
// of `isa` in a throwaway worktree. Never part of production code.

use serde_json::json;

#[test]
fn audit_probe_half() {
    let Some(dir) = std::env::var_os("AUDIT_OUT_DIR") else { return };
    if std::env::var_os("AUDIT_HALF").is_none() {
        return;
    }
    let mut obs = Vec::new();
    for h in [0x0001u16, 0x0200, 0x03FF, 0x0400, 0x3C00, 0x8001] {
        obs.push(json!({"id": format!("half_to_f64_{h:04x}"), "observed": format!("{:e}", super::half_to_f64(h))}));
    }
    // f64 -> half for values whose half result is subnormal. In debug builds
    // the audited code panics here ("attempt to subtract with overflow").
    for v in [5.960464477539063e-8f64, 3.0517578125e-5] {
        let r = std::panic::catch_unwind(|| super::f64_to_half(v));
        obs.push(json!({"id": format!("f64_to_half_{v:e}"),
                        "observed": match r { Ok(h) => format!("{h:#06x}"), Err(_) => "PANIC".into() }}));
    }
    std::fs::write(std::path::Path::new(&dir).join("half_observed.json"),
                   serde_json::to_string_pretty(&obs).unwrap()).unwrap();
}
