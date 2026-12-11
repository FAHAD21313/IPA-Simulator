//! Swift runtime metadata subsystem of the loader.
//!
//! Extracted from loader.rs in the Cycle-15/16 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md and the
//! debt register in docs/architecture/module-inventory.md).
//!
//! Owns modelled Swift type metadata: symbolic typeref decoding,
//! metadata records and generic instantiation, value-witness
//! (vw) operations, witness-table preparation/resolution,
//! nominal descriptor naming and String describing, relative
//! pointer helpers, native error boxes, and modelled object /
//! array-buffer allocation stamp helpers. Outcome types
//! (TypeMetadataOutcome, WitnessOutcome) stay in the parent
//! module as storage-level contracts.

use std::collections::BTreeMap;

/// Owned state of the swift subsystem (Cycle-17 ownership pass):
/// previously flat fields on `LoadedImage`, now a cohesive
/// state-owning component borrowed through `LoadedImage`.
#[derive(Debug, Default)]
pub(super) struct SwiftState {
    pub(super) witness_tables: BTreeMap<(u64, u64), u64>,
    pub(super) type_metadata_cache: BTreeMap<Vec<u8>, u64>,
    pub(super) instantiate_trampoline: u64,
    pub(super) descriptor_metadata: BTreeMap<(u64, bool), u64>,
    pub(super) pending_access: Vec<(u64, bool)>,
    pub(super) optional_by_payload: BTreeMap<u64, u64>,
    pub(super) vw_trampolines: [u64; 8],
    pub(super) existential_metadata: BTreeMap<(u64, bool), u64>,
    pub(super) main_actor_singleton: Option<u64>,
}

use super::{
    LoadedImage, TypeMetadataOutcome, WITNESS_FIRST_REQUIREMENT_OFFSET, WitnessOutcome,
    parse_nominal_name,
};

impl LoadedImage {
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
    pub(super) fn metadata_record(&mut self, key: &[u8]) -> u64 {
        if let Some(&va) = self.swift.type_metadata_cache.get(key) {
            return va;
        }
        let Some(template) = self.alloc(16, 8) else {
            return 0;
        };
        self.memory
            .write_u64(template + 8, self.swift.instantiate_trampoline)
            .ok();
        let Some(base) = self.alloc(72, 8) else {
            return 0;
        };
        self.memory.write_u64(base, template).ok();
        let va = base + 8;
        self.swift.type_metadata_cache.insert(key.to_vec(), va);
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
                if let Some(&va) = self.swift.existential_metadata.get(&(descriptor, optional)) {
                    return TypeMetadataOutcome::Ready(va);
                }
                let va = self.make_modelled_existential(descriptor, optional);
                if va != 0 {
                    self.swift
                        .existential_metadata
                        .insert((descriptor, optional), va);
                    return TypeMetadataOutcome::Ready(va);
                }
                return TypeMetadataOutcome::Ready(self.type_by_mangled_name(name_ptr, len));
            }
            let flags = self.rd32s(descriptor);
            // Generic nominal descriptors need instantiation
            // arguments; keep the fabricated-record fall-back.
            if flags & 0x80 == 0
                && let Some(&va) = self.swift.descriptor_metadata.get(&(descriptor, optional))
            {
                return TypeMetadataOutcome::Ready(va);
            }
            if flags & 0x80 == 0 {
                if optional
                    && let Some(&payload) = self.swift.descriptor_metadata.get(&(descriptor, false))
                {
                    let va = self.make_optional_metadata(payload);
                    if va != 0 {
                        self.swift
                            .descriptor_metadata
                            .insert((descriptor, true), va);
                        return TypeMetadataOutcome::Ready(va);
                    }
                }
                if let Some(func) = self.rel_direct(descriptor + 12) {
                    self.swift.pending_access.push((descriptor, optional));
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
        let Some((descriptor, optional)) = self.swift.pending_access.pop() else {
            return canonical;
        };
        if canonical == 0 {
            return 0;
        }
        self.swift
            .descriptor_metadata
            .insert((descriptor, false), canonical);
        if optional {
            let va = self.make_optional_metadata(canonical);
            if va != 0 {
                self.swift
                    .descriptor_metadata
                    .insert((descriptor, true), va);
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
        for (i, slot) in self.swift.vw_trampolines.iter().enumerate() {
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
        for (i, slot) in self.swift.vw_trampolines.iter().enumerate() {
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
        if let Some(&va) = self
            .swift
            .type_metadata_cache
            .get(b"Foundation.URL".as_slice())
        {
            return va;
        }
        let va = self.modelled_metadata(0x200, 0, 16, 7, 7, 0);
        if va != 0 {
            self.swift
                .type_metadata_cache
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
        if let Some(&va) = self.swift.optional_by_payload.get(&payload) {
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
        for (i, slot) in self.swift.vw_trampolines.iter().enumerate() {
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
        self.swift.optional_by_payload.insert(payload, meta);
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
    pub(super) fn swift_string_pair(&mut self, text: &str) -> (u64, u64) {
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
    pub(super) fn descriptor_name(&self, descriptor: u64) -> Option<String> {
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
        for (key, va) in &self.swift.type_metadata_cache {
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
            && self.memory.read_u64(template + 8).unwrap_or(0) == self.swift.instantiate_trampoline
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
        if let Some(&table) = self.swift.witness_tables.get(&(conformance_va, type_va)) {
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
        self.swift
            .witness_tables
            .insert((conformance_va, type_va), table);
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

    /// `_swift_dynamicCastObjCClass(object, metatype)`: return the
    /// object when its ObjC class is the metatype's class (or a
    /// known mutable subclass of it), else 0.
    pub fn swift_dynamic_cast_objc_class(&mut self, object: u64, metatype: u64) -> u64 {
        if object == 0 || metatype == 0 {
            return 0;
        }
        // Target class name from the metatype.
        let target = self
            .objc
            .external_classes
            .iter()
            .find(|(_, va)| **va == metatype)
            .map(|(name, _)| name.clone())
            .or_else(|| {
                self.swift
                    .type_metadata_cache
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
}
