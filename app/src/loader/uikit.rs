//! UIKit modelling subsystem of the loader.
//!
//! Extracted from loader.rs in the Cycle-16 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns the modelled UIKit surface backed by loader state:
//! UIScreen/UIDevice/trait-collection objects, the key-window
//! bookkeeping behind the modelled UIApplicationMain lifecycle,
//! UIColor asset-colour resolution (Assets.car components), and
//! UIFont construction. Scene/app lifecycle state machines stay
//! in the backends (cpu::ui_launch, engine ui_launch); this
//! module is the shared guest-side object model they query.

use std::collections::BTreeMap;

/// Owned state of the ui subsystem (Cycle-17 ownership pass):
/// previously flat fields on `LoadedImage`, now a cohesive
/// state-owning component borrowed through `LoadedImage`.
#[derive(Debug, Default)]
pub(super) struct UiState {
    pub(super) uiscreen_singleton: Option<u64>,
    pub(super) uidevice_singleton: Option<u64>,
    pub(super) trait_singleton: Option<u64>,
    pub(super) uiapplication_singleton: Option<u64>,
    pub(super) app_delegate: Option<u64>,
    pub(super) key_window: Option<u64>,
    pub(super) window_root: BTreeMap<u64, u64>,
    pub(super) window_scene: BTreeMap<u64, u64>,
    pub(super) config_delegate_class: BTreeMap<u64, u64>,
    pub(super) has_scene_configurations: bool,
    pub(super) scene_delegate_class_name: Option<String>,
    pub(super) assets_car: Vec<u8>,
}

use super::LoadedImage;

impl LoadedImage {
    /// Cached UIScreen singleton object.
    pub fn uiscreen(&mut self) -> u64 {
        if let Some(s) = self.ui.uiscreen_singleton {
            return s;
        }
        let Some(cls) = self.external_class("UIScreen") else {
            return 0;
        };
        let obj = self.alloc_object(cls).unwrap_or(0);
        self.ui.uiscreen_singleton = Some(obj);
        obj
    }

    /// Cached UIDevice singleton object.
    pub fn uidevice(&mut self) -> u64 {
        if let Some(s) = self.ui.uidevice_singleton {
            return s;
        }
        let Some(cls) = self.external_class("UIDevice") else {
            return 0;
        };
        let obj = self.alloc_object(cls).unwrap_or(0);
        self.ui.uidevice_singleton = Some(obj);
        obj
    }

    /// Cached UITraitCollection singleton (main-screen traits).
    pub fn trait_collection(&mut self) -> u64 {
        if let Some(s) = self.ui.trait_singleton {
            return s;
        }
        let Some(cls) = self.external_class("UITraitCollection") else {
            return 0;
        };
        let obj = self.alloc_object(cls).unwrap_or(0);
        self.ui.trait_singleton = Some(obj);
        obj
    }

    /// Record the UIApplication + delegate pair at launch so
    /// modelled `delegate`/`windows`/`keyWindow` queries answer.
    pub fn note_uiapplication(&mut self, app: u64, delegate: u64) {
        self.ui.uiapplication_singleton = Some(app);
        self.ui.app_delegate = Some(delegate);
    }

    /// Key window object, if the guest made one key.
    #[allow(dead_code)] // used by tests; lifecycle reads via key_window_root
    pub fn key_window(&self) -> Option<u64> {
        self.ui.key_window
    }

    /// Delegate class recorded for a UISceneConfiguration object
    /// (via `setDelegateClass:` or modelled init), if any.
    pub fn config_delegate_class_of(&self, config: u64) -> u64 {
        self.ui
            .config_delegate_class
            .get(&config)
            .copied()
            .unwrap_or(0)
    }

    /// Root view controller of the key window, if set.
    pub fn key_window_root(&self) -> Option<u64> {
        self.ui
            .key_window
            .and_then(|w| self.ui.window_root.get(&w).copied())
    }

    /// Best-effort Assets.car color extraction: find the rendition
    /// record for `name` (48-byte records: name[20], u16 fields,
    /// data offset u32 at +32), then interpret the data at
    /// candidate CAR bases as (colorSpace i32, RGBA doubles) and
    /// validate ranges. Returns None when nothing validates.
    fn car_color_components(&self, name: &str) -> Option<[f64; 4]> {
        let car = &self.ui.assets_car;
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

    pub(super) fn make_uifont(
        &mut self,
        class_va: u64,
        kind: crate::font::FontKind,
        size: f64,
    ) -> u64 {
        match self.alloc_object(class_va) {
            Some(object) => {
                self.graphics.uifonts.insert(object, (kind, size));
                object
            }
            None => 0,
        }
    }
}

impl LoadedImage {
    /// Whether the bundle declares scene configurations
    /// (host-set after load from Info.plist).
    pub fn has_scene_configurations(&self) -> bool {
        self.ui.has_scene_configurations
    }

    /// Host setter applied after loading (Info.plist facts).
    pub fn set_has_scene_configurations(&mut self, value: bool) {
        self.ui.has_scene_configurations = value;
    }

    /// Default scene delegate class name from Info.plist, if any.
    pub fn scene_delegate_class_name(&self) -> Option<String> {
        self.ui.scene_delegate_class_name.clone()
    }

    /// Host setter applied after loading (Info.plist facts).
    pub fn set_scene_delegate_class_name(&mut self, value: Option<String>) {
        self.ui.scene_delegate_class_name = value;
    }

    /// Host setter for the bundle Assets.car bytes.
    pub fn set_assets_car(&mut self, value: Vec<u8>) {
        self.ui.assets_car = value;
    }
}

impl LoadedImage {
    /// UIKit modelled selector dispatch (UIFont/UIScreen/UIDevice/UIWindow/scene configuration/UIColor), extracted from the central objc_msg_send in the Cycle-17 ownership pass. Returns None when no UIKit handler matches.
    #[allow(clippy::too_many_arguments)] // register-shaped ObjC call
    pub(super) fn uikit_msg_send(
        &mut self,
        receiver: u64,
        selector: &str,
        fp_args: [f64; 4],
        sret: u64,
        arg2: u64,
        arg3: u64,
        arg4: u64,
        arg5: u64,
    ) -> Option<u64> {
        Some(match selector {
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
            _ => return None,
        })
    }
}
