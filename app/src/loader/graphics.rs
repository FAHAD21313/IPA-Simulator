//! Graphics subsystem state and shared types of the loader.
//!
//! Extracted in the Cycle-17 ownership pass (see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns `GraphicsState` — the state-owning component behind
//! `LoadedImage.graphics` — plus the captured-geometry types
//! shared by the three graphics modules: `core_graphics`
//! (CGColor/CGImage/CGContext recording), `quartz_core`
//! (CALayer tree + flattening) and `core_text` (fonts, attributed
//! strings, lines). The state fields were previously flat on
//! `LoadedImage`.
//!
//! Ownership: `GraphicsState` is owned solely by `LoadedImage`;
//! the three graphics modules borrow it through `LoadedImage`
//! methods. `uifonts` lives here (not in uikit) because UIFont
//! construction (uikit) and CoreText line drawing (core_text)
//! share the same font cache.

use std::collections::BTreeMap;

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

/// Owned graphics state (see module doc).
#[derive(Debug, Default)]
pub(super) struct GraphicsState {
    pub(super) cgcolors: BTreeMap<u64, [f64; 4]>,
    pub(super) ca_nodes: BTreeMap<u64, CaNode>,
    pub(super) layer_for_view: BTreeMap<u64, u64>,
    pub(super) view_for_layer: BTreeMap<u64, u64>,
    pub(super) ca_transaction_depth: u32,
    pub(super) ca_dirty: bool,
    pub(super) cgproviders: BTreeMap<u64, Vec<u8>>,
    pub(super) cgimages: BTreeMap<u64, CgImage>,
    pub(super) cgcontexts: BTreeMap<u64, CgContext>,
    pub(super) ct_fonts: BTreeMap<u64, (crate::font::FontKind, f64)>,
    pub(super) ct_attrstrings: BTreeMap<u64, (String, crate::font::FontKind, f64)>,
    pub(super) ct_lines: BTreeMap<u64, u64>,
    pub(super) uifonts: BTreeMap<u64, (crate::font::FontKind, f64)>,
}
