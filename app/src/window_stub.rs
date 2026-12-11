//! Non-Windows host-window stub.
//!
//! The real Win32 implementation lives in `window.rs` and is compiled only
//! on Windows (`main.rs` gates the module by `target_os`). On every other
//! platform this stub provides the same small API with no-window semantics:
//! `show_window` reports failure, so trace mode stops with
//! `host-window-failed` (exit 5) exactly as it does when Win32 window
//! creation fails. GUI execution on Linux is a later platform milestone
//! (see `docs/architecture/platform.md`); this stub exists so the crate
//! builds, tests, and benchmarks natively on Linux instead of failing to
//! link against `user32`/`gdi32`.

/// Mirrors `window::WindowConfig` field-for-field.
#[allow(dead_code)] // fields are consumed by the real Win32 window only
#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub title: String,
    pub subtitle: String,
    pub smoke: bool,
    #[allow(dead_code)]
    pub profile: crate::profile::DeviceProfile,
}

pub const UIAPPLICATION_MAIN_SYMBOL: &str =
    "_$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF";

pub fn window_shown() -> bool {
    false
}

pub fn destroy_window() {}

/// Pump for `secs` seconds. No window exists, so nothing is ever pumped;
/// returns `false` (no quit requested), matching a timeout with no events.
pub fn pump_slice(_secs: f64) -> bool {
    false
}

pub fn set_render_layers(_rects: Vec<crate::loader::FlatRect>) {}

pub fn take_pending_events() -> u64 {
    0
}

#[allow(dead_code)] // API parity with window.rs; callers are Windows-only today
pub fn pump_messages_for(_secs: f64) -> bool {
    false
}

pub fn show_window(_config: &WindowConfig) -> bool {
    false
}

/// Non-blocking pump hook (no window exists on this platform).
pub fn pump_nonblocking() {}
