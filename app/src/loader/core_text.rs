//! CoreText modelling (fonts, attributed strings, lines) of
//! the loader.
//!
//! Extracted in the Cycle-17 ownership pass (see
//! docs/decisions/ADR-0007-module-decomposition.md). Owns
//! CTFont/CTLine creation and the (recorded, not rasterised)
//! line-draw path into bitmap contexts; state lives in
//! `super::graphics::GraphicsState`. CF dictionary storage
//! lives in `super::darwin`.

use super::{LoadedImage, graphics::DrawOp};

impl LoadedImage {
    pub fn ct_font_create(&mut self, name_obj: u64, size: f64) -> Option<u64> {
        let name = self
            .darwin
            .cfstring_store
            .get(&name_obj)
            .cloned()
            .unwrap_or_default();
        let kind = crate::font::FontKind::from_name(&name);
        let object = self.token_object("CTFont", 16)?;
        self.graphics.ct_fonts.insert(object, (kind, size));
        Some(object)
    }

    pub fn cf_attributed_string_create(&mut self, string_obj: u64, attrs: u64) -> Option<u64> {
        let text = self.darwin.cfstring_store.get(&string_obj)?.clone();
        // Resolve font (kind+size) from the attributes dictionary:
        // any value that is a known CTFont supplies both.
        let mut found = (crate::font::FontKind::SfPro, 0.0f64);
        if let Some(dict) = self.darwin.cf_dictionaries.get(&attrs) {
            for value in dict.values() {
                if let Some(f) = self.graphics.ct_fonts.get(value) {
                    found = *f;
                    break;
                }
            }
        }
        let object = self.token_object("CFAttributedString", 16)?;
        self.graphics
            .ct_attrstrings
            .insert(object, (text, found.0, found.1));
        Some(object)
    }

    pub fn ct_line_create(&mut self, attr_string: u64) -> Option<u64> {
        if !self.graphics.ct_attrstrings.contains_key(&attr_string) {
            return None;
        }
        let object = self.token_object("CTLine", 16)?;
        self.graphics.ct_lines.insert(object, attr_string);
        Some(object)
    }

    pub fn ct_line_draw(&mut self, line: u64, ctx: u64) {
        let attr = match self.graphics.ct_lines.get(&line) {
            Some(a) => *a,
            None => return,
        };
        let (text, font, size) = match self.graphics.ct_attrstrings.get(&attr) {
            Some(v) => v.clone(),
            None => return,
        };
        let Some(c) = self.graphics.cgcontexts.get_mut(&ctx) else {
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
        self.graphics.ca_dirty = true;
    }

    /// Text of a CFString/NSString object (cfstring store first,
    /// then the canonical NSString layout {isa, refcount, bytes*, len}).
    pub fn string_object_text(&self, object: u64) -> String {
        if let Some(s) = self.darwin.cfstring_store.get(&object) {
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
}
