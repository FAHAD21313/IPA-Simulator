//! QuartzCore modelling (CALayer tree, transactions, flattening)
//! of the loader.
//!
//! Extracted in the Cycle-17 ownership pass (see
//! docs/decisions/ADR-0007-module-decomposition.md). Owns the
//! layer-tree state transitions and the pure `flatten_nodes`
//! projection from layer tree to window-space rects; state
//! lives in `super::graphics::GraphicsState`.

use std::collections::BTreeMap;

use super::{
    LoadedImage,
    graphics::{CaNode, CgImage, DrawOp, FlatOp, FlatRect},
};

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

impl LoadedImage {
    pub fn ca_transaction_begin(&mut self) {
        self.graphics.ca_transaction_depth += 1;
    }

    pub fn ca_transaction_commit(&mut self) {
        self.graphics.ca_transaction_depth = self.graphics.ca_transaction_depth.saturating_sub(1);
        if self.graphics.ca_transaction_depth == 0 {
            self.graphics.ca_dirty = true;
        }
    }

    pub fn ca_transaction_flush(&mut self) {
        self.graphics.ca_dirty = true;
    }

    pub(super) fn ca_node(&mut self, object: u64) -> &mut CaNode {
        self.graphics.ca_nodes.entry(object).or_default()
    }

    /// The `CALayer` associated with a view object (allocated once),
    /// mirroring the view's frame/background at creation time.
    pub fn layer_for_view(&mut self, view: u64) -> Option<u64> {
        if let Some(&layer) = self.graphics.layer_for_view.get(&view) {
            return Some(layer);
        }
        let class = self.external_class("CALayer")?;
        let layer = self.alloc_object(class)?;
        self.graphics.layer_for_view.insert(view, layer);
        self.graphics.view_for_layer.insert(layer, view);
        let frame = self
            .graphics
            .ca_nodes
            .get(&view)
            .map(|n| n.frame)
            .unwrap_or([0.0; 4]);
        let bg = self
            .graphics
            .ca_nodes
            .get(&view)
            .and_then(|n| n.background_color);
        let node = self.ca_node(layer);
        node.is_layer = true;
        node.frame = frame;
        node.background_color = bg;
        Some(layer)
    }

    pub(super) fn ca_sync_layer(&mut self, view: u64) {
        if let Some(&layer) = self.graphics.layer_for_view.get(&view) {
            let (frame, bg) = match self.graphics.ca_nodes.get(&view) {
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
        let dirty = self.graphics.ca_dirty;
        self.graphics.ca_dirty = false;
        dirty
    }

    pub fn flatten_visible(&mut self) -> Vec<FlatRect> {
        self.graphics.ca_dirty = false;
        flatten_nodes(
            &self.graphics.ca_nodes,
            &self.graphics.cgcolors,
            &self.graphics.view_for_layer,
            &self.graphics.cgimages,
        )
    }
}

impl LoadedImage {
    /// QuartzCore modelled selector dispatch (CALayer property accessors), extracted from the central objc_msg_send in the Cycle-17 ownership pass. Returns None when no QuartzCore handler matches.
    #[allow(clippy::too_many_arguments)] // register-shaped ObjC call
    pub(super) fn quartz_msg_send(
        &mut self,
        receiver: u64,
        selector: &str,
        fp_args: [f64; 4],
        _sret: u64,
        arg2: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Option<u64> {
        Some(match selector {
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
                self.graphics.ca_dirty = true;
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
            _ => return None,
        })
    }
}
