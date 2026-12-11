use std::collections::BTreeMap;

use crate::error::{AppError, AppResult};
use crate::macho::{LinkeditRange, MachO};

pub mod guest_memory;
pub use guest_memory::{
    BindInfo, GuestMemory, HEAP_CAPACITY, ISLAND_CAPACITY, STACK_HEADROOM_BYTES,
    STACK_RESERVE_BYTES,
};

/// Bind symbols that denote data (classes, metaclasses, protocols, ivar
/// offsets, the empty cache) rather than callable functions.
pub fn is_data_symbol(symbol: &str) -> bool {
    if symbol.ends_with("__swiftEmptyArrayStorage") {
        return true;
    }
    if symbol.starts_with("_OBJC_CLASS_$_")
        || symbol.starts_with("_OBJC_METACLASS_$_")
        || symbol.starts_with("_OBJC_PROTOCOL_$_")
        || symbol.starts_with("_OBJC_IVAR_$_")
        || symbol.contains("empty_cache")
    {
        return true;
    }
    if symbol.starts_with("_$s") || symbol.starts_with("_$S") {
        // Swift mangling: function entities carry function suffixes
        // (FZ/FTq/Tq/Ma/vgZ/vsZ/WZ/F); everything else (protocol
        // descriptors, witness tables, metadata variables, globals)
        // denotes data.
        let is_func = symbol.ends_with("FZ")
            || symbol.ends_with("FTq")
            || symbol.ends_with("Tq")
            || symbol.ends_with("Ma")
            || symbol.ends_with("vgZ")
            || symbol.ends_with("vsZ")
            || symbol.ends_with("WZ")
            || symbol.ends_with('F');
        return !is_func;
    }
    // Itanium C++ data entities (Mach-O symbols carry the leading
    // underscore, hence __Z): vtables, typeinfo, typeinfo names,
    // construction vtables, guard variables for function-local
    // statics, reference temporaries, and the statics themselves.
    // (Lambdas under __ZZ...EUl... are functions and stay callable.)
    if symbol.starts_with("__ZTV")
        || symbol.starts_with("__ZTI")
        || symbol.starts_with("__ZTS")
        || symbol.starts_with("__ZTT")
        || symbol.starts_with("__ZGV")
        || symbol.starts_with("__ZGR")
    {
        return true;
    }
    if symbol.starts_with("__ZZ") && !symbol.contains("EUl") {
        return true;
    }
    // Static data members: __ZN<nested>E<member>E with no argument
    // list after the final E (member functions always carry args).
    if symbol.starts_with("__ZN") && symbol.ends_with('E') && !symbol.ends_with("EE") {
        return true;
    }
    false
}

/// Format a guest C format string against variadic arguments
/// (subset: flags/width/precision, h/hh/l/ll/q/z/t/j lengths,
/// `%d %i %u %x %X %o %c %s %p %f %e %E %g %G %%`). Integer args come
/// from GPRs, floating args from SIMD/FP registers, each in order.
/// This is a pure formatter; callers perform the actual output.
pub fn format_guest_printf(
    fmt: &[u8],
    ints: &[u64],
    fps: &[f64],
    resolve_str: &dyn Fn(u64) -> Vec<u8>,
) -> Vec<u8> {
    let s = String::from_utf8_lossy(fmt).into_owned();
    let chs: Vec<char> = s.chars().collect();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    let mut ai = 0usize;
    let mut fi = 0usize;
    while i < chs.len() {
        if chs[i] != '%' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(chs[i].encode_utf8(&mut buf).as_bytes());
            i += 1;
            continue;
        }
        i += 1;
        if i < chs.len() && chs[i] == '%' {
            out.push(b'%');
            i += 1;
            continue;
        }
        let mut flags = String::new();
        while i < chs.len() && matches!(chs[i], '-' | '+' | ' ' | '0' | '#') {
            flags.push(chs[i]);
            i += 1;
        }
        let mut width: Option<usize> = None;
        if i < chs.len() && chs[i] == '*' {
            let wv = ints.get(ai).copied().unwrap_or(0) as i64;
            width = Some(wv.unsigned_abs() as usize);
            if wv < 0 && !flags.contains('-') {
                flags.push('-');
            }
            ai += 1;
            i += 1;
        } else {
            let start = i;
            while i < chs.len() && chs[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                width = chs[start..i].iter().collect::<String>().parse().ok();
            }
        }
        let mut prec: Option<usize> = None;
        if i < chs.len() && chs[i] == '.' {
            i += 1;
            if i < chs.len() && chs[i] == '*' {
                prec = Some((ints.get(ai).copied().unwrap_or(0) as i64).max(0) as usize);
                ai += 1;
                i += 1;
            } else {
                let start = i;
                while i < chs.len() && chs[i].is_ascii_digit() {
                    i += 1;
                }
                prec = Some(
                    chs[start..i]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .unwrap_or(0),
                );
                if start == i {
                    prec = Some(0);
                }
            }
        }
        let mut lenmod = String::new();
        while i < chs.len() && matches!(chs[i], 'h' | 'l' | 'q' | 'z' | 't' | 'j' | 'L') {
            lenmod.push(chs[i]);
            i += 1;
        }
        if i >= chs.len() {
            break;
        }
        let conv = chs[i];
        i += 1;
        let left = flags.contains('-');
        let zero = flags.contains('0') && !left;
        let plus = flags.contains('+');
        let space = flags.contains(' ') && !plus;
        let alt = flags.contains('#');
        let w = width.unwrap_or(0);
        let pad = |out: &mut Vec<u8>, text: &[u8], zero_ok: bool| {
            let cur = text.len();
            if left {
                out.extend_from_slice(text);
                if cur < w {
                    out.extend(std::iter::repeat_n(b' ', w - cur));
                }
            } else if cur >= w {
                out.extend_from_slice(text);
            } else if zero && zero_ok {
                let zeros = w - cur;
                let mut split = 0usize;
                if !text.is_empty() && (text[0] == b'-' || text[0] == b'+' || text[0] == b' ') {
                    split = 1;
                }
                if text.len() > split + 1 && text[split] == b'0' && text[split + 1] == b'x' {
                    split += 2;
                }
                out.extend_from_slice(&text[..split]);
                out.extend(std::iter::repeat_n(b'0', zeros));
                out.extend_from_slice(&text[split..]);
            } else {
                out.extend(std::iter::repeat_n(b' ', w - cur));
                out.extend_from_slice(text);
            }
        };
        match conv {
            'd' | 'i' => {
                let raw = ints.get(ai).copied().unwrap_or(0);
                ai += 1;
                let v: i64 = match lenmod.as_str() {
                    "hh" => i64::from(raw as u8 as i8),
                    "h" => i64::from(raw as u16 as i16),
                    "l" | "ll" | "q" | "z" | "t" | "j" => raw as i64,
                    _ => i64::from(raw as u32 as i32),
                };
                let mut text = format!("{v}");
                if let Some(p) = prec {
                    let neg = text.starts_with('-');
                    let digits = if neg { &text[1..] } else { &text[..] };
                    let digits = if digits == "0" && p == 0 {
                        String::new()
                    } else if digits.len() < p {
                        format!("{}{digits}", "0".repeat(p - digits.len()))
                    } else {
                        digits.to_string()
                    };
                    text = format!(
                        "{}{digits}",
                        if neg {
                            "-"
                        } else if plus {
                            "+"
                        } else if space {
                            " "
                        } else {
                            ""
                        }
                    );
                } else if plus {
                    text = format!("+{text}");
                } else if space && !text.starts_with('-') {
                    text = format!(" {text}");
                }
                pad(&mut out, text.as_bytes(), prec.is_none());
            }
            'u' | 'x' | 'X' | 'o' => {
                let raw = ints.get(ai).copied().unwrap_or(0);
                ai += 1;
                let v: u64 = match lenmod.as_str() {
                    "hh" => u64::from(raw as u8),
                    "h" => u64::from(raw as u16),
                    "l" | "ll" | "q" | "z" | "t" | "j" => raw,
                    _ => u64::from(raw as u32),
                };
                let mut digits = match conv {
                    'u' => format!("{v}"),
                    'x' => format!("{v:x}"),
                    'X' => format!("{v:X}"),
                    _ => format!("{v:o}"),
                };
                if let Some(p) = prec {
                    if digits == "0" && p == 0 {
                        digits.clear();
                    } else if digits.len() < p {
                        digits = format!("{}{digits}", "0".repeat(p - digits.len()));
                    }
                }
                let mut prefix = String::new();
                if alt && v != 0 && matches!(conv, 'x' | 'X') {
                    prefix = if conv == 'x' {
                        "0x".into()
                    } else {
                        "0X".into()
                    };
                }
                if alt && conv == 'o' && !digits.starts_with('0') {
                    prefix = "0".into();
                }
                let text = format!("{prefix}{digits}");
                pad(&mut out, text.as_bytes(), prec.is_none());
            }
            'c' => {
                let raw = ints.get(ai).copied().unwrap_or(0);
                ai += 1;
                pad(&mut out, &[(raw as u8)], false);
            }
            's' => {
                let raw = ints.get(ai).copied().unwrap_or(0);
                ai += 1;
                let text: Vec<u8> = if raw == 0 {
                    b"(null)".to_vec()
                } else {
                    resolve_str(raw)
                };
                let text = match prec {
                    Some(p) => text[..text.len().min(p)].to_vec(),
                    None => text,
                };
                pad(&mut out, &text, false);
            }
            'p' => {
                let raw = ints.get(ai).copied().unwrap_or(0);
                ai += 1;
                let text = if raw == 0 {
                    "(nil)".to_string()
                } else {
                    format!("0x{raw:x}")
                };
                pad(&mut out, text.as_bytes(), false);
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let v = fps.get(fi).copied().unwrap_or(0.0);
                fi += 1;
                let p = prec.unwrap_or(6);
                let mut text = match conv {
                    'f' | 'F' => format!("{v:.p$}"),
                    'e' | 'E' => {
                        let s = format!("{v:.p$e}", p = p);
                        if conv == 'E' { s.to_uppercase() } else { s }
                    }
                    _ => {
                        // C %g: shortest round-trip, trimmed; precision
                        // semantics approximated with Rust Display/exponent.
                        let s = format!("{v:.p$e}", p = p.saturating_sub(1));
                        // fall back to trimmed decimal when exponent form
                        // would be longer than fixed for moderate values
                        let fixed = format!("{v:.p$}", p = p.min(6));
                        if fixed.len() <= s.len() + 2 {
                            let t = fixed
                                .trim_end_matches('0')
                                .trim_end_matches('.')
                                .to_string();
                            if t.is_empty() || t == "-" {
                                "0".to_string()
                            } else {
                                t
                            }
                        } else if conv == 'G' {
                            s.to_uppercase()
                        } else {
                            s
                        }
                    }
                };
                if plus && !text.starts_with('-') {
                    text = format!("+{text}");
                } else if space && !text.starts_with('-') {
                    text = format!(" {text}");
                }
                if conv == 'F' || conv == 'E' || conv == 'G' {
                    text = text.to_uppercase();
                }
                pad(&mut out, text.as_bytes(), true);
            }
            other => {
                out.push(b'%');
                out.extend_from_slice(other.to_string().as_bytes());
            }
        }
    }
    out
}

/// libc++ iostream ctor/dtor symbols modelled as no-op `this`
/// returns (both backends). Insertion/extraction operators are
/// deliberately NOT claimed.
pub fn is_iostream_ctor_dtor(s: &str) -> bool {
    const P: [&str; 6] = [
        "__ZNSt3__18ios_base4initEPv",
        "__ZNSt3__115basic_streambufIcNS_11char_traitsIcEEE",
        "__ZNSt3__113basic_ostreamIcNS_11char_traitsIcEEE",
        "__ZNSt3__19basic_iosIcNS_11char_traitsIcEEE",
        "__ZNSt3__113basic_istreamIcNS_11char_traitsIcEEE",
        "__ZNSt3__18ios_base",
    ];
    if !P.iter().any(|p| s.starts_with(p)) {
        return false;
    }
    s.contains("C1E")
        || s.contains("C2E")
        || s.contains("D1Ev")
        || s.contains("D2Ev")
        || s.contains("6sentryC1")
        || s.contains("6sentryD1")
        || s.contains("4initEPv")
}

/// Split Darwin-ABI variadic arguments into integer and FP vectors.
/// On Darwin arm64, variadic arguments are passed on the stack in
/// argument order (8-byte slots; FP args also occupy stack slots as
/// promoted doubles) — NOT in x2-x7/v0-v7. The format string is
/// scanned to assign each slot to the int or FP sequence (`*`
/// width/precision consume int slots).
pub fn darwin_varargs(img: &LoadedImage, sp: u64, fmt: &[u8]) -> (Vec<u64>, Vec<f64>) {
    let text = String::from_utf8_lossy(fmt).into_owned();
    let chs: Vec<char> = text.chars().collect();
    let mut ints: Vec<u64> = Vec::new();
    let mut fps: Vec<f64> = Vec::new();
    let mut slot = 0u64;
    let next = |slot: &mut u64| -> u64 {
        let v = img.memory.read_u64(sp + *slot * 8).unwrap_or(0);
        *slot += 1;
        v
    };
    let mut i = 0usize;
    while i < chs.len() {
        if chs[i] != '%' {
            i += 1;
            continue;
        }
        i += 1;
        if i < chs.len() && chs[i] == '%' {
            i += 1;
            continue;
        }
        while i < chs.len() && matches!(chs[i], '-' | '+' | ' ' | '0' | '#') {
            i += 1;
        }
        if i < chs.len() && chs[i] == '*' {
            ints.push(next(&mut slot));
            i += 1;
        } else {
            while i < chs.len() && chs[i].is_ascii_digit() {
                i += 1;
            }
        }
        if i < chs.len() && chs[i] == '.' {
            i += 1;
            if i < chs.len() && chs[i] == '*' {
                ints.push(next(&mut slot));
                i += 1;
            } else {
                while i < chs.len() && chs[i].is_ascii_digit() {
                    i += 1;
                }
            }
        }
        while i < chs.len() && matches!(chs[i], 'h' | 'l' | 'q' | 'z' | 't' | 'j' | 'L') {
            i += 1;
        }
        if i >= chs.len() {
            break;
        }
        let conv = chs[i];
        i += 1;
        match conv {
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' | 'a' | 'A' => {
                fps.push(f64::from_bits(next(&mut slot)));
            }
            'n' => {
                ints.push(next(&mut slot));
            }
            'd' | 'i' | 'u' | 'x' | 'X' | 'o' | 'c' | 's' | 'p' => {
                ints.push(next(&mut slot));
            }
            _ => {}
        }
    }
    (ints, fps)
}

/// Lexicographic byte comparison with libc `strcmp` return sign.
pub fn cpp_bytes_cmp(a: &[u8], b: &[u8]) -> i64 {
    let n = a.len().min(b.len());
    for i in 0..n {
        if a[i] != b[i] {
            return i64::from(a[i]) - i64::from(b[i]);
        }
    }
    if a.len() == b.len() {
        0
    } else if a.len() > b.len() {
        i64::from(a[n])
    } else {
        -i64::from(b[n])
    }
}

/// Whether `symbol` belongs to the modelled libc++ `std::string`
/// family (char/wide basic_string operations and `to_string`).
pub fn cpp_string_symbol_known(symbol: &str) -> bool {
    if let Some(kind) = symbol.strip_prefix("__ZNSt3__19to_stringE") {
        return matches!(kind, "i" | "x" | "l" | "j" | "m" | "y");
    }
    let suffix = if let Some(s) =
        symbol.strip_prefix("__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE")
    {
        s
    } else if let Some(s) =
        symbol.strip_prefix("__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE")
    {
        s
    } else {
        return false;
    };
    if suffix.starts_with("C1E") || suffix.starts_with("C2E") {
        return true;
    }
    matches!(
        suffix,
        "D1Ev"
            | "D2Ev"
            | "aSERKS5_"
            | "6assignERKS5_"
            | "6assignEPKc"
            | "6assignEPKcm"
            | "6appendEPKc"
            | "6appendEPKcm"
            | "6appendERKS5_"
            | "6appendEmc"
            | "9push_backEc"
            | "6insertEmPKc"
            | "6insertEmPKcm"
            | "6insertEmmc"
            | "5eraseEm"
            | "5eraseEmm"
            | "5c_strEv"
            | "4dataEv"
            | "4sizeEv"
            | "6lengthEv"
            | "5emptyEv"
            | "7compareEPKc"
            | "7compareEPKcm"
            | "7compareERKS5_"
            | "6resizeEmc"
            | "6resizeEm"
            | "6resizeEmw"
    )
}

/// Validate `bytes` as UTF-8, replacing each invalid sequence with
/// U+FFFD. Returns the repaired bytes and whether any repair happened.
pub fn repair_utf8(bytes: &[u8]) -> (Vec<u8>, bool) {
    if std::str::from_utf8(bytes).is_ok() {
        return (bytes.to_vec(), false);
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut repairs = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let width = if b < 0x80 {
            1
        } else if (0xC2..=0xDF).contains(&b) {
            2
        } else if (0xE0..=0xEF).contains(&b) {
            3
        } else if (0xF0..=0xF4).contains(&b) {
            4
        } else {
            0
        };
        if width == 1 {
            out.push(b);
            i += 1;
            continue;
        }
        let valid = width > 0
            && i + width <= bytes.len()
            && bytes[i + 1..i + width]
                .iter()
                .all(|c| (0x80..=0xBF).contains(c))
            && std::str::from_utf8(&bytes[i..i + width]).is_ok();
        if valid {
            out.extend_from_slice(&bytes[i..i + width]);
            i += width;
        } else {
            out.extend_from_slice("\u{FFFD}".as_bytes());
            repairs = true;
            i += 1;
        }
    }
    (out, repairs)
}

/// Flatten a captured node tree into drawable rects (see
/// `LoadedImage::flatten_visible`).
pub fn flatten_nodes(
    nodes: &BTreeMap<u64, CaNode>,
    colors: &BTreeMap<u64, [f64; 4]>,
    view_for_layer: &BTreeMap<u64, u64>,
    images: &BTreeMap<u64, CgImage>,
) -> Vec<FlatRect> {
    #[allow(clippy::too_many_arguments)]
    fn expand_ops(
        ops: &[DrawOp],
        images: &BTreeMap<u64, CgImage>,
        off_x: f64,
        off_y: f64,
        scale_x: f64,
        scale_y: f64,
        alpha: f64,
        depth: u32,
        out: &mut Vec<FlatOp>,
    ) {
        if depth > 8 {
            return;
        }
        for op in ops {
            match op {
                DrawOp::Fill { rect, rgba } => out.push(FlatOp::Fill {
                    rect: [
                        off_x + rect[0] * scale_x,
                        off_y + rect[1] * scale_y,
                        rect[2] * scale_x,
                        rect[3] * scale_y,
                    ],
                    rgba: [rgba[0], rgba[1], rgba[2], rgba[3] * alpha],
                }),
                DrawOp::Clear { rect } => out.push(FlatOp::Fill {
                    rect: [
                        off_x + rect[0] * scale_x,
                        off_y + rect[1] * scale_y,
                        rect[2] * scale_x,
                        rect[3] * scale_y,
                    ],
                    rgba: [0.0, 0.0, 0.0, 0.0],
                }),
                DrawOp::Text {
                    text,
                    size,
                    rgba,
                    x,
                    y,
                    font,
                } => out.push(FlatOp::Text {
                    text: text.clone(),
                    size: size * scale_y,
                    rgba: [rgba[0], rgba[1], rgba[2], rgba[3] * alpha],
                    x: off_x + x * scale_x,
                    y: off_y + y * scale_y,
                    font: *font,
                }),
                DrawOp::Image { rect, image } => {
                    if let Some(img) = images.get(image) {
                        let sx = if img.width > 0 {
                            rect[2] / img.width as f64
                        } else {
                            1.0
                        };
                        let sy = if img.height > 0 {
                            rect[3] / img.height as f64
                        } else {
                            1.0
                        };
                        expand_ops(
                            &img.ops,
                            images,
                            off_x + rect[0] * scale_x,
                            off_y + rect[1] * scale_y,
                            scale_x * sx,
                            scale_y * sy,
                            alpha,
                            depth + 1,
                            out,
                        );
                    }
                }
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn walk(
        nodes: &BTreeMap<u64, CaNode>,
        colors: &BTreeMap<u64, [f64; 4]>,
        view_for_layer: &BTreeMap<u64, u64>,
        images: &BTreeMap<u64, CgImage>,
        key: u64,
        off_x: f64,
        off_y: f64,
        alpha: f64,
        depth: u32,
        out: &mut Vec<FlatRect>,
    ) {
        if depth > 64 {
            return;
        }
        let Some(node) = nodes.get(&key) else {
            return;
        };
        if node.hidden {
            return;
        }
        let alpha = alpha * node.opacity;
        let x = off_x + node.frame[0];
        let y = off_y + node.frame[1];
        let is_view_layer = node.is_layer && view_for_layer.contains_key(&key);
        if !is_view_layer {
            let rgba = node
                .background_color
                .and_then(|c| colors.get(&c).copied())
                .map(|c| [c[0], c[1], c[2], c[3] * alpha]);
            let mut ops: Vec<FlatOp> = Vec::new();
            if let Some(img_id) = node.contents
                && let Some(img) = images.get(&img_id)
            {
                let sx = if img.width > 0 {
                    node.frame[2] / img.width as f64
                } else {
                    1.0
                };
                let sy = if img.height > 0 {
                    node.frame[3] / img.height as f64
                } else {
                    1.0
                };
                expand_ops(&img.ops, images, x, y, sx, sy, alpha, 0, &mut ops);
            }
            let rgba = rgba.unwrap_or([0.85, 0.85, 0.85, alpha]);
            if node.background_color.is_some() || node.contents.is_some() {
                out.push(FlatRect {
                    x,
                    y,
                    w: node.frame[2],
                    h: node.frame[3],
                    rgba,
                    ops,
                });
            }
        }
        for child in &node.children {
            walk(
                nodes,
                colors,
                view_for_layer,
                images,
                *child,
                x,
                y,
                alpha,
                depth + 1,
                out,
            );
        }
    }
    let mut out = Vec::new();
    let mut roots: Vec<u64> = nodes
        .iter()
        .filter(|(_, n)| n.parent.is_none())
        .map(|(k, _)| *k)
        .collect();
    roots.sort_unstable();
    for root in roots {
        walk(
            nodes,
            colors,
            view_for_layer,
            images,
            root,
            0.0,
            0.0,
            1.0,
            0,
            &mut out,
        );
    }
    out
}

/// Parse the nominal type name out of a Swift descriptor symbol such
/// as `_$ss23_ContiguousArrayStorageCMn` or `_$ss6UInt32VMn`:
/// strip the `_$s`/`_$S` prefix, skip the module (known-module
/// abbreviation `s`/`SC`/`So` or a length-prefixed identifier), then
/// read the length-prefixed type identifier.
pub fn parse_nominal_name(symbol: &str) -> Option<String> {
    fn identifier(s: &str) -> Option<(String, &str)> {
        let digits: usize = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let len: usize = s[..digits].parse().ok()?;
        let rest = &s[digits..];
        if rest.len() < len {
            return None;
        }
        Some((rest[..len].to_string(), &rest[len..]))
    }
    let rest = symbol
        .strip_prefix("_$s")
        .or_else(|| symbol.strip_prefix("_$S"))?;
    let after_module = if let Some(r) = rest.strip_prefix("SC").or_else(|| rest.strip_prefix("So"))
    {
        r
    } else if let Some(r) = rest.strip_prefix('s') {
        r
    } else {
        identifier(rest)?.1
    };
    let (name, _) = identifier(after_module)?;
    Some(name)
}

/// Synchronization object a guest thread can be blocked on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKey {
    Mutex(u64),
    Cond(u64),
    DispatchSemaphore(u64),
    Join(u64),
}

/// Outcome of a modelled blocking primitive call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOutcome {
    /// Completed immediately with this modelled return code.
    Done(u64),
    /// Caller (backend) must suspend the current guest thread;
    /// `pending_block` + thread registry already updated.
    Blocked,
}

/// Per-guest-thread modelled state (shared process memory and
/// code are global; CPU snapshots live in the backends).
#[derive(Debug, Clone)]
pub struct GuestThreadInfo {
    pub start_routine: u64,
    pub arg: u64,
    pub stack_top: u64,
    pub exited: bool,
    pub exit_code: u64,
    pub blocked_on: Option<BlockKey>,
    /// Mutex to reacquire when a cond_wait wakeup fires.
    pub relock_mutex: Option<u64>,
    /// True when blocked via a timed wait (cond timedwait).
    pub timed: bool,
    pub joinable: bool,
    /// `pthread_join` retval_out slot while blocked on Join.
    pub join_retval_out: Option<u64>,
    /// Modelled mach thread id (pthread_threadid_np).
    pub thread_id: u64,
}

#[derive(Debug, Clone, Copy)]
struct MutexState {
    owner: Option<u64>,
    depth: u32,
    kind: u32,
}

/// Handle of the modelled main guest thread.
pub const MAIN_THREAD: u64 = 0;

#[derive(Debug)]
pub struct LoadedImage {
    pub memory: GuestMemory,
    binds: BTreeMap<u64, BindInfo>,
    /// Symbols defined in any loaded image (main + frameworks),
    /// mapped to their slid VAs. Dyld binds to such symbols
    /// (vague-linkage local statics/functions, same-image GOT
    /// entries) resolve to the definition, not to a model allocation.
    defined_symbols: BTreeMap<String, u64>,
    stub_ranges: Vec<(u64, u64, u64)>,
    /// Executable VA ranges (segments with execute protection), recorded at
    /// load for translation-time code-source validation.
    pub exec_ranges: Vec<(u64, u64)>,
    pub initializers: Vec<u64>,
    heap_next: u64,
    external_classes: BTreeMap<String, u64>,
    executable_name: String,
    argv_array: Option<u64>,
    heap_end: u64,
    trampolines: BTreeMap<u64, u64>,
    trampoline_symbols: BTreeMap<u64, BindInfo>,
    island_range: (u64, u64),
    data_bindings: BTreeMap<u64, u64>,
    witness_tables: BTreeMap<(u64, u64), u64>,
    type_metadata_cache: BTreeMap<Vec<u8>, u64>,
    instantiate_trampoline: u64,
    /// Canonical metadata resolved from nominal type descriptors
    /// (keyed by (descriptor, isOptional)); filled when a guest
    /// access function returns.
    descriptor_metadata: BTreeMap<(u64, bool), u64>,
    /// Stack of (descriptor, isOptional) awaiting access-function
    /// completion, in callback order.
    pending_access: Vec<(u64, bool)>,
    /// Modelled optional metadata by payload canonical pointer.
    optional_by_payload: BTreeMap<u64, u64>,
    /// Island trampoline addresses for modelled value-witness
    /// functions (see `VW_SYMBOLS`).
    vw_trampolines: [u64; 8],
    /// Interned selector pointers by name (`sel_registerName`).
    selector_cache: BTreeMap<String, u64>,
    /// Modelled existential metadata by (protocol descriptor,
    /// isOptional): runtime-generated existential containers have
    /// no guest access function.
    existential_metadata: BTreeMap<(u64, bool), u64>,
    /// Island trampoline for the modelled TLS fast thunk that
    /// replaces `__tlv_bootstrap` in a descriptor after bootstrap.
    tlv_fast_thunk: u64,
    /// Loaded images in dyld order: (header VA, slide, name).
    /// Element 0 is the main executable (slide 0).
    dyld_images: Vec<(u64, u64, String)>,
    /// Virtual device/OS profile (single source of truth for
    /// guest identity/geometry; see `crate::profile`).
    pub profile: crate::profile::DeviceProfile,
    /// Scene-manifest facts from the bundle Info.plist (set by
    /// the host after loading): whether scene configurations
    /// exist, and the default configuration's delegate class.
    pub has_scene_configurations: bool,
    pub scene_delegate_class_name: Option<String>,
    /// Modelled singletons/process objects (set at launch).
    uiscreen_singleton: Option<u64>,
    uidevice_singleton: Option<u64>,
    trait_singleton: Option<u64>,
    pub uiapplication_singleton: Option<u64>,
    pub app_delegate: Option<u64>,
    /// Key window + per-window root view controllers / scenes.
    pub key_window: Option<u64>,
    window_root: BTreeMap<u64, u64>,
    window_scene: BTreeMap<u64, u64>,
    /// UISceneConfiguration objects -> delegate class VA recorded
    /// at initWithName:sessionRole: time.
    config_delegate_class: BTreeMap<u64, u64>,
    /// Raw Assets.car bytes of the bundle (set by the host after
    /// loading; used for named-color resolution).
    pub assets_car: Vec<u8>,
    /// Darwin `__error()` cells by guest thread handle
    /// (0 = main thread; lazily allocated, zero-initialised).
    errno_cells: BTreeMap<u64, u64>,
    user_defaults_singleton: Option<u64>,
    /// TLS blocks keyed by (descriptor VA, guest thread handle).
    tlv_storage: BTreeMap<(u64, u64), u64>,
    /// Guest thread registry by handle (0 = main thread, which
    /// has no GuestThreadInfo entry; spawned threads do).
    threads: BTreeMap<u64, GuestThreadInfo>,
    /// Spawned thread handles in creation order (deterministic
    /// scheduling rotation: main first, then creation order).
    thread_order: Vec<u64>,
    /// Handle of the guest thread currently executing on the
    /// modelled CPU (0 = main). Backends set this at every
    /// context switch; loader TLS/errno/thread APIs key off it.
    current_thread: u64,
    /// Set by blocking modelled calls (mutex/cond/semaphore/
    /// join); consumed by the backend to suspend the thread.
    pending_block: Option<BlockKey>,
    /// Modelled pthread mutex state by mutex address.
    mutexes: BTreeMap<u64, MutexState>,
    /// pthread mutexattr kind by attr object address
    /// (0=NORMAL default, 2=RECURSIVE modelled).
    mutexattr_kinds: BTreeMap<u64, u32>,
    /// pthread_attr detach state by attr object address
    /// (0=joinable default, 1=detached).
    attr_detach: BTreeMap<u64, u64>,
    /// Cached modelled main-thread pthread_t token.
    main_pthread: Option<u64>,
    /// Next modelled mach thread id (main = 1).
    next_thread_id: u64,
    /// pthread_setname_np names by thread handle.
    thread_names: BTreeMap<u64, String>,
    /// Registered TLS destructors (dtor, arg, descriptor,
    /// thread) from `__tlv_atexit`; invoked by backends at
    /// thread exit when the mechanism lands.
    tlv_destructors: Vec<(u64, u64, u64, u64)>,
    /// Next free top for carved per-thread stacks (starts
    /// 64 MiB below stack_top; main stack reserve).
    next_thread_stack_top: u64,
    malloc_sizes: BTreeMap<u64, u64>,
    random_state: u64,
    main_runloop: Option<u64>,
    runloop_stopped: bool,
    runloop_wakeups: u64,
    runloop_sources: i64,
    cgcolors: BTreeMap<u64, [f64; 4]>,
    ca_nodes: BTreeMap<u64, CaNode>,
    layer_for_view: BTreeMap<u64, u64>,
    view_for_layer: BTreeMap<u64, u64>,
    ca_transaction_depth: u32,
    ca_dirty: bool,
    cfdata_store: BTreeMap<u64, Vec<u8>>,
    cfstring_store: BTreeMap<u64, String>,
    cgproviders: BTreeMap<u64, Vec<u8>>,
    cgimages: BTreeMap<u64, CgImage>,
    cgcontexts: BTreeMap<u64, CgContext>,
    ct_fonts: BTreeMap<u64, (crate::font::FontKind, f64)>,
    ct_attrstrings: BTreeMap<u64, (String, crate::font::FontKind, f64)>,
    ct_lines: BTreeMap<u64, u64>,
    start_instant: std::time::Instant,
    /// Virtual media-clock advance applied on top of host elapsed
    /// time (run-loop idle turns jump to the next due timer).
    media_time_offset: f64,
    cf_timers: BTreeMap<u64, CfTimer>,
    displaylinks: BTreeMap<u64, CfDisplayLink>,
    cf_dictionaries: BTreeMap<u64, BTreeMap<u64, u64>>,
    /// Mach semaphore counts by port id (single-threaded model).
    semaphores: BTreeMap<u32, i64>,
    /// GCD dispatch semaphore counts by object address.
    dispatch_semaphores: BTreeMap<u64, i64>,
    /// Blocked-on key for the modelled main thread (spawned
    /// threads track theirs in GuestThreadInfo).
    main_blocked_on: Option<BlockKey>,
    /// Mutex the main thread must reacquire on cond wakeup.
    main_relock_mutex: Option<u64>,
    /// Main thread blocked via a timed wait.
    main_timed: bool,
    /// pthread_join retval_out slot for the main thread waiter.
    main_join_retval_out: Option<u64>,
    /// Return codes to materialise when a blocked thread is
    /// resumed (0 = acquired/woken, 110 = timed out).
    resume_codes: BTreeMap<u64, u64>,
    /// Set by thread_exit_current for the backend to consume.
    pending_exit: Option<u64>,
    next_semaphore: u32,
    /// Bridged NSArray elements by token object address.
    nsarray_store: BTreeMap<u64, Vec<u64>>,
    processinfo_singleton: Option<u64>,
    /// Guest environment variables: name -> (value, guest C-string ptr).
    environ: BTreeMap<String, (String, u64)>,
    uifonts: BTreeMap<u64, (crate::font::FontKind, f64)>,
    main_queue: Option<u64>,
    global_queue: Option<u64>,
    main_queue_blocks: std::collections::VecDeque<u64>,
    after_blocks: Vec<(f64, u64)>,
    main_actor_singleton: Option<u64>,
}

/// WitnessTableFirstRequirementOffset (MetadataValues.h): the first
/// requirement's witness occupies word index 1 of a witness table.
pub const WITNESS_FIRST_REQUIREMENT_OFFSET: usize = 1;

/// Modelled value-witness trampoline symbols, in ValueWitnessTable
/// order (8 required witnesses).
pub const VW_SYMBOLS: [&str; 8] = [
    "_simulator_vw_initializeBufferWithCopyOfBuffer",
    "_simulator_vw_destroy",
    "_simulator_vw_initializeWithCopy",
    "_simulator_vw_assignWithCopy",
    "_simulator_vw_initializeWithTake",
    "_simulator_vw_assignWithTake",
    "_simulator_vw_getEnumTagSinglePayload",
    "_simulator_vw_storeEnumTagSinglePayload",
];

/// Outcome of resolving a type by mangled name: ready metadata, or a
/// guest descriptor access function must be called first (with a
/// complete blocking `MetadataRequest` in x0) and its x0 returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeMetadataOutcome {
    Ready(u64),
    Access {
        func: u64,
        descriptor: u64,
        optional: bool,
    },
}

/// Outcome of resolving a protocol witness table from a conformance
/// descriptor: either ready to use, or a guest instantiator function
/// must be called with (table, type, instantiationArgs) first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WitnessOutcome {
    Ready(u64),
    Instantiate { func: u64, table: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchQueueKind {
    Main,
    Global,
    Serial,
    Concurrent,
}

/// A captured `CFRunLoopTimer`.
#[derive(Debug, Clone)]
pub struct CfTimer {
    pub fire_at: f64,
    pub interval: f64,
    pub callback: u64,
    pub info: u64,
    pub active: bool,
}

/// A captured `CADisplayLink`.
#[derive(Debug, Clone)]
pub struct CfDisplayLink {
    pub target: u64,
    pub sel: String,
    pub active: bool,
    pub last_tick: f64,
}

/// Next fire time for a repeating timer after `now`, or None for a
/// one-shot timer that just fired.
pub fn timer_next_fire(fire_at: f64, interval: f64, now: f64) -> Option<f64> {
    if interval <= 0.0 {
        return None;
    }
    let steps = ((now - fire_at) / interval).floor() + 1.0;
    Some(fire_at + steps * interval)
}

/// Whether a 60 Hz display link is due.
pub fn displaylink_due(last_tick: f64, now: f64) -> bool {
    now - last_tick >= 1.0 / 60.0
}

/// One recorded drawing operation inside a bitmap context / image.
#[derive(Debug, Clone, PartialEq)]
pub enum DrawOp {
    Fill {
        rect: [f64; 4],
        rgba: [f64; 4],
    },
    Clear {
        rect: [f64; 4],
    },
    Text {
        text: String,
        size: f64,
        rgba: [f64; 4],
        x: f64,
        y: f64,
        font: crate::font::FontKind,
    },
    Image {
        rect: [f64; 4],
        image: u64,
    },
}

/// Captured CGImage: dimensions plus either pixel bytes (provider
/// images) or recorded draw operations (context images).
#[derive(Debug, Clone)]
pub struct CgImage {
    pub width: u64,
    pub height: u64,
    pub bits_per_component: u64,
    pub bits_per_pixel: u64,
    pub bytes_per_row: u64,
    pub ops: Vec<DrawOp>,
}

/// Captured bitmap graphics context with its current transform,
/// fill color, and recorded operations.
#[derive(Debug, Clone)]
pub struct CgContext {
    pub width: u64,
    pub height: u64,
    pub fill: [f64; 4],
    pub transform: [f64; 6],
    pub ops: Vec<DrawOp>,
    pub gstate_stack: Vec<([f64; 4], [f64; 6])>,
}

/// Captured state for one view/layer object in the render tree.
#[derive(Debug, Clone)]
pub struct CaNode {
    pub frame: [f64; 4],
    pub background_color: Option<u64>,
    pub opacity: f64,
    pub hidden: bool,
    pub corner_radius: f64,
    pub border_width: f64,
    pub border_color: Option<u64>,
    pub contents: Option<u64>,
    pub parent: Option<u64>,
    pub children: Vec<u64>,
    pub is_layer: bool,
}

impl Default for CaNode {
    fn default() -> Self {
        CaNode {
            frame: [0.0, 0.0, 0.0, 0.0],
            background_color: None,
            opacity: 1.0,
            hidden: false,
            corner_radius: 0.0,
            border_width: 0.0,
            border_color: None,
            contents: None,
            parent: None,
            children: Vec::new(),
            is_layer: false,
        }
    }
}

/// One flattened, drawable rectangle (points, CoreAnimation
/// top-left origin) with effective (premultiplied) alpha.
#[derive(Debug, Clone, PartialEq)]
pub struct FlatRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub rgba: [f64; 4],
    pub ops: Vec<FlatOp>,
}

/// A fully-resolved draw operation in window coordinates.
#[derive(Debug, Clone, PartialEq)]
pub enum FlatOp {
    Fill {
        rect: [f64; 4],
        rgba: [f64; 4],
    },
    Text {
        text: String,
        size: f64,
        rgba: [f64; 4],
        x: f64,
        y: f64,
        font: crate::font::FontKind,
    },
}

/// Affine transform [a, b, c, d, tx, ty]:
/// x' = a*x + c*y + tx, y' = b*x + d*y + ty.
pub fn affine_concat(t: &[f64; 6], m: &[f64; 6]) -> [f64; 6] {
    [
        t[0] * m[0] + t[1] * m[2],
        t[0] * m[1] + t[1] * m[3],
        t[2] * m[0] + t[3] * m[2],
        t[2] * m[1] + t[3] * m[3],
        t[4] * m[0] + t[5] * m[2] + m[4],
        t[4] * m[1] + t[5] * m[3] + m[5],
    ]
}

/// Transform an axis-aligned rect by an affine and return its bounds.
pub fn transform_rect(rect: [f64; 4], t: &[f64; 6]) -> [f64; 4] {
    let corners = [
        (rect[0], rect[1]),
        (rect[0] + rect[2], rect[1]),
        (rect[0], rect[1] + rect[3]),
        (rect[0] + rect[2], rect[1] + rect[3]),
    ];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        let tx = t[0] * x + t[2] * y + t[4];
        let ty = t[1] * x + t[3] * y + t[5];
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    [min_x, min_y, max_x - min_x, max_y - min_y]
}

fn malformed(exe: &str) -> AppError {
    AppError::unsupported_binary(format!("{exe}: malformed Mach-O binary"))
}

fn align_up(v: u64, align: u64) -> u64 {
    v.div_ceil(align) * align
}

fn u16le(data: &[u8], off: usize, exe: &str) -> AppResult<u16> {
    let b = data.get(off..off + 2).ok_or_else(|| malformed(exe))?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn u32le(data: &[u8], off: usize, exe: &str) -> AppResult<u32> {
    let b = data.get(off..off + 4).ok_or_else(|| malformed(exe))?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64le(data: &[u8], off: usize, exe: &str) -> AppResult<u64> {
    let b = data.get(off..off + 8).ok_or_else(|| malformed(exe))?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn pool_string(data: &[u8], start: usize, limit: usize) -> String {
    let Some(bytes) = data.get(start..limit) else {
        return String::new();
    };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn library_name(macho: &MachO, lib_ordinal: i64) -> String {
    if lib_ordinal > 0
        && let Some(name) = macho.linked_libraries.get((lib_ordinal - 1) as usize)
    {
        return name.clone();
    }
    "<unknown>".to_string()
}

/// Load the main executable's segments into guest memory and build the
/// GOT-slot -> (symbol, library) map from chained fixups and/or legacy
/// dyld_info bind opcodes.
/// Load the main executable plus any embedded framework images.
/// Frameworks are relocated (slide) in name order into arenas
/// above the trampoline island; all images' binds merge into one
/// map (slots are VA-distinct) feeding trampoline assignment.
pub fn load_images(
    macho: &MachO,
    exe: &str,
    frameworks: &[(String, MachO)],
) -> AppResult<LoadedImage> {
    let included: Vec<_> = macho
        .segments
        .iter()
        .filter(|s| s.name != "__PAGEZERO" && s.vmsize > 0)
        .collect();
    if included.is_empty() {
        return Err(malformed(exe));
    }
    let base = included
        .iter()
        .map(|s| s.vmaddr)
        .min()
        .ok_or_else(|| malformed(exe))?;
    let seg_end = included
        .iter()
        .map(|s| s.vmaddr + s.vmsize)
        .max()
        .ok_or_else(|| malformed(exe))?;
    // Layout (VAs):
    //   [images][1MiB][heap 16MiB][island 1MiB][frameworks][stack reserve]
    // `image_top` keeps the historical heap/island/framework VAs; the
    // stack lives in its own disjoint reserve above the frameworks so a
    // descending stack can never reach image mappings. The reserve is
    // inside the zero-initialised flat allocation (calloc-style pages:
    // untouched reserve pages cost no physical memory).
    let image_top = align_up(seg_end, 0x1000)
        .checked_add(0x100000)
        .ok_or_else(|| malformed(exe))?;
    // Order frameworks by linked-library order up front so the stack
    // floor (and therefore the total span) is known before allocation.
    let mut ordered: Vec<&(String, MachO)> = frameworks.iter().collect();
    ordered.sort_by_key(|(name, _)| {
        macho
            .linked_libraries
            .iter()
            .position(|l| l.contains(&format!("/{name}.framework/")))
            .unwrap_or(usize::MAX)
    });
    let mut fw_cursor_pre = align_up(image_top + HEAP_CAPACITY + ISLAND_CAPACITY, 0x100000);
    for (fw_name, fw) in &ordered {
        let fw_included: Vec<_> = fw
            .segments
            .iter()
            .filter(|s| s.name != "__PAGEZERO" && s.vmsize > 0)
            .collect();
        if fw_included.is_empty() {
            continue;
        }
        let fw_pref_end = fw_included
            .iter()
            .map(|s| s.vmaddr + s.vmsize)
            .max()
            .ok_or_else(|| malformed(fw_name))?;
        fw_cursor_pre = align_up(fw_cursor_pre + (fw_pref_end - fw.image_base), 0x100000);
    }
    let stack_floor = align_up(fw_cursor_pre, 0x1000);
    let stack_top = stack_floor
        .checked_add(STACK_RESERVE_BYTES)
        .ok_or_else(|| malformed(exe))?;
    let total =
        usize::try_from(stack_top - base + STACK_HEADROOM_BYTES).map_err(|_| malformed(exe))?;
    let mut data = vec![0u8; total];

    for seg in &included {
        let copy_len = seg.filesize.min(seg.vmsize) as usize;
        let file_start = seg.fileoff as usize;
        let Some(bytes) = macho.data.get(file_start..file_start + copy_len) else {
            return Err(malformed(exe));
        };
        let guest_start = (seg.vmaddr - base) as usize;
        data[guest_start..guest_start + copy_len].copy_from_slice(bytes);
    }

    let mut image = LoadedImage {
        memory: GuestMemory {
            base,
            data,
            stack_top,
            stack_floor,
            protected: Vec::new(),
            protection_frozen: false,
        },
        binds: BTreeMap::new(),
        defined_symbols: BTreeMap::new(),
        stub_ranges: macho.stub_range().into_iter().collect(),
        exec_ranges: Vec::new(),
        initializers: Vec::new(),
        heap_next: align_up(image_top, 16),
        external_classes: BTreeMap::new(),
        executable_name: exe.to_string(),
        argv_array: None,
        heap_end: image_top + HEAP_CAPACITY,
        trampolines: BTreeMap::new(),
        trampoline_symbols: BTreeMap::new(),
        island_range: (0, 0),
        data_bindings: BTreeMap::new(),
        witness_tables: BTreeMap::new(),
        type_metadata_cache: BTreeMap::new(),
        instantiate_trampoline: 0,
        descriptor_metadata: BTreeMap::new(),
        pending_access: Vec::new(),
        optional_by_payload: BTreeMap::new(),
        vw_trampolines: [0; 8],
        selector_cache: BTreeMap::new(),
        existential_metadata: BTreeMap::new(),
        tlv_fast_thunk: 0,
        dyld_images: Vec::new(),
        profile: crate::profile::DeviceProfile::iphone_18_pro_max(),
        has_scene_configurations: false,
        scene_delegate_class_name: None,
        uiscreen_singleton: None,
        uidevice_singleton: None,
        trait_singleton: None,
        uiapplication_singleton: None,
        app_delegate: None,
        key_window: None,
        window_root: BTreeMap::new(),
        window_scene: BTreeMap::new(),
        config_delegate_class: BTreeMap::new(),
        assets_car: Vec::new(),
        errno_cells: BTreeMap::new(),
        user_defaults_singleton: None,
        tlv_storage: BTreeMap::new(),
        threads: BTreeMap::new(),
        thread_order: Vec::new(),
        current_thread: 0,
        pending_block: None,
        mutexes: BTreeMap::new(),
        mutexattr_kinds: BTreeMap::new(),
        attr_detach: BTreeMap::new(),
        main_pthread: None,
        next_thread_id: 2,
        thread_names: BTreeMap::new(),
        tlv_destructors: Vec::new(),
        next_thread_stack_top: stack_top - (64 << 20),
        malloc_sizes: BTreeMap::new(),
        random_state: 0x853C_49E6_748F_EA9B,
        main_runloop: None,
        runloop_stopped: false,
        runloop_wakeups: 0,
        runloop_sources: 0,
        cgcolors: BTreeMap::new(),
        ca_nodes: BTreeMap::new(),
        layer_for_view: BTreeMap::new(),
        view_for_layer: BTreeMap::new(),
        ca_transaction_depth: 0,
        ca_dirty: false,
        cfdata_store: BTreeMap::new(),
        cfstring_store: BTreeMap::new(),
        cgproviders: BTreeMap::new(),
        cgimages: BTreeMap::new(),
        cgcontexts: BTreeMap::new(),
        ct_fonts: BTreeMap::new(),
        ct_attrstrings: BTreeMap::new(),
        ct_lines: BTreeMap::new(),
        start_instant: std::time::Instant::now(),
        media_time_offset: 0.0,
        cf_timers: BTreeMap::new(),
        displaylinks: BTreeMap::new(),
        cf_dictionaries: BTreeMap::new(),
        semaphores: BTreeMap::new(),
        dispatch_semaphores: BTreeMap::new(),
        main_blocked_on: None,
        main_relock_mutex: None,
        main_timed: false,
        main_join_retval_out: None,
        resume_codes: BTreeMap::new(),
        pending_exit: None,
        next_semaphore: 1,
        nsarray_store: BTreeMap::new(),
        processinfo_singleton: None,
        environ: BTreeMap::new(),
        uifonts: BTreeMap::new(),
        main_queue: None,
        global_queue: None,
        main_queue_blocks: std::collections::VecDeque::new(),
        after_blocks: Vec::new(),
        main_actor_singleton: None,
    };

    for seg in &macho.segments {
        // Protection follows the Mach-O initprot write bit. dyld's
        // post-relocation mprotect of __DATA_CONST is NOT modelled:
        // real __DATA_CONST segments carry initprot=RW (fixups write
        // through them pre-freeze here), and the spec fixtures use
        // __DATA_CONST as writable scratch. Deviation recorded.
        if seg.vmsize > 0 && seg.initprot & 2 == 0 {
            image
                .memory
                .protect_range(seg.vmaddr, seg.vmaddr + seg.vmsize);
        }
        if seg.vmsize > 0 && seg.initprot & 4 != 0 {
            image
                .exec_ranges
                .push((seg.vmaddr, seg.vmaddr + seg.vmsize));
        }
    }
    for (name, va) in &macho.defined_symbols {
        image.defined_symbols.entry(name.clone()).or_insert(*va);
    }
    if let Some(range) = macho.chained_fixups {
        apply_chained_fixups(macho, range, &mut image, exe, 0)?;
    }
    if let Some(info) = macho.dyld_info {
        for range in [info.bind, info.weak_bind, info.lazy_bind] {
            if range.size > 0 {
                parse_legacy_binds(macho, range, &mut image.binds, exe, 0)?;
            }
        }
        if info.rebase.size > 0 {
            parse_legacy_rebases(macho, info.rebase, &mut image, exe, 0)?;
        }
    }

    image
        .dyld_images
        .push((macho.image_base, 0, exe.to_string()));

    // Embedded framework images, relocated above the island arena.
    let mut fw_cursor = align_up(image_top + HEAP_CAPACITY + ISLAND_CAPACITY, 0x100000);
    for (fw_name, fw) in &ordered {
        let included: Vec<_> = fw
            .segments
            .iter()
            .filter(|s| s.name != "__PAGEZERO" && s.vmsize > 0)
            .collect();
        if included.is_empty() {
            continue;
        }
        let fw_pref_end = included
            .iter()
            .map(|s| s.vmaddr + s.vmsize)
            .max()
            .ok_or_else(|| malformed(fw_name))?;
        let span = fw_pref_end - fw.image_base;
        let slide = fw_cursor.wrapping_sub(fw.image_base);
        image
            .dyld_images
            .push((fw.image_base.wrapping_add(slide), slide, fw_name.clone()));
        for (name, va) in &fw.defined_symbols {
            image
                .defined_symbols
                .entry(name.clone())
                .or_insert(va.wrapping_add(slide));
        }
        image.memory.ensure_end(fw_cursor + span);
        for seg in &included {
            let copy_len = seg.filesize.min(seg.vmsize) as usize;
            let file_start = seg.fileoff as usize;
            let Some(bytes) = fw.data.get(file_start..file_start + copy_len) else {
                return Err(malformed(fw_name));
            };
            let guest_start = (seg.vmaddr + slide - base) as usize;
            image.memory.data[guest_start..guest_start + copy_len].copy_from_slice(bytes);
        }
        for seg in &included {
            if seg.vmsize > 0 && seg.initprot & 2 == 0 {
                image
                    .memory
                    .protect_range(seg.vmaddr + slide, seg.vmaddr + slide + seg.vmsize);
            }
            if seg.vmsize > 0 && seg.initprot & 4 != 0 {
                image
                    .exec_ranges
                    .push((seg.vmaddr + slide, seg.vmaddr + slide + seg.vmsize));
            }
        }
        if let Some(range) = fw.chained_fixups {
            apply_chained_fixups(fw, range, &mut image, fw_name, slide)?;
        }
        if let Some(info) = fw.dyld_info {
            for range in [info.bind, info.weak_bind, info.lazy_bind] {
                if range.size > 0 {
                    parse_legacy_binds(fw, range, &mut image.binds, fw_name, slide)?;
                }
            }
            if info.rebase.size > 0 {
                parse_legacy_rebases(fw, info.rebase, &mut image, fw_name, slide)?;
            }
        }
        if let Some((s, e, sz)) = fw.stub_range() {
            image.stub_ranges.push((s + slide, e + slide, sz));
        }
        for va in fw.initializers() {
            image.initializers.push(va + slide);
        }
        fw_cursor = align_up(fw_cursor + span, 0x100000);
    }
    // The main executable's own initializers run last, before LC_MAIN.
    image.initializers.extend(macho.initializers());

    // Assign trampoline addresses for function bind slots in the island
    // directly above the heap, extending guest memory to cover it.
    let island_base = image_top + HEAP_CAPACITY;
    let mut trampolines: BTreeMap<u64, u64> = BTreeMap::new();
    let mut trampoline_symbols: BTreeMap<u64, BindInfo> = BTreeMap::new();
    // Function binds whose symbol is defined in a loaded image
    // resolve directly to the definition VA (no trampoline): the
    // guest calls the real code there.
    let mut direct_values: BTreeMap<u64, u64> = BTreeMap::new();
    let mut next = island_base;
    for (slot, bind) in &image.binds {
        if !is_data_symbol(&bind.symbol) {
            if let Some(&va) = image.defined_symbols.get(&bind.symbol) {
                direct_values.insert(*slot, va);
            } else {
                trampolines.insert(*slot, next);
                trampoline_symbols.insert(next, bind.clone());
                next += 16;
            }
        }
    }
    if next > island_base + ISLAND_CAPACITY {
        return Err(malformed(exe));
    }
    // Synthetic trampoline for _swift_instantiateGenericMetadata, stored
    // at template+8 of fabricated type-metadata records (see below).
    let instantiate_trampoline = next;
    trampolines.insert(u64::MAX, next);
    trampoline_symbols.insert(
        next,
        BindInfo {
            symbol: "_swift_instantiateGenericMetadata".to_string(),
            library: "/usr/lib/swift/libswiftCore.dylib".to_string(),
        },
    );
    next += 16;
    // Modelled value-witness trampolines for metadata we construct
    // ourselves (optional-of-nominal types); see `make_optional_metadata`.
    let mut vw_trampolines = [0u64; 8];
    for (i, symbol) in VW_SYMBOLS.iter().enumerate() {
        vw_trampolines[i] = next;
        trampoline_symbols.insert(
            next,
            BindInfo {
                symbol: (*symbol).to_string(),
                library: String::new(),
            },
        );
        next += 16;
    }
    let tlv_fast_thunk = next;
    trampoline_symbols.insert(
        next,
        BindInfo {
            symbol: "_simulator_tlv_fast_thunk".to_string(),
            library: String::new(),
        },
    );
    next += 16;
    {
        let need = (next - base) as usize;
        if need > image.memory.data.len() {
            image.memory.data.resize(need, 0);
        }
    }
    image.trampolines = trampolines;
    image.trampoline_symbols = trampoline_symbols;
    image.island_range = (island_base, next);
    image.instantiate_trampoline = instantiate_trampoline;
    image.vw_trampolines = vw_trampolines;
    image.tlv_fast_thunk = tlv_fast_thunk;
    image.memory.protect_range(island_base, next);
    // Materialize function bind slots: write each trampoline address into
    // the slot's guest memory. Guest loads of function pointers then read
    // real memory, so they stay correct even if the descending guest
    // stack ever overlaps image VAs (the Stremio x30 corruption, where
    // load-time interception returned trampolines for stack slots).
    {
        let slots: Vec<(u64, u64)> = image
            .binds
            .keys()
            .filter_map(|slot| {
                image
                    .trampolines
                    .get(slot)
                    .or_else(|| direct_values.get(slot))
                    .map(|t| (*slot, *t))
            })
            .collect();
        for (slot, tramp) in slots {
            if let Some(off) = slot.checked_sub(base)
                && let Some(dst) = image.memory.data.get_mut(off as usize..off as usize + 8)
            {
                dst.copy_from_slice(&tramp.to_le_bytes());
            }
        }
    }
    // Materialize data/class bind slots the same way. Chained bind
    // slots otherwise retain raw fixup bits in memory, which native
    // (engine-mode) loads read directly — the interpreter instead
    // intercepts such loads via `bind_load_value`. The first
    // divergence this caused in Stremio was the `std::cerr` bind:
    // the interpreter lazily allocated its 64-byte object on first
    // slot load, the engine read fixup garbage as the stream
    // pointer and never allocated, shifting every later heap
    // allocation by 0x40 and corrupting iostream state until
    // NodeMobile init tore down into the CheckedUvLoopClose assert.
    // Materializing at load makes both backends read identical
    // memory; `bind_load_value`'s caches keep lazy interpreter
    // loads returning the same VAs.
    {
        let slots: Vec<u64> = image
            .binds
            .iter()
            .filter(|(_, b)| is_data_symbol(&b.symbol))
            .map(|(slot, _)| *slot)
            .collect();
        for slot in slots {
            if let Some(v) = image.bind_load_value(slot)
                && let Some(off) = slot.checked_sub(base)
                && let Some(dst) = image.memory.data.get_mut(off as usize..off as usize + 8)
            {
                dst.copy_from_slice(&v.to_le_bytes());
            }
        }
    }
    // Loading is complete: enable dyld-style read-only protections
    // so stray guest writes to TEXT/DATA_CONST fault loudly instead
    // of silently corrupting code.
    image.memory.freeze_protection();
    Ok(image)
}

fn apply_chained_fixups(
    macho: &MachO,
    range: LinkeditRange,
    image: &mut LoadedImage,
    exe: &str,
    slide: u64,
) -> AppResult<()> {
    let data = &macho.data;
    let base = range.off as usize;
    let limit = base
        .checked_add(range.size as usize)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| malformed(exe))?;

    // dyld_chained_fixups_header (fixup-chains.h)
    let starts_off = u32le(data, base + 4, exe)? as usize;
    let imports_off = u32le(data, base + 8, exe)? as usize;
    let symbols_off = u32le(data, base + 12, exe)? as usize;
    let imports_count = u32le(data, base + 16, exe)? as usize;
    let imports_format = u32le(data, base + 20, exe)?;
    let symbols_format = u32le(data, base + 24, exe)?;
    if symbols_format != 0 {
        return Err(AppError::unsupported_binary(format!(
            "{exe}: unsupported chained fixups symbols format {symbols_format}"
        )));
    }

    let mut imports: Vec<BindInfo> = Vec::with_capacity(imports_count);
    for i in 0..imports_count {
        let (lib_ordinal, name_offset): (i64, usize) = match imports_format {
            1 | 2 => {
                let stride = if imports_format == 2 { 8 } else { 4 };
                let v = u32le(data, base + imports_off + i * stride, exe)?;
                let raw = i64::from(v & 0xFF);
                let ord = if raw > 0xF0 { raw - 256 } else { raw };
                (ord, (v >> 9) as usize)
            }
            3 => {
                let v = u64le(data, base + imports_off + i * 16, exe)?;
                let raw = i64::from((v & 0xFFFF) as u32);
                let ord = if raw > 0xFFF0 { raw - 65536 } else { raw };
                (ord, (v >> 32) as usize)
            }
            other => {
                return Err(AppError::unsupported_binary(format!(
                    "{exe}: unsupported chained fixups imports format {other}"
                )));
            }
        };
        let name = pool_string(data, base + symbols_off + name_offset, limit);
        imports.push(BindInfo {
            symbol: name,
            library: library_name(macho, lib_ordinal),
        });
    }

    // dyld_chained_starts_in_image, then per-segment page chains.
    let starts_base = base + starts_off;
    let seg_count = u32le(data, starts_base, exe)? as usize;
    for seg_idx in 0..seg_count {
        let seg_rel = u32le(data, starts_base + 4 + seg_idx * 4, exe)? as usize;
        if seg_rel == 0 {
            continue;
        }
        let Some(seg) = macho.segments.get(seg_idx) else {
            return Err(malformed(exe));
        };
        let seg_vmaddr = seg.vmaddr + slide;
        let p = starts_base + seg_rel;
        let page_size = u64::from(u16le(data, p + 4, exe)?);
        let pointer_format = u16le(data, p + 6, exe)?;
        if pointer_format != 6 && pointer_format != 1 {
            // Supported: DYLD_CHAINED_PTR_64_OFFSET (6) and
            // DYLD_CHAINED_PTR_ARM64E (1), incl. authenticated entries.
            return Err(AppError::unsupported_binary(format!(
                "{exe}: unsupported chained pointer format {pointer_format}"
            )));
        }
        if page_size == 0 {
            return Err(malformed(exe));
        }
        let page_count = u16le(data, p + 20, exe)? as usize;
        for page in 0..page_count {
            let raw_start = u16le(data, p + 22 + page * 2, exe)?;
            if raw_start == 0xFFFF {
                continue;
            }
            let mut starts: Vec<u16> = Vec::new();
            if raw_start & 0x8000 != 0 {
                // DYLD_CHAINED_PTR_START_MULTI: index into chain_starts[]
                // (the u16 pool after page_start[]); the last entry has the
                // high bit set.
                let pool = p + 22 + page_count * 2;
                let mut idx = (raw_start & 0x7FFF) as usize;
                loop {
                    let v = u16le(data, pool + idx * 2, exe)?;
                    starts.push(v & 0x7FFF);
                    idx += 1;
                    if v & 0x8000 != 0 || idx > 0x7FFF {
                        break;
                    }
                }
            } else {
                starts.push(raw_start);
            }
            for start in starts {
                let mut addr = seg_vmaddr + page as u64 * page_size + u64::from(start);
                // DYLD_CHAINED_PTR_64_OFFSET walk: next is in 4-byte units.
                let max_steps = (page_size / 4 + 2) as usize;
                for _ in 0..max_steps {
                    let Some(raw) = image.memory.read_u64(addr).ok() else {
                        break;
                    };
                    let (bind, next, ordinal, resolved) = if pointer_format == 6 {
                        let bind = raw >> 63 == 1;
                        let next = ((raw >> 51) & 0xFFF) * 4;
                        if bind {
                            (true, next, Some((raw & 0xFF_FFFF) as usize), 0)
                        } else {
                            let target = raw & ((1u64 << 36) - 1);
                            let high8 = (raw >> 36) & 0xFF;
                            // PTR_64_OFFSET: target/high8 form a runtime
                            // offset from the preferred image base.
                            (
                                false,
                                next,
                                None,
                                macho.image_base + slide + ((high8 << 36) | target),
                            )
                        }
                    } else {
                        // DYLD_CHAINED_PTR_ARM64E (format 1), stride 8:
                        // bind is bit 62, auth is bit 63, next is 11 bits.
                        let auth = raw >> 63 == 1;
                        let bind = raw >> 62 & 1 == 1;
                        let next = ((raw >> 51) & 0x7FF) * 8;
                        if bind {
                            (true, next, Some((raw & 0xFFFF) as usize), 0)
                        } else if auth {
                            // Authenticated runtime offset: canonicalise by
                            // stripping diversity/key at load.
                            (
                                false,
                                next,
                                None,
                                macho.image_base + slide + (raw & 0xFFFF_FFFF),
                            )
                        } else {
                            // Unauthenticated vmaddr: target:43 | high8.
                            let va = (((raw >> 43) & 0xFF) << 43) | (raw & ((1u64 << 43) - 1));
                            (false, next, None, va + slide)
                        }
                    };
                    if bind {
                        if let Some(info) = ordinal.and_then(|o| imports.get(o)) {
                            image.binds.insert(addr, info.clone());
                        }
                    } else {
                        image.memory.write_u64(addr, resolved).ok();
                    }
                    if next == 0 {
                        break;
                    }
                    addr += next;
                }
            }
        }
    }
    Ok(())
}

fn read_uleb(data: &[u8], pos: &mut usize, exe: &str) -> AppResult<u64> {
    let mut result: u64 = 0;
    let mut shift = 0;
    loop {
        let byte = *data.get(*pos).ok_or_else(|| malformed(exe))?;
        *pos += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift > 63 {
            return Err(malformed(exe));
        }
    }
}

fn read_sleb(data: &[u8], pos: &mut usize, exe: &str) -> AppResult<i64> {
    let mut result: i64 = 0;
    let mut shift = 0;
    loop {
        let byte = *data.get(*pos).ok_or_else(|| malformed(exe))?;
        *pos += 1;
        result |= i64::from(byte & 0x7F) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            if shift < 64 && byte & 0x40 != 0 {
                result |= -1i64 << shift;
            }
            return Ok(result);
        }
        if shift > 63 {
            return Err(malformed(exe));
        }
    }
}

fn parse_legacy_binds(
    macho: &MachO,
    range: LinkeditRange,
    binds: &mut BTreeMap<u64, BindInfo>,
    exe: &str,
    slide: u64,
) -> AppResult<()> {
    let start = range.off as usize;
    let Some(data) = macho.data.get(start..start + range.size as usize) else {
        return Err(malformed(exe));
    };
    let mut pos = 0usize;
    let mut seg_idx: usize = 0;
    let mut seg_offset: u64 = 0;
    let mut lib_ordinal: i64 = 0;
    let mut symbol = String::new();

    let record = |binds: &mut BTreeMap<u64, BindInfo>,
                  seg_idx: usize,
                  seg_offset: u64,
                  lib_ordinal: i64,
                  symbol: &str| {
        if let Some(seg) = macho.segments.get(seg_idx) {
            binds.insert(
                seg.vmaddr + slide + seg_offset,
                BindInfo {
                    symbol: symbol.to_string(),
                    library: library_name(macho, lib_ordinal),
                },
            );
        }
    };

    while pos < data.len() {
        let opcode = data[pos];
        pos += 1;
        let imm = (opcode & 0x0F) as usize;
        match opcode & 0xF0 {
            0x00 => {} // DONE
            0x10 => lib_ordinal = imm as i64,
            0x20 => lib_ordinal = read_uleb(data, &mut pos, exe)? as i64,
            0x30 => lib_ordinal = read_sleb(data, &mut pos, exe)?,
            0x40 => {
                let end = data[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|e| pos + e)
                    .unwrap_or(data.len());
                symbol = String::from_utf8_lossy(&data[pos..end]).into_owned();
                pos = end + 1;
            }
            0x50 => {} // SET_TYPE_IMM: only pointer binds occur here
            0x60 => {
                let _ = read_sleb(data, &mut pos, exe)?;
            }
            0x70 => {
                seg_idx = imm;
                seg_offset = read_uleb(data, &mut pos, exe)?;
            }
            0x80 => {
                seg_offset = seg_offset.wrapping_add(read_uleb(data, &mut pos, exe)?);
            }
            0x90 => {
                record(binds, seg_idx, seg_offset, lib_ordinal, &symbol);
                seg_offset = seg_offset.wrapping_add(8);
            }
            0xA0 => {
                record(binds, seg_idx, seg_offset, lib_ordinal, &symbol);
                seg_offset = seg_offset
                    .wrapping_add(read_uleb(data, &mut pos, exe)?)
                    .wrapping_add(8);
            }
            0xB0 => {
                record(binds, seg_idx, seg_offset, lib_ordinal, &symbol);
                seg_offset = seg_offset.wrapping_add((imm as u64) * 8 + 8);
            }
            0xC0 => {
                let count = read_uleb(data, &mut pos, exe)?;
                let skip = read_uleb(data, &mut pos, exe)?;
                for _ in 0..count {
                    record(binds, seg_idx, seg_offset, lib_ordinal, &symbol);
                    seg_offset = seg_offset.wrapping_add(skip).wrapping_add(8);
                }
            }
            _ => return Err(malformed(exe)),
        }
    }
    Ok(())
}

/// Apply legacy dyld_info rebase opcodes: slide preferred pointer
/// values already present in the image by the image slide. This is
/// how images without chained fixups (e.g. NodeMobile) relocate
/// vtables and other internal pointers.
fn parse_legacy_rebases(
    macho: &MachO,
    range: LinkeditRange,
    image: &mut LoadedImage,
    exe: &str,
    slide: u64,
) -> AppResult<()> {
    let start = range.off as usize;
    let Some(data) = macho.data.get(start..start + range.size as usize) else {
        return Err(malformed(exe));
    };
    let mut pos = 0usize;
    let mut seg_idx: usize = 0;
    let mut seg_offset: u64 = 0;
    let mut ty: u32 = 1;

    fn type_size(ty: u32, exe: &str) -> AppResult<u64> {
        match ty {
            // REBASE_TYPE_POINTER, REBASE_TYPE_TEXT64_OFFSET
            1 | 3 => Ok(8),
            // REBASE_TYPE_TEXT32_ABS32
            2 => Ok(4),
            other => Err(AppError::unsupported_binary(format!(
                "{exe}: unsupported rebase type {other}"
            ))),
        }
    }

    while pos < data.len() {
        let byte = data[pos];
        pos += 1;
        let opcode = byte >> 4;
        let imm = u64::from(byte & 0xF);
        let do_rebase =
            |image: &mut LoadedImage, seg_idx: usize, seg_offset: u64, ty: u32| -> AppResult<()> {
                let Some(seg) = macho.segments.get(seg_idx) else {
                    return Err(malformed(exe));
                };
                let addr = seg.vmaddr + slide + seg_offset;
                match ty {
                    1 | 3 => {
                        let v = image.memory.read_u64(addr).map_err(|_| malformed(exe))?;
                        image.memory.write_u64(addr, v.wrapping_add(slide)).ok();
                    }
                    2 => {
                        let b = image
                            .memory
                            .read_bytes(addr, 4)
                            .map_err(|_| malformed(exe))?;
                        let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                        let nv = v.wrapping_add(slide as u32);
                        image.memory.write_bytes(addr, &nv.to_le_bytes()).ok();
                    }
                    _ => return type_size(ty, exe).map(|_| ()),
                }
                Ok(())
            };
        match opcode {
            0x0 => break,           // DONE
            0x1 => ty = imm as u32, // SET_TYPE_IMM
            0x2 => {
                // SET_SEGMENT_AND_OFFSET_ULEB
                seg_idx = imm as usize;
                seg_offset = read_uleb(data, &mut pos, exe)?;
            }
            0x3 => {
                // ADD_ADDR_ULEB
                seg_offset = seg_offset.wrapping_add(read_uleb(data, &mut pos, exe)?);
            }
            0x4 => {
                // ADD_ADDR_IMM_SCALED
                seg_offset = seg_offset.wrapping_add(imm * 8);
            }
            0x5 => {
                // DO_REBASE_IMM_TIMES
                let step = type_size(ty, exe)?;
                for _ in 0..imm {
                    do_rebase(image, seg_idx, seg_offset, ty)?;
                    seg_offset = seg_offset.wrapping_add(step);
                }
            }
            0x6 => {
                // DO_REBASE_ULEB_TIMES
                let count = read_uleb(data, &mut pos, exe)?;
                let step = type_size(ty, exe)?;
                for _ in 0..count {
                    do_rebase(image, seg_idx, seg_offset, ty)?;
                    seg_offset = seg_offset.wrapping_add(step);
                }
            }
            0x7 => {
                // DO_REBASE_ADD_ADDR_ULEB: rebase once, then advance
                // the segment offset by the ULEB step.
                let step = read_uleb(data, &mut pos, exe)?;
                do_rebase(image, seg_idx, seg_offset, ty)?;
                seg_offset = seg_offset.wrapping_add(step);
            }
            0x8 => {
                // DO_REBASE_ULEB_TIMES_SKIPPING_ULEB
                let count = read_uleb(data, &mut pos, exe)?;
                let skip = read_uleb(data, &mut pos, exe)?;
                let step = type_size(ty, exe)?;
                for _ in 0..count {
                    do_rebase(image, seg_idx, seg_offset, ty)?;
                    seg_offset = seg_offset.wrapping_add(step).wrapping_add(skip);
                }
            }
            _ => return Err(malformed(exe)),
        }
    }
    Ok(())
}

impl LoadedImage {
    fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        let va = align_up(self.heap_next, align.max(1));
        let end = va.checked_add(size)?;
        if end > self.heap_end {
            return None;
        }
        self.heap_next = end;
        Some(va)
    }

    pub fn external_class(&mut self, name: &str) -> Option<u64> {
        if let Some(&va) = self.external_classes.get(name) {
            return Some(va);
        }
        let mut name_bytes = name.as_bytes().to_vec();
        name_bytes.push(0);
        let name_va = self.alloc(name_bytes.len() as u64, 8)?;
        self.memory.write_bytes(name_va, &name_bytes).ok()?;
        let rw = self.alloc(72, 8)?;
        let rw_meta = self.alloc(72, 8)?;
        let metaclass = self.alloc(40, 8)?;
        let class = self.alloc(40, 8)?;
        // class_rw_data: instanceSize at +8, name pointer at +24.
        // NSString/NSData modelled instances carry {isa, rc, bytes*, len}.
        let instance_size: u64 = if name == "NSString" || name == "NSData" {
            32
        } else {
            8
        };
        self.memory.write_u64(rw + 8, instance_size).ok()?;
        self.memory.write_u64(rw + 24, name_va).ok()?;
        self.memory.write_u64(rw_meta + 8, 40).ok()?;
        self.memory.write_u64(rw_meta + 24, name_va).ok()?;
        // Metaclass: isa = itself, data = its rw.
        self.memory.write_u64(metaclass, metaclass).ok()?;
        self.memory.write_u64(metaclass + 32, rw_meta).ok()?;
        // Class: isa = metaclass, data = its rw.
        self.memory.write_u64(class, metaclass).ok()?;
        self.memory.write_u64(class + 32, rw).ok()?;
        self.external_classes.insert(name.to_string(), class);
        Some(class)
    }

    fn class_name(&self, object: u64) -> Option<String> {
        // `object` may be an instance, a class, or a metaclass: the
        // isa word leads to a class/metaclass whose rw data carries
        // the name at +24 (metaclass rw name = class name).
        let class_va = self.memory.read_u64(object).ok()?;
        if class_va == 0 {
            return None;
        }
        let data_bits = self.memory.read_u64(class_va + 32).ok()?;
        let data_ptr = data_bits & !3;
        if data_ptr == 0 {
            return None;
        }
        let name_ptr = self.memory.read_u64(data_ptr + 24).ok()?;
        self.memory.read_cstring(name_ptr)
    }

    /// Real `_objc_opt_self`: validate the guest class struct at `class_va`,
    /// patch its superclass slot from the bind map and allocate an empty
    /// cache when needed, then return the class pointer unchanged.
    pub fn objc_opt_self(&mut self, class_va: u64) -> Option<u64> {
        let class_name = self.class_name(class_va)?;
        self.external_classes.insert(class_name, class_va);

        if let Some(bind) = self.binds.get(&(class_va + 8)).cloned()
            && let Some(name) = bind.symbol.strip_prefix("_OBJC_CLASS_$_")
        {
            let external = self.external_class(name)?;
            self.memory.write_u64(class_va + 8, external).ok()?;
        }
        let cache_val = self.memory.read_u64(class_va + 16).unwrap_or(0);
        if cache_val == 0 || self.memory.read_u64(cache_val).is_err() {
            let cache = self.alloc(32, 16)?;
            self.memory.write_u64(class_va + 16, cache).ok()?;
        }
        Some(class_va)
    }

    /// `CommandLine.unsafeArgv`: a cached guest `char**` whose first entry
    /// points at the bundle executable name, followed by a null entry.
    pub fn commandline_argv(&mut self) -> Option<u64> {
        if let Some(array) = self.argv_array {
            return Some(array);
        }
        let mut name_bytes = self.executable_name.as_bytes().to_vec();
        name_bytes.push(0);
        let name_va = self.alloc(name_bytes.len() as u64, 8)?;
        self.memory.write_bytes(name_va, &name_bytes).ok()?;
        let array = self.alloc(16, 8)?;
        self.memory.write_u64(array, name_va).ok()?;
        self.memory.write_u64(array + 8, 0).ok()?;
        self.argv_array = Some(array);
        Some(array)
    }

    pub fn commandline_argc(&self) -> u64 {
        if self.argv_array.is_some() { 1 } else { 0 }
    }

    /// `_swift_getObjCClassFromMetadata`: pass the pointer through when it
    /// has a valid class shape, otherwise return None (guest sees 0).
    pub fn swift_get_objc_class(&mut self, metadata_va: u64) -> Option<u64> {
        if metadata_va == 0 {
            return None;
        }
        // Already an ObjC class object (modelled external or guest).
        if self.external_classes.values().any(|&va| va == metadata_va) {
            return Some(metadata_va);
        }
        // Canonical Swift type metadata: descriptor at +8 (value
        // types) carries the type name; bridged types map to their
        // ObjC counterparts, other names resolve as ObjC classes
        // of the same name when bound.
        let descriptor = self.memory.read_u64(metadata_va + 8).unwrap_or(0);
        if descriptor != 0
            && let Some(name) = self.descriptor_name(descriptor)
        {
            let mapped = match name.as_str() {
                "String" | "NSString" | "SubString" => Some("NSString"),
                "Data" | "NSData" => Some("NSData"),
                "Array" | "NSArray" => Some("NSArray"),
                "Dictionary" | "NSDictionary" => Some("NSDictionary"),
                "Set" | "NSSet" => Some("NSSet"),
                "Date" | "NSDate" => Some("NSDate"),
                "URL" | "NSURL" => Some("NSURL"),
                "Error" | "NSError" => Some("NSError"),
                "Int" | "UInt" | "Double" | "Float" | "Bool" | "NSNumber" => Some("NSNumber"),
                _ => None,
            };
            if let Some(objc_name) = mapped {
                return self.external_class(objc_name);
            }
            let by_name = self.objc_class_by_name(&name);
            if by_name != 0 {
                return Some(by_name);
            }
        }
        self.class_name(metadata_va).map(|_| metadata_va)
    }

    /// `_NSStringFromClass`: allocate `{isa, name*, length}` (32 bytes) for
    /// a fabricated `NSString` class carrying the guest class's name.
    pub fn ns_string_from_class(&mut self, class_va: u64) -> Option<u64> {
        let name = self.class_name(class_va)?;
        let data_bits = self.memory.read_u64(class_va + 32).ok()?;
        let name_ptr = self.memory.read_u64((data_bits & !3) + 24).ok()?;
        let isa = self.external_class("NSString")?;
        let object = self.alloc(32, 8)?;
        self.memory.write_u64(object, isa).ok()?;
        self.memory.write_u64(object + 8, 1u64 << 32).ok()?;
        self.memory.write_u64(object + 16, name_ptr).ok()?;
        self.memory.write_u64(object + 24, name.len() as u64).ok()?;
        Some(object)
    }

    /// `_unconditionallyBridgeFromObjectiveC`: validate the phase-7
    /// NSString layout and return its text as a Swift String pair
    /// (Swift 6.0.3 `_countAndFlags`/`_object` layout).
    pub fn bridge_string(&mut self, object_va: u64) -> Option<(u64, u64)> {
        let isa = self.memory.read_u64(object_va).ok()?;
        if isa == 0 {
            return None;
        }
        let name_ptr = self.memory.read_u64(object_va + 16).ok()?;
        let len = usize::try_from(self.memory.read_u64(object_va + 24).ok()?).ok()?;
        let name = self.memory.read_cstring(name_ptr)?;
        if name.len() != len {
            return None;
        }
        Some(self.swift_string_pair(&name))
    }

    fn class_instance_size(&self, class_va: u64) -> u64 {
        let Some(bits) = self.memory.read_u64(class_va + 32).ok() else {
            return 8;
        };
        let size = self.memory.read_u64((bits & !3) + 8).unwrap_or(0) & 0xFFFF_FFFF;
        if size == 0 || size > 1_000_000 {
            8
        } else {
            size
        }
    }

    /// Resolve a guest IMP for (receiver, selector) by walking the
    /// receiver's class method lists (isa from the object).
    pub fn objc_resolve_imp(&self, receiver: u64, selector: &str) -> Option<(u64, u64)> {
        let isa = self.memory.read_u64(receiver).ok()?;
        if isa == 0 {
            return None;
        }
        self.find_imp(isa, selector)
    }

    /// `objc_msgSend` dispatch for the selectors this host implements.
    /// `is_super` unwraps the `objc_super` struct in the receiver slot.
    /// Swift `String` -> `NSString` bridge (`_bridgeToObjectiveC`):
    /// decode the two-word String (Swift 6.0.3 `_StringObject`
    /// layout, see `decode_string_pair`), then allocate an NSString
    /// object in the canonical layout ({isa, refcount, bytes*, len}).
    pub fn bridge_to_objective_c(&mut self, word0: u64, word1: u64) -> Option<u64> {
        let bytes: Vec<u8> = self.decode_string_pair(word0, word1)?;
        let isa = self.external_class("NSString")?;
        let buffer = self.alloc(bytes.len() as u64, 8)?;
        self.memory.write_bytes(buffer, &bytes).ok()?;
        let object = self.alloc(32, 8)?;
        self.memory.write_u64(object, isa).ok()?;
        self.memory.write_u64(object + 8, 1u64 << 32).ok()?;
        self.memory.write_u64(object + 16, buffer).ok()?;
        self.memory
            .write_u64(object + 24, bytes.len() as u64)
            .ok()?;
        Some(object)
    }

    /// `Locale.preferredLanguages`: a one-element
    /// `_ArrayBuffer<String>` (header, count 1 at +16, bridged
    /// capacity word at +24, heap-String element at +32) carrying
    /// the emulated preferred language identifier `en-US`.
    pub fn locale_preferred_languages(&mut self) -> Option<u64> {
        let (word0, word1) = self.swift_string_pair("en-US");
        let array = self.alloc(48, 8)?;
        let isa = self.metadata_record(b"ArrayBuffer<String>");
        self.memory.write_u64(array, isa).ok();
        self.memory.write_u64(array + 8, 3).ok();
        self.memory.write_u64(array + 16, 1).ok();
        self.memory.write_u64(array + 24, 3).ok();
        self.memory.write_u64(array + 32, word0).ok();
        self.memory.write_u64(array + 40, word1).ok();
        Some(array)
    }

    /// `__error()`: Darwin errno accessor; returns the address
    /// of the current guest thread's modelled errno cell
    /// (allocated once per thread, zero-initialised).
    pub fn errno_ptr(&mut self) -> u64 {
        let me = self.current_thread;
        if let Some(&cell) = self.errno_cells.get(&me) {
            return cell;
        }
        let cell = self.alloc(8, 8).unwrap_or(0);
        self.errno_cells.insert(me, cell);
        cell
    }

    /// Handle of the guest thread currently executing.
    #[allow(dead_code)] // exercised by tests; backends track their own handle
    pub fn current_thread(&self) -> u64 {
        self.current_thread
    }

    /// Backend context-switch hook: identity of the guest
    /// thread whose CPU state is now loaded.
    pub fn set_current_thread(&mut self, handle: u64) {
        self.current_thread = handle;
    }

    /// Allocate a fresh guest stack (1 MiB modelled, top
    /// pointer aligned to 16 bytes for AAPCS64) carved downward
    /// from below the main thread's 64 MiB reserve under
    /// `stack_top`, staying inside [stack_floor, stack_top).
    pub fn thread_stack_alloc(&mut self) -> Option<u64> {
        const STACK_SIZE: u64 = 1 << 20;
        let top = self.next_thread_stack_top & !0xF;
        let base = top.checked_sub(STACK_SIZE)?;
        if base < self.memory.stack_floor() {
            return None;
        }
        self.next_thread_stack_top = base;
        Some(top)
    }

    /// `pthread_create(out, attr, start, arg)`: register a new
    /// guest thread (handle token + fresh stack) for backend
    /// scheduling; the start routine is NOT run here. Returns
    /// 0 on success, ENOMEM (12) / EINVAL (22) on failure.
    pub fn pthread_create(&mut self, out: u64, attr: u64, start: u64, arg: u64) -> u64 {
        if start == 0 {
            return 22;
        }
        let Some(handle) = self.token_object("pthread_t", 16) else {
            return 12;
        };
        let Some(stack_top) = self.thread_stack_alloc() else {
            return 12;
        };
        let joinable = self.attr_detach.get(&attr).copied().unwrap_or(0) == 0;
        let thread_id = self.next_thread_id;
        self.next_thread_id += 1;
        self.threads.insert(
            handle,
            GuestThreadInfo {
                start_routine: start,
                arg,
                stack_top,
                exited: false,
                exit_code: 0,
                blocked_on: None,
                relock_mutex: None,
                timed: false,
                joinable,
                join_retval_out: None,
                thread_id,
            },
        );
        self.thread_order.push(handle);
        if out != 0 {
            self.memory.write_u64(out, handle).ok();
        }
        0
    }

    /// Snapshot of a spawned thread's registry entry.
    pub fn thread_info(&self, handle: u64) -> Option<GuestThreadInfo> {
        self.threads.get(&handle).cloned()
    }

    /// `pthread_self()`: modelled thread handle (token object
    /// for main, the registered handle for spawned threads).
    pub fn pthread_self(&mut self) -> u64 {
        if self.current_thread == MAIN_THREAD {
            if self.main_pthread.is_none() {
                self.main_pthread = self.token_object("pthread_t", 16);
            }
            self.main_pthread.unwrap_or(0)
        } else {
            self.current_thread
        }
    }

    /// `pthread_threadid_np(thread)`: modelled mach thread id
    /// (0 = current thread; main = 1, spawned assigned in
    /// creation order). Unknown handles yield 0.
    pub fn pthread_threadid_np(&mut self, thread: u64) -> u64 {
        if thread == 0 {
            if self.current_thread == MAIN_THREAD {
                1
            } else {
                self.threads
                    .get(&self.current_thread)
                    .map(|t| t.thread_id)
                    .unwrap_or(0)
            }
        } else if Some(thread) == self.main_pthread {
            1
        } else {
            self.threads.get(&thread).map(|t| t.thread_id).unwrap_or(0)
        }
    }

    /// `pthread_setname_np(thread, name)`: record the modelled
    /// thread name (16-char truncation is guest-visible only
    /// via getname, modelled alongside).
    pub fn pthread_setname_np(&mut self, thread: u64, name_ptr: u64) -> u64 {
        let handle = if thread == 0 {
            self.current_thread
        } else {
            thread
        };
        if let Some(name) = self.memory.read_cstring(name_ptr) {
            self.thread_names.insert(handle, name);
        }
        0
    }

    /// `pthread_getname_np(thread, buf, len)`: copy the
    /// modelled name (NUL-terminated, truncated to len-1).
    pub fn pthread_getname_np(&mut self, thread: u64, buf: u64, len: u64) -> u64 {
        let handle = if thread == 0 {
            self.current_thread
        } else {
            thread
        };
        let name = self.thread_names.get(&handle).cloned().unwrap_or_default();
        if buf != 0 && len > 0 {
            let bytes = name.as_bytes();
            let n = (bytes.len()).min((len - 1) as usize);
            self.memory.write_bytes(buf, &bytes[..n]).ok();
            self.memory.write_bytes(buf + n as u64, &[0]).ok();
        }
        0
    }

    /// `pthread_detach(thread)`: mark joinable=false.
    pub fn pthread_detach(&mut self, thread: u64) -> u64 {
        match self.threads.get_mut(&thread) {
            Some(info) => {
                info.joinable = false;
                0
            }
            None => 22,
        }
    }

    fn rotation(&self) -> Vec<u64> {
        let mut order = vec![MAIN_THREAD];
        order.extend_from_slice(&self.thread_order);
        order
    }

    fn blocked_on(&self, handle: u64) -> Option<BlockKey> {
        if handle == MAIN_THREAD {
            self.main_blocked_on
        } else {
            self.threads.get(&handle).and_then(|t| t.blocked_on)
        }
    }

    fn set_blocked(&mut self, handle: u64, key: BlockKey, relock: Option<u64>, timed: bool) {
        if handle == MAIN_THREAD {
            self.main_blocked_on = Some(key);
            self.main_relock_mutex = relock;
            self.main_timed = timed;
        } else if let Some(info) = self.threads.get_mut(&handle) {
            info.blocked_on = Some(key);
            info.relock_mutex = relock;
            info.timed = timed;
        }
        self.pending_block = Some(key);
    }

    fn clear_blocked(&mut self, handle: u64) {
        if handle == MAIN_THREAD {
            self.main_blocked_on = None;
            self.main_relock_mutex = None;
            self.main_timed = false;
        } else if let Some(info) = self.threads.get_mut(&handle) {
            info.blocked_on = None;
            info.relock_mutex = None;
            info.timed = false;
        }
    }

    /// Record guest thread termination (start-routine return
    /// or `pthread_exit`): mark exited, store the exit code,
    /// and wake any thread blocked in `pthread_join` on it
    /// (writing the exit code to joiners' retval_out slots).
    pub fn thread_exit_current(&mut self, code: u64) {
        let me = self.current_thread;
        self.pending_exit = Some(code);
        if me != MAIN_THREAD
            && let Some(info) = self.threads.get_mut(&me)
        {
            info.exited = true;
            info.exit_code = code;
            info.blocked_on = None;
        }
        let key = BlockKey::Join(me);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                let out = if h == MAIN_THREAD {
                    self.main_join_retval_out
                } else {
                    self.threads.get(&h).and_then(|t| t.join_retval_out)
                };
                if let Some(out) = out
                    && out != 0
                {
                    self.memory.write_u64(out, code).ok();
                }
                self.clear_blocked(h);
                self.resume_codes.insert(h, 0);
            }
        }
    }

    /// Backend consumes the pending-exit request set by
    /// `pthread_exit` / start-routine return handling.
    pub fn take_pending_exit(&mut self) -> Option<u64> {
        self.pending_exit.take()
    }

    /// Take a pending block request recorded by a blocking
    /// modelled call (backend suspends the current thread).
    pub fn take_pending_block(&mut self) -> Option<BlockKey> {
        self.pending_block.take()
    }

    /// Resume code to materialise as x0 when a previously
    /// blocked thread is switched back in (0 = acquired/woken,
    /// 110 = timed out).
    pub fn take_resume_code(&mut self, handle: u64) -> Option<u64> {
        self.resume_codes.remove(&handle)
    }

    /// Deterministic next runnable thread in rotation order
    /// (main first, then creation order), searching strictly
    /// after `after` and wrapping. Returns `after` itself when
    /// it is the only runnable thread.
    pub fn thread_next_runnable(&self, after: u64) -> Option<u64> {
        let order = self.rotation();
        let start = order.iter().position(|&h| h == after).unwrap_or(0);
        for k in 1..=order.len() {
            let h = order[(start + k) % order.len()];
            if self.thread_runnable(h) {
                return Some(h);
            }
        }
        None
    }

    fn thread_runnable(&self, handle: u64) -> bool {
        if handle == MAIN_THREAD {
            self.main_blocked_on.is_none()
        } else {
            self.threads
                .get(&handle)
                .is_some_and(|t| !t.exited && t.blocked_on.is_none())
        }
    }

    /// Whether any guest thread other than `except` is runnable.
    pub fn thread_any_runnable_excluding(&self, except: u64) -> bool {
        self.rotation()
            .iter()
            .any(|&h| h != except && self.thread_runnable(h))
    }

    /// Whether the given thread is currently blocked.
    #[allow(dead_code)] // exercised by tests; scheduler uses blocked_on
    pub fn thread_is_blocked(&self, handle: u64) -> bool {
        self.blocked_on(handle).is_some()
    }

    /// Wake the lowest-rotation waiter blocked on `key`,
    /// transferring mutex ownership for Mutex keys. Returns
    /// true when a waiter was woken.
    fn wake_one(&mut self, key: BlockKey) -> bool {
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                match key {
                    BlockKey::Mutex(addr) => {
                        let st = self.mutexes.entry(addr).or_insert(MutexState {
                            owner: None,
                            depth: 0,
                            kind: 0,
                        });
                        st.owner = Some(h);
                        st.depth = 1;
                        self.clear_blocked(h);
                        self.resume_codes.insert(h, 0);
                        return true;
                    }
                    _ => {
                        self.clear_blocked(h);
                        self.resume_codes.insert(h, 0);
                        return true;
                    }
                }
            }
        }
        false
    }

    /// `pthread_mutex_init(mutex, attr)`: register modelled
    /// mutex state (kind from mutexattr_settype, default NORMAL).
    pub fn mutex_init(&mut self, mutex: u64, attr: u64) -> u64 {
        if mutex == 0 {
            return 22;
        }
        let kind = self.mutexattr_kinds.get(&attr).copied().unwrap_or(0);
        self.mutexes.insert(
            mutex,
            MutexState {
                owner: None,
                depth: 0,
                kind,
            },
        );
        0
    }

    /// `pthread_mutexattr_settype(attr, kind)`: remember kind.
    pub fn mutexattr_settype(&mut self, attr: u64, kind: u32) -> u64 {
        self.mutexattr_kinds.insert(attr, kind);
        0
    }

    /// `pthread_mutex_lock`: acquire, or block (backend
    /// suspends via pending_block). NORMAL relock by owner
    /// blocks (self-deadlock, detected by backend); RECURSIVE
    /// (kind 2) relocks with depth++.
    pub fn mutex_lock(&mut self, mutex: u64) -> BlockOutcome {
        let me = self.current_thread;
        let st = self.mutexes.entry(mutex).or_insert(MutexState {
            owner: None,
            depth: 0,
            kind: 0,
        });
        match st.owner {
            None => {
                st.owner = Some(me);
                st.depth = 1;
                BlockOutcome::Done(0)
            }
            Some(owner) if owner == me && st.kind == 2 => {
                st.depth = st.depth.saturating_add(1);
                BlockOutcome::Done(0)
            }
            _ => {
                let key = BlockKey::Mutex(mutex);
                self.set_blocked(me, key, None, false);
                BlockOutcome::Blocked
            }
        }
    }

    /// `pthread_mutex_trylock`: 0 acquired, EBUSY (16) if held.
    pub fn mutex_trylock(&mut self, mutex: u64) -> u64 {
        let me = self.current_thread;
        let st = self.mutexes.entry(mutex).or_insert(MutexState {
            owner: None,
            depth: 0,
            kind: 0,
        });
        match st.owner {
            None => {
                st.owner = Some(me);
                st.depth = 1;
                0
            }
            Some(owner) if owner == me && st.kind == 2 => {
                st.depth = st.depth.saturating_add(1);
                0
            }
            _ => 16,
        }
    }

    /// `pthread_mutex_unlock`: release; wakes one waiter via
    /// ownership transfer. EPERM (1) when not the owner.
    pub fn mutex_unlock(&mut self, mutex: u64) -> u64 {
        let me = self.current_thread;
        let Some(st) = self.mutexes.get_mut(&mutex) else {
            return 1;
        };
        if st.owner != Some(me) {
            return 1;
        }
        st.depth = st.depth.saturating_sub(1);
        if st.depth > 0 {
            return 0;
        }
        st.owner = None;
        self.wake_one(BlockKey::Mutex(mutex));
        0
    }

    /// `pthread_mutex_destroy`: drop modelled state (16=EBUSY
    /// when still locked, mirroring libpthread).
    pub fn mutex_destroy(&mut self, mutex: u64) -> u64 {
        match self.mutexes.get(&mutex) {
            Some(st) if st.owner.is_some() => 16,
            _ => {
                self.mutexes.remove(&mutex);
                0
            }
        }
    }

    fn mutex_release_for_cond(&mut self, mutex: u64, me: u64) -> bool {
        let Some(st) = self.mutexes.get_mut(&mutex) else {
            return false;
        };
        if st.owner != Some(me) {
            return false;
        }
        st.depth = 0;
        st.owner = None;
        true
    }

    fn cond_wake_waiter(&mut self, handle: u64) -> bool {
        // Reacquire the waiter's mutex (transfer on success);
        // on contention the waiter stays blocked on the mutex.
        let relock = if handle == MAIN_THREAD {
            self.main_relock_mutex
        } else {
            self.threads.get(&handle).and_then(|t| t.relock_mutex)
        };
        if let Some(mutex) = relock {
            let free = {
                let st = self.mutexes.entry(mutex).or_insert(MutexState {
                    owner: None,
                    depth: 0,
                    kind: 0,
                });
                if st.owner.is_none() {
                    st.owner = Some(handle);
                    st.depth = 1;
                    true
                } else {
                    false
                }
            };
            if free {
                self.clear_blocked(handle);
                self.resume_codes.insert(handle, 0);
                return true;
            }
            if handle == MAIN_THREAD {
                self.main_blocked_on = Some(BlockKey::Mutex(mutex));
            } else if let Some(info) = self.threads.get_mut(&handle) {
                info.blocked_on = Some(BlockKey::Mutex(mutex));
                info.relock_mutex = None;
            }
            return false;
        }
        self.clear_blocked(handle);
        self.resume_codes.insert(handle, 0);
        true
    }

    /// `pthread_cond_wait(cond, mutex)`: release mutex (waking
    /// its waiters), block on cond; signal transfers mutex
    /// ownership back before wakeup completes.
    pub fn cond_wait(&mut self, cond: u64, mutex: u64) -> BlockOutcome {
        self.cond_wait_common(cond, mutex, false)
    }

    /// `pthread_cond_timedwait`: like cond_wait, but returns
    /// ETIMEDOUT (110) immediately when no other thread is
    /// runnable to signal (modelled finite-timeout expiry).
    pub fn cond_timedwait(&mut self, cond: u64, mutex: u64) -> BlockOutcome {
        self.cond_wait_common(cond, mutex, true)
    }

    fn cond_wait_common(&mut self, cond: u64, mutex: u64, timed: bool) -> BlockOutcome {
        let me = self.current_thread;
        if !self.mutex_release_for_cond(mutex, me) {
            return BlockOutcome::Done(1); // EPERM: mutex not owned
        }
        self.wake_one(BlockKey::Mutex(mutex));
        if timed && !self.thread_any_runnable_excluding(me) {
            // Nothing can signal: reacquire and time out.
            let st = self.mutexes.entry(mutex).or_insert(MutexState {
                owner: None,
                depth: 0,
                kind: 0,
            });
            if st.owner.is_none() {
                st.owner = Some(me);
                st.depth = 1;
            }
            return BlockOutcome::Done(110);
        }
        let key = BlockKey::Cond(cond);
        self.set_blocked(me, key, Some(mutex), timed);
        BlockOutcome::Blocked
    }

    /// `pthread_cond_signal`: wake the lowest-rotation waiter.
    pub fn cond_signal(&mut self, cond: u64) -> u64 {
        let key = BlockKey::Cond(cond);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                self.cond_wake_waiter(h);
                break;
            }
        }
        0
    }

    /// `pthread_cond_broadcast`: wake all cond waiters.
    pub fn cond_broadcast(&mut self, cond: u64) -> u64 {
        let key = BlockKey::Cond(cond);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                self.cond_wake_waiter(h);
            }
        }
        0
    }

    /// Expire one timed waiter (backend deadlock rescue):
    /// reacquires its mutex when free and queues ETIMEDOUT.
    /// Returns true when a waiter was expired.
    pub fn expire_timed_waiter(&mut self) -> bool {
        for h in self.rotation() {
            let timed = if h == MAIN_THREAD {
                self.main_timed
            } else {
                self.threads.get(&h).is_some_and(|t| t.timed)
            };
            if !timed || self.blocked_on(h).is_none() {
                continue;
            }
            // Same relock path as a signal wake, but the resume
            // code is ETIMEDOUT instead of 0.
            let relock = if h == MAIN_THREAD {
                self.main_relock_mutex
            } else {
                self.threads.get(&h).and_then(|t| t.relock_mutex)
            };
            if let Some(mutex) = relock {
                let st = self.mutexes.entry(mutex).or_insert(MutexState {
                    owner: None,
                    depth: 0,
                    kind: 0,
                });
                if st.owner.is_none() {
                    st.owner = Some(h);
                    st.depth = 1;
                    self.clear_blocked(h);
                    self.resume_codes.insert(h, 110);
                    return true;
                }
                continue;
            }
            self.clear_blocked(h);
            self.resume_codes.insert(h, 110);
            return true;
        }
        false
    }

    /// `pthread_join(thread, retval_out)`: Done(0) with the
    /// exit code written when exited; Done(ESRCH=3) unknown,
    /// Done(EINVAL=22) detached; otherwise Blocked.
    pub fn pthread_join(&mut self, thread: u64, retval_out: u64) -> BlockOutcome {
        let Some(info) = self.threads.get(&thread) else {
            return BlockOutcome::Done(3);
        };
        if !info.joinable {
            return BlockOutcome::Done(22);
        }
        if info.exited {
            let code = info.exit_code;
            if retval_out != 0 {
                self.memory.write_u64(retval_out, code).ok();
            }
            return BlockOutcome::Done(0);
        }
        let me = self.current_thread;
        if me == MAIN_THREAD {
            self.main_join_retval_out = Some(retval_out);
        } else if let Some(w) = self.threads.get_mut(&me) {
            w.join_retval_out = Some(retval_out);
        }
        let key = BlockKey::Join(thread);
        self.set_blocked(me, key, None, false);
        BlockOutcome::Blocked
    }

    /// `strerror_r(errnum, buf, buflen)`: XSI variant; writes the
    /// Darwin strerror text for `errnum` into `buf` and returns 0,
    /// or ERANGE (34) when the buffer is too small (truncated text
    /// still written, NUL-terminated when buflen > 0).
    pub fn strerror_r(&mut self, errnum: u64, buf: u64, buflen: u64) -> u64 {
        let text: String = match errnum {
            0 => "Undefined error: 0".to_string(),
            1 => "Operation not permitted".to_string(),
            2 => "No such file or directory".to_string(),
            3 => "No such process".to_string(),
            4 => "Interrupted system call".to_string(),
            5 => "Input/output error".to_string(),
            6 => "Device not configured".to_string(),
            9 => "Bad file descriptor".to_string(),
            11 => "Resource temporarily unavailable".to_string(),
            12 => "Cannot allocate memory".to_string(),
            13 => "Permission denied".to_string(),
            17 => "File exists".to_string(),
            20 => "Not a directory".to_string(),
            21 => "Is a directory".to_string(),
            22 => "Invalid argument".to_string(),
            28 => "No space left on device".to_string(),
            30 => "Read-only file system".to_string(),
            34 => "Result too large".to_string(),
            36 => "File name too long".to_string(),
            39 => "Directory not empty".to_string(),
            40 => "Too many levels of symbolic links".to_string(),
            other => format!("Unknown error: {other}"),
        };
        if buf == 0 || buflen == 0 {
            return 34;
        }
        let bytes = text.as_bytes();
        let cap = (buflen as usize).saturating_sub(1);
        let n = bytes.len().min(cap);
        self.memory.write_bytes(buf, &bytes[..n]).ok();
        self.memory.write_bytes(buf + n as u64, &[0]).ok();
        if bytes.len() > cap { 34 } else { 0 }
    }

    /// `posix_memalign(memptr, alignment, size)`: allocates
    /// `size` bytes aligned to `alignment`, stores the pointer
    /// at `*memptr`, returns 0. Returns EINVAL (22) when
    /// alignment is not a power-of-two multiple of
    /// sizeof(void*), ENOMEM (12) on allocation failure.
    pub fn posix_memalign(&mut self, memptr: u64, alignment: u64, size: u64) -> u64 {
        if alignment < 8 || !alignment.is_power_of_two() {
            return 22;
        }
        let Some(ptr) = self.alloc(size.max(1), alignment) else {
            return 12;
        };
        if memptr == 0 {
            return 22;
        }
        self.memory.write_u64(memptr, ptr).ok();
        0
    }

    /// `pthread_attr_init(attr)`: zero the modelled attr opaque
    /// storage (56 bytes on Darwin) at the guest-provided pointer.
    pub fn pthread_attr_init(&mut self, attr: u64) -> u64 {
        if attr != 0 {
            self.memory.write_bytes(attr, &[0u8; 56]).ok();
        }
        0
    }

    /// `__tlv_bootstrap(descriptor)`: dyld TLS bootstrap. Allocate
    /// the TLS storage block (zeroed 64 bytes in this
    /// single-threaded model), store it in the descriptor's data
    /// field (+16), replace the thunk (+0) with the modelled fast
    /// thunk, and return the block. Repeated calls (via either the
    /// original thunk or the fast thunk) return the same block.
    pub fn tlv_bootstrap(&mut self, descriptor: u64) -> Option<u64> {
        let me = self.current_thread;
        let existed = self.tlv_storage.contains_key(&(descriptor, me));
        let block = self.tlv_block_for(descriptor)?;
        if me == MAIN_THREAD && !existed {
            self.memory.write_u64(descriptor + 16, block).ok()?;
        }
        if self.tlv_fast_thunk != 0 {
            self.memory
                .write_u64(descriptor, self.tlv_fast_thunk)
                .ok()?;
        }
        Some(block)
    }

    /// Per-thread TLS block for `descriptor`, lazily allocated
    /// (zeroed) on first access by this thread - dyld
    /// `instantiateVariable` semantics (template copy +
    /// initializer are guest-side in this model: guest std
    /// lazy-init writes block contents itself).
    pub fn tlv_block_for(&mut self, descriptor: u64) -> Option<u64> {
        let me = self.current_thread;
        if let Some(&block) = self.tlv_storage.get(&(descriptor, me)) {
            return Some(block);
        }
        let block = self.alloc(64, 8)?;
        self.tlv_storage.insert((descriptor, me), block);
        Some(block)
    }

    /// `__tlv_atexit(dtor, arg, descriptor)`: register a TLS
    /// destructor for the current thread's block; returns 0.
    /// Destructors are invoked by the backends at thread exit
    /// (pending mechanism; registration alone is faithful for
    /// threads that never exit in the modelled run).
    pub fn tlv_atexit(&mut self, dtor: u64, arg: u64, descriptor: u64) -> u64 {
        self.tlv_destructors
            .push((dtor, arg, descriptor, self.current_thread));
        0
    }

    /// Modelled TLS fast thunk installed by `tlv_bootstrap`:
    /// returns the current thread's storage block for the
    /// descriptor, lazily allocating it on first access.
    pub fn tlv_fast_thunk(&mut self, descriptor: u64) -> u64 {
        self.tlv_block_for(descriptor).unwrap_or(0)
    }

    /// Host `malloc` over the guest heap (bump allocator; freed
    /// blocks are leaked, which is sound for the single-shot guest
    /// process model). Sizes are tracked for `realloc` copies.
    pub fn executable_name(&self) -> &str {
        &self.executable_name
    }

    pub fn host_malloc(&mut self, size: u64) -> u64 {
        let size = if size == 0 { 16 } else { size };
        let Some(ptr) = self.alloc(size, 8) else {
            return 0;
        };
        self.malloc_sizes.insert(ptr, size);
        ptr
    }

    pub fn host_calloc(&mut self, nmemb: u64, size: u64) -> u64 {
        let Some(total) = nmemb.checked_mul(size) else {
            return 0;
        };
        let ptr = self.host_malloc(total);
        if ptr != 0 {
            self.memory
                .write_bytes(ptr, &vec![0u8; total as usize])
                .ok();
        }
        ptr
    }

    /// Bytes of the NUL-terminated string at `va` (without the NUL),
    /// scanned in chunks; stops at the first unmapped page.
    pub fn cstring_bytes(&self, va: u64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cur = va;
        loop {
            match self.memory.read_bytes(cur, 256) {
                Ok(chunk) => {
                    if let Some(pos) = chunk.iter().position(|&b| b == 0) {
                        out.extend_from_slice(&chunk[..pos]);
                        return out;
                    }
                    out.extend_from_slice(&chunk);
                    cur += 256;
                    if out.len() > 1 << 20 {
                        return out;
                    }
                }
                Err(_) => return out,
            }
        }
    }

    /// `memcpy` over guest memory between two guest addresses
    /// (chunked so a bogus guest length cannot force a huge host
    /// allocation; stops at the first unmapped page).
    pub fn mem_copy(&mut self, dst: u64, src: u64, len: u64) {
        let mut done = 0u64;
        while done < len {
            let chunk = (len - done).min(1 << 16) as usize;
            let Ok(bytes) = self.memory.read_bytes(src + done, chunk) else {
                break;
            };
            if self.memory.write_bytes(dst + done, &bytes).is_err() {
                break;
            }
            done += chunk as u64;
        }
    }

    /// `memset` over guest memory (chunked, see `mem_copy`).
    pub fn mem_set(&mut self, dst: u64, byte: u8, len: u64) {
        let block = [byte; 4096];
        let mut done = 0u64;
        while done < len {
            let chunk = (len - done).min(block.len() as u64) as usize;
            if self
                .memory
                .write_bytes(dst + done, &block[..chunk])
                .is_err()
            {
                break;
            }
            done += chunk as u64;
        }
    }

    // -- libc++ std::string model -------------------------------------
    // Layout (verified against guest inline string code in NodeMobile):
    // the flag byte at +23 is the top byte of the third qword. Short
    // strings keep their bytes at +0 with the RAW element count in the
    // size byte at +23 for char (at +20 for wchar_t, 5 units at +0);
    // bit 7 of that byte is the is_long flag (char short counts are
    // <= 22, so the bit is clear). Long strings store the data pointer
    // at +0, the element size at +8 and the capacity at +16 with bit
    // 63 set as the long flag. (An earlier size<<1 model was wrong:
    // guest ctors store the strlen result unshifted, e.g. Implies'
    // `strb w21,[sp,#0x1f]` with w21 = strlen(value).)

    fn cpp_string_read_raw(&self, addr: u64, elem: usize) -> Vec<u8> {
        let flag = self
            .memory
            .read_bytes(addr + 23, 1)
            .map(|b| b[0])
            .unwrap_or(0);
        if flag & 0x80 != 0 {
            let ptr = self.memory.read_u64(addr).unwrap_or(0);
            let size = self.memory.read_u64(addr + 8).unwrap_or(0) as usize;
            self.memory.read_bytes(ptr, size * elem).unwrap_or_default()
        } else {
            let size_byte = if elem == 4 {
                self.memory
                    .read_bytes(addr + 20, 1)
                    .map(|b| b[0])
                    .unwrap_or(0)
            } else {
                flag
            };
            let size = (size_byte & 0x7f) as usize;
            self.memory
                .read_bytes(addr, size * elem)
                .unwrap_or_default()
        }
    }

    fn cpp_string_write_raw(&mut self, addr: u64, bytes: &[u8], elem: usize) {
        let count = bytes.len() / elem;
        let short_max = if elem == 4 { 5 } else { 22 };
        if count <= short_max {
            self.memory.write_bytes(addr, &[0u8; 24]).ok();
            self.memory.write_bytes(addr, bytes).ok();
            let size_pos = if elem == 4 { 20 } else { 23 } as u64;
            self.memory
                .write_bytes(addr + size_pos, &[count as u8])
                .ok();
        } else {
            let ptr = self.host_malloc(bytes.len() as u64 + elem as u64);
            if ptr != 0 {
                self.memory.write_bytes(ptr, bytes).ok();
                let nul = vec![0u8; elem];
                self.memory.write_bytes(ptr + bytes.len() as u64, &nul).ok();
            }
            self.memory.write_u64(addr, ptr).ok();
            self.memory.write_u64(addr + 8, count as u64).ok();
            self.memory
                .write_u64(addr + 16, (count as u64) | (1u64 << 63))
                .ok();
        }
    }

    /// Bytes of the char `std::string` object at `addr`.
    pub fn cpp_string_read(&self, addr: u64) -> Vec<u8> {
        self.cpp_string_read_raw(addr, 1)
    }

    /// Overwrite the char `std::string` object at `addr`.
    pub fn cpp_string_write(&mut self, addr: u64, bytes: &[u8]) {
        self.cpp_string_write_raw(addr, bytes, 1);
    }

    /// Code units of the wide `std::string` object at `addr`.
    pub fn cpp_wstring_read(&self, addr: u64) -> Vec<u32> {
        let raw = self.cpp_string_read_raw(addr, 4);
        raw.as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    /// Overwrite the wide `std::string` object at `addr`.
    pub fn cpp_wstring_write(&mut self, addr: u64, units: &[u32]) {
        let mut bytes = Vec::with_capacity(units.len() * 4);
        for u in units {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        self.cpp_string_write_raw(addr, &bytes, 4);
    }

    /// Data pointer of a char string object (its own address when
    /// short, the heap buffer when long).
    pub fn cpp_string_data_ptr(&self, addr: u64) -> u64 {
        let flag = self
            .memory
            .read_bytes(addr + 23, 1)
            .map(|b| b[0])
            .unwrap_or(0);
        if flag & 0x80 != 0 {
            self.memory.read_u64(addr).unwrap_or(0)
        } else {
            addr
        }
    }

    /// Dispatch one libc++ `std::string` / `to_string` symbol.
    /// Returns the value for x0, or None when the symbol is not part
    /// of the modelled family.
    pub fn cpp_string_call(&mut self, symbol: &str, regs: &[u64; 8], sret: u64) -> Option<u64> {
        if let Some(kind) = symbol.strip_prefix("__ZNSt3__19to_stringE") {
            let text = match kind {
                "i" => format!("{}", regs[0] as u32 as i32),
                "x" => format!("{}", regs[0] as i64),
                "l" => format!("{}", regs[0] as i64),
                "j" => format!("{}", regs[0] as u32),
                "m" | "y" => format!("{}", regs[0]),
                _ => return None,
            };
            if sret != 0 {
                self.cpp_string_write(sret, text.as_bytes());
            }
            return Some(sret);
        }
        let (wide, suffix) = symbol
            .strip_prefix("__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE")
            .map(|s| (false, s))
            .or_else(|| {
                symbol
                    .strip_prefix(
                        "__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE",
                    )
                    .map(|s| (true, s))
            })?;
        let this = regs[0];
        if wide {
            return match suffix {
                "6resizeEmw" => {
                    let count = (regs[1] as usize).min(1 << 22);
                    let fill = regs[2] as u32;
                    let mut units = self.cpp_wstring_read(this);
                    units.resize(count, fill);
                    self.cpp_wstring_write(this, &units);
                    Some(this)
                }
                "4sizeEv" | "6lengthEv" => Some(self.cpp_wstring_read(this).len() as u64),
                "5emptyEv" => Some(u64::from(self.cpp_wstring_read(this).is_empty())),
                "4dataEv" | "5c_strEv" => Some(self.cpp_string_data_ptr(this)),
                "D1Ev" | "D2Ev" => Some(0),
                _ => None,
            };
        }
        match suffix {
            s if s.starts_with("C1E") || s.starts_with("C2E") => {
                let rest = &s[3..];
                if rest.contains("PKcm") {
                    let bytes = self
                        .memory
                        .read_bytes(regs[1], regs[2] as usize)
                        .unwrap_or_default();
                    self.cpp_string_write(this, &bytes);
                } else if rest.contains("PKc") {
                    let bytes = self.cstring_bytes(regs[1]);
                    self.cpp_string_write(this, &bytes);
                } else if rest.contains("RKS") {
                    let bytes = self.cpp_string_read(regs[1]);
                    self.cpp_string_write(this, &bytes);
                } else {
                    self.cpp_string_write(this, &[]);
                }
                Some(this)
            }
            "D1Ev" | "D2Ev" => Some(0),
            "aSERKS5_" | "6assignERKS5_" => {
                let bytes = self.cpp_string_read(regs[1]);
                self.cpp_string_write(this, &bytes);
                Some(this)
            }
            "6assignEPKc" => {
                let bytes = self.cstring_bytes(regs[1]);
                self.cpp_string_write(this, &bytes);
                Some(this)
            }
            "6assignEPKcm" => {
                let bytes = self
                    .memory
                    .read_bytes(regs[1], regs[2] as usize)
                    .unwrap_or_default();
                self.cpp_string_write(this, &bytes);
                Some(this)
            }
            "6appendEPKc" => {
                let mut cur = self.cpp_string_read(this);
                cur.extend_from_slice(&self.cstring_bytes(regs[1]));
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "6appendEPKcm" => {
                let mut cur = self.cpp_string_read(this);
                let add = self
                    .memory
                    .read_bytes(regs[1], regs[2] as usize)
                    .unwrap_or_default();
                cur.extend_from_slice(&add);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "6appendERKS5_" => {
                let mut cur = self.cpp_string_read(this);
                let add = self.cpp_string_read(regs[1]);
                cur.extend_from_slice(&add);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "6appendEmc" => {
                let mut cur = self.cpp_string_read(this);
                // Host-model guard: a bogus guest count must not force
                // a huge host allocation (real libc++ would throw).
                let count = (regs[1] as usize).min(1 << 24);
                cur.resize(cur.len() + count, regs[2] as u8);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "9push_backEc" => {
                let mut cur = self.cpp_string_read(this);
                cur.push(regs[1] as u8);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "6insertEmPKc" | "6insertEmPKcm" => {
                let mut cur = self.cpp_string_read(this);
                let pos = (regs[1] as usize).min(cur.len());
                let add = if suffix == "6insertEmPKcm" {
                    self.memory
                        .read_bytes(regs[2], regs[3] as usize)
                        .unwrap_or_default()
                } else {
                    self.cstring_bytes(regs[2])
                };
                let tail = cur.split_off(pos);
                cur.extend_from_slice(&add);
                cur.extend_from_slice(&tail);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "6insertEmmc" => {
                let mut cur = self.cpp_string_read(this);
                let pos = (regs[1] as usize).min(cur.len());
                let count = (regs[2] as usize).min(1 << 24);
                let tail = cur.split_off(pos);
                cur.resize(cur.len() + count, regs[3] as u8);
                cur.extend_from_slice(&tail);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "5eraseEm" | "5eraseEmm" => {
                let mut cur = self.cpp_string_read(this);
                let pos = (regs[1] as usize).min(cur.len());
                let end = if suffix == "5eraseEmm" {
                    (pos + regs[2] as usize).min(cur.len())
                } else {
                    cur.len()
                };
                cur.drain(pos..end);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "5c_strEv" | "4dataEv" => Some(self.cpp_string_data_ptr(this)),
            "4sizeEv" | "6lengthEv" => Some(self.cpp_string_read(this).len() as u64),
            "5emptyEv" => Some(u64::from(self.cpp_string_read(this).is_empty())),
            "7compareEPKc" => {
                let a = self.cpp_string_read(this);
                let b = self.cstring_bytes(regs[1]);
                Some(cpp_bytes_cmp(&a, &b) as u64)
            }
            "7compareEPKcm" => {
                let a = self.cpp_string_read(this);
                let b = self
                    .memory
                    .read_bytes(regs[1], regs[2] as usize)
                    .unwrap_or_default();
                Some(cpp_bytes_cmp(&a, &b) as u64)
            }
            "7compareERKS5_" => {
                let a = self.cpp_string_read(this);
                let b = self.cpp_string_read(regs[1]);
                Some(cpp_bytes_cmp(&a, &b) as u64)
            }
            "6resizeEmc" => {
                let mut cur = self.cpp_string_read(this);
                cur.resize((regs[1] as usize).min(1 << 24), regs[2] as u8);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            "6resizeEm" => {
                let mut cur = self.cpp_string_read(this);
                cur.resize((regs[1] as usize).min(1 << 24), 0);
                self.cpp_string_write(this, &cur);
                Some(this)
            }
            _ => None,
        }
    }

    /// `sscanf` subset: `%d %i %u %ld %li %lu %lld %llu %f %lf %g %s %c %%`.
    pub fn guest_sscanf(&mut self, input: u64, fmt: u64, args: &[u64]) -> i64 {
        let fmt_bytes = self.cstring_bytes(fmt);
        let input_bytes = self.cstring_bytes(input);
        let fmt_s = String::from_utf8_lossy(&fmt_bytes).into_owned();
        let input_s = String::from_utf8_lossy(&input_bytes).into_owned();
        let fchars: Vec<char> = fmt_s.chars().collect();
        let ichars: Vec<char> = input_s.chars().collect();
        let mut fi = 0usize;
        let mut ii = 0usize;
        let mut assigned: i64 = 0;
        let mut argi = 0usize;
        let skip_ws = |ii: &mut usize| {
            while *ii < ichars.len() && ichars[*ii].is_whitespace() {
                *ii += 1;
            }
        };
        while fi < fchars.len() {
            let fc = fchars[fi];
            if fc.is_whitespace() {
                skip_ws(&mut ii);
                fi += 1;
                continue;
            }
            if fc != '%' {
                if ii >= ichars.len() {
                    break;
                }
                if ichars[ii] != fc {
                    break;
                }
                ii += 1;
                fi += 1;
                continue;
            }
            fi += 1;
            if fi < fchars.len() && fchars[fi] == '%' {
                if ii < ichars.len() && ichars[ii] == '%' {
                    ii += 1;
                }
                fi += 1;
                continue;
            }
            let mut long_len = 0usize;
            while fi < fchars.len() && (fchars[fi] == 'l' || fchars[fi] == 'h') {
                long_len += 1;
                fi += 1;
            }
            if fi >= fchars.len() {
                break;
            }
            let conv = fchars[fi];
            fi += 1;
            let Some(&dst) = args.get(argi) else {
                break;
            };
            argi += 1;
            match conv {
                'd' | 'i' | 'u' => {
                    skip_ws(&mut ii);
                    let start = ii;
                    if ii < ichars.len() && (ichars[ii] == '-' || ichars[ii] == '+') {
                        ii += 1;
                    }
                    while ii < ichars.len() && ichars[ii].is_ascii_digit() {
                        ii += 1;
                    }
                    if ii == start || (ii == start + 1 && !ichars[start].is_ascii_digit()) {
                        break;
                    }
                    let text: String = ichars[start..ii].iter().collect();
                    if conv == 'u' {
                        let v: u64 = text.parse().unwrap_or(0);
                        if long_len > 0 {
                            self.memory.write_u64(dst, v).ok();
                        } else {
                            self.memory.write_bytes(dst, &(v as u32).to_le_bytes()).ok();
                        }
                    } else {
                        let v: i64 = text.parse().unwrap_or(0);
                        if long_len > 0 {
                            self.memory.write_u64(dst, v as u64).ok();
                        } else {
                            self.memory.write_bytes(dst, &(v as i32).to_le_bytes()).ok();
                        }
                    }
                    assigned += 1;
                }
                'f' | 'e' | 'g' | 'a' | 'E' | 'G' | 'F' => {
                    skip_ws(&mut ii);
                    let start = ii;
                    while ii < ichars.len()
                        && (ichars[ii].is_ascii_digit()
                            || matches!(ichars[ii], '-' | '+' | '.' | 'e' | 'E'))
                    {
                        ii += 1;
                    }
                    if ii == start {
                        break;
                    }
                    let text: String = ichars[start..ii].iter().collect();
                    let v: f64 = text.parse().unwrap_or(0.0);
                    if long_len > 0 {
                        self.memory.write_u64(dst, v.to_bits()).ok();
                    } else {
                        self.memory.write_bytes(dst, &(v as f32).to_le_bytes()).ok();
                    }
                    assigned += 1;
                }
                's' => {
                    skip_ws(&mut ii);
                    let start = ii;
                    while ii < ichars.len() && !ichars[ii].is_whitespace() {
                        ii += 1;
                    }
                    if ii == start {
                        break;
                    }
                    let text: String = ichars[start..ii].iter().collect();
                    let mut bytes = text.into_bytes();
                    bytes.push(0);
                    self.memory.write_bytes(dst, &bytes).ok();
                    assigned += 1;
                }
                'c' => {
                    if ii >= ichars.len() {
                        break;
                    }
                    let mut buf = [0u8; 4];
                    let s = ichars[ii].encode_utf8(&mut buf);
                    self.memory.write_bytes(dst, s.as_bytes()).ok();
                    ii += 1;
                    assigned += 1;
                }
                _ => break,
            }
        }
        if assigned == 0 && ii >= ichars.len() {
            -1
        } else {
            assigned
        }
    }

    pub fn host_realloc(&mut self, ptr: u64, new_size: u64) -> u64 {
        if ptr == 0 {
            return self.host_malloc(new_size);
        }
        let Some(new_ptr) = self.alloc(new_size.max(16), 8) else {
            return 0;
        };
        let old_size = self.malloc_sizes.get(&ptr).copied().unwrap_or(new_size);
        let copy = old_size.min(new_size) as usize;
        if copy > 0
            && let Ok(bytes) = self.memory.read_bytes(ptr, copy)
        {
            self.memory.write_bytes(new_ptr, &bytes).ok();
        }
        self.malloc_sizes.insert(new_ptr, new_size.max(16));
        new_ptr
    }

    /// `CCRandomGenerateBytes(bytes, count)`: fill with bytes from a
    /// deterministic SplitMix64 stream (guest-visible randomness is
    /// not cryptographic here; the API contract — filled buffer and
    /// success return — is honoured). Returns 0 (kCCSuccess) or
    /// -4300 (kCCParamError) for an unwritable buffer.
    pub fn cc_random_generate_bytes(&mut self, buffer: u64, count: u64) -> u64 {
        // Fill in chunks directly into guest memory so a bogus guest
        // count cannot force a huge host allocation.
        let mut state = self.random_state;
        let mut done: u64 = 0;
        while done < count {
            let chunk_len = (count - done).min(4096) as usize;
            let mut buf = [0u8; 4096];
            for piece in buf[..chunk_len].chunks_mut(8) {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                let rand = z.to_le_bytes();
                piece.copy_from_slice(&rand[..piece.len()]);
            }
            if self
                .memory
                .write_bytes(buffer + done, &buf[..chunk_len])
                .is_err()
            {
                self.random_state = state;
                return (-4300i64) as u64;
            }
            done += chunk_len as u64;
        }
        self.random_state = state;
        0
    }

    /// Host `write(fd, buf, count)`: forwards bytes to the host
    /// process's stdout (fd 1) or stderr (fd 2) and returns the
    /// byte count, or -1 on an unreadable buffer.
    pub fn host_write(&mut self, fd: u64, buffer: u64, count: u64) -> u64 {
        use std::io::Write;
        let Ok(count) = usize::try_from(count) else {
            return u64::MAX;
        };
        let Ok(bytes) = self.memory.read_bytes(buffer, count) else {
            return u64::MAX;
        };
        let written = if fd == 1 {
            let mut out = std::io::stdout().lock();
            out.write_all(&bytes).map(|()| count)
        } else if fd == 2 {
            let mut err = std::io::stderr().lock();
            err.write_all(&bytes).map(|()| count)
        } else {
            Ok(count)
        };
        match written {
            Ok(n) => n as u64,
            Err(_) => u64::MAX,
        }
    }

    /// The main run loop object: allocated once (32-byte CFType-shaped
    /// struct) and returned by both `CFRunLoopGetMain` and
    /// `CFRunLoopGetCurrent` in this single-threaded model.
    pub fn main_runloop(&mut self) -> Option<u64> {
        if let Some(rl) = self.main_runloop {
            return Some(rl);
        }
        let rl = self.alloc(32, 8)?;
        let isa = self.metadata_record(b"CFRunLoop");
        self.memory.write_u64(rl, isa).ok();
        self.memory.write_u64(rl + 8, 3).ok();
        self.main_runloop = Some(rl);
        Some(rl)
    }

    pub fn runloop_add_source(&mut self) -> u64 {
        self.runloop_sources += 1;
        0
    }

    pub fn runloop_remove_source(&mut self) -> u64 {
        self.runloop_sources -= 1;
        0
    }

    pub fn runloop_stop(&mut self) {
        self.runloop_stopped = true;
    }

    pub fn runloop_wake_up(&mut self) {
        self.runloop_wakeups += 1;
    }

    /// Consume the stopped flag: true exactly once after `Stop`.
    pub fn runloop_take_stopped(&mut self) -> bool {
        let stopped = self.runloop_stopped;
        self.runloop_stopped = false;
        stopped
    }

    pub fn runloop_take_wakeup(&mut self) -> bool {
        if self.runloop_wakeups > 0 {
            self.runloop_wakeups -= 1;
            true
        } else {
            false
        }
    }

    /// `String._fromUTF8Repairing(_:)`: validate the byte buffer as
    /// UTF-8, replacing invalid sequences with U+FFFD. Returns
    /// `(word0, word1, repairs_made)`: the repaired text encoded as
    /// a Swift String pair (Swift 6.0.3 `_StringObject` layout).
    pub fn string_from_utf8_repairing(&mut self, ptr: u64, count: u64) -> Option<(u64, u64, u64)> {
        let count = usize::try_from(count).ok()?;
        if count > 1_048_576 {
            return None;
        }
        let bytes = self.memory.read_bytes(ptr, count).ok()?;
        let (repaired, repairs) = repair_utf8(&bytes);
        let text = String::from_utf8_lossy(&repaired).into_owned();
        let (word0, word1) = self.swift_string_pair(&text);
        Some((word0, word1, u64::from(repairs)))
    }

    /// `CGColorCreateDeviceRGB` (and Generic/SRGB variants):
    /// allocate a color object carrying the four components.
    pub fn cgcolor_create(&mut self, r: f64, g: f64, b: f64, a: f64) -> Option<u64> {
        let isa = self.external_class("CGColor")?;
        let object = self.alloc(32, 8)?;
        self.memory.write_u64(object, isa).ok()?;
        self.memory.write_u64(object + 8, 1u64 << 32).ok()?;
        self.cgcolors.insert(object, [r, g, b, a]);
        Some(object)
    }

    pub fn cgcolor_components(&self, object: u64) -> Option<[f64; 4]> {
        self.cgcolors.get(&object).copied()
    }

    pub fn ca_transaction_begin(&mut self) {
        self.ca_transaction_depth += 1;
    }

    pub fn ca_transaction_commit(&mut self) {
        self.ca_transaction_depth = self.ca_transaction_depth.saturating_sub(1);
        if self.ca_transaction_depth == 0 {
            self.ca_dirty = true;
        }
    }

    pub fn ca_transaction_flush(&mut self) {
        self.ca_dirty = true;
    }

    fn ca_node(&mut self, object: u64) -> &mut CaNode {
        self.ca_nodes.entry(object).or_default()
    }

    /// The `CALayer` associated with a view object (allocated once),
    /// mirroring the view's frame/background at creation time.
    pub fn layer_for_view(&mut self, view: u64) -> Option<u64> {
        if let Some(&layer) = self.layer_for_view.get(&view) {
            return Some(layer);
        }
        let class = self.external_class("CALayer")?;
        let layer = self.alloc_object(class)?;
        self.layer_for_view.insert(view, layer);
        self.view_for_layer.insert(layer, view);
        let frame = self
            .ca_nodes
            .get(&view)
            .map(|n| n.frame)
            .unwrap_or([0.0; 4]);
        let bg = self.ca_nodes.get(&view).and_then(|n| n.background_color);
        let node = self.ca_node(layer);
        node.is_layer = true;
        node.frame = frame;
        node.background_color = bg;
        Some(layer)
    }

    fn ca_sync_layer(&mut self, view: u64) {
        if let Some(&layer) = self.layer_for_view.get(&view) {
            let (frame, bg) = match self.ca_nodes.get(&view) {
                Some(n) => (n.frame, n.background_color),
                None => return,
            };
            let node = self.ca_node(layer);
            node.frame = frame;
            if bg.is_some() {
                node.background_color = bg;
            }
        }
    }

    /// Flatten the captured view/layer tree into drawable rects:
    /// roots are nodes never added as a child (layer objects that
    /// belong to a view are skipped — the view draws itself);
    /// frames accumulate parent offsets; opacity multiplies down.
    pub fn ca_take_dirty_snapshot(&mut self) -> bool {
        let dirty = self.ca_dirty;
        self.ca_dirty = false;
        dirty
    }

    pub fn flatten_visible(&mut self) -> Vec<FlatRect> {
        self.ca_dirty = false;
        flatten_nodes(
            &self.ca_nodes,
            &self.cgcolors,
            &self.view_for_layer,
            &self.cgimages,
        )
    }

    /// `CFRunLoopTimerCreate`: a timer object (not yet active until
    /// added to a run loop). Fire date is absolute host time.
    pub fn cf_timer_create(
        &mut self,
        fire_at: f64,
        interval: f64,
        callback: u64,
        info: u64,
    ) -> Option<u64> {
        let object = self.token_object("CFRunLoopTimer", 16)?;
        self.cf_timers.insert(
            object,
            CfTimer {
                fire_at,
                interval,
                callback,
                info,
                active: false,
            },
        );
        Some(object)
    }

    /// Mark a timer active (added to a run loop).
    pub fn cf_timer_activate(&mut self, object: u64) {
        if let Some(t) = self.cf_timers.get_mut(&object) {
            t.active = true;
        }
    }

    /// Earliest due active timer, consuming/rescheduling it.
    /// Zero-callback timers are consumed silently.
    pub fn due_timer(&mut self, now: f64) -> Option<(u64, u64)> {
        loop {
            let due = self
                .cf_timers
                .iter()
                .filter(|(_, t)| t.active && t.fire_at <= now)
                .min_by(|a, b| {
                    a.1.fire_at
                        .partial_cmp(&b.1.fire_at)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(id, _)| *id);
            let id = due?;
            let (callback, info, next) = {
                let t = self.cf_timers.get(&id)?;
                let next = timer_next_fire(t.fire_at, t.interval, now);
                (t.callback, t.info, next)
            };
            match next {
                Some(fire_at) => {
                    if let Some(t) = self.cf_timers.get_mut(&id) {
                        t.fire_at = fire_at;
                    }
                }
                None => {
                    if let Some(t) = self.cf_timers.get_mut(&id) {
                        t.active = false;
                    }
                }
            }
            if callback != 0 {
                return Some((callback, info));
            }
        }
    }

    /// `CADisplayLinkCreateWithTarget(target, selector)`.
    pub fn displaylink_create(&mut self, target: u64, sel_va: u64) -> Option<u64> {
        let sel = self.memory.read_cstring(sel_va).unwrap_or_default();
        let object = self.token_object("CADisplayLink", 16)?;
        self.displaylinks.insert(
            object,
            CfDisplayLink {
                target,
                sel,
                active: false,
                last_tick: self.ca_current_media_time(),
            },
        );
        Some(object)
    }

    pub fn displaylink_set_active(&mut self, object: u64, active: bool) {
        let now = self.ca_current_media_time();
        if let Some(d) = self.displaylinks.get_mut(&object) {
            d.active = active;
            if active {
                d.last_tick = now;
            }
        }
    }

    /// Next due active display link (target, selector, link id),
    /// advancing its tick clock.
    pub fn due_displaylink(&mut self, now: f64) -> Option<(u64, String, u64)> {
        for (id, link) in self.displaylinks.iter_mut() {
            if link.active && displaylink_due(link.last_tick, now) {
                link.last_tick = now;
                if !link.sel.is_empty() {
                    return Some((link.target, link.sel.clone(), *id));
                }
            }
        }
        None
    }

    /// Queue object for `kind`, allocated once per kind for the
    /// main/global singletons and per call for created queues.
    pub fn dispatch_queue(&mut self, kind: DispatchQueueKind) -> Option<u64> {
        match kind {
            DispatchQueueKind::Main => {
                if let Some(q) = self.main_queue {
                    return Some(q);
                }
                let q = self.token_object("OS_dispatch_queue", 16)?;
                self.main_queue = Some(q);
                Some(q)
            }
            DispatchQueueKind::Global => {
                if let Some(q) = self.global_queue {
                    return Some(q);
                }
                let q = self.token_object("OS_dispatch_queue", 16)?;
                self.global_queue = Some(q);
                Some(q)
            }
            DispatchQueueKind::Serial | DispatchQueueKind::Concurrent => {
                self.token_object("OS_dispatch_queue", 16)
            }
        }
    }

    pub fn dispatch_is_main_queue(&self, queue: u64) -> bool {
        self.main_queue == Some(queue)
    }

    /// Invoke pointer of a heap/stack block (the `invoke` field at
    /// offset 16 in the standard block layout).
    pub fn block_invoke(&self, block: u64) -> Option<u64> {
        self.memory.read_u64(block + 16).ok()
    }

    pub fn dispatch_enqueue_main(&mut self, block: u64) {
        self.main_queue_blocks.push_back(block);
    }

    pub fn dispatch_pop_main_block(&mut self) -> Option<u64> {
        self.main_queue_blocks.pop_front()
    }

    pub fn dispatch_after_insert(&mut self, deadline_secs: f64, block: u64) {
        self.after_blocks.push((deadline_secs, block));
    }

    pub fn dispatch_pop_due_after(&mut self, now: f64) -> Option<u64> {
        let pos = self.after_blocks.iter().position(|(d, _)| *d <= now)?;
        Some(self.after_blocks.remove(pos).1)
    }

    /// Monotonic nanoseconds for `dispatch_time`.
    pub fn dispatch_now_ns(&self) -> u64 {
        (self.ca_current_media_time() * 1e9) as u64
    }

    /// `dispatch_queue_create(label, attr)`: concurrent when attr
    /// is the `__dispatch_queue_attr_concurrent` data symbol value.
    pub fn dispatch_queue_create(&mut self, attr: u64) -> Option<u64> {
        let concurrent_addr = self
            .binds
            .iter()
            .find(|(_, b)| b.symbol == "__dispatch_queue_attr_concurrent")
            .map(|(slot, _)| *slot)
            .and_then(|slot| self.bind_load_value(slot))
            .unwrap_or(0);
        let kind = if attr != 0 && attr == concurrent_addr {
            DispatchQueueKind::Concurrent
        } else {
            DispatchQueueKind::Serial
        };
        self.dispatch_queue(kind)
    }

    pub fn main_actor_metadata(&mut self) -> u64 {
        self.metadata_record(b"MainActor")
    }

    /// `Foundation.__DataStorage` class metadata accessor
    /// (`_$s10Foundation13__DataStorageCMa`): fabricated record used
    /// as the isa for guest-allocated Data storage objects.
    pub fn data_storage_metadata(&mut self) -> u64 {
        self.metadata_record(b"__DataStorage")
    }

    /// `__DataStorage.init(length:)` allocating constructor:
    /// modelled storage object {isa, refcount, length, offset=0,
    /// bytes at +32} zero-filled.
    pub fn data_storage_init(&mut self, length: u64) -> u64 {
        let bytes = length.div_ceil(8).saturating_mul(8);
        let Some(base) = self.alloc(32 + bytes, 8) else {
            return 0;
        };
        let isa = self.data_storage_metadata();
        self.memory.write_u64(base, isa).ok();
        self.memory.write_u64(base + 8, 1u64 << 32).ok();
        self.memory.write_u64(base + 16, length).ok();
        self.memory.write_u64(base + 24, 0).ok();
        base
    }

    /// `__DataStorage.bytes` getter: pointer to the byte storage.
    pub fn data_storage_bytes(&self, obj: u64) -> u64 {
        if obj == 0 { 0 } else { obj + 32 }
    }

    /// `__DataStorage.init(bytes:length:copy:deallocator:offset:)`
    /// allocating constructor: copy `length` bytes from `bytes_ptr`
    /// into a fresh modelled storage object.
    pub fn data_storage_init_with_bytes(
        &mut self,
        bytes_ptr: u64,
        length: u64,
        offset: u64,
    ) -> u64 {
        let size = length as usize;
        let bytes = self.memory.read_bytes(bytes_ptr, size).unwrap_or_default();
        let padded = length.div_ceil(8).saturating_mul(8);
        let Some(base) = self.alloc(32 + padded, 8) else {
            return 0;
        };
        let isa = self.data_storage_metadata();
        self.memory.write_u64(base, isa).ok();
        self.memory.write_u64(base + 8, 1u64 << 32).ok();
        self.memory.write_u64(base + 16, length).ok();
        self.memory.write_u64(base + 24, offset).ok();
        self.memory.write_bytes(base + 32, &bytes).ok();
        base
    }

    /// `Data._bridgeToObjectiveC()`: decode the three-word Data
    /// value (word0 = (offset: i32, end: i32), word1 = storage
    /// pointer tagged by form in bits 62..63, word2 = range
    /// reference) and allocate a modelled NSData object
    /// {isa, refcount, bytes*, len}. Inline form (0) unpacks 14
    /// inline bytes with count in word1 bits 48..55; storage form
    /// (1) resolves through the modelled __DataStorage getters.
    pub fn data_bridge_to_objective_c(&mut self, w0: u64, w1: u64) -> Option<u64> {
        let form = w1 >> 62;
        let bytes: Vec<u8> = match form {
            0 => {
                let count = ((w1 >> 48) & 0xFF) as usize;
                if count > 14 {
                    return None;
                }
                let mut b = w0.to_le_bytes().to_vec();
                b.extend_from_slice(&w1.to_le_bytes()[..6]);
                b.truncate(count);
                b
            }
            1 => {
                let storage = w1 & 0x3FFF_FFFF_FFFF_FFFF;
                let offset = w0 as u32 as i32 as i64;
                let end = (w0 >> 32) as u32 as i32 as i64;
                let length = end.checked_sub(offset)?;
                if !(0..=1_048_576).contains(&length) {
                    return None;
                }
                let base = self.data_storage_bytes(storage);
                let storage_offset = self.data_storage_offset(storage) as i64;
                let start = (base as i64 + (offset - storage_offset)) as u64;
                self.memory.read_bytes(start, length as usize).ok()?
            }
            _ => return None,
        };
        let isa = self.external_class("NSData")?;
        let buffer = self.alloc(bytes.len().max(1) as u64, 8)?;
        self.memory.write_bytes(buffer, &bytes).ok()?;
        let object = self.alloc(32, 8)?;
        self.memory.write_u64(object, isa).ok()?;
        self.memory.write_u64(object + 8, 1u64 << 32).ok()?;
        self.memory.write_u64(object + 16, buffer).ok()?;
        self.memory
            .write_u64(object + 24, bytes.len() as u64)
            .ok()?;
        Some(object)
    }

    /// `sel_registerName(name)`: interned selector pointer (a
    /// guest allocation holding the name C string; identical names
    /// return the identical pointer, matching SEL identity).
    pub fn sel_register_name(&mut self, name_ptr: u64) -> u64 {
        let Some(name) = self.memory.read_cstring(name_ptr) else {
            return 0;
        };
        if let Some(&va) = self.selector_cache.get(&name) {
            return va;
        }
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        let Some(va) = self.alloc(bytes.len() as u64, 8) else {
            return 0;
        };
        self.memory.write_bytes(va, &bytes).ok();
        self.selector_cache.insert(name, va);
        va
    }

    /// Modelled NSString object for `text` ({isa, refcount,
    /// bytes*, len}, the same layout `bridge_to_objective_c`
    /// produces).
    pub fn modelled_nsstring(&mut self, text: &str) -> u64 {
        let Some(isa) = self.external_class("NSString") else {
            return 0;
        };
        let bytes = text.as_bytes();
        let Some(buffer) = self.alloc(bytes.len().max(1) as u64, 8) else {
            return 0;
        };
        self.memory.write_bytes(buffer, bytes).ok();
        let Some(object) = self.alloc(32, 8) else {
            return 0;
        };
        self.memory.write_u64(object, isa).ok();
        self.memory.write_u64(object + 8, 1u64 << 32).ok();
        self.memory.write_u64(object + 16, buffer).ok();
        self.memory.write_u64(object + 24, bytes.len() as u64).ok();
        object
    }

    /// Cached UIScreen singleton object.
    pub fn uiscreen(&mut self) -> u64 {
        if let Some(s) = self.uiscreen_singleton {
            return s;
        }
        let Some(cls) = self.external_class("UIScreen") else {
            return 0;
        };
        let obj = self.alloc_object(cls).unwrap_or(0);
        self.uiscreen_singleton = Some(obj);
        obj
    }

    /// Cached UIDevice singleton object.
    pub fn uidevice(&mut self) -> u64 {
        if let Some(s) = self.uidevice_singleton {
            return s;
        }
        let Some(cls) = self.external_class("UIDevice") else {
            return 0;
        };
        let obj = self.alloc_object(cls).unwrap_or(0);
        self.uidevice_singleton = Some(obj);
        obj
    }

    /// Cached UITraitCollection singleton (main-screen traits).
    pub fn trait_collection(&mut self) -> u64 {
        if let Some(s) = self.trait_singleton {
            return s;
        }
        let Some(cls) = self.external_class("UITraitCollection") else {
            return 0;
        };
        let obj = self.alloc_object(cls).unwrap_or(0);
        self.trait_singleton = Some(obj);
        obj
    }

    /// Record the UIApplication + delegate pair at launch so
    /// modelled `delegate`/`windows`/`keyWindow` queries answer.
    pub fn note_uiapplication(&mut self, app: u64, delegate: u64) {
        self.uiapplication_singleton = Some(app);
        self.app_delegate = Some(delegate);
    }

    /// Key window object, if the guest made one key.
    #[allow(dead_code)] // used by tests; lifecycle reads via key_window_root
    pub fn key_window(&self) -> Option<u64> {
        self.key_window
    }

    /// Delegate class recorded for a UISceneConfiguration object
    /// (via `setDelegateClass:` or modelled init), if any.
    pub fn config_delegate_class_of(&self, config: u64) -> u64 {
        self.config_delegate_class
            .get(&config)
            .copied()
            .unwrap_or(0)
    }

    /// Root view controller of the key window, if set.
    pub fn key_window_root(&self) -> Option<u64> {
        self.key_window
            .and_then(|w| self.window_root.get(&w).copied())
    }

    /// `_objc_getClass(name)`: class pointer by name — modelled
    /// external classes first, then guest-defined classes via
    /// their `_OBJC_CLASS_$_<name>` bind slots, then system classes
    /// referenced by any loaded image's binds (fabricated external
    /// class). Unknown names return 0 (Nil), matching dyld.
    pub fn objc_get_class(&mut self, name_ptr: u64) -> u64 {
        let Some(name) = self.memory.read_cstring(name_ptr) else {
            return 0;
        };
        self.objc_class_by_name(&name)
    }

    /// Class pointer by name (see `objc_get_class`).
    pub fn objc_class_by_name(&mut self, name: &str) -> u64 {
        if let Some(&va) = self.external_classes.get(name) {
            return va;
        }
        let symbol = format!("_OBJC_CLASS_$_{name}");
        for (slot, bind) in &self.binds {
            if bind.symbol == symbol {
                if let Some(&va) = self.data_bindings.get(slot) {
                    self.external_classes.insert(name.to_string(), va);
                    return va;
                }
                return self.external_class(name).unwrap_or(0);
            }
        }
        0
    }

    /// `_dyld_image_count()`: number of loaded images (main +
    /// embedded frameworks, in dyld order).
    pub fn dyld_image_count(&self) -> u64 {
        self.dyld_images.len() as u64
    }

    /// `_dyld_get_image_header(i)`: mach_header VA of image `i`, or
    /// 0 when out of range.
    pub fn dyld_image_header(&self, index: u64) -> u64 {
        self.dyld_images
            .get(index as usize)
            .map(|&(base, _, _)| base)
            .unwrap_or(0)
    }

    /// `_dyld_get_image_vmaddr_slide(i)`: slide of image `i`.
    pub fn dyld_image_slide(&self, index: u64) -> u64 {
        self.dyld_images
            .get(index as usize)
            .map(|&(_, slide, _)| slide)
            .unwrap_or(0)
    }

    /// `_dyld_get_image_name(i)`: freshly allocated C string with
    /// image `i`'s modelled path/name, or 0 when out of range.
    pub fn dyld_image_name(&mut self, index: u64) -> u64 {
        let Some((_, _, name)) = self.dyld_images.get(index as usize).cloned() else {
            return 0;
        };
        let mut bytes = name.into_bytes();
        bytes.push(0);
        match self.alloc(bytes.len() as u64, 8) {
            Some(ptr) => {
                self.memory.write_bytes(ptr, &bytes).ok();
                ptr
            }
            None => 0,
        }
    }

    /// `_swift_dynamicCastObjCClass(object, metatype)`: return the
    /// object when its ObjC class is the metatype's class (or a
    /// known mutable subclass of it), else 0.
    pub fn swift_dynamic_cast_objc_class(&mut self, object: u64, metatype: u64) -> u64 {
        if object == 0 || metatype == 0 {
            return 0;
        }
        // Target class name from the metatype.
        let target = self
            .external_classes
            .iter()
            .find(|(_, va)| **va == metatype)
            .map(|(name, _)| name.clone())
            .or_else(|| {
                self.type_metadata_cache
                    .iter()
                    .find(|(_, va)| **va == metatype)
                    .and_then(|(key, _)| {
                        // ObjC type encoding `So<length><name>C`.
                        let s = std::str::from_utf8(key).ok()?;
                        let rest = s.strip_prefix("So")?;
                        let digits: usize = rest.chars().take_while(|c| c.is_ascii_digit()).count();
                        let len: usize = rest[..digits].parse().ok()?;
                        let name = &rest[digits..digits + len];
                        if rest[digits + len..].starts_with('C') {
                            Some(name.to_string())
                        } else {
                            None
                        }
                    })
            })
            .or_else(|| self.class_name(metatype))
            .filter(|n| !n.is_empty() && n.len() <= 128);
        let Some(target) = target else {
            return 0;
        };
        let Some(isa) = self.memory.read_u64(object).ok().filter(|&v| v != 0) else {
            return 0;
        };
        let Some(object_class) = self.class_name(isa) else {
            return 0;
        };
        let mutable_subclass = matches!(
            (target.as_str(), object_class.as_str()),
            ("NSString", "NSMutableString")
                | ("NSData", "NSMutableData")
                | ("NSArray", "NSMutableArray")
                | ("NSDictionary", "NSMutableDictionary")
                | ("NSSet", "NSMutableSet")
                | ("NSNumber", "NSDecimalNumber")
        );
        if object_class == target || mutable_subclass {
            object
        } else {
            0
        }
    }

    /// `_swift_dynamicCastClassUnconditional(object, metatype)`:
    /// like `swift_dynamicCastObjCClass`, but traps on failure in
    /// the real runtime. The modelled runtime cannot prove
    /// failure for classes without hierarchy info, so it returns
    /// the object (the guest's force-cast precondition).
    pub fn swift_dynamic_cast_class_unconditional(&mut self, object: u64, metatype: u64) -> u64 {
        if object == 0 {
            return 0;
        }
        let _ = self.swift_dynamic_cast_objc_class(object, metatype);
        object
    }

    /// Best-effort Assets.car color extraction: find the rendition
    /// record for `name` (48-byte records: name[20], u16 fields,
    /// data offset u32 at +32), then interpret the data at
    /// candidate CAR bases as (colorSpace i32, RGBA doubles) and
    /// validate ranges. Returns None when nothing validates.
    fn car_color_components(&self, name: &str) -> Option<[f64; 4]> {
        let car = &self.assets_car;
        if car.len() < 36 {
            return None;
        }
        let needle = name.as_bytes();
        let mut search = 0usize;
        while let Some(pos) = car[search..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|p| search + p)
        {
            search = pos + 1;
            if pos + 36 > car.len() {
                continue;
            }
            // Record layout: name field padded to 20 bytes, then
            // six u16 fields, then the data offset u32 at +32.
            if car[pos..].iter().take(needle.len() + 1).next_back() != Some(&0) {
                continue;
            }
            let data_off =
                u32::from_le_bytes([car[pos + 32], car[pos + 33], car[pos + 34], car[pos + 35]])
                    as usize;
            for base in [512usize, 0, 4096] {
                let off = base + data_off;
                if off + 36 > car.len() {
                    continue;
                }
                let cs = i32::from_le_bytes([car[off], car[off + 1], car[off + 2], car[off + 3]]);
                if !(0..=32).contains(&cs) {
                    continue;
                }
                let mut vals = [0.0f64; 4];
                let mut ok = true;
                for (i, v) in vals.iter_mut().enumerate() {
                    let b = &car[off + 4 + i * 8..off + 12 + i * 8];
                    *v = f64::from_le_bytes(b.try_into().unwrap_or([0; 8]));
                    if !(0.0..=1.0).contains(v) {
                        ok = false;
                    }
                }
                if ok && vals[3] > 0.0 {
                    return Some(vals);
                }
            }
        }
        None
    }

    /// `UIColor.colorNamed:...`: modelled UIColor object with
    /// components resolved from Assets.car when possible; the
    /// fallback for unresolvable names is a documented
    /// system-service approximation (primary label colors in the
    /// app's dark style), not guest-logic fabrication. Exact
    /// catalog extraction for every rendition is backlog.
    pub fn uicolor_named(&mut self, name: &str) -> u64 {
        let comps = self.car_color_components(name).unwrap_or_else(|| {
            let lower = name.to_ascii_lowercase();
            if lower.contains("background") {
                [0.07, 0.07, 0.09, 1.0]
            } else if lower.contains("primary")
                || lower.contains("label")
                || lower.contains("text")
                || lower.contains("font")
            {
                [1.0, 1.0, 1.0, 1.0]
            } else {
                [0.0, 0.0, 0.0, 1.0]
            }
        });
        let Some(isa) = self.external_class("UIColor") else {
            return 0;
        };
        let Some(object) = self.alloc(48, 8) else {
            return 0;
        };
        self.memory.write_u64(object, isa).ok();
        self.memory.write_u64(object + 8, 1u64 << 32).ok();
        for (i, v) in comps.iter().enumerate() {
            self.memory
                .write_u64(object + 16 + (i as u64) * 8, v.to_bits())
                .ok();
        }
        object
    }

    /// Components stored on a modelled UIColor object.
    pub fn uicolor_components(&self, object: u64) -> [f64; 4] {
        let mut out = [0.0; 4];
        for (i, v) in out.iter_mut().enumerate() {
            *v = f64::from_bits(
                self.memory
                    .read_u64(object + 16 + (i as u64) * 8)
                    .unwrap_or(0),
            );
        }
        out
    }

    /// `_StringGuts.grow(additionalCapacity)`: reallocate the
    /// string's storage to hold `count + additional` code units,
    /// preserving contents and count (Swift 6.0.3 layout at the
    /// inout struct pointer in x20). The new storage uses the
    /// immortal-literal encoding (bytes at masked-address + 32).
    pub fn string_guts_grow(&mut self, struct_ptr: u64, additional: u64) {
        if struct_ptr == 0 {
            return;
        }
        let Ok(w0) = self.memory.read_u64(struct_ptr) else {
            return;
        };
        let Ok(w1) = self.memory.read_u64(struct_ptr + 8) else {
            return;
        };
        let Some(bytes) = self.decode_string_pair(w0, w1) else {
            return;
        };
        let want = bytes.len().saturating_add(additional as usize);
        let Some(ptr) = self.alloc(want.max(1) as u64, 8) else {
            return;
        };
        self.memory.write_bytes(ptr, &bytes).ok();
        let object = 0x8000_0000_0000_0000 | ((ptr - 32) & 0x0FFF_FFFF_FFFF_FFFF);
        // Keep the original countAndFlags word (count unchanged);
        // small strings being grown become heap strings: if the
        // original was small, synthesize countAndFlags from the
        // decoded byte count with tail-allocated immortal flags.
        let new_w0 = if w1 & 0x2000_0000_0000_0000 != 0 {
            let mut flags = 0x1000_0000_0000_0000u64;
            if bytes.is_ascii() {
                flags |= 0xC000_0000_0000_0000;
            }
            bytes.len() as u64 | flags
        } else {
            w0
        };
        self.memory.write_u64(struct_ptr, new_w0).ok();
        self.memory.write_u64(struct_ptr + 8, object).ok();
    }

    /// `String.append(_:)`: append `other` (register pair) to the
    /// inout String struct at `struct_ptr`, rewriting it with
    /// `swift_string_pair` encoding.
    pub fn string_append(&mut self, struct_ptr: u64, ow0: u64, ow1: u64) {
        if struct_ptr == 0 {
            return;
        }
        let (Ok(w0), Ok(w1), Some(other)) = (
            self.memory.read_u64(struct_ptr),
            self.memory.read_u64(struct_ptr + 8),
            self.decode_string_pair(ow0, ow1),
        ) else {
            return;
        };
        let Some(cur) = self.decode_string_pair(w0, w1) else {
            return;
        };
        let mut combined = cur;
        combined.extend_from_slice(&other);
        let text = String::from_utf8_lossy(&combined).into_owned();
        let (nw0, nw1) = self.swift_string_pair(&text);
        self.memory.write_u64(struct_ptr, nw0).ok();
        self.memory.write_u64(struct_ptr + 8, nw1).ok();
    }

    /// `_swift_getObjectType(object)`: dynamic type metadata of a
    /// heap object (its isa word in this model, where modelled
    /// class/metadata pointers occupy the isa slot).
    pub fn swift_get_object_type(&self, object: u64) -> u64 {
        if object == 0 {
            0
        } else {
            self.memory.read_u64(object).unwrap_or(0)
        }
    }

    /// `_sel_getName(sel)`: the selector's name C string (our SEL
    /// representation is the name allocation itself).
    pub fn sel_get_name(&self, sel: u64) -> u64 {
        if sel != 0 && self.memory.read_cstring(sel).is_some() {
            sel
        } else {
            0
        }
    }

    /// `Data._unconditionallyBridgeFromObjectiveC(_:)`: wrap a
    /// modelled NSData object's bytes in a Data value (storage
    /// form): word0 = (0 offset | length<<32), word1 = storage
    /// pointer tagged with form 1 in bits 62..63, word2 = 0.
    pub fn data_unconditionally_bridge(&mut self, nsdata: u64) -> (u64, u64, u64) {
        if nsdata == 0 {
            return (0, 0, 0);
        }
        let bytes_ptr = self.memory.read_u64(nsdata + 16).unwrap_or(0);
        let length = self.memory.read_u64(nsdata + 24).unwrap_or(0);
        let storage = self.data_storage_init_with_bytes(bytes_ptr, length, 0);
        let word0 = length << 32;
        let word1 = storage | (1u64 << 62);
        (word0, word1, 0)
    }

    /// `__DataStorage.length` getter: byte count of the storage.
    pub fn data_storage_length(&self, obj: u64) -> u64 {
        if obj == 0 {
            0
        } else {
            self.memory.read_u64(obj + 16).unwrap_or(0)
        }
    }

    /// `__DataStorage.offset` getter: byte offset into the storage
    /// allocation (0 for whole-allocation storages).
    pub fn data_storage_offset(&self, obj: u64) -> u64 {
        if obj == 0 {
            0
        } else {
            self.memory.read_u64(obj + 24).unwrap_or(0)
        }
    }

    pub fn is_main_actor(&self, object: u64) -> bool {
        self.main_actor_singleton == Some(object) && object != 0
    }

    /// The shared `MainActor` executor singleton.
    pub fn main_actor(&mut self) -> Option<u64> {
        if let Some(a) = self.main_actor_singleton {
            return Some(a);
        }
        let object = self.token_object("MainActor", 16)?;
        self.main_actor_singleton = Some(object);
        Some(object)
    }

    /// Elapsed host time in seconds (`CACurrentMediaTime`), plus
    /// any virtual advance applied while the run loop was idle.
    pub fn ca_current_media_time(&self) -> f64 {
        self.start_instant.elapsed().as_secs_f64() + self.media_time_offset
    }

    /// Earliest future due time among active CF timers and
    /// dispatch_after main-queue blocks, if any.
    pub fn next_due_media_time(&self) -> Option<f64> {
        let timer = self
            .cf_timers
            .values()
            .filter(|t| t.active)
            .map(|t| t.fire_at)
            .reduce(f64::min);
        let after = self.after_blocks.iter().map(|(d, _)| *d).reduce(f64::min);
        match (timer, after) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Advance the virtual media clock to at least `to` seconds.
    pub fn advance_media_clock(&mut self, to: f64) {
        let elapsed = self.start_instant.elapsed().as_secs_f64();
        if to > elapsed + self.media_time_offset {
            self.media_time_offset = to - elapsed;
        }
    }

    /// Host monotonic time in nanoseconds since load; backs both
    /// `mach_absolute_time` (timebase numer=denom=1 in this model) and
    /// `mach_continuous_time` (continuous clock, nanoseconds).
    pub fn mach_time_ns(&self) -> u64 {
        (self.ca_current_media_time() * 1e9) as u64
    }

    /// Wall-clock time since the Unix epoch as (seconds, nanoseconds).
    pub fn wall_clock(&self) -> (i64, u64) {
        match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos() as u64),
            Err(_) => (0, 0),
        }
    }

    /// `gettimeofday(tv, tz)`: write {sec, usec} (and a zero timezone
    /// record when `tz != 0`); returns 0.
    pub fn write_timeval(&mut self, tv: u64, tz: u64) -> u64 {
        let (sec, nsec) = self.wall_clock();
        if tv != 0 {
            self.memory.write_u64(tv, sec as u64).ok();
            self.memory
                .write_bytes(tv + 8, &((nsec / 1000) as u32).to_le_bytes())
                .ok();
        }
        if tz != 0 {
            self.memory.write_bytes(tz, &[0u8; 8]).ok();
        }
        0
    }

    /// `clock_gettime(clk, tp)`: write {sec, nsec}; returns 0, or -1
    /// (as u64::MAX, errno EINVAL) for an unknown clock id.
    /// Darwin `clockid_t` enum (Libc `sys/_time.h`): REALTIME=0,
    /// MONOTONIC_RAW=4, MONOTONIC_RAW_APPROX=5, MONOTONIC=6,
    /// UPTIME_RAW=8, UPTIME_RAW_APPROX=9, PROCESS_CPUTIME_ID=12,
    /// THREAD_CPUTIME_ID=16. REALTIME is wall time; the monotonic
    /// family uses the load-relative monotonic clock (CPU-time
    /// clocks approximate with the same elapsed base in this
    /// single-threaded model).
    pub fn write_timespec(&mut self, clk: u64, tp: u64) -> u64 {
        if tp == 0 {
            return u64::MAX;
        }
        let (sec, nsec): (i64, u64) = match clk {
            0 => self.wall_clock(),
            4 | 5 | 6 | 8 | 9 | 12 | 16 => {
                let ns = self.mach_time_ns();
                ((ns / 1_000_000_000) as i64, ns % 1_000_000_000)
            }
            _ => {
                let cell = self.errno_ptr();
                self.memory.write_u64(cell, 22).ok(); // EINVAL
                return u64::MAX;
            }
        };
        self.memory.write_u64(tp, sec as u64).ok();
        self.memory.write_u64(tp + 8, nsec).ok();
        0
    }

    /// Sleep the host thread for a guest-requested duration
    /// (`nanosleep`/`usleep` in the single-threaded model).
    pub fn guest_sleep_ns(ns: u64) {
        if ns > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(ns));
        }
    }

    /// `__cxa_guard_acquire` (single-threaded): returns 1 (marking the
    /// guard in-progress by setting its low byte) when initialization
    /// must run, 0 when already initialized or in progress.
    pub fn cxa_guard_acquire(&mut self, guard: u64) -> u64 {
        if self.memory.read_u64(guard).unwrap_or(1) != 0 {
            0
        } else {
            self.memory.write_u64(guard, 1).ok();
            1
        }
    }

    /// `__cxa_guard_release`: mark the guard initialized.
    pub fn cxa_guard_release(&mut self, guard: u64) {
        self.memory.write_u64(guard, 1).ok();
    }

    /// `__cxa_guard_abort`: reset the guard for a later retry.
    pub fn cxa_guard_abort(&mut self, guard: u64) {
        self.memory.write_u64(guard, 0).ok();
    }

    /// Mach `semaphore_create(task, out, policy, value)`: allocate a
    /// port id with the given initial count, store it at `out`,
    /// return KERN_SUCCESS (0).
    pub fn semaphore_create(&mut self, out: u64, value: u64) -> u64 {
        let id = self.next_semaphore;
        self.next_semaphore = self.next_semaphore.wrapping_add(1).max(1);
        self.semaphores.insert(id, value as i64);
        if out != 0 {
            self.memory.write_bytes(out, &id.to_le_bytes()).ok();
        }
        0
    }

    /// `semaphore_signal`: increment the count.
    pub fn semaphore_signal(&mut self, sem: u64) -> u64 {
        if let Some(c) = self.semaphores.get_mut(&(sem as u32)) {
            *c += 1;
        }
        0
    }

    /// `semaphore_signal_all`: wake every waiter (count bump in the
    /// single-threaded model, where waits never block).
    pub fn semaphore_signal_all(&mut self, sem: u64) -> u64 {
        if let Some(c) = self.semaphores.get_mut(&(sem as u32)) {
            *c += 1024;
        }
        0
    }

    /// `semaphore_wait`: decrement when positive; in the
    /// single-threaded model a zero count returns success without
    /// blocking (no other guest thread exists to signal, the same
    /// documented deviation as the pthread mutex no-ops).
    pub fn semaphore_wait(&mut self, sem: u64) -> u64 {
        if let Some(c) = self.semaphores.get_mut(&(sem as u32))
            && *c > 0
        {
            *c -= 1;
        }
        0
    }

    /// `dispatch_semaphore_create(value)`: GCD semaphore with
    /// the given initial count (may be negative).
    pub fn dispatch_semaphore_create(&mut self, value: i64) -> u64 {
        let Some(object) = self.token_object("dispatch_semaphore", 32) else {
            return 0;
        };
        self.dispatch_semaphores.insert(object, value);
        object
    }

    /// `dispatch_semaphore_signal`: hand the token to a blocked
    /// waiter when one exists (count unchanged, returns 1);
    /// otherwise increment the count (returns 0), per GCD.
    pub fn dispatch_semaphore_signal(&mut self, sem: u64) -> u64 {
        let key = BlockKey::DispatchSemaphore(sem);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                self.clear_blocked(h);
                self.resume_codes.insert(h, 0);
                return 1;
            }
        }
        if let Some(c) = self.dispatch_semaphores.get_mut(&sem) {
            *c += 1;
        }
        0
    }

    /// `dispatch_semaphore_wait(sem, timeout)`: decrement and
    /// return 0 when positive. Timeout 0 (DISPATCH_TIME_NOW) or
    /// a finite timeout with no other runnable thread returns
    /// 1 (timed out) immediately; otherwise blocks (backend
    /// suspends via pending_block). DISPATCH_TIME_FOREVER is
    /// u64::MAX.
    pub fn dispatch_semaphore_wait2(&mut self, sem: u64, timeout: u64) -> BlockOutcome {
        let me = self.current_thread;
        let count = self.dispatch_semaphores.entry(sem).or_insert(0);
        if *count > 0 {
            *count -= 1;
            return BlockOutcome::Done(0);
        }
        if timeout == 0 {
            return BlockOutcome::Done(1);
        }
        let finite = timeout != u64::MAX;
        if finite && !self.thread_any_runnable_excluding(me) {
            return BlockOutcome::Done(1);
        }
        let key = BlockKey::DispatchSemaphore(sem);
        self.set_blocked(me, key, None, finite);
        BlockOutcome::Blocked
    }

    /// `pthread_attr_setdetachstate(attr, state)`: remember the
    /// detach state for later `pthread_create` calls.
    pub fn pthread_attr_setdetachstate(&mut self, attr: u64, state: u64) -> u64 {
        self.attr_detach.insert(attr, state);
        0
    }

    /// Stored detach state for an attr object (0 = joinable).
    pub fn pthread_attr_getdetachstate_value(&self, attr: u64) -> u64 {
        self.attr_detach.get(&attr).copied().unwrap_or(0)
    }

    /// `semaphore_destroy`: drop the semaphore.
    pub fn semaphore_destroy(&mut self, sem: u64) -> u64 {
        self.semaphores.remove(&(sem as u32));
        0
    }

    /// Swift `Array._bridgeToObjectiveC()` -> `NSArray`: snapshot the
    /// modelled _ArrayBuffer elements (count at +16, elements at +32;
    /// guest-bridged buffers carry the count at +24 with an owner
    /// pointer at +16) into a token NSArray object.
    pub fn array_bridge_to_nsarray(&mut self, buffer: u64) -> Option<u64> {
        if buffer == 0 {
            return None;
        }
        let at16 = self.memory.read_u64(buffer + 16).unwrap_or(0);
        let at24 = self.memory.read_u64(buffer + 24).unwrap_or(0);
        let count = if at16 > 0x10_0000 && at24 <= 0x10_0000 {
            at24
        } else {
            at16
        }
        .min(1 << 20) as usize;
        let mut elems = Vec::with_capacity(count);
        for i in 0..count {
            elems.push(
                self.memory
                    .read_u64(buffer + 32 + (i as u64) * 8)
                    .unwrap_or(0),
            );
        }
        let object = self.token_object("NSArray", 16)?;
        self.nsarray_store.insert(object, elems);
        Some(object)
    }

    /// Allocate a token object of the given external class, used as
    /// the identity for CF/CG objects whose state lives host-side.
    fn token_object(&mut self, class_name: &str, size: u64) -> Option<u64> {
        let isa = self.external_class(class_name)?;
        let object = self.alloc(size.max(16), 8)?;
        self.memory.write_u64(object, isa).ok()?;
        self.memory.write_u64(object + 8, 1u64 << 32).ok();
        Some(object)
    }

    pub fn cfdata_create(&mut self, bytes_ptr: u64, len: u64) -> Option<u64> {
        let len = usize::try_from(len).ok()?;
        if len > 16 * 1024 * 1024 {
            return None;
        }
        let bytes = self.memory.read_bytes(bytes_ptr, len).ok()?;
        let object = self.token_object("CFData", 16)?;
        self.cfdata_store.insert(object, bytes);
        Some(object)
    }

    pub fn cfdata_bytes(&self, object: u64) -> Option<&Vec<u8>> {
        self.cfdata_store.get(&object)
    }

    pub fn cfstring_create_with_cstring(&mut self, cstr_ptr: u64) -> Option<u64> {
        let text = self.memory.read_cstring(cstr_ptr)?;
        let object = self.token_object("CFString", 16)?;
        self.cfstring_store.insert(object, text);
        Some(object)
    }

    pub fn cfstring_text(&self, object: u64) -> Option<&str> {
        self.cfstring_store.get(&object).map(String::as_str)
    }

    /// Stable guest pointer to a copy of a CFData's bytes.
    pub fn cfdata_get_byte_ptr(&mut self, object: u64) -> Option<u64> {
        let bytes = self.cfdata_store.get(&object)?.clone();
        let ptr = self.alloc(bytes.len().max(1) as u64, 8)?;
        self.memory.write_bytes(ptr, &bytes).ok()?;
        Some(ptr)
    }

    pub fn cg_provider_create_with_data(&mut self, data_ptr: u64, len: u64) -> Option<u64> {
        let len = usize::try_from(len).ok()?;
        if len > 64 * 1024 * 1024 {
            return None;
        }
        let bytes = self.memory.read_bytes(data_ptr, len).ok()?;
        let object = self.token_object("CGDataProvider", 16)?;
        self.cgproviders.insert(object, bytes);
        Some(object)
    }

    pub fn cg_provider_create_with_cfdata(&mut self, cfdata: u64) -> Option<u64> {
        let bytes = self.cfdata_store.get(&cfdata)?.clone();
        let object = self.token_object("CGDataProvider", 16)?;
        self.cgproviders.insert(object, bytes);
        Some(object)
    }

    /// `CGDataProviderCopyData`: a fresh CFData holding the bytes.
    pub fn cg_provider_copy_cfdata(&mut self, provider: u64) -> Option<u64> {
        let bytes = self.cgproviders.get(&provider)?.clone();
        let object = self.token_object("CFData", 16)?;
        self.cfdata_store.insert(object, bytes);
        Some(object)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cgimage_create(
        &mut self,
        width: u64,
        height: u64,
        bpc: u64,
        bytes_per_row: u64,
        spp: u64,
        provider: u64,
    ) -> Option<u64> {
        let object = self.token_object("CGImage", 16)?;
        self.cgimages.insert(
            object,
            CgImage {
                width,
                height,
                bits_per_component: bpc,
                bits_per_pixel: bpc.saturating_mul(spp),
                bytes_per_row,
                ops: Vec::new(),
            },
        );
        let _ = provider;
        Some(object)
    }

    pub fn cgimage_create_with_rect(&mut self, image: u64, rect: [f64; 4]) -> Option<u64> {
        let (ops, bpc, bpp, bpr) = {
            let src = self.cgimages.get(&image)?;
            (
                src.ops.clone(),
                src.bits_per_component,
                src.bits_per_pixel,
                src.bytes_per_row,
            )
        };
        let object = self.token_object("CGImage", 16)?;
        self.cgimages.insert(
            object,
            CgImage {
                width: rect[2].max(0.0) as u64,
                height: rect[3].max(0.0) as u64,
                bits_per_component: bpc,
                bits_per_pixel: bpp,
                bytes_per_row: bpr,
                ops,
            },
        );
        Some(object)
    }

    pub fn cgimage(&self, object: u64) -> Option<&CgImage> {
        self.cgimages.get(&object)
    }

    pub fn bitmap_context_create(&mut self, width: u64, height: u64) -> Option<u64> {
        let object = self.token_object("CGContext", 16)?;
        self.cgcontexts.insert(
            object,
            CgContext {
                width,
                height,
                fill: [0.0, 0.0, 0.0, 1.0],
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                ops: Vec::new(),
                gstate_stack: Vec::new(),
            },
        );
        Some(object)
    }

    pub fn bitmap_context_create_image(&mut self, ctx: u64) -> Option<u64> {
        let (w, h, ops) = {
            let c = self.cgcontexts.get(&ctx)?;
            (c.width, c.height, c.ops.clone())
        };
        let object = self.token_object("CGImage", 16)?;
        self.cgimages.insert(
            object,
            CgImage {
                width: w,
                height: h,
                bits_per_component: 8,
                bits_per_pixel: 32,
                bytes_per_row: w.saturating_mul(4),
                ops,
            },
        );
        Some(object)
    }

    fn ctx_transform_rect(&self, ctx: u64, rect: [f64; 4]) -> Option<[f64; 4]> {
        let t = self.cgcontexts.get(&ctx)?.transform;
        Some(transform_rect(rect, &t))
    }

    pub fn cg_context_set_fill_color(&mut self, ctx: u64, rgba: [f64; 4]) {
        if let Some(c) = self.cgcontexts.get_mut(&ctx) {
            c.fill = rgba;
        }
    }

    pub fn cg_context_fill_rect(&mut self, ctx: u64, rect: [f64; 4]) {
        let (rect, fill) = match (
            self.ctx_transform_rect(ctx, rect),
            self.cgcontexts.get(&ctx),
        ) {
            (Some(r), Some(c)) => (r, c.fill),
            _ => return,
        };
        if let Some(c) = self.cgcontexts.get_mut(&ctx) {
            c.ops.push(DrawOp::Fill { rect, rgba: fill });
        }
        self.ca_dirty = true;
    }

    pub fn cg_context_clear_rect(&mut self, ctx: u64, rect: [f64; 4]) {
        let Some(rect) = self.ctx_transform_rect(ctx, rect) else {
            return;
        };
        if let Some(c) = self.cgcontexts.get_mut(&ctx) {
            c.ops.push(DrawOp::Clear { rect });
        }
        self.ca_dirty = true;
    }

    pub fn cg_context_draw_image(&mut self, ctx: u64, rect: [f64; 4], image: u64) {
        let Some(rect) = self.ctx_transform_rect(ctx, rect) else {
            return;
        };
        if let Some(c) = self.cgcontexts.get_mut(&ctx) {
            c.ops.push(DrawOp::Image { rect, image });
        }
        self.ca_dirty = true;
    }

    pub fn cg_context_save_gstate(&mut self, ctx: u64) {
        if let Some(c) = self.cgcontexts.get_mut(&ctx) {
            c.gstate_stack.push((c.fill, c.transform));
        }
    }

    pub fn cg_context_restore_gstate(&mut self, ctx: u64) {
        if let Some(c) = self.cgcontexts.get_mut(&ctx)
            && let Some((fill, transform)) = c.gstate_stack.pop()
        {
            c.fill = fill;
            c.transform = transform;
        }
    }

    pub fn cg_context_concat_transform(&mut self, ctx: u64, m: [f64; 6]) {
        if let Some(c) = self.cgcontexts.get_mut(&ctx) {
            c.transform = affine_concat(&c.transform, &m);
        }
    }

    pub fn ct_font_create(&mut self, name_obj: u64, size: f64) -> Option<u64> {
        let name = self
            .cfstring_store
            .get(&name_obj)
            .cloned()
            .unwrap_or_default();
        let kind = crate::font::FontKind::from_name(&name);
        let object = self.token_object("CTFont", 16)?;
        self.ct_fonts.insert(object, (kind, size));
        Some(object)
    }

    pub fn cf_dictionary_create(&mut self) -> Option<u64> {
        let object = self.token_object("CFDictionary", 16)?;
        self.cf_dictionaries.insert(object, BTreeMap::new());
        Some(object)
    }

    pub fn cf_dictionary_set(&mut self, dict: u64, key: u64, value: u64) {
        if let Some(d) = self.cf_dictionaries.get_mut(&dict) {
            d.insert(key, value);
        }
    }

    pub fn cf_attributed_string_create(&mut self, string_obj: u64, attrs: u64) -> Option<u64> {
        let text = self.cfstring_store.get(&string_obj)?.clone();
        // Resolve font (kind+size) from the attributes dictionary:
        // any value that is a known CTFont supplies both.
        let mut found = (crate::font::FontKind::SfPro, 0.0f64);
        if let Some(dict) = self.cf_dictionaries.get(&attrs) {
            for value in dict.values() {
                if let Some(f) = self.ct_fonts.get(value) {
                    found = *f;
                    break;
                }
            }
        }
        let object = self.token_object("CFAttributedString", 16)?;
        self.ct_attrstrings.insert(object, (text, found.0, found.1));
        Some(object)
    }

    pub fn ct_line_create(&mut self, attr_string: u64) -> Option<u64> {
        if !self.ct_attrstrings.contains_key(&attr_string) {
            return None;
        }
        let object = self.token_object("CTLine", 16)?;
        self.ct_lines.insert(object, attr_string);
        Some(object)
    }

    pub fn ct_line_draw(&mut self, line: u64, ctx: u64) {
        let attr = match self.ct_lines.get(&line) {
            Some(a) => *a,
            None => return,
        };
        let (text, font, size) = match self.ct_attrstrings.get(&attr) {
            Some(v) => v.clone(),
            None => return,
        };
        let Some(c) = self.cgcontexts.get_mut(&ctx) else {
            return;
        };
        let (x, y) = (c.transform[4], c.transform[5]);
        let rgba = c.fill;
        c.ops.push(DrawOp::Text {
            text,
            size: if size > 0.0 { size } else { 12.0 },
            rgba,
            x,
            y,
            font,
        });
        self.ca_dirty = true;
    }

    fn make_uifont(&mut self, class_va: u64, kind: crate::font::FontKind, size: f64) -> u64 {
        match self.alloc_object(class_va) {
            Some(object) => {
                self.uifonts.insert(object, (kind, size));
                object
            }
            None => 0,
        }
    }

    /// Text of a CFString/NSString object (cfstring store first,
    /// then the canonical NSString layout {isa, refcount, bytes*, len}).
    pub fn string_object_text(&self, object: u64) -> String {
        if let Some(s) = self.cfstring_store.get(&object) {
            return s.clone();
        }
        let Ok(buf) = self.memory.read_u64(object + 16) else {
            return String::new();
        };
        let Ok(len) = self.memory.read_u64(object + 24) else {
            return String::new();
        };
        let Ok(len) = usize::try_from(len) else {
            return String::new();
        };
        match self.memory.read_bytes(buf, len) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)] // register-file shaped ObjC call
    pub fn objc_msg_send(
        &mut self,
        receiver: u64,
        selector_va: u64,
        is_super: bool,
        fp_args: [f64; 4],
        sret: u64,
        arg2: u64,
        arg3: u64,
        arg4: u64,
        arg5: u64,
    ) -> u64 {
        let Some(selector) = self.memory.read_cstring(selector_va) else {
            return 0;
        };
        if selector.is_empty() {
            return 0;
        }
        let receiver = if is_super {
            self.memory.read_u64(receiver).unwrap_or(0)
        } else {
            receiver
        };
        if receiver == 0 {
            return 0;
        }
        match selector.as_str() {
            "count" if self.nsarray_store.contains_key(&receiver) => {
                self.nsarray_store[&receiver].len() as u64
            }
            "length" if self.class_name(receiver).as_deref() == Some("NSData") => {
                self.memory.read_u64(receiver + 24).unwrap_or(0)
            }
            "bytes" if self.class_name(receiver).as_deref() == Some("NSData") => {
                self.memory.read_u64(receiver + 16).unwrap_or(0)
            }
            "initWithData:" if self.class_name(receiver).as_deref() == Some("NSData") => {
                // NSData initWithData:: copy bytes+length from the
                // argument modelled NSData ({isa, refcount, bytes*,
                // len} layout) into this fresh instance.
                if arg2 != 0 {
                    let len = self.memory.read_u64(arg2 + 24).unwrap_or(0);
                    let src = self.memory.read_u64(arg2 + 16).unwrap_or(0);
                    if len <= 1_048_576
                        && src != 0
                        && let Ok(bytes) = self.memory.read_bytes(src, len as usize)
                        && let Some(buffer) = self.alloc(len.max(1), 8)
                    {
                        self.memory.write_bytes(buffer, &bytes).ok();
                        self.memory.write_u64(receiver + 16, buffer).ok();
                        self.memory.write_u64(receiver + 24, len).ok();
                    }
                }
                receiver
            }
            "initWithBytes:length:encoding:" | "initWithBytes:length:" => {
                // NSString initWithBytes (UTF-8 encoding 4): copy the
                // bytes into modelled storage and return self.
                let len = arg3 as usize;
                if len <= 1_048_576
                    && let Ok(bytes) = self.memory.read_bytes(arg2, len)
                    && let Some(buffer) = self.alloc(len.max(1) as u64, 8)
                {
                    self.memory.write_bytes(buffer, &bytes).ok();
                    self.memory.write_u64(receiver + 16, buffer).ok();
                    self.memory.write_u64(receiver + 24, len as u64).ok();
                }
                receiver
            }
            "objectAtIndex:" if self.nsarray_store.contains_key(&receiver) => self.nsarray_store
                [&receiver]
                .get(arg2 as usize)
                .copied()
                .unwrap_or(0),
            "firstObject" if self.nsarray_store.contains_key(&receiver) => {
                self.nsarray_store[&receiver].first().copied().unwrap_or(0)
            }
            "lastObject" if self.nsarray_store.contains_key(&receiver) => {
                self.nsarray_store[&receiver].last().copied().unwrap_or(0)
            }
            "operatingSystemVersion" if self.processinfo_singleton == Some(receiver) => {
                // NSOperatingSystemVersion {major, minor, patch} via
                // the sret pointer, from the device profile.
                let (major, minor, patch) = self.profile.os_version;
                if sret != 0 {
                    self.memory.write_u64(sret, major).ok();
                    self.memory.write_u64(sret + 8, minor).ok();
                    self.memory.write_u64(sret + 16, patch).ok();
                }
                sret
            }
            "operatingSystemVersionString" if self.processinfo_singleton == Some(receiver) => {
                let text = format!(
                    "Version {} (Build {})",
                    self.profile.os_version_string(),
                    self.profile.os_build
                );
                self.modelled_nsstring(&text)
            }
            "processInfo" if self.class_name(receiver).as_deref() == Some("NSProcessInfo") => {
                if self.processinfo_singleton.is_none() {
                    self.processinfo_singleton = self.token_object("NSProcessInfo", 16);
                }
                self.processinfo_singleton.unwrap_or(0)
            }
            "alloc" => self.alloc_object(receiver).unwrap_or(0),
            "init" | "retain" | "autorelease" => receiver,
            "release" => 0,
            "class" => self.memory.read_u64(receiver).unwrap_or(0),
            "stringForKey:" | "objectForKey:" | "arrayForKey:" | "dictionaryForKey:"
                if self.user_defaults_singleton == Some(receiver) =>
            {
                // No defaults have been written to the store yet.
                0
            }
            "boolForKey:" | "integerForKey:" | "doubleForKey:" | "floatForKey:"
                if self.user_defaults_singleton == Some(receiver) =>
            {
                0
            }
            "standardUserDefaults"
                if self.class_name(receiver).as_deref() == Some("NSUserDefaults") =>
            {
                if let Some(singleton) = self.user_defaults_singleton {
                    singleton
                } else {
                    match self.alloc_object(receiver) {
                        Some(object) => {
                            self.user_defaults_singleton = Some(object);
                            object
                        }
                        None => 0,
                    }
                }
            }
            "systemFontOfSize:" | "boldSystemFontOfSize:" | "italicSystemFontOfSize:"
                if self.class_name(receiver).as_deref() == Some("UIFont") =>
            {
                self.make_uifont(receiver, crate::font::FontKind::SfPro, fp_args[0])
            }
            "monospacedSystemFontOfSize:weight:"
                if self.class_name(receiver).as_deref() == Some("UIFont") =>
            {
                self.make_uifont(receiver, crate::font::FontKind::SfMono, fp_args[0])
            }
            "fontWithName:size:" if self.class_name(receiver).as_deref() == Some("UIFont") => {
                let name = self.string_object_text(arg2);
                let kind = crate::font::FontKind::from_name(&name);
                self.make_uifont(receiver, kind, fp_args[0])
            }
            "pointSize" => self
                .uifonts
                .get(&receiver)
                .map(|(_, size)| size.to_bits())
                .unwrap_or(0),
            "layer" => self.layer_for_view(receiver).unwrap_or(0),
            "setFrame:" => {
                self.ca_node(receiver).frame = fp_args;
                self.ca_sync_layer(receiver);
                receiver
            }
            "setBounds:" => {
                let node = self.ca_node(receiver);
                node.frame[2] = fp_args[2];
                node.frame[3] = fp_args[3];
                self.ca_sync_layer(receiver);
                receiver
            }
            "setPosition:" => {
                let node = self.ca_node(receiver);
                node.frame[0] = fp_args[0];
                node.frame[1] = fp_args[1];
                self.ca_sync_layer(receiver);
                receiver
            }
            "setBackgroundColor:" => {
                self.ca_node(receiver).background_color = Some(arg2);
                self.ca_sync_layer(receiver);
                receiver
            }
            "setBorderColor:" => {
                self.ca_node(receiver).border_color = Some(arg2);
                receiver
            }
            "setBorderWidth:" => {
                self.ca_node(receiver).border_width = fp_args[0];
                receiver
            }
            "setContents:" => {
                self.ca_node(receiver).contents = Some(arg2);
                receiver
            }
            "setOpacity:" => {
                self.ca_node(receiver).opacity = fp_args[0];
                receiver
            }
            "setCornerRadius:" => {
                self.ca_node(receiver).corner_radius = fp_args[0];
                receiver
            }
            "setHidden:" => {
                self.ca_node(receiver).hidden = arg2 & 1 != 0;
                receiver
            }
            "setNeedsDisplay" | "setNeedsDisplayInRect:" => {
                self.ca_dirty = true;
                receiver
            }
            "addSublayer:"
            | "addSubview:"
            | "insertSublayer:atIndex:"
            | "insertSubview:atIndex:" => {
                let child = arg2;
                if child != 0 {
                    self.ca_node(child).parent = Some(receiver);
                    let siblings = &mut self.ca_node(receiver).children;
                    if !siblings.contains(&child) {
                        siblings.push(child);
                    }
                }
                receiver
            }
            "removeFromSuperview" | "removeFromSuperlayer" => {
                let parent = self.ca_node(receiver).parent.take();
                if let Some(p) = parent {
                    self.ca_node(p).children.retain(|c| *c != receiver);
                }
                receiver
            }
            "addToRunLoop:forMode:" => {
                self.displaylink_set_active(receiver, true);
                receiver
            }
            "start" => {
                self.displaylink_set_active(receiver, true);
                receiver
            }
            "stop" => {
                self.displaylink_set_active(receiver, false);
                receiver
            }
            "setPaused:" => {
                self.displaylink_set_active(receiver, arg2 & 1 == 0);
                receiver
            }
            "colorNamed:inBundle:compatibleWithTraitCollection:" | "colorNamed:"
                if self.class_name(receiver).as_deref() == Some("UIColor") =>
            {
                let name = self.string_object_text(arg2);
                self.uicolor_named(&name)
            }
            "getRed:green:blue:alpha:" => {
                let comps = self.uicolor_components(receiver);
                for (ptr, v) in [
                    (arg2, comps[0]),
                    (arg3, comps[1]),
                    (arg4, comps[2]),
                    (arg5, comps[3]),
                ] {
                    if ptr != 0 {
                        self.memory.write_u64(ptr, v.to_bits()).ok();
                    }
                }
                1
            }
            "CGColor" if self.class_name(receiver).as_deref() == Some("UIColor") => {
                let c = self.uicolor_components(receiver);
                self.cgcolor_create(c[0], c[1], c[2], c[3]).unwrap_or(0)
            }
            "mainScreen" if self.class_name(receiver).as_deref() == Some("UIScreen") => {
                self.uiscreen()
            }
            "bounds" if self.uiscreen_singleton == Some(receiver) => {
                if sret == 0 {
                    0
                } else {
                    let b = self.profile.bounds_points();
                    for (i, v) in [b.0, b.1, b.2, b.3].iter().enumerate() {
                        self.memory
                            .write_u64(sret + (i as u64) * 8, v.to_bits())
                            .ok();
                    }
                    sret
                }
            }
            "nativeBounds" if self.uiscreen_singleton == Some(receiver) => {
                if sret == 0 {
                    0
                } else {
                    let b = self.profile.native_bounds_pixels();
                    for (i, v) in [b.0, b.1, b.2, b.3].iter().enumerate() {
                        self.memory
                            .write_u64(sret + (i as u64) * 8, f64::from(*v).to_bits())
                            .ok();
                    }
                    sret
                }
            }
            "scale" | "nativeScale" if self.uiscreen_singleton == Some(receiver) => {
                self.profile.scale.to_bits()
            }
            "maximumFramesPerSecond" if self.uiscreen_singleton == Some(receiver) => {
                self.profile.max_refresh_hz
            }
            "traitCollection" if self.uiscreen_singleton == Some(receiver) => {
                self.trait_collection()
            }
            "horizontalSizeClass" if self.trait_singleton == Some(receiver) => {
                if self.profile.orientation.is_landscape() {
                    2
                } else {
                    1
                }
            }
            "verticalSizeClass" if self.trait_singleton == Some(receiver) => {
                if self.profile.orientation.is_landscape() {
                    1
                } else {
                    2
                }
            }
            "userInterfaceIdiom" if self.trait_singleton == Some(receiver) => 0,
            "displayScale" if self.trait_singleton == Some(receiver) => {
                self.profile.scale.to_bits()
            }
            "safeAreaInsets" => {
                if sret == 0 {
                    0
                } else {
                    let ins = self.profile.safe_area_insets();
                    for (i, v) in [ins.0, ins.1, ins.2, ins.3].iter().enumerate() {
                        self.memory
                            .write_u64(sret + (i as u64) * 8, v.to_bits())
                            .ok();
                    }
                    sret
                }
            }
            "currentDevice" if self.class_name(receiver).as_deref() == Some("UIDevice") => {
                self.uidevice()
            }
            "name" if self.uidevice_singleton == Some(receiver) => {
                let n = self.profile.device_name.clone();
                self.modelled_nsstring(&n)
            }
            "model" | "localizedModel" if self.uidevice_singleton == Some(receiver) => {
                let n = self.profile.device_family.clone();
                self.modelled_nsstring(&n)
            }
            "systemName" if self.uidevice_singleton == Some(receiver) => {
                let n = self.profile.os_name.clone();
                self.modelled_nsstring(&n)
            }
            "systemVersion" if self.uidevice_singleton == Some(receiver) => {
                let n = self.profile.os_version_string();
                self.modelled_nsstring(&n)
            }
            "userInterfaceIdiom" if self.uidevice_singleton == Some(receiver) => 0,
            "orientation" if self.uidevice_singleton == Some(receiver) => {
                self.profile.orientation.ui_device_value()
            }
            "delegate" if self.uiapplication_singleton == Some(receiver) => {
                self.app_delegate.unwrap_or(0)
            }
            "keyWindow" if self.uiapplication_singleton == Some(receiver) => {
                self.key_window.unwrap_or(0)
            }
            "windows" if self.uiapplication_singleton == Some(receiver) => {
                match self.external_class("NSArray") {
                    Some(cls) => match self.alloc_object(cls) {
                        Some(obj) => {
                            let elems = self.key_window.into_iter().collect();
                            self.nsarray_store.insert(obj, elems);
                            obj
                        }
                        None => 0,
                    },
                    None => 0,
                }
            }
            "initWithFrame:" => {
                let node = self.ca_node(receiver);
                node.frame = [fp_args[0], fp_args[1], fp_args[2], fp_args[3]];
                receiver
            }
            "initWithWindowScene:" => {
                self.window_scene.insert(receiver, arg2);
                receiver
            }
            "setRootViewController:" => {
                self.window_root.insert(receiver, arg2);
                self.ca_dirty = true;
                receiver
            }
            "rootViewController" => self.window_root.get(&receiver).copied().unwrap_or(0),
            "makeKeyAndVisible" => {
                self.key_window = Some(receiver);
                self.ca_dirty = true;
                receiver
            }
            "initWithName:sessionRole:" => {
                if let Some(name) = self.scene_delegate_class_name.clone()
                    && let cls = self.objc_class_by_name(&name)
                    && cls != 0
                {
                    self.config_delegate_class.insert(receiver, cls);
                }
                receiver
            }
            "delegateClass" => self
                .config_delegate_class
                .get(&receiver)
                .copied()
                .unwrap_or(0),
            "setDelegateClass:" => {
                self.config_delegate_class.insert(receiver, arg2);
                receiver
            }
            "frame" | "bounds" => {
                if sret == 0 {
                    0
                } else {
                    let frame = self
                        .ca_nodes
                        .get(&receiver)
                        .map(|n| n.frame)
                        .unwrap_or([0.0; 4]);
                    for (i, v) in frame.iter().enumerate() {
                        self.memory
                            .write_u64(sret + (i as u64) * 8, v.to_bits())
                            .ok();
                    }
                    sret
                }
            }
            _ if selector.starts_with("init") => {
                // System-class initializers with no guest IMP:
                // allocation already happened (objc_alloc), so the
                // modelled init returns self.
                receiver
            }
            _ => 0,
        }
    }

    pub fn alloc_object(&mut self, class_va: u64) -> Option<u64> {
        let size = self.class_instance_size(class_va);
        let object = self.alloc(size, 8)?;
        self.memory.write_u64(object, class_va).ok()?;
        Some(object)
    }

    pub fn lookup_class(&self, name: &str) -> Option<u64> {
        self.external_classes.get(name).copied()
    }

    /// Find a method IMP by selector name walking method lists up the
    /// superclass chain. Returns `(imp_va, selector_string_va)`.
    pub fn find_imp(&self, class_va: u64, selector: &str) -> Option<(u64, u64)> {
        let mut cur = class_va;
        for _ in 0..32 {
            let data_bits = self.memory.read_u64(cur + 32).ok()?;
            let data_ptr = data_bits & !3;
            if data_ptr != 0 {
                let methods = self.memory.read_u64(data_ptr + 32).unwrap_or(0);
                if methods != 0 {
                    let entsize_raw = self.memory.read_u32(methods).unwrap_or(0);
                    let count = self.memory.read_u32(methods + 4).unwrap_or(0).min(4096);
                    // METHOD_LIST_IS_RELATIVE is the high bit (0x8000_0000);
                    // the low bits hold the entry size (12 relative / 24 absolute).
                    let relative = entsize_raw & 0x8000_0000 != 0;
                    let stride: u64 = if relative { 12 } else { 24 };
                    for i in 0..u64::from(count) {
                        let entry = methods + 8 + i * stride;
                        let (sel_va, imp_va) = if relative {
                            let name_off = i64::from(self.memory.read_u32(entry).ok()? as i32);
                            let imp_off = i64::from(self.memory.read_u32(entry + 8).ok()? as i32);
                            // The name offset lands on a selref slot whose
                            // (fixup-resolved) contents are the selector string.
                            let selref_va = entry.wrapping_add(name_off as u64);
                            let sel_va = self.memory.read_u64(selref_va).unwrap_or(0);
                            (sel_va, (entry + 8).wrapping_add(imp_off as u64))
                        } else {
                            (
                                self.memory.read_u64(entry).ok()?,
                                self.memory.read_u64(entry + 16).ok()?,
                            )
                        };
                        if self.memory.read_cstring(sel_va).as_deref() == Some(selector) {
                            return Some((imp_va, sel_va));
                        }
                    }
                }
            }
            let superclass = self.memory.read_u64(cur + 8).unwrap_or(0);
            if superclass == 0 {
                break;
            }
            cur = superclass;
        }
        None
    }

    /// Value a guest 8-byte load from a bind slot should observe: the
    /// trampoline address for function symbols, a fabricated class for
    /// class/metaclass symbols, and 0 for other data symbols.
    /// Whether `slot` is a function bind (materialised into guest memory
    /// at load; such loads must read memory, not interception).
    pub fn is_function_bind(&self, slot: u64) -> bool {
        self.binds
            .get(&slot)
            .is_some_and(|b| !is_data_symbol(&b.symbol))
    }

    pub fn bind_load_value(&mut self, slot: u64) -> Option<u64> {
        let bind = self.binds.get(&slot)?.clone();
        if !is_data_symbol(&bind.symbol) {
            // TLS descriptor storage slots start out pointing at
            // __tlv_bootstrap; once bootstrapped they hold the real
            // storage pointer.
            if bind.symbol == "__tlv_bootstrap"
                && let Some(&block) = self.tlv_storage.get(&(slot, self.current_thread))
            {
                return Some(block);
            }
            return self.trampolines.get(&slot).copied();
        }
        // Same-image definitions (vague-linkage local statics and
        // weak definitions bound through the GOT): dyld resolves
        // these to the definition's own slid VA, whose storage the
        // image already carries — not to a fresh zeroed allocation.
        if let Some(&va) = self.defined_symbols.get(&bind.symbol) {
            return Some(va);
        }
        if let Some(name) = bind.symbol.strip_prefix("_OBJC_CLASS_$_") {
            self.external_class(name)
        } else if let Some(name) = bind.symbol.strip_prefix("_OBJC_METACLASS_$_") {
            let class = self.external_class(name)?;
            self.memory.read_u64(class).ok()
        } else if bind.symbol.starts_with("_OBJC_IVAR_$_") {
            Some(0)
        } else if let Some(&va) = self.data_bindings.get(&slot) {
            Some(va)
        } else if bind.symbol.ends_with("__swiftEmptyArrayStorage") {
            // libswiftCore's empty `_ArrayBuffer` singleton: static
            // refcount, `isa` = ArrayBuffer metadata, count 0 at +16,
            // bridged capacity word 1 (capacity 0, uniquely referenced)
            // at +24, elements (none) at +32.
            let va = self.alloc(64, 8)?;
            self.data_bindings.insert(slot, va);
            let isa = self.metadata_record(b"$sSaB0V");
            self.memory.write_u64(va, isa).ok();
            // Static singleton: immortal InlineRefCounts word.
            self.memory
                .write_u64(va + 8, (1u64 << 63) | (2u64 << 33) | 0xFFFF_FFFF)
                .ok();
            self.memory.write_u64(va + 24, 1).ok();
            Some(va)
        } else {
            let va = self.alloc(64, 8)?;
            self.data_bindings.insert(slot, va);
            if bind.symbol.ends_with("_CGAffineTransformIdentity") {
                for (i, v) in [1.0f64, 0.0, 0.0, 1.0, 0.0, 0.0].iter().enumerate() {
                    self.memory.write_u64(va + (i as u64) * 8, v.to_bits()).ok();
                }
            }
            Some(va)
        }
    }

    pub fn trampoline_info(&self, pc: u64) -> Option<(String, String)> {
        let (start, end) = self.island_range;
        if pc < start || pc >= end {
            return None;
        }
        self.trampoline_symbols
            .get(&pc)
            .map(|bind| (bind.symbol.clone(), bind.library.clone()))
    }

    /// `dlsym` lookup over the loaded guest namespace: symbols defined
    /// in any loaded image resolve to their slid VA; imported function
    /// symbols resolve to their island trampoline; imported data
    /// symbols to their fabricated slot value. Unknown names yield 0
    /// (NULL), matching dlsym failure semantics (callers probe for
    /// optional symbols such as `mach_continuous_time` and fall back).
    /// `name` is the C name without the Mach-O leading underscore.
    pub fn resolve_dlsym(&self, name: &str) -> u64 {
        let underscored = format!("_{name}");
        for cand in [name, underscored.as_str()] {
            if let Some(&va) = self.defined_symbols.get(cand) {
                return va;
            }
        }
        for (addr, info) in &self.trampoline_symbols {
            if info.symbol == name || info.symbol == underscored {
                return *addr;
            }
        }
        for (slot, info) in &self.binds {
            if info.symbol == name || info.symbol == underscored {
                if let Some(&v) = self.data_bindings.get(slot) {
                    return v;
                }
                return *slot;
            }
        }
        0
    }

    /// `__availability_version_check`: `count` entries of
    /// `{platform, packedVersion}` pairs at `versions_ptr`
    /// (`packedVersion = major<<16 | minor<<8 | patch`). Returns 1 when
    /// every iOS (platform 2) entry is at most the profile OS version.
    pub fn availability_check(&self, count: u64, versions_ptr: u64) -> u64 {
        if count == 0 || count > 16 {
            return 0;
        }
        for i in 0..count {
            let base = versions_ptr + i * 8;
            let Ok(platform) = self.memory.read_u32(base) else {
                return 0;
            };
            let Ok(version) = self.memory.read_u32(base + 4) else {
                return 0;
            };
            if platform == 2 && u64::from(version) > self.profile.os_version_packed() {
                return 0;
            }
        }
        1
    }

    /// Decode a binary typeref mangling stream: symbolic references
    /// (kind byte 0x01 direct / 0x02 indirect, followed by a
    /// little-endian i32 offset added to the payload field address)
    /// naming nominal descriptors. Returns the decoded type name
    /// (`Nominal<Arg, ...>`) and the generic argument count, or `None`
    /// when the stream carries no resolvable reference.
    fn decode_symbolic_type(&self, bytes: &[u8], name_ptr: u64) -> Option<(String, usize)> {
        let mut refs: Vec<String> = Vec::new();
        let mut i = 0usize;
        while i + 4 < bytes.len() {
            let kind = bytes[i];
            if (1..=8).contains(&kind) {
                let payload =
                    i32::from_le_bytes([bytes[i + 1], bytes[i + 2], bytes[i + 3], bytes[i + 4]]);
                let field_va = name_ptr + i as u64 + 1;
                let target = field_va.wrapping_add(i64::from(payload) as u64);
                let resolved = if kind == 0x02 {
                    self.binds
                        .get(&target)
                        .and_then(|bind| parse_nominal_name(&bind.symbol))
                } else if kind == 0x01 {
                    let rel = self.memory.read_u32(target + 8).ok()? as i32;
                    let name_va = (target + 8).wrapping_add(i64::from(rel) as u64);
                    self.memory.read_cstring(name_va)
                } else {
                    None
                };
                if let Some(name) = resolved {
                    refs.push(name);
                }
                i += 5;
                continue;
            }
            i += 1;
        }
        let (first, rest) = refs.split_first()?;
        let type_name = if rest.is_empty() {
            first.clone()
        } else {
            format!("{}<{}>", first, rest.join(", "))
        };
        Some((type_name, rest.len()))
    }

    /// `_swift_getTypeByMangledNameInContext`: extract an Objective-C type
    /// (`So<length><name>C`) from the mangled bytes and return its
    /// fabricated external class, or 0 when no such type encodes.
    pub fn type_by_mangled_name(&mut self, name_ptr: u64, len: u64) -> u64 {
        let Ok(count) = usize::try_from(len) else {
            return 0;
        };
        let Some(bytes) = self.memory.read_bytes(name_ptr, count).ok() else {
            return 0;
        };
        let mut i = 0;
        while i + 2 < bytes.len() {
            if &bytes[i..i + 2] == b"So" {
                let mut j = i + 2;
                let mut name_len: usize = 0;
                let mut digits = 0usize;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    name_len = name_len * 10 + usize::from(bytes[j] - b'0');
                    j += 1;
                    digits += 1;
                }
                if digits > 0
                    && name_len > 0
                    && j + name_len < bytes.len()
                    && bytes[j + name_len] == b'C'
                    && let Ok(name) = std::str::from_utf8(&bytes[j..j + name_len])
                {
                    return self.external_class(name).unwrap_or(0);
                }
            }
            i += 1;
        }
        // Binary typeref stream with symbolic references: decode the
        // nominal type (first reference) and generic argument count
        // (remaining references), cache the record by decoded name,
        // and stamp the pattern field count (superclass + flags +
        // generic arguments) at +0x10, the word guest instantiation
        // helpers read before copying fields from +0x20.
        if let Some((type_name, arg_count)) = self.decode_symbolic_type(&bytes, name_ptr) {
            let va = self.metadata_record(type_name.as_bytes());
            if va != 0 {
                self.memory.write_u64(va + 0x10, 2 + arg_count as u64).ok();
            }
            return va;
        }
        // Non-ObjC type: return a cached metadata record (see
        // `metadata_record` for the layout).
        self.metadata_record(&bytes)
    }

    /// Cached fabricated type-metadata record for an opaque key: a
    /// 16-byte template (instantiation trampoline at +8) followed by a
    /// 72-byte allocation whose first word points back at the template;
    /// the record address is `base + 8`, so `[record-8]` is the template.
    fn metadata_record(&mut self, key: &[u8]) -> u64 {
        if let Some(&va) = self.type_metadata_cache.get(key) {
            return va;
        }
        let Some(template) = self.alloc(16, 8) else {
            return 0;
        };
        self.memory
            .write_u64(template + 8, self.instantiate_trampoline)
            .ok();
        let Some(base) = self.alloc(72, 8) else {
            return 0;
        };
        self.memory.write_u64(base, template).ok();
        let va = base + 8;
        self.type_metadata_cache.insert(key.to_vec(), va);
        va
    }

    /// Parse a binary typeref stream holding a single symbolic
    /// nominal-type reference (kind 0x01 direct / 0x02 indirect),
    /// optionally followed by `Sg` (Optional<...>; Demangler
    /// `demangleStandardSubstitution`), `_p`/`_pSg` (existential
    /// protocol-list type, optionally wrapped in Optional), or
    /// 0xFF alignment padding.
    /// Returns (descriptor VA, isOptional, isExistential).
    fn symbolic_nominal(&self, bytes: &[u8], name_ptr: u64) -> Option<(u64, bool, bool)> {
        if bytes.len() < 5 {
            return None;
        }
        let kind = bytes[0];
        if kind != 1 && kind != 2 {
            return None;
        }
        let payload = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        let field = name_ptr + 1;
        let target = field.wrapping_add(i64::from(payload) as u64);
        let descriptor = if kind == 1 {
            target
        } else {
            self.memory.read_u64(target).ok()?
        };
        if descriptor == 0 || self.memory.read_u32(descriptor).is_err() {
            return None;
        }
        let mut rest = &bytes[5..];
        while matches!(rest.first(), Some(0xFF)) {
            rest = &rest[1..];
        }
        let (optional, existential) = if rest == b"Sg" {
            (true, false)
        } else if rest == b"_pSg" {
            (true, true)
        } else if rest == b"_p" {
            (false, true)
        } else if rest.is_empty() || rest == [0] {
            (false, false)
        } else {
            return None;
        };
        Some((descriptor, optional, existential))
    }

    /// `_swift_getTypeByMangledNameInContext` resolution with real
    /// canonical metadata: a single nominal reference resolves by
    /// calling the descriptor's guest access function (whose return
    /// x0 is the canonical metadata); `Sg`-wrapped references then
    /// wrap the payload in modelled optional metadata. Other
    /// typerefs fall back to the fabricated-record model.
    pub fn resolve_type_by_mangled(&mut self, name_ptr: u64, len: u64) -> TypeMetadataOutcome {
        let Ok(count) = usize::try_from(len) else {
            return TypeMetadataOutcome::Ready(0);
        };
        let bytes = self.memory.read_bytes(name_ptr, count).unwrap_or_default();
        if let Some((descriptor, optional, existential)) = self.symbolic_nominal(&bytes, name_ptr) {
            if existential {
                if let Some(&va) = self.existential_metadata.get(&(descriptor, optional)) {
                    return TypeMetadataOutcome::Ready(va);
                }
                let va = self.make_modelled_existential(descriptor, optional);
                if va != 0 {
                    self.existential_metadata.insert((descriptor, optional), va);
                    return TypeMetadataOutcome::Ready(va);
                }
                return TypeMetadataOutcome::Ready(self.type_by_mangled_name(name_ptr, len));
            }
            let flags = self.rd32s(descriptor);
            // Generic nominal descriptors need instantiation
            // arguments; keep the fabricated-record fall-back.
            if flags & 0x80 == 0
                && let Some(&va) = self.descriptor_metadata.get(&(descriptor, optional))
            {
                return TypeMetadataOutcome::Ready(va);
            }
            if flags & 0x80 == 0 {
                if optional
                    && let Some(&payload) = self.descriptor_metadata.get(&(descriptor, false))
                {
                    let va = self.make_optional_metadata(payload);
                    if va != 0 {
                        self.descriptor_metadata.insert((descriptor, true), va);
                        return TypeMetadataOutcome::Ready(va);
                    }
                }
                if let Some(func) = self.rel_direct(descriptor + 12) {
                    self.pending_access.push((descriptor, optional));
                    return TypeMetadataOutcome::Access {
                        func,
                        descriptor,
                        optional,
                    };
                }
            }
        }
        TypeMetadataOutcome::Ready(self.type_by_mangled_name(name_ptr, len))
    }

    /// Record the result of a guest descriptor access-function call
    /// (its x0) and return the metadata the caller should receive
    /// (wrapping in optional metadata when the typeref was `Sg`).
    pub fn complete_pending_access(&mut self, canonical: u64) -> u64 {
        let Some((descriptor, optional)) = self.pending_access.pop() else {
            return canonical;
        };
        if canonical == 0 {
            return 0;
        }
        self.descriptor_metadata
            .insert((descriptor, false), canonical);
        if optional {
            let va = self.make_optional_metadata(canonical);
            if va != 0 {
                self.descriptor_metadata.insert((descriptor, true), va);
                return va;
            }
        }
        canonical
    }

    /// Modelled existential metadata for `any <Protocol>` (and its
    /// Optional): the opaque existential container is 40 bytes
    /// (3 inline value words + type + witness pointers); Optional
    /// appends a tag byte at +40. Value witnesses are the generic
    /// modelled trampolines (bitwise container copy).
    fn make_modelled_existential(&mut self, protocol_desc: u64, optional: bool) -> u64 {
        let (size, tag_offset): (u64, u64) = if optional { (41, 40) } else { (40, u64::MAX) };
        let stride = size.div_ceil(8) * 8;
        let flags: u64 = 7 | if optional { 0x20_0000 } else { 0 };
        let Some(vw) = self.alloc(96, 8) else {
            return 0;
        };
        for (i, slot) in self.vw_trampolines.iter().enumerate() {
            self.memory.write_u64(vw + (i as u64) * 8, *slot).ok();
        }
        self.memory.write_u64(vw + 64, size).ok();
        self.memory.write_u64(vw + 72, stride).ok();
        self.memory.write_u64(vw + 80, flags).ok();
        self.memory.write_u64(vw + 88, 0).ok();
        let Some(base) = self.alloc(48, 16) else {
            return 0;
        };
        let meta = base + 16;
        self.memory.write_u64(base, 0).ok();
        self.memory.write_u64(base + 8, vw).ok();
        // Kind: Optional (0x202) wrapping an existential, or
        // Existential (0x303 = 3 | runtime-private | non-heap).
        self.memory
            .write_u64(meta, if optional { 0x202 } else { 0x303 })
            .ok();
        self.memory.write_u64(meta + 8, protocol_desc).ok();
        self.memory.write_u64(meta + 16, protocol_desc).ok();
        self.memory.write_u64(meta + 24, tag_offset).ok();
        meta
    }

    /// Modelled canonical metadata with a generic value-witness
    /// table (trampoline functions, bitwise copies) for system
    /// framework types that have no guest descriptor. Layout:
    /// header (layoutString=0, VW pointer) at meta-16/meta-8, then
    /// kind word, description slot (0), generic-arg slot, and our
    /// tag-offset stash at meta+24 (u64::MAX = none).
    pub(crate) fn modelled_metadata(
        &mut self,
        kind_word: u64,
        generic_arg: u64,
        size: u64,
        align_mask: u64,
        flags: u64,
        extra: u32,
    ) -> u64 {
        let align = (align_mask + 1).max(1);
        let stride = (size.div_ceil(align) * align).max(1);
        let Some(vw) = self.alloc(96, 8) else {
            return 0;
        };
        for (i, slot) in self.vw_trampolines.iter().enumerate() {
            self.memory.write_u64(vw + (i as u64) * 8, *slot).ok();
        }
        self.memory.write_u64(vw + 64, size).ok();
        self.memory.write_u64(vw + 72, stride).ok();
        self.memory.write_u64(vw + 80, flags).ok();
        self.memory.write_u64(vw + 88, u64::from(extra)).ok();
        let Some(base) = self.alloc(48, 16) else {
            return 0;
        };
        let meta = base + 16;
        self.memory.write_u64(base, 0).ok();
        self.memory.write_u64(base + 8, vw).ok();
        self.memory.write_u64(meta, kind_word).ok();
        self.memory.write_u64(meta + 8, 0).ok();
        self.memory.write_u64(meta + 16, generic_arg).ok();
        self.memory.write_u64(meta + 24, u64::MAX).ok();
        meta
    }

    /// `Foundation.URL` metadata accessor (`_$s10Foundation3URLVMa`):
    /// modelled struct metadata (16 bytes) with generic witnesses.
    pub fn url_metadata(&mut self) -> u64 {
        if let Some(&va) = self.type_metadata_cache.get(b"Foundation.URL".as_slice()) {
            return va;
        }
        let va = self.modelled_metadata(0x200, 0, 16, 7, 7, 0);
        if va != 0 {
            self.type_metadata_cache
                .insert(b"Foundation.URL".to_vec(), va);
        }
        va
    }

    /// Modelled `Optional<payload>` metadata (swift_getOptionalMetadata
    /// equivalent) for a payload with real canonical metadata. Layout
    /// per EnumImpl single-payload rules: payload at offset 0; when
    /// the payload has no extra inhabitants, one tag byte at
    /// `payloadSize` (0 = some, 1 = none for the single empty case);
    /// otherwise the empty case uses an extra inhabitant and no tag
    /// byte is appended (tag offset stored as u64::MAX at meta+24).
    /// The value-witness functions are generic modelled trampolines
    /// (`VW_SYMBOLS`) performing bitwise payload+tag copies; the
    /// guest heap is leak-managed, so modelled destroy is a no-op.
    pub(crate) fn make_optional_metadata(&mut self, payload: u64) -> u64 {
        if let Some(&va) = self.optional_by_payload.get(&payload) {
            return va;
        }
        let payload_vw = payload
            .checked_sub(8)
            .and_then(|p| self.memory.read_u64(p).ok())
            .unwrap_or(0);
        let (psize, palign_mask) = self.type_layout(payload);
        let extra = if payload_vw != 0 {
            self.rd32s(payload_vw + 88)
        } else {
            0
        };
        let pflags = if payload_vw != 0 {
            self.rd32s(payload_vw + 80)
        } else {
            0
        };
        let (size, tag_offset, extra_out) = if extra >= 1 {
            (psize, u64::MAX, extra - 1)
        } else {
            (psize + 1, psize, 0)
        };
        let align = (palign_mask + 1).max(1);
        let stride = (size.div_ceil(align) * align).max(1);
        let flags = (palign_mask as u32) | 0x20_0000 | (pflags & 0x1_0000);
        let Some(vw) = self.alloc(96, 8) else {
            return 0;
        };
        for (i, slot) in self.vw_trampolines.iter().enumerate() {
            self.memory.write_u64(vw + (i as u64) * 8, *slot).ok();
        }
        self.memory.write_u64(vw + 64, size).ok();
        self.memory.write_u64(vw + 72, stride).ok();
        self.memory.write_u64(vw + 80, u64::from(flags)).ok();
        self.memory.write_u64(vw + 88, u64::from(extra_out)).ok();
        let Some(base) = self.alloc(48, 16) else {
            return 0;
        };
        let meta = base + 16;
        self.memory.write_u64(base, 0).ok();
        self.memory.write_u64(base + 8, vw).ok();
        // Kind = Optional (2 | IsNonHeap 0x200); Description unknown
        // (stdlib descriptor not loaded) stays 0; generic arg at +16.
        self.memory.write_u64(meta, 0x202).ok();
        self.memory.write_u64(meta + 8, 0).ok();
        self.memory.write_u64(meta + 16, payload).ok();
        self.memory.write_u64(meta + 24, tag_offset).ok();
        self.optional_by_payload.insert(payload, meta);
        meta
    }

    /// Size of a type from its value-witness table (metadata-8 head).
    fn vw_size_of(&self, ty: u64) -> u64 {
        if ty >= 8
            && let Ok(vw) = self.memory.read_u64(ty - 8)
            && vw != 0
            && let Ok(size) = self.memory.read_u64(vw + 64)
            && size <= (1 << 20)
        {
            return size;
        }
        self.type_layout(ty).0
    }

    /// Bitwise modelled value-witness copy (initialize/assignWithCopy
    /// share it; `take` additionally invalidates the source).
    fn vw_copy(&mut self, dest: u64, src: u64, ty: u64, take: bool) -> u64 {
        let size = self.vw_size_of(ty);
        if dest != 0 && src != 0 && size > 0 {
            if let Ok(bytes) = self.memory.read_bytes(src, size as usize) {
                self.memory.write_bytes(dest, &bytes).ok();
            }
            if take && src != dest {
                let zeros = vec![0u8; size as usize];
                self.memory.write_bytes(src, &zeros).ok();
            }
        }
        dest
    }

    /// Modelled `initializeWithCopy`/`assignWithCopy` (see `vw_copy`).
    pub fn vw_initialize_with_copy(&mut self, dest: u64, src: u64, ty: u64) -> u64 {
        self.vw_copy(dest, src, ty, false)
    }

    /// Modelled `initializeWithTake`/`assignWithTake` (see `vw_copy`).
    pub fn vw_initialize_with_take(&mut self, dest: u64, src: u64, ty: u64) -> u64 {
        self.vw_copy(dest, src, ty, true)
    }

    /// Modelled `initializeBufferWithCopyOfBuffer`: bitwise copy
    /// between the two value buffers.
    pub fn vw_initialize_buffer_with_copy(&mut self, dest: u64, src: u64, ty: u64) -> u64 {
        self.vw_copy(dest, src, ty, false)
    }

    /// Modelled `getEnumTagSinglePayload` for modelled optional
    /// metadata: tag byte at the stored tag offset (payload present
    /// when the offset is the extra-inhabitant sentinel).
    pub fn vw_get_tag(&mut self, ptr: u64, ty: u64) -> u64 {
        let off = self.memory.read_u64(ty + 24).unwrap_or(u64::MAX);
        if off == u64::MAX || ptr == 0 {
            return 0;
        }
        self.memory
            .read_bytes(ptr + off, 1)
            .map(|b| u64::from(b[0]))
            .unwrap_or(0)
    }

    /// Modelled `storeEnumTagSinglePayload` (see `vw_get_tag`).
    pub fn vw_store_tag(&mut self, ptr: u64, tag: u64, ty: u64) -> u64 {
        let off = self.memory.read_u64(ty + 24).unwrap_or(u64::MAX);
        if off != u64::MAX && ptr != 0 {
            self.memory
                .write_bytes(ptr + off, &[(tag & 0xFF) as u8])
                .ok();
        }
        ptr
    }

    /// Encode a Rust string as a Swift String register pair in the
    /// Swift 6.0.3 `_StringObject` layout (`StringObject.swift`):
    /// word0 = _countAndFlags (heap: count in low 48 bits, flags in
    /// bits 60..63 — isASCII/isNFC/isTailAllocated; small: first 8
    /// inline bytes), word1 = discriminated object (heap: storage
    /// address minus nativeBias 32 with discriminator nibble; small:
    /// remaining inline bytes plus discriminator/count in the top
    /// byte, 0xE0|count for ASCII, 0xA0|count otherwise). Heap
    /// strings are encoded as immortal literals (discriminator
    /// 0x8000..., bytes at masked-address + 32), which need no
    /// storage header or ARC.
    fn swift_string_pair(&mut self, text: &str) -> (u64, u64) {
        let bytes = text.as_bytes();
        let is_ascii = bytes.is_ascii();
        if bytes.len() <= 15 {
            let mut w0 = [0u8; 8];
            let mut w1 = [0u8; 8];
            let first = bytes.len().min(8);
            w0[..first].copy_from_slice(&bytes[..first]);
            if bytes.len() > 8 {
                w1[..bytes.len() - 8].copy_from_slice(&bytes[8..]);
            }
            let word0 = u64::from_le_bytes(w0);
            let discr: u64 = if is_ascii { 0xE } else { 0xA };
            let word1 = (discr << 60) | ((bytes.len() as u64) << 56) | u64::from_le_bytes(w1);
            return (word0, word1);
        }
        match self.alloc(bytes.len() as u64, 8) {
            Some(ptr) => {
                self.memory.write_bytes(ptr, bytes).ok();
                let mut flags = 0x1000_0000_0000_0000u64; // isTailAllocated
                if is_ascii {
                    flags |= 0xC000_0000_0000_0000; // isASCII | isNFC
                }
                let word0 = bytes.len() as u64 | flags;
                let object = 0x8000_0000_0000_0000 | ((ptr - 32) & 0x0FFF_FFFF_FFFF_FFFF);
                (word0, object)
            }
            None => (0, 0),
        }
    }

    /// Decode a Swift String register pair (Swift 6.0.3
    /// `_StringObject` layout) to UTF-8 bytes. Heap forms read the
    /// native/immortal tail storage at masked-address + 32; foreign
    /// (bridged NSString) forms read our modelled NSString layout.
    pub fn decode_string_pair(&self, w0: u64, w1: u64) -> Option<Vec<u8>> {
        if w1 & 0x2000_0000_0000_0000 != 0 {
            // isSmall (word1 bit61): count in bits 56..59, inline bytes
            // split across word0 (bytes 0..8) and word1 low 7 bytes.
            let count = ((w1 >> 56) & 0xF) as usize;
            if count > 15 {
                return None;
            }
            let mut b = w0.to_le_bytes().to_vec();
            b.extend_from_slice(&w1.to_le_bytes()[..7]);
            b.truncate(count);
            Some(b)
        } else if w1 & 0x1000_0000_0000_0000 != 0 {
            // isForeign (word1 bit60): bridged Cocoa object.
            let obj = w1 & 0x0FFF_FFFF_FFFF_FFFF;
            let ptr = self.memory.read_u64(obj + 16).ok()?;
            let count = usize::try_from(self.memory.read_u64(obj + 24).ok()?).ok()?;
            if count > 1_048_576 {
                return None;
            }
            self.memory.read_bytes(ptr, count).ok()
        } else {
            // Large native/immortal: count in word0 low 48 bits, bytes
            // at masked object address + nativeBias (32).
            let count = usize::try_from(w0 & 0x0000_FFFF_FFFF_FFFF).ok()?;
            if count > 1_048_576 {
                return None;
            }
            let start = (w1 & 0x0FFF_FFFF_FFFF_FFFF) + 32;
            self.memory.read_bytes(start, count).ok()
        }
    }

    /// Decode a Swift String pair stored at `ptr` (two words).
    fn decode_string_at(&self, ptr: u64) -> Option<String> {
        let w0 = self.memory.read_u64(ptr).ok()?;
        let w1 = self.memory.read_u64(ptr + 8).ok()?;
        let bytes = self.decode_string_pair(w0, w1)?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `_StringObject.sharedUTF8` getter: (startPointer, count) for
    /// the string's UTF-8 bytes. Native/immortal heap forms return
    /// the storage pointer directly (+32 bias); small/foreign forms
    /// return a fresh modelled copy (leak-managed heap).
    pub fn string_shared_utf8(&mut self, w0: u64, w1: u64) -> Option<(u64, u64)> {
        let is_small = w1 & 0x2000_0000_0000_0000 != 0;
        let is_foreign = w1 & 0x1000_0000_0000_0000 != 0;
        if !is_small && !is_foreign {
            let count = w0 & 0x0000_FFFF_FFFF_FFFF;
            if count > 1_048_576 {
                return None;
            }
            return Some(((w1 & 0x0FFF_FFFF_FFFF_FFFF) + 32, count));
        }
        let bytes = self.decode_string_pair(w0, w1)?;
        let ptr = self.alloc(bytes.len().max(1) as u64, 8)?;
        self.memory.write_bytes(ptr, &bytes).ok()?;
        Some((ptr, bytes.len() as u64))
    }

    /// Nominal descriptor name (Name field rel32 at descriptor+8).
    fn descriptor_name(&self, descriptor: u64) -> Option<String> {
        if descriptor == 0 {
            return None;
        }
        let rel = self.rd32s(descriptor + 8) as i32;
        let name_va = (descriptor + 8).wrapping_add(i64::from(rel) as u64);
        self.memory.read_cstring(name_va)
    }

    /// Enum case name by index from the field descriptor records
    /// (FieldName rel32 at record+8, 12-byte records after the
    /// 16-byte FieldDescriptor header).
    fn enum_case_name(&self, descriptor: u64, index: u64) -> Option<String> {
        let fields = self.rel_direct(descriptor + 16)?;
        let count = self.rd32s(fields + 12) as u64;
        if index >= count {
            return None;
        }
        let record = fields + 16 + index * 12;
        let rel = self.rd32s(record + 8) as i32;
        if rel == 0 {
            return None;
        }
        let name_va = (record + 8).wrapping_add(i64::from(rel) as u64);
        self.memory.read_cstring(name_va)
    }

    /// Scalar stdlib types reached through fabricated metadata
    /// records (cache key = mangled typeref bytes such as `Si`).
    fn describe_scalar(&self, key: &[u8], value: u64) -> Option<String> {
        let (inner, optional) = match key.strip_suffix(b"Sg") {
            Some(i) => (i, true),
            None => (key, false),
        };
        let size: u64 = match inner {
            b"Si" | b"Su" | b"Sd" => 8,
            b"Sf" => 4,
            b"Sb" => 1,
            b"SS" => 16,
            _ => return None,
        };
        if optional {
            let tag = self
                .memory
                .read_bytes(value + size, 1)
                .map(|b| b[0])
                .unwrap_or(1);
            if tag != 0 {
                return Some("nil".to_string());
            }
            let inner_text = self.describe_scalar(inner, value)?;
            return Some(format!("Optional({inner_text})"));
        }
        let text = match inner {
            b"Si" => self
                .memory
                .read_u64(value)
                .map(|v| (v as i64).to_string())
                .ok()?,
            b"Su" => self.memory.read_u64(value).ok()?.to_string(),
            b"Sd" => self
                .memory
                .read_u64(value)
                .map(|v| f64::from_bits(v).to_string())
                .ok()?,
            b"Sf" => {
                let b = self.memory.read_bytes(value, 4).ok()?;
                f32::from_le_bytes([b[0], b[1], b[2], b[3]]).to_string()
            }
            b"Sb" => {
                let b = self.memory.read_bytes(value, 1).ok()?;
                if b[0] != 0 {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            b"SS" => self.decode_string_at(value)?,
            _ => return None,
        };
        Some(text)
    }

    /// Modelled `String(describing:)` (`_$sSS10describingSSx_tclufC`,
    /// args: value pointer, type metadata; returns String pair).
    /// Uses real reflection data where available: enum case names
    /// and tags from the descriptor/value, nominal type names, and
    /// scalar decoding for stdlib types. Struct/class values
    /// without scalar decoding render as their type name (fields
    /// are not reflected).
    pub fn string_describing(&mut self, value: u64, ty: u64) -> (u64, u64) {
        let text = self.describe_value(value, ty);
        self.swift_string_pair(&text)
    }

    fn describe_value(&self, value: u64, ty: u64) -> String {
        if ty == 0 || value == 0 {
            return "nil".to_string();
        }
        // Fabricated stdlib records keyed by mangled bytes.
        for (key, va) in &self.type_metadata_cache {
            if *va == ty
                && let Some(text) = self.describe_scalar(key, value)
            {
                return text;
            }
        }
        let kind_word = self.memory.read_u64(ty).unwrap_or(0);
        // Modelled optional metadata: payload at +16, tag at +24.
        if kind_word == 0x202 {
            let payload = self.memory.read_u64(ty + 16).unwrap_or(0);
            let tag_off = self.memory.read_u64(ty + 24).unwrap_or(u64::MAX);
            if tag_off != u64::MAX {
                let tag = self
                    .memory
                    .read_bytes(value + tag_off, 1)
                    .map(|b| b[0])
                    .unwrap_or(1);
                if tag != 0 {
                    return "nil".to_string();
                }
            }
            if payload != 0 {
                return format!("Optional({})", self.describe_value(value, payload));
            }
            return "nil".to_string();
        }
        let descriptor = self.memory.read_u64(ty + 8).unwrap_or(0);
        let name = self.descriptor_name(descriptor).unwrap_or_default();
        match kind_word {
            0x201 => {
                // Enum: payload-case count in low 16 bits at +20.
                let layout = self.rd32s(descriptor + 20);
                let num_payload = u64::from(layout & 0xFFFF);
                if num_payload == 0 {
                    let size = self.vw_size_of(ty).min(8);
                    let tag = self
                        .memory
                        .read_bytes(value, size as usize)
                        .map(|b| {
                            let mut v = 0u64;
                            for (i, byte) in b.iter().enumerate() {
                                v |= u64::from(*byte) << (8 * i);
                            }
                            v
                        })
                        .unwrap_or(0);
                    if let Some(case) = self.enum_case_name(descriptor, tag) {
                        return case;
                    }
                }
                if name.is_empty() {
                    "unknown".to_string()
                } else {
                    name
                }
            }
            0x200 => {
                if name == "String" {
                    self.decode_string_at(value).unwrap_or_default()
                } else if name.is_empty() {
                    "unknown".to_string()
                } else {
                    name
                }
            }
            _ => {
                if name.is_empty() {
                    "unknown".to_string()
                } else {
                    name
                }
            }
        }
    }

    /// `malloc_size(ptr)`: usable size from the modelled allocation
    /// table (0 for NULL or pointers we did not allocate).
    pub fn malloc_size(&self, ptr: u64) -> u64 {
        if ptr == 0 {
            0
        } else {
            self.malloc_sizes.get(&ptr).copied().unwrap_or(0)
        }
    }

    /// `getenv(name)`: pointer to the modelled value string, or NULL
    /// when unset (the guest environment starts empty).
    pub fn guest_getenv(&mut self, name_ptr: u64) -> u64 {
        let name = self.memory.read_cstring(name_ptr).unwrap_or_default();
        match self.environ.get(&name) {
            Some((_, ptr)) => *ptr,
            None => 0,
        }
    }

    /// `setenv(name, value, overwrite)`: record the variable and
    /// (re)materialize its C string in guest memory.
    pub fn guest_setenv(&mut self, name_ptr: u64, value_ptr: u64, overwrite: u64) -> u64 {
        let name = self.memory.read_cstring(name_ptr).unwrap_or_default();
        if name.is_empty() || name.contains('=') {
            return u64::MAX; // -1 EINVAL
        }
        if self.environ.contains_key(&name) && overwrite == 0 {
            return 0;
        }
        let value = self.memory.read_cstring(value_ptr).unwrap_or_default();
        let ptr = self.host_malloc(value.len() as u64 + 1);
        if ptr == 0 {
            return u64::MAX;
        }
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.memory.write_bytes(ptr, &bytes).ok();
        self.environ.insert(name, (value, ptr));
        0
    }

    /// `unsetenv(name)`: remove the variable; returns 0.
    pub fn guest_unsetenv(&mut self, name_ptr: u64) -> u64 {
        let name = self.memory.read_cstring(name_ptr).unwrap_or_default();
        self.environ.remove(&name);
        0
    }

    /// `os_log_create(subsystem, category)`: an opaque log handle
    /// token; logging itself is discarded in this model.
    pub fn os_log_create(&mut self) -> u64 {
        self.token_object("os_log", 16).unwrap_or(0)
    }

    /// `_swift_isUniquelyReferenced_nonNull_native(obj)`: 1 when the
    /// modelled strong refcount word is exactly 1 (our fabricated
    /// objects carry 1<<32), else 0 (conservative copy-on-write).
    pub fn swift_is_uniquely_referenced(&self, obj: u64) -> u64 {
        if obj != 0 && self.memory.read_u64(obj + 8).unwrap_or(0) == (1u64 << 32) {
            1
        } else {
            0
        }
    }

    /// RelativeDirectPointer read at `field`: None when the stored
    /// offset is zero (nullable encoding).
    fn rd32s(&self, va: u64) -> u32 {
        self.memory.read_u32(va).unwrap_or(0)
    }

    fn rd16s(&self, va: u64) -> u16 {
        self.rd32s(va) as u16
    }

    /// RelativeDirectPointer read at `field`: None when the stored
    fn rel_direct(&self, field: u64) -> Option<u64> {
        let v = self.memory.read_u32(field).unwrap_or(0) as i32;
        if v == 0 {
            None
        } else {
            Some(field.wrapping_add(v as i64 as u64))
        }
    }

    /// RelativeIndirectablePointer read at `field`: low bit set means
    /// indirect (target is the pointer stored at field+offset).
    fn rel_indirectable(&self, field: u64) -> Option<u64> {
        let v = self.memory.read_u32(field).unwrap_or(0) as i32;
        if v == 0 {
            return None;
        }
        let addr = field.wrapping_add(((v & !1) as i64) as u64);
        if v & 1 == 1 {
            let p = self.memory.read_u64(addr).unwrap_or(0);
            if p == 0 { None } else { Some(p) }
        } else {
            Some(addr)
        }
    }

    /// (size, alignment mask) of a type from its metadata value
    /// witness table (FullMetadata header: ValueWitnesses at
    /// metadata-8; table layout: 8 required fn pointers, then size,
    /// stride, flags). Falls back to (16, 7) for fabricated records
    /// without a readable table.
    fn type_layout(&self, ty: u64) -> (u64, u64) {
        if ty == 0 {
            return (16, 7);
        }
        let vw = self.memory.read_u64(ty - 8).unwrap_or(0);
        if vw == 0 {
            return (16, 7);
        }
        let size = self.memory.read_u64(vw + 64).unwrap_or(0);
        let flags = self.memory.read_u32(vw + 80).unwrap_or(0);
        if size > (1 << 20) {
            return (16, 7);
        }
        (size, u64::from(flags & 0xFF))
    }

    /// The modelled __SwiftNativeNSError class object (isa marker for
    /// native Swift error boxes, per ErrorObject.h ObjC layout).
    fn native_error_class(&mut self) -> u64 {
        self.external_class("__SwiftNativeNSError").unwrap_or(0)
    }

    /// `swift_allocError(type, conformance, value, isTake)` returning
    /// the BoxPair (object, payload). Darwin ObjC-bridged box layout
    /// (ErrorObject.h): SwiftErrorHeader (40B: CFRuntimeBase, code,
    /// domain, userInfo), then type@+40, errorConformance@+48,
    /// hashableBase@+56, hashableConformance@+64; payload tail-allocated
    /// at +72 aligned to the type alignment. The initial value (when
    /// non-null) is copied into the payload (take/copy are identical
    /// byte-wise in the leak model).
    pub fn swift_alloc_error(&mut self, type_va: u64, conformance: u64, value: u64) -> (u64, u64) {
        let (size, align_mask) = self.type_layout(type_va);
        let padding = (72u64).wrapping_neg() & align_mask;
        let value_offset = 72 + padding;
        let total = value_offset + size;
        let isa = self.native_error_class();
        if isa == 0 {
            return (0, 0);
        }
        let align = (align_mask + 1).max(8);
        let Some(bx) = self.alloc(total, align) else {
            return (0, 0);
        };
        self.memory.write_u64(bx, isa).ok();
        self.memory.write_u64(bx + 40, type_va).ok();
        self.memory.write_u64(bx + 48, conformance).ok();
        // hashableBaseType/hashableConformance (+56/+64) stay zero.
        let payload = bx + value_offset;
        if value != 0
            && size > 0
            && let Ok(bytes) = self.memory.read_bytes(value, size as usize)
        {
            self.memory.write_bytes(payload, &bytes).ok();
        }
        (bx, payload)
    }

    /// `swift_getErrorValue(errorObject, scratch, out)` (C ABI):
    /// writes ErrorValueResult {value, type, conformance} to `out`.
    /// Native boxes (isa == modelled __SwiftNativeNSError) yield
    /// their payload pointer; bridged NSError objects yield the
    /// scratch slot holding the object itself.
    pub fn swift_get_error_value(&mut self, error_object: u64, scratch: u64, out: u64) {
        if error_object == 0 || out == 0 {
            return;
        }
        let isa = self.memory.read_u64(error_object).unwrap_or(0);
        let native = self.native_error_class();
        if isa != 0 && isa == native {
            let ty = self.memory.read_u64(error_object + 40).unwrap_or(0);
            let conformance = self.memory.read_u64(error_object + 48).unwrap_or(0);
            let (_size, align_mask) = self.type_layout(ty);
            let padding = (72u64).wrapping_neg() & align_mask;
            let payload = error_object + 72 + padding;
            self.memory.write_u64(out, payload).ok();
            self.memory.write_u64(out + 8, ty).ok();
            self.memory.write_u64(out + 16, conformance).ok();
        } else {
            // Pure NSError: value is the object itself via scratch.
            if scratch != 0 {
                self.memory.write_u64(scratch, error_object).ok();
            }
            let ty = self.swift_get_objc_class(isa).unwrap_or(0);
            self.memory.write_u64(out, scratch).ok();
            self.memory.write_u64(out + 8, ty).ok();
            let conf = self.swift_get_witness_table(0, ty);
            self.memory.write_u64(out + 16, conf).ok();
        }
    }

    /// `_swift_instantiateGenericMetadata(template)`: our fabricated
    /// type records are `template` (16 bytes, trampoline at +8)
    /// followed by the record at `template + 8` pointing back, so
    /// instantiation is the identity-plus-8 map on our templates and
    /// the identity on anything else.
    pub fn swift_instantiate_generic_metadata(&mut self, template: u64) -> u64 {
        if template != 0
            && self.memory.read_u64(template + 8).unwrap_or(0) == self.instantiate_trampoline
        {
            template + 8
        } else {
            template
        }
    }

    /// `_swift_getWitnessTable(conformance, type, instantiationArgs)`:
    /// resolve (or instantiate) the witness table for a protocol
    /// conformance descriptor parsed from guest memory. Returns
    /// Ready(table) or Instantiate{func, table} when the conformance
    /// has a generic witness table requiring the guest instantiator.
    pub fn prepare_witness_table(&mut self, conformance_va: u64, type_va: u64) -> WitnessOutcome {
        if conformance_va == 0 || type_va == 0 {
            return WitnessOutcome::Ready(0);
        }
        if let Some(&table) = self.witness_tables.get(&(conformance_va, type_va)) {
            return WitnessOutcome::Ready(table);
        }
        let protocol_va = self.rel_indirectable(conformance_va);
        let flags = self.rd32s(conformance_va + 12);
        let pattern_va = self.rel_direct(conformance_va + 8);
        let num_requirements = protocol_va
            .map(|p| self.rd32s(p + 16) as usize)
            .unwrap_or(0);
        // Trailing generic witness table location (fixed part is 16
        // bytes; conditional requirements are 12 bytes each).
        let num_conditional = ((flags >> 8) & 0xFF) as usize;
        let num_pack_desc = ((flags >> 24) & 0xFF) as usize;
        let has_resilient = flags & (1 << 16) != 0;
        let has_generic = flags & (1 << 17) != 0;
        let mut gen_off = 16u64;
        if flags & (1 << 6) != 0 {
            gen_off += 4; // retroactive context pointer
        }
        gen_off += (num_conditional as u64) * 12;
        gen_off += (num_pack_desc as u64) * 4;
        let mut resilient_count = 0usize;
        if has_resilient {
            resilient_count = self.rd32s(conformance_va + gen_off) as usize;
            gen_off += 4 + (resilient_count as u64) * 8;
        }
        let (size_words, requires_instantiation, instantiator) = if has_generic {
            let gen_va = conformance_va + gen_off;
            let sz = self.rd16s(gen_va) as usize;
            let priv_req = self.rd16s(gen_va + 2);
            let inst = self.rel_direct(gen_va + 4);
            let req = (priv_req & 1) == 1
                || inst.is_some()
                || (priv_req >> 1) > 0
                || sz != num_requirements + 1
                || resilient_count > 0;
            (sz, req, inst)
        } else {
            (num_requirements + 1, false, None)
        };
        let size_words = size_words.clamp(1, 4096);
        let Some(table) = self.alloc((size_words as u64) * 8, 8) else {
            return WitnessOutcome::Ready(0);
        };
        // Copy the pattern (Description back-reference + entries are
        // already absolute, rebased pointers in guest memory).
        if let Some(pat) = pattern_va {
            for i in 0..size_words {
                let v = self.memory.read_u64(pat + (i as u64) * 8).unwrap_or(0);
                self.memory.write_u64(table + (i as u64) * 8, v).ok();
            }
        } else {
            self.memory.write_u64(table, conformance_va).ok();
        }
        // Resilient witnesses override pattern entries by requirement.
        if has_resilient && resilient_count > 0 {
            let base = gen_off - 4 - (resilient_count as u64) * 8;
            let req_base = protocol_va
                .map(|p| {
                    p + 24 + (self.rd32s(p + 12) as usize as u64) * 12
                        - (WITNESS_FIRST_REQUIREMENT_OFFSET as u64) * 8
                })
                .unwrap_or(0);
            for i in 0..resilient_count {
                let field = conformance_va + base + 4 + (i as u64) * 8;
                if let Some(req_ptr) = self.rel_indirectable(field)
                    && req_base != 0
                    && req_ptr >= req_base
                {
                    let idx = ((req_ptr - req_base) / 8) as usize;
                    if idx + 1 < size_words
                        && let Some(imp) = self.rel_direct(field + 4)
                    {
                        self.memory
                            .write_u64(table + ((idx + 1) as u64) * 8, imp)
                            .ok();
                    }
                }
            }
        }
        self.witness_tables.insert((conformance_va, type_va), table);
        if requires_instantiation && let Some(func) = instantiator {
            return WitnessOutcome::Instantiate { func, table };
        }
        WitnessOutcome::Ready(table)
    }

    /// `_swift_getWitnessTable`: table for (conformance, type),
    /// instantiating synchronously only when no guest instantiator
    /// is required (see prepare_witness_table for the full path).
    pub fn swift_get_witness_table(&mut self, conformance_va: u64, type_va: u64) -> u64 {
        match self.prepare_witness_table(conformance_va, type_va) {
            WitnessOutcome::Ready(t) => t,
            WitnessOutcome::Instantiate { table, .. } => table,
        }
    }

    /// `_swift_initStaticObject(object)`: stamps the immortal
    /// InlineRefCounts word at object+8 (official HeapObject layout:
    /// metadata at +0, refcounts at +8) and returns the object
    /// unchanged. A null object returns 0.
    pub fn swift_init_static_object(&mut self, object: u64) -> u64 {
        if object == 0 {
            return 0;
        }
        // Immortal: UseSlowRC | StrongExtra=2 | low32 all ones.
        self.memory
            .write_u64(object + 8, (1u64 << 63) | (2u64 << 33) | 0xFFFF_FFFF)
            .ok();
        object
    }

    /// `_swift_allocObject(metadata, size, alignMask)`: allocates
    /// `size + 16` zeroed bytes with alignment `alignMask + 1` clamped to
    /// [8, 4096], stamps the metadata pointer at `base+0` and the new
    /// InlineRefCounts word (strongExtra=0, unowned=1 → 3) at `base + 8`,
    /// and returns the base. Zero metadata returns 0.
    pub fn swift_alloc_object(&mut self, metadata: u64, size: u64, align_mask: u64) -> u64 {
        if metadata == 0 {
            return 0;
        }
        let Some(total) = size.checked_add(16) else {
            return 0;
        };
        let align = align_mask.wrapping_add(1).clamp(8, 4096);
        let Some(base) = self.alloc(total, align) else {
            return 0;
        };
        self.memory.write_u64(base, metadata).ok();
        self.memory.write_u64(base + 8, 3).ok();
        base
    }

    /// `sysctlbyname(name, oldp, oldlenp)`: size-query semantics.
    /// Returns 0 on success and `u64::MAX` (-1) on error.
    pub fn sysctlbyname(&mut self, name_ptr: u64, oldp: u64, oldlenp: u64) -> u64 {
        let Some(name) = self.memory.read_cstring(name_ptr) else {
            return u64::MAX;
        };
        let mut cpu_arch = self.profile.cpu_arch.as_bytes().to_vec();
        cpu_arch.push(0);
        let mut model = self.profile.product_identifier.as_bytes().to_vec();
        model.push(0);
        let mut osversion = self.profile.os_build.as_bytes().to_vec();
        osversion.push(0);
        let data: Vec<u8> = match name.as_str() {
            "hw.machine" => cpu_arch,
            "hw.model" => model,
            "hw.ncpu" => 8u32.to_le_bytes().to_vec(),
            "hw.memsize" => (8u64 << 30).to_le_bytes().to_vec(),
            "kern.osversion" => osversion,
            _ => return u64::MAX,
        };
        let needed = data.len() as u64;
        let capacity = if oldlenp == 0 {
            needed
        } else {
            match self.memory.read_u64(oldlenp) {
                Ok(v) => v,
                Err(_) => return u64::MAX,
            }
        };
        if oldp == 0 {
            if oldlenp != 0 && self.memory.write_u64(oldlenp, needed).is_err() {
                return u64::MAX;
            }
            return 0;
        }
        if capacity < needed {
            if oldlenp != 0 {
                self.memory.write_u64(oldlenp, needed).ok();
            }
            return u64::MAX;
        }
        if self.memory.write_bytes(oldp, &data).is_err() {
            return u64::MAX;
        }
        if oldlenp != 0 && self.memory.write_u64(oldlenp, needed).is_err() {
            return u64::MAX;
        }
        0
    }

    /// `Array._allocateBufferUninitialized(minimumCapacity)`:
    /// `_ArrayBuffer` layout — metadata at +0, InlineRefCounts word
    /// (3 for a new uniquely-referenced buffer) at +8, count word
    /// (0) at +16, bridged capacity word `(capacity << 1) | 1` at +24,
    /// elements at +32. Element size comes from the element metadata's
    /// `instanceSize` (fallback 8). Zero metadata returns 0.
    pub fn swift_allocate_buffer_uninitialized(&mut self, capacity: u64, metadata: u64) -> u64 {
        if metadata == 0 {
            return 0;
        }
        let elem_size = self.class_instance_size(metadata);
        let Some(total) = capacity
            .checked_mul(elem_size)
            .and_then(|n| n.checked_add(32))
        else {
            return 0;
        };
        let Some(base) = self.alloc(total, 8) else {
            return 0;
        };
        self.memory.write_u64(base, metadata).ok();
        self.memory.write_u64(base + 8, 3).ok();
        self.memory.write_u64(base + 24, (capacity << 1) | 1).ok();
        base
    }

    /// Decode a stub's `adrp`+`ldr` pair to its GOT slot and resolve it.
    pub fn resolve_stub(&self, stub_addr: u64) -> (String, String) {
        let unknown = || ("<unknown>".to_string(), "<unknown>".to_string());
        let Ok(w0) = self.memory.read_u32(stub_addr) else {
            return unknown();
        };
        let Ok(w1) = self.memory.read_u32(stub_addr + 4) else {
            return unknown();
        };
        if w0 & 0x9F00_0000 != 0x9000_0000 {
            return unknown();
        }
        let imm_lo = i64::from((w0 >> 29) & 0x3);
        let imm_hi = i64::from((w0 >> 5) & 0x7_FFFF);
        let mut imm = (imm_hi << 2) | imm_lo;
        if imm & (1 << 20) != 0 {
            imm -= 1 << 21;
        }
        let page = (stub_addr & !0xFFF).wrapping_add((imm << 12) as u64);
        // ldr Xt, [Xn, #imm12] (unsigned 64-bit immediate)
        if w1 & 0xFFC0_0000 != 0xF940_0000 {
            return unknown();
        }
        let got = page + (u64::from((w1 >> 10) & 0xFFF) << 3);
        match self.binds.get(&got) {
            Some(info) => (info.symbol.clone(), info.library.clone()),
            None => unknown(),
        }
    }

    /// Whether `pc` lies in any loaded image's `__stubs` section.
    pub fn in_stub_range(&self, pc: u64) -> bool {
        self.stub_ranges
            .iter()
            .any(|(start, end, _)| pc >= *start && pc < *end)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CaNode, displaylink_due, flatten_nodes, format_guest_printf, parse_nominal_name,
        repair_utf8, timer_next_fire,
    };
    use std::collections::BTreeMap;

    #[test]
    fn guest_printf_subset() {
        let resolve = |p: u64| -> Vec<u8> {
            match p {
                7 => b"hi".to_vec(),
                _ => Vec::new(),
            }
        };
        let out = format_guest_printf(
            b"%d %05u %x %s %c %f %% %ld %-6s|",
            &[0xFFFF_FFFFu64, 42, 0xAB, 7, 65, 0xFFFF_FFFF_FFFF_FFFFu64, 7],
            &[1.5],
            &resolve,
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "-1 00042 ab hi A 1.500000 % -1 hi    |"
        );
    }

    #[test]
    fn nominal_names_from_descriptor_symbols() {
        assert_eq!(
            parse_nominal_name("_$ss23_ContiguousArrayStorageCMn").as_deref(),
            Some("_ContiguousArrayStorage")
        );
        assert_eq!(
            parse_nominal_name("_$ss6UInt32VMn").as_deref(),
            Some("UInt32")
        );
        assert_eq!(
            parse_nominal_name("_$s7Stremio16DeepLinkDelegatePMn").as_deref(),
            Some("DeepLinkDelegate")
        );
        assert_eq!(parse_nominal_name("_swift_allocObject"), None);
        assert_eq!(parse_nominal_name("_$ss5Int32V").as_deref(), Some("Int32"));
    }

    #[test]
    fn utf8_repair_cases() {
        assert_eq!(repair_utf8(b"en-US"), (b"en-US".to_vec(), false));
        assert_eq!(
            repair_utf8(&[0x61, 0xFF, 0x62]),
            (vec![0x61, 0xEF, 0xBF, 0xBD, 0x62], true)
        );
        assert_eq!(
            repair_utf8("héllo".as_bytes()),
            ("héllo".as_bytes().to_vec(), false)
        );
        assert_eq!(
            repair_utf8(&[0xE2, 0x82]),
            (vec![0xEF, 0xBF, 0xBD, 0xEF, 0xBF, 0xBD], true)
        );
    }

    #[test]
    fn flatten_accumulates_offsets_and_opacity() {
        let mut nodes: BTreeMap<u64, CaNode> = BTreeMap::new();
        let mut colors: BTreeMap<u64, [f64; 4]> = BTreeMap::new();
        colors.insert(9, [1.0, 0.0, 0.0, 0.5]);
        let root = CaNode {
            frame: [0.0, 0.0, 400.0, 800.0],
            background_color: Some(9),
            opacity: 0.5,
            children: vec![2],
            ..CaNode::default()
        };
        nodes.insert(1, root);
        let child = CaNode {
            frame: [10.0, 20.0, 100.0, 50.0],
            background_color: Some(9),
            parent: Some(1),
            ..CaNode::default()
        };
        nodes.insert(2, child);
        let rects = flatten_nodes(&nodes, &colors, &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0].rgba, [1.0, 0.0, 0.0, 0.25]);
        assert_eq!((rects[1].x, rects[1].y), (10.0, 20.0));
        assert_eq!(rects[1].rgba[3], 0.25);
    }

    #[test]
    fn timer_and_displaylink_due_logic() {
        assert_eq!(timer_next_fire(1.0, 0.0, 2.0), None);
        assert_eq!(timer_next_fire(1.0, 0.5, 1.2), Some(1.5));
        assert_eq!(timer_next_fire(1.0, 0.5, 3.7), Some(4.0));
        assert!(displaylink_due(1.0, 1.02));
        assert!(!displaylink_due(1.0, 1.001));
    }
}
