//! Linux/X11 host window: same API as `window.rs` (Win32) and
//! `window_stub.rs`. Direct FFI to libX11 (no additional crates).
//! Used on Linux when a display is available; falls back to
//! no-window semantics (`show_window` returns false) when
//! `XOpenDisplay` fails, exactly like the stub.

#![allow(clippy::too_many_arguments)]

use std::ffi::{CString, c_char, c_int, c_long, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub title: String,
    pub subtitle: String,
    pub smoke: bool,
    pub profile: crate::profile::DeviceProfile,
}

pub const UIAPPLICATION_MAIN_SYMBOL: &str =
    "_$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF";

type Display = c_void;
type Window = u64;
type Colormap = u64;

#[repr(C)]
struct XColor {
    pixel: u64,
    red: u16,
    green: u16,
    blue: u16,
    flags: i16,
    pad: i16,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[link(name = "X11")]
// SAFETY: FFI declarations only; call sites pass the live display
// handle and buffers sized for the X11 requests documented above.
unsafe extern "C" {
    fn XOpenDisplay(display_name: *const c_char) -> *mut Display;
    fn XCloseDisplay(display: *mut Display) -> c_int;
    fn XRootWindow(display: *mut Display, screen: c_int) -> Window;
    fn XCreateSimpleWindow(
        display: *mut Display,
        parent: Window,
        x: c_int,
        y: c_int,
        width: u32,
        height: u32,
        border_width: u32,
        border: u64,
        background: u64,
    ) -> Window;
    fn XDestroyWindow(display: *mut Display, window: Window) -> c_int;
    fn XMapWindow(display: *mut Display, window: Window) -> c_int;
    fn XSelectInput(display: *mut Display, window: Window, mask: c_long) -> c_int;
    fn XStoreName(display: *mut Display, window: Window, name: *const c_char) -> c_int;
    fn XFlush(display: *mut Display) -> c_int;
    fn XSync(display: *mut Display, discard: c_int) -> c_int;
    fn XPending(display: *mut Display) -> c_int;
    fn XNextEvent(display: *mut Display, event: *mut c_void) -> c_int;
    fn XConnectionNumber(display: *mut Display) -> c_int;
    fn XDisplayWidth(display: *mut Display, screen: c_int) -> c_int;
    fn XDisplayHeight(display: *mut Display, screen: c_int) -> c_int;
    fn XDefaultColormap(display: *mut Display, screen: c_int) -> Colormap;
    fn XAllocColor(display: *mut Display, colormap: Colormap, color: *mut XColor) -> c_int;
    fn XCreateGC(
        display: *mut Display,
        drawable: Window,
        mask: u64,
        values: *mut c_void,
    ) -> *mut c_void;
    fn XFreeGC(display: *mut Display, gc: *mut c_void) -> c_int;
    fn XSetForeground(display: *mut Display, gc: *mut c_void, pixel: u64) -> c_int;
    fn XFillRectangle(
        display: *mut Display,
        drawable: Window,
        gc: *mut c_void,
        x: c_int,
        y: c_int,
        width: u32,
        height: u32,
    ) -> c_int;
}

// SAFETY: FFI declaration only; the call site passes a valid pollfd.
unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: u64, timeout: c_int) -> c_int;
}

struct X11State {
    display: *mut Display,
    window: Window,
    gc: *mut c_void,
    colormap: Colormap,
    width: i32,
    height: i32,
    profile: crate::profile::DeviceProfile,
    #[allow(dead_code)] // retained for future title-bar updates via XStoreName
    title: String,
}

// SAFETY: Display/GC handles are only touched while holding STATE lock.
unsafe impl Send for X11State {}

static STATE: OnceLock<Mutex<Option<X11State>>> = OnceLock::new();
static LAYERS: OnceLock<Mutex<Vec<crate::loader::FlatRect>>> = OnceLock::new();
static EVENT_COUNT: AtomicU64 = AtomicU64::new(0);
static CLOSED: AtomicBool = AtomicBool::new(false);

fn state_slot() -> &'static Mutex<Option<X11State>> {
    STATE.get_or_init(|| Mutex::new(None))
}

fn layers_slot() -> &'static Mutex<Vec<crate::loader::FlatRect>> {
    LAYERS.get_or_init(|| Mutex::new(Vec::new()))
}

const EXPOSURE_MASK: c_long = 1 << 15;
const STRUCTURE_NOTIFY_MASK: c_long = 1 << 17;
const BUTTON_PRESS_MASK: c_long = 1 << 2;
const KEY_PRESS_MASK: c_long = 1 << 0;

const EV_EXPOSE: i32 = 12;
const EV_DESTROY_NOTIFY: i32 = 17;
const EV_CONFIGURE_NOTIFY: i32 = 22;
const EV_BUTTON_PRESS: i32 = 4;
const EV_KEY_PRESS: i32 = 2;

fn alloc_pixel(display: *mut Display, colormap: Colormap, r: f64, g: f64, b: f64) -> u64 {
    let chan = |v: f64| (v.clamp(0.0, 1.0) * 65535.0) as u16;
    let mut color = XColor {
        pixel: 0,
        red: chan(r),
        green: chan(g),
        blue: chan(b),
        flags: 0,
        pad: 0,
    };
    // SAFETY: display/colormap from XOpenDisplay/XDefaultColormap.
    let ok = unsafe { XAllocColor(display, colormap, &mut color) };
    if ok != 0 { color.pixel } else { 0 }
}

fn blend_over(bg: [f64; 3], rgba: [f64; 4]) -> [f64; 3] {
    let a = rgba[3].clamp(0.0, 1.0);
    [
        rgba[0] * a + bg[0] * (1.0 - a),
        rgba[1] * a + bg[1] * (1.0 - a),
        rgba[2] * a + bg[2] * (1.0 - a),
    ]
}

/// Redraw background + layer fills in window coordinates.
/// Caller holds the STATE lock. Text ops are not rasterized on
/// Linux yet (fills + geometry still track the guest frame).
fn redraw_locked(st: &X11State) {
    if st.width <= 0 || st.height <= 0 {
        return;
    }
    let bg = [23.0 / 255.0, 23.0 / 255.0, 31.0 / 255.0];
    // SAFETY: st holds live X11 handles owned by this module.
    unsafe {
        let bg_pixel = alloc_pixel(st.display, st.colormap, bg[0], bg[1], bg[2]);
        XSetForeground(st.display, st.gc, bg_pixel);
        XFillRectangle(
            st.display,
            st.window,
            st.gc,
            0,
            0,
            st.width as u32,
            st.height as u32,
        );
    }
    let layers = layers_slot()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|e| e.into_inner().clone());
    // Guest points -> host pixels via the profile viewport
    // transform (aspect preserved, centered), as in window.rs.
    let (tscale, tox, toy) = st.profile.host_transform(st.width as f64, st.height as f64);
    let fill = |x: f64, y: f64, w: f64, h: f64, rgba: [f64; 4]| {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let c = blend_over(bg, rgba);
        // SAFETY: as above.
        unsafe {
            let px = alloc_pixel(st.display, st.colormap, c[0], c[1], c[2]);
            XSetForeground(st.display, st.gc, px);
            XFillRectangle(
                st.display,
                st.window,
                st.gc,
                (tox + x * tscale).round() as c_int,
                (toy + y * tscale).round() as c_int,
                (w * tscale).round().max(0.0) as u32,
                (h * tscale).round().max(0.0) as u32,
            );
        }
    };
    for layer in &layers {
        fill(layer.x, layer.y, layer.w, layer.h, layer.rgba);
        for op in &layer.ops {
            if let crate::loader::FlatOp::Fill { rect, rgba } = op {
                fill(rect[0], rect[1], rect[2], rect[3], *rgba);
            }
        }
    }
    // SAFETY: flush queued drawing to the server.
    unsafe {
        XFlush(st.display);
    }
}

fn drain_events_locked(st: &mut X11State) -> bool {
    // Returns true when the window was destroyed.
    let mut event = [0u64; 24]; // XEvent is a 192-byte union on LP64.
    loop {
        // SAFETY: display is live; event buffer is sized for XEvent.
        let pending = unsafe { XPending(st.display) };
        if pending <= 0 {
            return CLOSED.load(Ordering::SeqCst);
        }
        // SAFETY: as above.
        unsafe {
            XNextEvent(st.display, event.as_mut_ptr().cast::<c_void>());
        }
        let ty = event[0] as u32 as i32;
        match ty {
            EV_DESTROY_NOTIFY => {
                CLOSED.store(true, Ordering::SeqCst);
                return true;
            }
            EV_EXPOSE => redraw_locked(st),
            EV_CONFIGURE_NOTIFY => {
                // width/height at byte offsets 56/60 (XConfigureEvent).
                let bytes = event.as_slice();
                // SAFETY: `event` is a [u64; 24] (192-byte) XEvent buffer
                // filled by XNextEvent above; offsets 56/60 stay in bounds.
                let raw = unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<u8>(), 192) };
                let w = i32::from_le_bytes(raw[56..60].try_into().unwrap());
                let h = i32::from_le_bytes(raw[60..64].try_into().unwrap());
                if w > 0 && h > 0 && (w != st.width || h != st.height) {
                    st.width = w;
                    st.height = h;
                    redraw_locked(st);
                }
            }
            EV_BUTTON_PRESS | EV_KEY_PRESS => {
                EVENT_COUNT.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

pub fn window_shown() -> bool {
    !CLOSED.load(Ordering::SeqCst)
        && state_slot()
            .lock()
            .map(|g| g.is_some())
            .unwrap_or_else(|e| e.into_inner().is_some())
}

pub fn destroy_window() {
    let mut slot = state_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(st) = slot.take() {
        // SAFETY: handles created by show_window, still owned here.
        unsafe {
            XFreeGC(st.display, st.gc);
            XDestroyWindow(st.display, st.window);
            XSync(st.display, 0);
            XCloseDisplay(st.display);
        }
    }
    CLOSED.store(false, Ordering::SeqCst);
}

pub fn pump_messages_for(secs: f64) -> bool {
    let capped = secs.clamp(0.0, 0.25);
    let deadline = Instant::now() + Duration::from_secs_f64(capped);
    let mut slot = state_slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = slot.as_mut() else {
        return true; // no window: treat as closed (stub parity-ish)
    };
    loop {
        if drain_events_locked(st) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return CLOSED.load(Ordering::SeqCst);
        }
        let remaining_ms = (deadline - now).as_millis().min(16) as c_int;
        // SAFETY: st.display is the live display opened by show_window.
        let fd = unsafe { XConnectionNumber(st.display) };
        let mut pfd = PollFd {
            fd,
            events: 0x1, // POLLIN
            revents: 0,
        };
        // SAFETY: pfd is a valid single pollfd for the retry duration.
        let ready = unsafe { poll(&mut pfd, 1, remaining_ms) };
        if ready < 0 {
            return CLOSED.load(Ordering::SeqCst);
        }
    }
}

pub fn pump_slice(secs: f64) -> bool {
    let was_shown = window_shown();
    if pump_messages_for(secs) {
        return true;
    }
    was_shown && !window_shown()
}

/// Non-blocking pump for the engine dispatcher hook (zero timeout).
pub fn pump_nonblocking() {
    let _ = pump_messages_for(0.0);
}

pub fn set_render_layers(rects: Vec<crate::loader::FlatRect>) {
    let mut slot = layers_slot().lock().unwrap_or_else(|e| e.into_inner());
    *slot = rects;
    drop(slot);
    if let Ok(mut guard) = state_slot().lock()
        && let Some(st) = guard.as_mut()
    {
        redraw_locked(st);
    }
}

pub fn take_pending_events() -> u64 {
    EVENT_COUNT.swap(0, Ordering::SeqCst)
}

pub fn show_window(config: &WindowConfig) -> bool {
    if window_shown() {
        return true;
    }
    // SAFETY: NULL display name uses the DISPLAY environment.
    let display = unsafe { XOpenDisplay(std::ptr::null()) };
    if display.is_null() {
        return false;
    }
    let screen = 0;
    // SAFETY: display just opened successfully.
    let (root, colormap) = unsafe {
        (
            XRootWindow(display, screen),
            XDefaultColormap(display, screen),
        )
    };
    // SAFETY: display just opened successfully.
    let (disp_w, disp_h) = unsafe {
        (
            XDisplayWidth(display, screen).max(0) as u32,
            XDisplayHeight(display, screen).max(0) as u32,
        )
    };
    let (cw, ch) = config.profile.initial_client_size(disp_w, disp_h);
    let (width, height) = (cw as i32, ch as i32);
    let bg = alloc_pixel(display, colormap, 23.0 / 255.0, 23.0 / 255.0, 31.0 / 255.0);
    // SAFETY: display/root valid.
    let window = unsafe {
        XCreateSimpleWindow(
            display,
            root,
            100,
            100,
            width as u32,
            height as u32,
            1,
            0,
            bg,
        )
    };
    if window == 0 {
        // SAFETY: display is ours to close.
        unsafe { XCloseDisplay(display) };
        return false;
    }
    let title = if config.title.is_empty() {
        config.subtitle.clone()
    } else if config.subtitle.is_empty() {
        config.title.clone()
    } else {
        format!("{} · {}", config.title, config.subtitle)
    };
    if let Ok(cs) = CString::new(title.clone()) {
        // SAFETY: cs is NUL-terminated and outlives the call.
        unsafe { XStoreName(display, window, cs.as_ptr()) };
    }
    // SAFETY: display/window valid.
    let gc = unsafe { XCreateGC(display, window, 0, std::ptr::null_mut()) };
    if gc.is_null() {
        // SAFETY: as above.
        unsafe {
            XDestroyWindow(display, window);
            XCloseDisplay(display);
        }
        return false;
    }
    // SAFETY: as above.
    unsafe {
        XSelectInput(
            display,
            window,
            EXPOSURE_MASK | STRUCTURE_NOTIFY_MASK | BUTTON_PRESS_MASK | KEY_PRESS_MASK,
        );
        XMapWindow(display, window);
        XSync(display, 0);
    }
    CLOSED.store(false, Ordering::SeqCst);
    let mut st = X11State {
        display,
        window,
        gc,
        colormap,
        width,
        height,
        profile: config.profile.clone(),
        title,
    };
    redraw_locked(&st);
    // Drain the initial Expose/Configure events we just generated.
    let _ = drain_events_locked(&mut st);
    *state_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(st);
    true
}
