//! Foundation modelling subsystem of the loader.
//!
//! Extracted from loader.rs in the Cycle-16 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns the modelled Foundation bridging surface: Swift Data
//! to Objective-C bridging (Data storage objects, NSArray
//! snapshots), selector registration, and modelled NSString
//! construction used by the ObjC runtime core. CoreFoundation
//! types (CFData/CFString/timers/runloop) live in loader/
//! darwin.rs; UIKit objects in loader/uikit.rs.

use std::collections::BTreeMap;

/// Owned state of the foundation subsystem (Cycle-17 ownership pass):
/// previously flat fields on `LoadedImage`, now a cohesive
/// state-owning component borrowed through `LoadedImage`.
#[derive(Debug, Default)]
pub(super) struct FoundationState {
    pub(super) nsarray_store: BTreeMap<u64, Vec<u64>>,
    pub(super) user_defaults_singleton: Option<u64>,
    pub(super) processinfo_singleton: Option<u64>,
}

use super::LoadedImage;

impl LoadedImage {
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
        if let Some(&va) = self.objc.selector_cache.get(&name) {
            return va;
        }
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        let Some(va) = self.alloc(bytes.len() as u64, 8) else {
            return 0;
        };
        self.memory.write_bytes(va, &bytes).ok();
        self.objc.selector_cache.insert(name, va);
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
        self.swift.main_actor_singleton == Some(object) && object != 0
    }

    /// The shared `MainActor` executor singleton.
    pub fn main_actor(&mut self) -> Option<u64> {
        if let Some(a) = self.swift.main_actor_singleton {
            return Some(a);
        }
        let object = self.token_object("MainActor", 16)?;
        self.swift.main_actor_singleton = Some(object);
        Some(object)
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
        self.foundation.nsarray_store.insert(object, elems);
        Some(object)
    }
}

impl LoadedImage {
    /// Foundation modelled selector dispatch (NSArray/NSData/NSString/NSProcessInfo/NSUserDefaults), extracted from the central objc_msg_send in the Cycle-17 ownership pass. Returns None when no Foundation handler matches; the caller (objc_msg_send) keeps generic ObjC behaviour as fallback.
    #[allow(clippy::too_many_arguments)] // register-shaped ObjC call
    pub(super) fn foundation_msg_send(
        &mut self,
        receiver: u64,
        selector: &str,
        _fp_args: [f64; 4],
        sret: u64,
        arg2: u64,
        arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Option<u64> {
        Some(match selector {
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
            _ => return None,
        })
    }
}
