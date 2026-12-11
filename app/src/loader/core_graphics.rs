//! CoreGraphics modelling (CGColor, CGImage providers/images,
//! bitmap contexts) of the loader.
//!
//! Extracted in the Cycle-17 ownership pass (see
//! docs/decisions/ADR-0007-module-decomposition.md). Owns the
//! CGColor/CGContext recording surface; state lives in
//! `super::graphics::GraphicsState`, shared types in
//! `super::graphics`. Layer-tree behaviour is in
//! `super::quartz_core`; text drawing in `super::core_text`.

use super::{
    LoadedImage,
    graphics::{CgContext, CgImage, DrawOp, affine_concat, transform_rect},
};

impl LoadedImage {
    /// `CGColorCreateDeviceRGB` (and Generic/SRGB variants):
    /// allocate a color object carrying the four components.
    pub fn cgcolor_create(&mut self, r: f64, g: f64, b: f64, a: f64) -> Option<u64> {
        let isa = self.external_class("CGColor")?;
        let object = self.alloc(32, 8)?;
        self.memory.write_u64(object, isa).ok()?;
        self.memory.write_u64(object + 8, 1u64 << 32).ok()?;
        self.graphics.cgcolors.insert(object, [r, g, b, a]);
        Some(object)
    }

    pub fn cgcolor_components(&self, object: u64) -> Option<[f64; 4]> {
        self.graphics.cgcolors.get(&object).copied()
    }

    pub fn cg_provider_create_with_data(&mut self, data_ptr: u64, len: u64) -> Option<u64> {
        let len = usize::try_from(len).ok()?;
        if len > 64 * 1024 * 1024 {
            return None;
        }
        let bytes = self.memory.read_bytes(data_ptr, len).ok()?;
        let object = self.token_object("CGDataProvider", 16)?;
        self.graphics.cgproviders.insert(object, bytes);
        Some(object)
    }

    pub fn cg_provider_create_with_cfdata(&mut self, cfdata: u64) -> Option<u64> {
        let bytes = self.darwin.cfdata_store.get(&cfdata)?.clone();
        let object = self.token_object("CGDataProvider", 16)?;
        self.graphics.cgproviders.insert(object, bytes);
        Some(object)
    }

    /// `CGDataProviderCopyData`: a fresh CFData holding the bytes.
    pub fn cg_provider_copy_cfdata(&mut self, provider: u64) -> Option<u64> {
        let bytes = self.graphics.cgproviders.get(&provider)?.clone();
        let object = self.token_object("CFData", 16)?;
        self.darwin.cfdata_store.insert(object, bytes);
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
        self.graphics.cgimages.insert(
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
            let src = self.graphics.cgimages.get(&image)?;
            (
                src.ops.clone(),
                src.bits_per_component,
                src.bits_per_pixel,
                src.bytes_per_row,
            )
        };
        let object = self.token_object("CGImage", 16)?;
        self.graphics.cgimages.insert(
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
        self.graphics.cgimages.get(&object)
    }

    pub fn bitmap_context_create(&mut self, width: u64, height: u64) -> Option<u64> {
        let object = self.token_object("CGContext", 16)?;
        self.graphics.cgcontexts.insert(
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
            let c = self.graphics.cgcontexts.get(&ctx)?;
            (c.width, c.height, c.ops.clone())
        };
        let object = self.token_object("CGImage", 16)?;
        self.graphics.cgimages.insert(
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
        let t = self.graphics.cgcontexts.get(&ctx)?.transform;
        Some(transform_rect(rect, &t))
    }

    pub fn cg_context_set_fill_color(&mut self, ctx: u64, rgba: [f64; 4]) {
        if let Some(c) = self.graphics.cgcontexts.get_mut(&ctx) {
            c.fill = rgba;
        }
    }

    pub fn cg_context_fill_rect(&mut self, ctx: u64, rect: [f64; 4]) {
        let (rect, fill) = match (
            self.ctx_transform_rect(ctx, rect),
            self.graphics.cgcontexts.get(&ctx),
        ) {
            (Some(r), Some(c)) => (r, c.fill),
            _ => return,
        };
        if let Some(c) = self.graphics.cgcontexts.get_mut(&ctx) {
            c.ops.push(DrawOp::Fill { rect, rgba: fill });
        }
        self.graphics.ca_dirty = true;
    }

    pub fn cg_context_clear_rect(&mut self, ctx: u64, rect: [f64; 4]) {
        let Some(rect) = self.ctx_transform_rect(ctx, rect) else {
            return;
        };
        if let Some(c) = self.graphics.cgcontexts.get_mut(&ctx) {
            c.ops.push(DrawOp::Clear { rect });
        }
        self.graphics.ca_dirty = true;
    }

    pub fn cg_context_draw_image(&mut self, ctx: u64, rect: [f64; 4], image: u64) {
        let Some(rect) = self.ctx_transform_rect(ctx, rect) else {
            return;
        };
        if let Some(c) = self.graphics.cgcontexts.get_mut(&ctx) {
            c.ops.push(DrawOp::Image { rect, image });
        }
        self.graphics.ca_dirty = true;
    }

    pub fn cg_context_save_gstate(&mut self, ctx: u64) {
        if let Some(c) = self.graphics.cgcontexts.get_mut(&ctx) {
            c.gstate_stack.push((c.fill, c.transform));
        }
    }

    pub fn cg_context_restore_gstate(&mut self, ctx: u64) {
        if let Some(c) = self.graphics.cgcontexts.get_mut(&ctx)
            && let Some((fill, transform)) = c.gstate_stack.pop()
        {
            c.fill = fill;
            c.transform = transform;
        }
    }

    pub fn cg_context_concat_transform(&mut self, ctx: u64, m: [f64; 6]) {
        if let Some(c) = self.graphics.cgcontexts.get_mut(&ctx) {
            c.transform = affine_concat(&c.transform, &m);
        }
    }
}
