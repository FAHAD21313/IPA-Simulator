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
        // Framework-specific modelled dispatch (Cycle 17): each
        // framework module owns its selector handlers; the
        // central match below keeps only generic ObjC behaviour.
        // Order preserves the previous arm precedence.
        if let Some(result) =
            self.foundation_msg_send(receiver, &selector, fp_args, sret, arg2, arg3, arg4, arg5)
        {
            return result;
        }
        if let Some(result) =
            self.uikit_msg_send(receiver, &selector, fp_args, sret, arg2, arg3, arg4, arg5)
        {
            return result;
        }
        if let Some(result) =
            self.quartz_msg_send(receiver, &selector, fp_args, sret, arg2, arg3, arg4, arg5)
        {
            return result;
        }
        if let Some(result) =
            self.darwin_msg_send(receiver, &selector, fp_args, sret, arg2, arg3, arg4, arg5)
        {
            return result;
        }
        match selector.as_str() {
            "alloc" => self.alloc_object(receiver).unwrap_or(0),
            "init" | "retain" | "autorelease" => receiver,
            "release" => 0,
            "class" => self.memory.read_u64(receiver).unwrap_or(0),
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
