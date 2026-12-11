//! Host window drawn from scratch with raw Win32/GDI calls in Rust.
//! Opened when the guest calls Swift's `UIApplicationMain` (trace + `--gui`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const UIAPPLICATION_MAIN_SYMBOL: &str =
    "_$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF";

#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub title: String,
    pub subtitle: String,
    pub smoke: bool,
    pub profile: crate::profile::DeviceProfile,
}

type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type HInstance = *mut c_void;
type Handle = *mut c_void;
// SAFETY: this alias only ever holds `window_proc` below, whose calling contract is documented there.
type WndProc = Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>;

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
    private: u32,
}

#[repr(C)]
struct PaintStruct {
    hdc: Hdc,
    f_erase: i32,
    rc_paint: Rect,
    f_restore: i32,
    f_inc_update: i32,
    rgb_reserved: [u8; 32],
}

#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: WndProc,
    cls_extra: i32,
    wnd_extra: i32,
    instance: HInstance,
    icon: Handle,
    cursor: Handle,
    background: Handle,
    menu_name: *const u16,
    class_name: *const u16,
}

#[link(name = "user32")]
#[link(name = "gdi32")]
// SAFETY: declarations only; every call into these functions is wrapped in its own SAFETY-commented unsafe block below.
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> HInstance;
    fn GetLastError() -> u32;
    fn RegisterClassW(wnd_class: *const WndClassW) -> u16;
    fn LoadCursorW(instance: HInstance, name: *const u16) -> Handle;
    fn LoadIconW(instance: HInstance, name: *const u16) -> Handle;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: *mut c_void,
        instance: HInstance,
        param: *mut c_void,
    ) -> Hwnd;
    fn ShowWindow(hwnd: Hwnd, cmd_show: i32) -> i32;
    fn UpdateWindow(hwnd: Hwnd) -> i32;
    fn IsWindow(hwnd: Hwnd) -> i32;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn PostQuitMessage(exit_code: i32);
    fn PeekMessageW(msg: *mut Msg, hwnd: Hwnd, first: u32, last: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn BeginPaint(hwnd: Hwnd, paint: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, paint: *const PaintStruct) -> i32;
    fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn CreateSolidBrush(color: u32) -> Handle;
    fn FillRect(dc: Hdc, rect: *const Rect, brush: Handle) -> i32;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u8,
        underline: u8,
        strike_out: u8,
        charset: u8,
        out_precision: u8,
        clip_precision: u8,
        quality: u8,
        pitch_and_family: u8,
        face_name: *const u16,
    ) -> Handle;
    fn SelectObject(dc: Hdc, object: Handle) -> Handle;
    fn DeleteObject(object: Handle) -> i32;
    fn SetTextColor(dc: Hdc, color: u32) -> u32;
    fn SetBkMode(dc: Hdc, mode: i32) -> i32;
    fn DrawTextW(dc: Hdc, text: *const u16, count: i32, rect: *mut Rect, flags: u32) -> i32;
    fn SetDIBitsToDevice(
        dc: Hdc,
        x_dest: i32,
        y_dest: i32,
        width: u32,
        height: u32,
        x_src: i32,
        y_src: i32,
        scan_lines: u32,
        bits: *const c_void,
        bmi: *const BitmapInfo,
        usage: u32,
    ) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn AdjustWindowRectEx(rect: *mut Rect, style: u32, menu: i32, ex_style: u32) -> i32;
    fn Sleep(ms: u32);
}

const WM_PAINT: u32 = 0x000F;
const WM_CLOSE: u32 = 0x0010;
const WM_DESTROY: u32 = 0x0002;
const WM_QUIT: u32 = 0x0012;
const PM_REMOVE: u32 = 0x0001;
const WS_OVERLAPPED_WINDOW: u32 = 0x00CF_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const CS_HREDRAW: u32 = 0x0002;
const CS_VREDRAW: u32 = 0x0001;
const SW_SHOW: i32 = 5;
const DT_LEFT: u32 = 0;
const DT_TOP: u32 = 0;
const DT_SINGLELINE: u32 = 0x20;
const DT_END_ELLIPSIS: u32 = 0x8000;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1409;
// COLORREF is 0x00BBGGRR.
const COLOR_BACKGROUND: u32 = 0x001F_1717; // RGB(23, 23, 31)
const COLOR_ACCENT: u32 = 0x00D9_5570; // RGB(112, 85, 217)
const COLOR_WHITE: u32 = 0x00FF_FFFF;
const COLOR_GRAY: u32 = 0x00B8_B8B8;
const CLASS_NAME: &str = "IpaSimulatorHostWindow";

static TEXTS: OnceLock<Mutex<(String, String)>> = OnceLock::new();
static PROFILE: OnceLock<Mutex<crate::profile::DeviceProfile>> = OnceLock::new();

fn profile_slot() -> &'static Mutex<crate::profile::DeviceProfile> {
    PROFILE.get_or_init(|| Mutex::new(crate::profile::DeviceProfile::iphone_18_pro_max()))
}

fn current_profile() -> crate::profile::DeviceProfile {
    match profile_slot().lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
static RENDER_LAYERS: OnceLock<Mutex<Vec<crate::loader::FlatRect>>> = OnceLock::new();
static WINDOW_HWND: OnceLock<Mutex<Option<usize>>> = OnceLock::new();

fn hwnd_slot() -> &'static Mutex<Option<usize>> {
    WINDOW_HWND.get_or_init(|| Mutex::new(None))
}

fn stored_hwnd() -> Hwnd {
    match hwnd_slot().lock() {
        Ok(guard) => guard.map_or(std::ptr::null_mut(), |v| v as Hwnd),
        Err(poisoned) => poisoned
            .into_inner()
            .map_or(std::ptr::null_mut(), |v| v as Hwnd),
    }
}

/// Whether the host window currently exists and is alive.
pub fn window_shown() -> bool {
    let hwnd = stored_hwnd();
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: hwnd is a handle this module created and stored.
    unsafe { IsWindow(hwnd) != 0 }
}

/// Destroy the host window if shown.
pub fn destroy_window() {
    let hwnd = match hwnd_slot().lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    if let Some(h) = hwnd {
        // SAFETY: h is the live window created by show_window.
        unsafe { DestroyWindow(h as Hwnd) };
    }
}

/// Non-blocking pump for the engine dispatcher hook (zero timeout).
pub fn pump_nonblocking() {
    let _ = pump_messages_for(0.0);
}

/// Pump messages for up to `secs`; true when the window closed.
pub fn pump_slice(secs: f64) -> bool {
    let was_shown = window_shown();
    if pump_messages_for(secs) {
        return true;
    }
    was_shown && !window_shown()
}
static EVENT_COUNT: AtomicU64 = AtomicU64::new(0);

/// Snapshot of guest layer rects to draw in the host window.
pub fn set_render_layers(rects: Vec<crate::loader::FlatRect>) {
    let slot = RENDER_LAYERS.get_or_init(|| Mutex::new(Vec::new()));
    match slot.lock() {
        Ok(mut guard) => *guard = rects,
        Err(poisoned) => *poisoned.into_inner() = rects,
    }
}

fn render_layers() -> Vec<crate::loader::FlatRect> {
    let slot = RENDER_LAYERS.get_or_init(|| Mutex::new(Vec::new()));
    match slot.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Number of host input events (mouse button / key) delivered
/// since the last call; the guest run loop consumes them.
pub fn take_pending_events() -> u64 {
    EVENT_COUNT.swap(0, Ordering::SeqCst)
}

fn texts() -> &'static Mutex<(String, String)> {
    TEXTS.get_or_init(|| Mutex::new((String::new(), String::new())))
}

fn current_texts() -> (String, String) {
    match texts().lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn resource_ptr(id: usize) -> *const u16 {
    id as *const u16
}

// SAFETY: the OS calls this only with a valid HWND of our own window and integer message parameters; pointer use inside is guarded at each call site.
unsafe extern "system" fn window_proc(
    hwnd: Hwnd,
    message: u32,
    w_param: usize,
    l_param: isize,
) -> isize {
    match message {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_CLOSE => {
            // SAFETY: hwnd is the window created by show_window on this thread.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // SAFETY: PostQuitMessage takes a plain exit code and no pointers.
            unsafe { PostQuitMessage(0) };
            0
        }
        0x0201 | 0x0100 => {
            // WM_LBUTTONDOWN / WM_KEYDOWN: queue a guest input event.
            EVENT_COUNT.fetch_add(1, Ordering::SeqCst);
            // SAFETY: forwarding the message unchanged to the default procedure.
            unsafe { DefWindowProcW(hwnd, message, w_param, l_param) }
        }
        _ => {
            // SAFETY: forwarding the message unchanged to the default procedure.
            unsafe { DefWindowProcW(hwnd, message, w_param, l_param) }
        }
    }
}

fn make_font(height: i32, weight: i32) -> Handle {
    let face = to_wide("Segoe UI");
    // SAFETY: face is a NUL-terminated UTF-16 buffer that outlives the call;
    // all other arguments are plain integers.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            1,
            2,
            2,
            4,
            32,
            face.as_ptr(),
        )
    }
}

fn draw_line(dc: Hdc, text: &str, rect: &mut Rect, font: Handle, flags: u32) {
    let wide = to_wide(text);
    // SAFETY: font was created by the caller for this DC and wide outlives the
    // call; the previous font is restored before the caller deletes it.
    unsafe {
        let prev = SelectObject(dc, font);
        DrawTextW(dc, wide.as_ptr(), wide.len() as i32 - 1, rect, flags);
        SelectObject(dc, prev);
    }
}

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

fn pack_pixel(rgba: [f64; 4]) -> u32 {
    let c = |i: usize| (rgba[i].clamp(0.0, 1.0) * 255.0).round() as u32;
    (c(3) << 24) | (c(0) << 16) | (c(1) << 8) | c(2)
}

fn blend_pixel(fb: &mut [u32], w: u32, h: u32, x: i32, y: i32, rgba: [f64; 4], coverage: f64) {
    if x < 0 || y < 0 || x as u32 >= w || y as u32 >= h {
        return;
    }
    let sa = rgba[3].clamp(0.0, 1.0) * coverage.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    let idx = (y as u32 * w + x as u32) as usize;
    let dst = fb[idx];
    let da = ((dst >> 24) & 0xFF) as f64 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        fb[idx] = 0;
        return;
    }
    let chan = |src_c: f64, shift: u32| -> u32 {
        let dc = ((dst >> shift) & 0xFF) as f64 / 255.0;
        let oc = (src_c.clamp(0.0, 1.0) * sa + dc * da * (1.0 - sa)) / out_a;
        (oc.clamp(0.0, 1.0) * 255.0).round() as u32
    };
    fb[idx] = ((out_a * 255.0).round() as u32) << 24
        | (chan(rgba[0], 16) << 16)
        | (chan(rgba[1], 8) << 8)
        | chan(rgba[2], 0);
}

fn blend_rect(fb: &mut [u32], w: u32, h: u32, rect: [f64; 4], rgba: [f64; 4]) {
    let (x, y, rw, rh) = (rect[0], rect[1], rect[2], rect[3]);
    let x0 = (x.round() as i64).clamp(0, i64::from(w));
    let y0 = (y.round() as i64).clamp(0, i64::from(h));
    let x1 = ((x + rw).round() as i64).clamp(0, i64::from(w));
    let y1 = ((y + rh).round() as i64).clamp(0, i64::from(h));
    for yy in y0..y1 {
        for xx in x0..x1 {
            blend_pixel(fb, w, h, xx as i32, yy as i32, rgba, 1.0);
        }
    }
}

fn paint(hwnd: Hwnd) {
    let mut ps = PaintStruct {
        hdc: std::ptr::null_mut(),
        f_erase: 0,
        rc_paint: Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        f_restore: 0,
        f_inc_update: 0,
        rgb_reserved: [0; 32],
    };
    // SAFETY: ps is a valid, zero-initialised PAINTSTRUCT kept alive for the
    // duration of both calls; hwnd is our live window.
    let dc = unsafe { BeginPaint(hwnd, &mut ps) };
    if dc.is_null() {
        return;
    }
    let mut client = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: client is a valid RECT; dc/hw from BeginPaint are owned here.
    unsafe { GetClientRect(hwnd, &mut client) };

    let layers = render_layers();
    if !layers.is_empty() {
        let w = client.right.max(0) as u32;
        let h = client.bottom.max(0) as u32;
        if w > 0 && h > 0 {
            let mut fb =
                vec![pack_pixel([23.0 / 255.0, 23.0 / 255.0, 31.0 / 255.0, 1.0]); (w * h) as usize];
            // Guest points -> host pixels via the device profile
            // viewport transform (aspect preserved, centered).
            let profile = current_profile();
            let (tscale, tox, toy) = profile.host_transform(w as f64, h as f64);
            let tx = |r: [f64; 4]| {
                [
                    tox + r[0] * tscale,
                    toy + r[1] * tscale,
                    r[2] * tscale,
                    r[3] * tscale,
                ]
            };
            for layer in &layers {
                blend_rect(
                    &mut fb,
                    w,
                    h,
                    tx([layer.x, layer.y, layer.w, layer.h]),
                    layer.rgba,
                );
                for op in &layer.ops {
                    match op {
                        crate::loader::FlatOp::Fill { rect, rgba } => {
                            blend_rect(&mut fb, w, h, tx(*rect), *rgba);
                        }
                        crate::loader::FlatOp::Text {
                            text,
                            size,
                            rgba,
                            x,
                            y,
                            font,
                        } => {
                            let mut pen_x = tox + *x * tscale;
                            let tsize = (*size * tscale) as f32;
                            for ch in text.chars() {
                                let (eff_font, gid) = crate::font::glyph_for(*font, ch);
                                if let Some(bmp) =
                                    crate::font::rasterize_cached(eff_font, gid, tsize)
                                {
                                    for py in 0..bmp.height {
                                        for px in 0..bmp.width {
                                            let cov = f64::from(
                                                bmp.alpha[(py * bmp.width + px) as usize],
                                            ) / 255.0;
                                            if cov > 0.0 {
                                                blend_pixel(
                                                    &mut fb,
                                                    w,
                                                    h,
                                                    pen_x.round() as i32 + bmp.left + px as i32,
                                                    (toy + *y * tscale).round() as i32
                                                        + bmp.top
                                                        + py as i32,
                                                    *rgba,
                                                    cov,
                                                );
                                            }
                                        }
                                    }
                                }
                                pen_x += crate::font::glyph_advance(eff_font, gid, tsize) as f64;
                            }
                        }
                    }
                }
            }
            let bmi = BitmapInfo {
                header: BitmapInfoHeader {
                    bi_size: 40,
                    bi_width: w as i32,
                    bi_height: -(h as i32),
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: 0,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                colors: [0],
            };
            // SAFETY: fb holds w*h 32-bit pixels; bmi describes a
            // top-down 32bpp DIB of exactly that size; dc is owned
            // by BeginPaint above.
            unsafe {
                SetDIBitsToDevice(
                    dc,
                    0,
                    0,
                    w,
                    h,
                    0,
                    0,
                    h,
                    fb.as_ptr() as *const c_void,
                    &bmi,
                    0,
                );
            }
        }
        // SAFETY: dc is owned by BeginPaint above.
        unsafe { EndPaint(hwnd, &ps) };
        return;
    }

    let (title, subtitle) = current_texts();
    let bg_brush = {
        // SAFETY: CreateSolidBrush takes a plain COLORREF value.
        unsafe { CreateSolidBrush(COLOR_BACKGROUND) }
    };
    let accent_brush = {
        // SAFETY: CreateSolidBrush takes a plain COLORREF value.
        unsafe { CreateSolidBrush(COLOR_ACCENT) }
    };
    let accent = Rect {
        left: 0,
        top: 0,
        right: client.right,
        bottom: 10,
    };
    // SAFETY: rects/brushes/dc are valid for the duration of these calls.
    unsafe {
        FillRect(dc, &client, bg_brush);
        FillRect(dc, &accent, accent_brush);
    }

    let title_font = make_font(-36, 700);
    let subtitle_font = make_font(-18, 400);
    let footer_font = make_font(-16, 400);

    // SAFETY: dc is owned by BeginPaint above; TRANSPARENT is BkMode 1.
    unsafe {
        SetBkMode(dc, 1);
        SetTextColor(dc, COLOR_WHITE);
    }
    let mut title_rect = Rect {
        left: 36,
        top: 56,
        right: client.right - 36,
        bottom: 56 + 44,
    };
    draw_line(
        dc,
        &title,
        &mut title_rect,
        title_font,
        DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    // SAFETY: dc is owned by BeginPaint above.
    unsafe { SetTextColor(dc, COLOR_GRAY) };
    let mut subtitle_rect = Rect {
        left: 36,
        top: 108,
        right: client.right - 36,
        bottom: 108 + 26,
    };
    draw_line(
        dc,
        &subtitle,
        &mut subtitle_rect,
        subtitle_font,
        DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    let mut footer_rect = Rect {
        left: 36,
        top: client.bottom - 52,
        right: client.right - 36,
        bottom: client.bottom - 24,
    };
    draw_line(
        dc,
        "IPA Simulator · native Rust host",
        &mut footer_rect,
        footer_font,
        DT_LEFT | DT_TOP | DT_SINGLELINE | DT_END_ELLIPSIS,
    );

    // SAFETY: every GDI object used above was created by this function and
    // must be deleted while this DC is still owned by BeginPaint/EndPaint.
    unsafe {
        DeleteObject(title_font);
        DeleteObject(subtitle_font);
        DeleteObject(footer_font);
        DeleteObject(bg_brush);
        DeleteObject(accent_brush);
        EndPaint(hwnd, &ps);
    }
}

/// Pump one queued message. Returns Some(message id) if one was dispatched.
fn pump_one_peek() -> Option<u32> {
    let mut msg = Msg {
        hwnd: std::ptr::null_mut(),
        message: 0,
        w_param: 0,
        l_param: 0,
        time: 0,
        pt: Point { x: 0, y: 0 },
        private: 0,
    };
    // SAFETY: msg is a valid zero-initialised MSG; null hwnd means the
    // thread queue, which is where our window messages are pumped.
    let got = unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) };
    if got == 0 {
        return None;
    }
    // SAFETY: msg was filled by PeekMessageW and is passed unchanged.
    unsafe {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    Some(msg.message)
}

/// Pump queued thread messages for up to `secs` seconds (used by the
/// guest run loop). Returns true when a quit message was seen.
pub fn pump_messages_for(secs: f64) -> bool {
    use std::time::{Duration, Instant};
    let capped = secs.clamp(0.0, 0.25);
    let deadline = Instant::now() + Duration::from_secs_f64(capped);
    loop {
        match pump_one_peek() {
            Some(WM_QUIT) => return true,
            Some(_) => continue,
            None => {}
        }
        if Instant::now() >= deadline {
            return false;
        }
        // SAFETY: Sleep takes a plain millisecond count.
        unsafe { Sleep(5) };
    }
}

/// Create and show the host window (idempotent while shown).
/// Returns false only when the window could not be created.
pub fn show_window(config: &WindowConfig) -> bool {
    if window_shown() {
        return true;
    }
    match profile_slot().lock() {
        Ok(mut guard) => guard.clone_from(&config.profile),
        Err(poisoned) => poisoned.into_inner().clone_from(&config.profile),
    }
    match texts().lock() {
        Ok(mut guard) => {
            guard.0.clone_from(&config.title);
            guard.1.clone_from(&config.subtitle);
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.0.clone_from(&config.title);
            guard.1.clone_from(&config.subtitle);
        }
    }

    // SAFETY: NULL module name returns this executable's HINSTANCE.
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    if instance.is_null() {
        return false;
    }

    if !CLASS_REGISTERED.swap(true, Ordering::SeqCst) {
        let class_name = to_wide(CLASS_NAME);
        // SAFETY: cursor/icon handles are system resources kept by the OS;
        // class_name outlives RegisterClassW, which copies the name.
        let cursor = unsafe { LoadCursorW(std::ptr::null_mut(), resource_ptr(32512)) };
        // SAFETY: same as above for the application icon resource.
        let icon = unsafe { LoadIconW(std::ptr::null_mut(), resource_ptr(32512)) };
        let wnd_class = WndClassW {
            style: CS_HREDRAW | CS_VREDRAW,
            wnd_proc: Some(window_proc),
            cls_extra: 0,
            wnd_extra: 0,
            instance,
            icon,
            cursor,
            background: std::ptr::null_mut(),
            menu_name: std::ptr::null(),
            class_name: class_name.as_ptr(),
        };
        // SAFETY: wnd_class is fully initialised and outlives the call.
        let atom = unsafe { RegisterClassW(&wnd_class) };
        if atom == 0 {
            // SAFETY: GetLastError takes no arguments.
            let err = unsafe { GetLastError() };
            if err != ERROR_CLASS_ALREADY_EXISTS {
                CLASS_REGISTERED.store(false, Ordering::SeqCst);
                return false;
            }
        }
    }

    let class_name = to_wide(CLASS_NAME);
    let title_wide = to_wide(&config.title);
    // SAFETY: GetSystemMetrics takes a plain integer index.
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    // SAFETY: GetSystemMetrics takes a plain integer index.
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    // Client size from the device profile (aspect preserved);
    // outer window size via AdjustWindowRectEx so the client
    // area matches the profile viewport at any host DPI.
    let (cw, ch) = config
        .profile
        .initial_client_size(screen_w.max(0) as u32, screen_h.max(0) as u32);
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: cw as i32,
        bottom: ch as i32,
    };
    // SAFETY: rect is a valid RECT; style is the window style used below.
    unsafe {
        AdjustWindowRectEx(&mut rect, WS_OVERLAPPED_WINDOW | WS_VISIBLE, 0, 0);
    }
    let (ow, oh) = (rect.right - rect.left, rect.bottom - rect.top);
    let x = ((screen_w - ow) / 2).max(0);
    let y = ((screen_h - oh) / 4).max(0);
    // SAFETY: strings outlive the call (the OS copies them); parent/menu are
    // null and the instance is this executable's module.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title_wide.as_ptr(),
            WS_OVERLAPPED_WINDOW | WS_VISIBLE,
            x,
            y,
            ow,
            oh,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: hwnd is the live window just created by this function.
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
    }
    match hwnd_slot().lock() {
        Ok(mut guard) => *guard = Some(hwnd as usize),
        Err(poisoned) => *poisoned.into_inner() = Some(hwnd as usize),
    }
    true
}
