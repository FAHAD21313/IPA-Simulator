//! Pure-Rust TrueType (glyf) parsing and glyph rasterization for
//! the simulator's CoreText/UIFont emulation. Fonts are read from
//! the official iOS font files in `spec/apple_ref/fonts/` (spec
//! reference only at build time for the embedded Arabic font;
//! SF Pro is loaded from that directory at runtime when present,
//! falling back to the embedded font's Latin glyphs).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Embedded SF Arabic (glyf outlines, variable-font default instance).
static SF_ARABIC: &[u8] =
    include_bytes!("../spec/apple_ref/fonts/official/SF-Arabic/Library/Fonts/SF-Arabic.ttf");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(clippy::enum_variant_names)]
pub enum FontKind {
    SfPro,
    SfArabic,
    SfMono,
}

impl FontKind {
    pub fn from_name(name: &str) -> FontKind {
        if name.contains("Arab") {
            FontKind::SfArabic
        } else if name.contains("Mono") {
            FontKind::SfMono
        } else {
            FontKind::SfPro
        }
    }
}

#[derive(Debug, Clone)]
pub struct GlyphBitmap {
    pub width: u32,
    pub height: u32,
    /// Pixel offset of the bitmap's left edge from the pen origin.
    pub left: i32,
    /// Pixel offset of the bitmap's top edge from the baseline.
    pub top: i32,
    /// Alpha coverage 0..=255, row-major top-to-bottom.
    pub alpha: Vec<u8>,
}

struct FontData {
    bytes: &'static [u8],
    units_per_em: u32,
    num_glyphs: u16,
    index_to_loc_format: i16,
    num_h_metrics: u16,
}

fn be_u16(d: &[u8], off: usize) -> Option<u16> {
    d.get(off..off + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
}
fn be_i16(d: &[u8], off: usize) -> Option<i16> {
    d.get(off..off + 2)
        .map(|b| i16::from_be_bytes([b[0], b[1]]))
}
fn be_u32(d: &[u8], off: usize) -> Option<u32> {
    d.get(off..off + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

impl FontData {
    fn table(&self, tag: &[u8; 4]) -> Option<&'static [u8]> {
        let num = be_u16(self.bytes, 4)? as usize;
        for i in 0..num {
            let rec = 12 + i * 16;
            if self.bytes.get(rec..rec + 4)? == tag {
                let off = be_u32(self.bytes, rec + 8)? as usize;
                let len = be_u32(self.bytes, rec + 12)? as usize;
                return self.bytes.get(off..off + len);
            }
        }
        None
    }

    fn parse(bytes: &'static [u8]) -> Option<FontData> {
        // SAFETY of indexing is handled by Option-returning readers.
        let probe = FontData {
            bytes,
            units_per_em: 0,
            num_glyphs: 0,
            index_to_loc_format: 0,
            num_h_metrics: 0,
        };
        let head = probe.table(b"head")?;
        let units_per_em = be_u16(head, 18)? as u32;
        let index_to_loc_format = be_i16(head, 50)?;
        let maxp = probe.table(b"maxp")?;
        let num_glyphs = be_u16(maxp, 4)?;
        let hhea = probe.table(b"hhea")?;
        let num_h_metrics = be_u16(hhea, 34)?;
        if units_per_em == 0 || num_glyphs == 0 {
            return None;
        }
        Some(FontData {
            bytes,
            units_per_em,
            num_glyphs,
            index_to_loc_format,
            num_h_metrics,
        })
    }

    fn glyph_id(&self, ch: char) -> u16 {
        let cmap = match self.table(b"cmap") {
            Some(c) => c,
            None => return 0,
        };
        let num = be_u16(cmap, 2).unwrap_or(0) as usize;
        // Prefer Unicode full (12), then BMP (4) subtables.
        let mut fmt4: Option<usize> = None;
        let mut fmt12: Option<usize> = None;
        for i in 0..num {
            let rec = 4 + i * 8;
            let (Some(_platform), Some(_enc), Some(off)) = (
                be_u16(cmap, rec),
                be_u16(cmap, rec + 2),
                be_u32(cmap, rec + 4),
            ) else {
                continue;
            };
            match be_u16(cmap, off as usize) {
                Some(12) => fmt12 = Some(off as usize),
                Some(4) => fmt4 = Some(off as usize),
                _ => {}
            }
        }
        let cp = ch as u32;
        if let Some(base) = fmt12 {
            let n_groups = be_u32(cmap, base + 12).unwrap_or(0) as usize;
            for g in 0..n_groups {
                let rec = base + 16 + g * 12;
                let (Some(start), Some(end), Some(gid)) = (
                    be_u32(cmap, rec),
                    be_u32(cmap, rec + 4),
                    be_u32(cmap, rec + 8),
                ) else {
                    continue;
                };
                if (start..=end).contains(&cp) {
                    return (gid + (cp - start)) as u16;
                }
            }
            return 0;
        }
        if let Some(base) = fmt4
            && cp <= 0xFFFF
        {
            let seg_x2 = be_u16(cmap, base + 6).unwrap_or(0) as usize;
            let seg_count = seg_x2 / 2;
            let end_off = base + 14;
            let start_off = end_off + seg_x2 + 2;
            let delta_off = start_off + seg_x2;
            let range_off = delta_off + seg_x2;
            for i in 0..seg_count {
                let end = be_u16(cmap, end_off + i * 2).unwrap_or(0);
                if cp > u32::from(end) {
                    continue;
                }
                let start = be_u16(cmap, start_off + i * 2).unwrap_or(0);
                if cp < u32::from(start) {
                    return 0;
                }
                let delta = be_i16(cmap, delta_off + i * 2).unwrap_or(0);
                let ro_off_pos = range_off + i * 2;
                let ro = be_u16(cmap, ro_off_pos).unwrap_or(0) as usize;
                if ro == 0 {
                    return (cp as i32 + i32::from(delta)) as u16;
                }
                let glyph_index_pos = ro_off_pos + ro + 2 * (cp as usize - start as usize);
                let gid = be_u16(cmap, glyph_index_pos).unwrap_or(0);
                if gid != 0 {
                    return (i32::from(gid) + i32::from(delta)) as u16;
                }
                return 0;
            }
        }
        0
    }

    fn advance(&self, gid: u16) -> u16 {
        let Some(hmtx) = self.table(b"hmtx") else {
            return 0;
        };
        let idx = if gid < self.num_h_metrics {
            gid as usize
        } else {
            (self.num_h_metrics.saturating_sub(1)) as usize
        };
        be_u16(hmtx, idx * 4).unwrap_or(0)
    }

    fn glyph_offset(&self, gid: u16) -> Option<(usize, usize)> {
        if gid >= self.num_glyphs {
            return None;
        }
        let loca = self.table(b"loca")?;
        let glyf = self.table(b"glyf")?;
        let (a, b) = if self.index_to_loc_format == 0 {
            (
                be_u16(loca, gid as usize * 2)? as usize * 2,
                be_u16(loca, (gid as usize + 1) * 2)? as usize * 2,
            )
        } else {
            (
                be_u32(loca, gid as usize * 4)? as usize,
                be_u32(loca, (gid as usize + 1) * 4)? as usize,
            )
        };
        if b <= a || b > glyf.len() {
            return None;
        }
        Some((a, b))
    }

    /// Outline of a glyph as contours of (x, y, on_curve) in font units.
    fn outline(&self, gid: u16, depth: u32) -> Vec<Vec<(f32, f32, bool)>> {
        if depth > 4 {
            return Vec::new();
        }
        let Some((start, end)) = self.glyph_offset(gid) else {
            return Vec::new();
        };
        let glyf = match self.table(b"glyf") {
            Some(g) => g,
            None => return Vec::new(),
        };
        let g = &glyf[start..end];
        let Some(n_contours) = be_i16(g, 0) else {
            return Vec::new();
        };
        if n_contours >= 0 {
            // Simple glyph.
            let n = n_contours as usize;
            let mut ends = Vec::new();
            for i in 0..n {
                match be_u16(g, 10 + i * 2) {
                    Some(v) => ends.push(v as usize),
                    None => return Vec::new(),
                }
            }
            let mut pos = 10 + n * 2;
            let ins_len = be_u16(g, pos).unwrap_or(0) as usize;
            pos += 2 + ins_len;
            let total = ends.last().copied().unwrap_or(0) + 1;
            let mut flags = vec![0u8; total];
            let mut fi = 0;
            while fi < total {
                let Some(flag) = g.get(pos) else {
                    return Vec::new();
                };
                pos += 1;
                flags[fi] = *flag;
                fi += 1;
                if flag & 0x08 != 0 {
                    let Some(rep) = g.get(pos) else {
                        return Vec::new();
                    };
                    pos += 1;
                    let rep = *rep as usize;
                    for _ in 0..rep {
                        if fi >= total {
                            break;
                        }
                        flags[fi] = *flag;
                        fi += 1;
                    }
                }
            }
            let mut xs = vec![0i32; total];
            let mut x = 0i32;
            for i in 0..total {
                let f = flags[i];
                if f & 0x02 != 0 {
                    let Some(b) = g.get(pos) else {
                        return Vec::new();
                    };
                    pos += 1;
                    x += if f & 0x10 != 0 {
                        i32::from(*b)
                    } else {
                        -i32::from(*b)
                    };
                } else if f & 0x10 == 0 {
                    match be_i16(g, pos) {
                        Some(v) => {
                            x += i32::from(v);
                            pos += 2;
                        }
                        None => return Vec::new(),
                    }
                }
                xs[i] = x;
            }
            let mut ys = vec![0i32; total];
            let mut y = 0i32;
            for i in 0..total {
                let f = flags[i];
                if f & 0x04 != 0 {
                    let Some(b) = g.get(pos) else {
                        return Vec::new();
                    };
                    pos += 1;
                    y += if f & 0x20 != 0 {
                        i32::from(*b)
                    } else {
                        -i32::from(*b)
                    };
                } else if f & 0x20 == 0 {
                    match be_i16(g, pos) {
                        Some(v) => {
                            y += i32::from(v);
                            pos += 2;
                        }
                        None => return Vec::new(),
                    }
                }
                ys[i] = y;
            }
            let mut contours = Vec::new();
            let mut start_idx = 0usize;
            for &end_idx in &ends {
                let mut contour = Vec::new();
                for i in start_idx..=end_idx {
                    contour.push((xs[i] as f32, ys[i] as f32, flags[i] & 0x01 != 0));
                }
                contours.push(contour);
                start_idx = end_idx + 1;
            }
            contours
        } else {
            // Composite glyph: component XY offsets (and uniform scale).
            let mut contours = Vec::new();
            let mut pos = 10usize;
            loop {
                let Some(flags) = be_u16(g, pos) else {
                    break;
                };
                pos += 2;
                let Some(comp_gid) = be_u16(g, pos) else {
                    break;
                };
                pos += 2;
                let (dx, dy) = if flags & 0x0001 != 0 {
                    let a = be_i16(g, pos).unwrap_or(0);
                    let b = be_i16(g, pos + 2).unwrap_or(0);
                    pos += 4;
                    (f32::from(a), f32::from(b))
                } else {
                    let a = g.get(pos).copied().unwrap_or(0);
                    let b = g.get(pos + 1).copied().unwrap_or(0);
                    pos += 2;
                    (f32::from(a as i8), f32::from(b as i8))
                };
                let mut scale = 1.0f32;
                if flags & 0x0008 != 0 {
                    let s = be_i16(g, pos).unwrap_or(0x4000);
                    pos += 2;
                    scale = f32::from(s) / 16384.0;
                } else if flags & 0x0040 != 0 {
                    pos += 4;
                } else if flags & 0x0080 != 0 {
                    pos += 8;
                }
                for contour in self.outline(comp_gid, depth + 1) {
                    contours.push(
                        contour
                            .into_iter()
                            .map(|(x, y, on)| (x * scale + dx, y * scale + dy, on))
                            .collect(),
                    );
                }
                if flags & 0x0020 == 0 {
                    break;
                }
            }
            contours
        }
    }

    /// Rasterize one glyph with 4x4 supersampled coverage.
    fn rasterize(&self, gid: u16, size_px: f32) -> GlyphBitmap {
        if !size_px.is_finite() || size_px <= 0.0 || size_px > 512.0 {
            return GlyphBitmap {
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                alpha: Vec::new(),
            };
        }
        let scale = size_px / self.units_per_em as f32;
        let contours = self.outline(gid, 0);
        // Flatten contours to polygons in pixel space (y down).
        let mut polys: Vec<Vec<(f32, f32)>> = Vec::new();
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for contour in &contours {
            if contour.is_empty() {
                continue;
            }
            let mut poly: Vec<(f32, f32)> = Vec::new();
            let n = contour.len();
            // Start point: first on-curve, or midpoint of first two offs.
            let mut start = contour[0];
            if !start.2 {
                let next = contour[1 % n];
                start = if next.2 {
                    next
                } else {
                    ((start.0 + next.0) / 2.0, (start.1 + next.1) / 2.0, true)
                };
            }
            let mut cur = (start.0 * scale, -start.1 * scale);
            poly.push(cur);
            for i in 0..n {
                let p = contour[(i + 1) % n];
                if p.2 {
                    cur = (p.0 * scale, -p.1 * scale);
                    poly.push(cur);
                } else {
                    let q = contour[(i + 2) % n];
                    let end = if q.2 {
                        (q.0 * scale, -q.1 * scale)
                    } else {
                        ((p.0 + q.0) / 2.0 * scale, -(p.1 + q.1) / 2.0 * scale)
                    };
                    let c = (p.0 * scale, -p.1 * scale);
                    for s in 1..=8 {
                        let t = s as f32 / 8.0;
                        let mt = 1.0 - t;
                        poly.push((
                            mt * mt * cur.0 + 2.0 * mt * t * c.0 + t * t * end.0,
                            mt * mt * cur.1 + 2.0 * mt * t * c.1 + t * t * end.1,
                        ));
                    }
                    cur = end;
                }
            }
            if poly.len() >= 2 {
                for &(x, y) in &poly {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
                polys.push(poly);
            }
        }
        if polys.is_empty() || !min_x.is_finite() {
            return GlyphBitmap {
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                alpha: Vec::new(),
            };
        }
        let left = min_x.floor() as i32;
        let top = min_y.floor() as i32;
        let right = max_x.ceil() as i32;
        let bottom = max_y.ceil() as i32;
        let w = (right - left).max(0) as u32;
        let h = (bottom - top).max(0) as u32;
        let mut alpha = vec![0u8; (w * h) as usize];
        let ss = 4.0f32;
        for py in 0..h {
            for px in 0..w {
                let mut inside = 0u32;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let x = left as f32 + px as f32 + (sx as f32 + 0.5) / ss;
                        let y = top as f32 + py as f32 + (sy as f32 + 0.5) / ss;
                        if point_inside(&polys, x, y) {
                            inside += 1;
                        }
                    }
                }
                alpha[(py * w + px) as usize] = (inside * 255 / 16) as u8;
            }
        }
        let _ = ss;
        GlyphBitmap {
            width: w,
            height: h,
            left,
            top,
            alpha,
        }
    }
}

fn point_inside(polys: &[Vec<(f32, f32)>], x: f32, y: f32) -> bool {
    // Nonzero winding over all contours.
    let mut winding: i32 = 0;
    for poly in polys {
        let n = poly.len();
        for i in 0..n {
            let (x1, y1) = poly[i];
            let (x2, y2) = poly[(i + 1) % n];
            if y1 <= y {
                if y2 > y && is_left(x1, y1, x2, y2, x, y) > 0.0 {
                    winding += 1;
                }
            } else if y2 <= y && is_left(x1, y1, x2, y2, x, y) < 0.0 {
                winding -= 1;
            }
        }
    }
    winding != 0
}

fn is_left(x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) -> f32 {
    (x2 - x1) * (y - y1) - (x - x1) * (y2 - y1)
}

static ARABIC_FONT: OnceLock<Option<FontData>> = OnceLock::new();
static PRO_FONT: OnceLock<Option<FontData>> = OnceLock::new();
type GlyphCache = Mutex<HashMap<(u8, u16, u32), Arc<GlyphBitmap>>>;
static GLYPH_CACHE: OnceLock<GlyphCache> = OnceLock::new();

fn arabic_font() -> Option<&'static FontData> {
    ARABIC_FONT
        .get_or_init(|| FontData::parse(SF_ARABIC))
        .as_ref()
}

fn pro_font() -> Option<&'static FontData> {
    PRO_FONT
        .get_or_init(|| {
            let candidates = [
                std::path::PathBuf::from(
                    "spec/apple_ref/fonts/official/SF-Pro/Library/Fonts/SF-Pro.ttf",
                ),
                std::path::PathBuf::from(
                    "../spec/apple_ref/fonts/official/SF-Pro/Library/Fonts/SF-Pro.ttf",
                ),
                std::path::PathBuf::from(
                    "app/spec/apple_ref/fonts/official/SF-Pro/Library/Fonts/SF-Pro.ttf",
                ),
            ];
            for path in candidates {
                if let Ok(bytes) = std::fs::read(&path) {
                    // Leak into 'static storage for the process lifetime
                    // (the font is parsed once and never freed).
                    let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
                    if let Some(f) = FontData::parse(leaked) {
                        return Some(f);
                    }
                }
            }
            None
        })
        .as_ref()
}

fn font_for(kind: FontKind) -> Option<&'static FontData> {
    match kind {
        FontKind::SfArabic => arabic_font(),
        FontKind::SfPro | FontKind::SfMono => pro_font().or_else(arabic_font),
    }
}

pub fn glyph_id(kind: FontKind, ch: char) -> u16 {
    font_for(kind).map_or(0, |f| f.glyph_id(ch))
}

/// Resolve a character to (effective font kind, glyph id) with
/// CoreText-style per-character fallback: the requested font first,
/// then SF Arabic, then SF Pro.
pub fn glyph_for(kind: FontKind, ch: char) -> (FontKind, u16) {
    let gid = glyph_id(kind, ch);
    if gid > 0 {
        return (kind, gid);
    }
    for alt in [FontKind::SfArabic, FontKind::SfPro, FontKind::SfMono] {
        if alt == kind {
            continue;
        }
        let alt_gid = glyph_id(alt, ch);
        if alt_gid > 0 {
            return (alt, alt_gid);
        }
    }
    (kind, 0)
}

pub fn glyph_advance(kind: FontKind, gid: u16, size_px: f32) -> f32 {
    font_for(kind).map_or(0.0, |f| {
        f.advance(gid) as f32 * size_px / f.units_per_em as f32
    })
}

/// Rasterize (cached) a glyph at `size_px` (em size in pixels).
pub fn rasterize_cached(kind: FontKind, gid: u16, size_px: f32) -> Option<Arc<GlyphBitmap>> {
    // Host-model guard: a bogus guest font size must not force a
    // giant bitmap allocation (real UI text is far below this cap).
    if !size_px.is_finite() || size_px <= 0.0 || size_px > 512.0 {
        return Some(Arc::new(GlyphBitmap {
            width: 0,
            height: 0,
            left: 0,
            top: 0,
            alpha: Vec::new(),
        }));
    }
    let key = (
        match kind {
            FontKind::SfPro => 0u8,
            FontKind::SfArabic => 1u8,
            FontKind::SfMono => 2u8,
        },
        gid,
        (size_px * 64.0) as u32,
    );
    let cache = GLYPH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(g) = guard.get(&key)
    {
        return Some(g.clone());
    }
    let font = font_for(kind)?;
    let bitmap = Arc::new(font.rasterize(gid, size_px));
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, bitmap.clone());
    }
    Some(bitmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_arabic_font_parses_and_rasterizes() {
        // A fresh clone without `git lfs pull` contains a 131-byte LFS
        // pointer file instead of font bytes. That is an environment
        // state, not a parse failure, so skip loudly instead of panicking:
        // CI should fetch LFS (see docs/IMPLEMENTATION_REPORT.md), and
        // with real bytes present the assertions below run unchanged.
        if SF_ARABIC.starts_with(b"version https://git-lfs.github.com") {
            eprintln!(
                "SKIP embedded_arabic_font_parses_and_rasterizes: \
                 SF-Arabic.ttf is an unfetched Git LFS pointer; run `git lfs pull`"
            );
            return;
        }
        let font = arabic_font().expect("SF-Arabic parses");
        assert!(font.units_per_em > 0);
        assert!(font.num_glyphs > 100);
        let arabic = font.glyph_id('\u{0627}');
        assert!(arabic > 0, "Arabic ALEF mapped");
        assert_eq!(
            font.glyph_id('A'),
            0,
            "SF-Arabic has no Latin cmap coverage"
        );
        assert!(font.advance(arabic) > 0);
        let bmp = font.rasterize(arabic, 32.0);
        assert!(bmp.width > 0 && bmp.height > 0);
        assert!(bmp.alpha.iter().any(|a| *a > 0), "glyph ALEF has coverage");
        let m: f32 = "\u{0627}\u{0644}\u{0633}\u{0644}\u{0627}\u{0645}"
            .chars()
            .map(|c| glyph_advance(FontKind::SfArabic, font.glyph_id(c), 16.0))
            .sum();
        assert!(m > 0.0);
        // SF Pro (glyf variable font) loads from the official bundle
        // when the simulator runs from the app directory.
        if let Some(pro) = pro_font() {
            assert!(pro.glyph_id('A') > 0, "SF-Pro maps Latin A");
            // SF-Pro has no Arabic coverage; per-character fallback
            // resolves Arabic through SF-Arabic instead.
            let (eff, gid) = glyph_for(FontKind::SfPro, '\u{0627}');
            assert_eq!(eff, FontKind::SfArabic);
            assert!(gid > 0, "fallback maps Arabic ALEF");
        }
    }
}
