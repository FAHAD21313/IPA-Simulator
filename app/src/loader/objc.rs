//! Objective-C runtime core of the loader.
//!
//! Extracted from loader.rs in the Cycle-15 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns modelled objc_msgSend dispatch (class/selector
//! resolution, modelled-class fast paths, guest IMP invocation
//! contract), modelled object allocation, class lookup, and IMP
//! search along the superclass chain. Class metadata itself is
//! fabricated and stored by the parent loader module; Swift
//! metadata lives in loader.rs (pending swift_meta split).

use std::collections::BTreeMap;

/// Owned state of the objc subsystem (Cycle-17 ownership pass):
/// previously flat fields on `LoadedImage`, now a cohesive
/// state-owning component borrowed through `LoadedImage`.
#[derive(Debug, Default)]
pub(super) struct ObjcState {
    pub(super) external_classes: BTreeMap<String, u64>,
    pub(super) selector_cache: BTreeMap<String, u64>,
}

use super::LoadedImage;

impl LoadedImage {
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
            "count" if self.foundation.nsarray_store.contains_key(&receiver) => {
                self.foundation.nsarray_store[&receiver].len() as u64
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
            "objectAtIndex:" if self.foundation.nsarray_store.contains_key(&receiver) => {
                self.foundation.nsarray_store[&receiver]
                    .get(arg2 as usize)
                    .copied()
                    .unwrap_or(0)
            }
            "firstObject" if self.foundation.nsarray_store.contains_key(&receiver) => {
                self.foundation.nsarray_store[&receiver]
                    .first()
                    .copied()
                    .unwrap_or(0)
            }
            "lastObject" if self.foundation.nsarray_store.contains_key(&receiver) => {
                self.foundation.nsarray_store[&receiver]
                    .last()
                    .copied()
                    .unwrap_or(0)
            }
            "operatingSystemVersion" if self.foundation.processinfo_singleton == Some(receiver) => {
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
            "operatingSystemVersionString"
                if self.foundation.processinfo_singleton == Some(receiver) =>
            {
                let text = format!(
                    "Version {} (Build {})",
                    self.profile.os_version_string(),
                    self.profile.os_build
                );
                self.modelled_nsstring(&text)
            }
            "processInfo" if self.class_name(receiver).as_deref() == Some("NSProcessInfo") => {
                if self.foundation.processinfo_singleton.is_none() {
                    self.foundation.processinfo_singleton = self.token_object("NSProcessInfo", 16);
                }
                self.foundation.processinfo_singleton.unwrap_or(0)
            }
            "alloc" => self.alloc_object(receiver).unwrap_or(0),
            "init" | "retain" | "autorelease" => receiver,
            "release" => 0,
            "class" => self.memory.read_u64(receiver).unwrap_or(0),
            "stringForKey:" | "objectForKey:" | "arrayForKey:" | "dictionaryForKey:"
                if self.foundation.user_defaults_singleton == Some(receiver) =>
            {
                // No defaults have been written to the store yet.
                0
            }
            "boolForKey:" | "integerForKey:" | "doubleForKey:" | "floatForKey:"
                if self.foundation.user_defaults_singleton == Some(receiver) =>
            {
                0
            }
            "standardUserDefaults"
                if self.class_name(receiver).as_deref() == Some("NSUserDefaults") =>
            {
                if let Some(singleton) = self.foundation.user_defaults_singleton {
                    singleton
                } else {
                    match self.alloc_object(receiver) {
                        Some(object) => {
                            self.foundation.user_defaults_singleton = Some(object);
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
                .graphics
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
            "bounds" if self.ui.uiscreen_singleton == Some(receiver) => {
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
            "nativeBounds" if self.ui.uiscreen_singleton == Some(receiver) => {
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
            "scale" | "nativeScale" if self.ui.uiscreen_singleton == Some(receiver) => {
                self.profile.scale.to_bits()
            }
            "maximumFramesPerSecond" if self.ui.uiscreen_singleton == Some(receiver) => {
                self.profile.max_refresh_hz
            }
            "traitCollection" if self.ui.uiscreen_singleton == Some(receiver) => {
                self.trait_collection()
            }
            "horizontalSizeClass" if self.ui.trait_singleton == Some(receiver) => {
                if self.profile.orientation.is_landscape() {
                    2
                } else {
                    1
                }
            }
            "verticalSizeClass" if self.ui.trait_singleton == Some(receiver) => {
                if self.profile.orientation.is_landscape() {
                    1
                } else {
                    2
                }
            }
            "userInterfaceIdiom" if self.ui.trait_singleton == Some(receiver) => 0,
            "displayScale" if self.ui.trait_singleton == Some(receiver) => {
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
            "name" if self.ui.uidevice_singleton == Some(receiver) => {
                let n = self.profile.device_name.clone();
                self.modelled_nsstring(&n)
            }
            "model" | "localizedModel" if self.ui.uidevice_singleton == Some(receiver) => {
                let n = self.profile.device_family.clone();
                self.modelled_nsstring(&n)
            }
            "systemName" if self.ui.uidevice_singleton == Some(receiver) => {
                let n = self.profile.os_name.clone();
                self.modelled_nsstring(&n)
            }
            "systemVersion" if self.ui.uidevice_singleton == Some(receiver) => {
                let n = self.profile.os_version_string();
                self.modelled_nsstring(&n)
            }
            "userInterfaceIdiom" if self.ui.uidevice_singleton == Some(receiver) => 0,
            "orientation" if self.ui.uidevice_singleton == Some(receiver) => {
                self.profile.orientation.ui_device_value()
            }
            "delegate" if self.ui.uiapplication_singleton == Some(receiver) => {
                self.ui.app_delegate.unwrap_or(0)
            }
            "keyWindow" if self.ui.uiapplication_singleton == Some(receiver) => {
                self.ui.key_window.unwrap_or(0)
            }
            "windows" if self.ui.uiapplication_singleton == Some(receiver) => {
                match self.external_class("NSArray") {
                    Some(cls) => match self.alloc_object(cls) {
                        Some(obj) => {
                            let elems = self.ui.key_window.into_iter().collect();
                            self.foundation.nsarray_store.insert(obj, elems);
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
                self.ui.window_scene.insert(receiver, arg2);
                receiver
            }
            "setRootViewController:" => {
                self.ui.window_root.insert(receiver, arg2);
                self.graphics.ca_dirty = true;
                receiver
            }
            "rootViewController" => self.ui.window_root.get(&receiver).copied().unwrap_or(0),
            "makeKeyAndVisible" => {
                self.ui.key_window = Some(receiver);
                self.graphics.ca_dirty = true;
                receiver
            }
            "initWithName:sessionRole:" => {
                if let Some(name) = self.ui.scene_delegate_class_name.clone()
                    && let cls = self.objc_class_by_name(&name)
                    && cls != 0
                {
                    self.ui.config_delegate_class.insert(receiver, cls);
                }
                receiver
            }
            "delegateClass" => self
                .ui
                .config_delegate_class
                .get(&receiver)
                .copied()
                .unwrap_or(0),
            "setDelegateClass:" => {
                self.ui.config_delegate_class.insert(receiver, arg2);
                receiver
            }
            "frame" | "bounds" => {
                if sret == 0 {
                    0
                } else {
                    let frame = self
                        .graphics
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
        self.objc.external_classes.get(name).copied()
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
}
