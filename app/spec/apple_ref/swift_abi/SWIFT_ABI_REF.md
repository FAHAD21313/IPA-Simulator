# Swift Runtime ABI reference (ARM64) — offsets summary

> Spec-only reference for a 100% pure-Rust reimplementation. Do not link
> libswiftCore or any C/C++ Swift runtime; reproduce these layouts in Rust.

## Provenance

- Source: `swiftlang/swift`, branch `main`, commit
  `a1e7ab7c3ae281c0205836b9301f53201f4015b3` (verified as current `main`
  via GitHub API on 2026-12-10; committer date 2026-12-10).
- Raw files fetched from `raw.githubusercontent.com/swiftlang/swift/main/...`
  and stored here preserving upstream paths. Line citations below are
  `file:line` relative to this `swift_abi/` directory.

| Local path | Bytes | Role |
|---|---:|---|
| `include/swift/ABI/HeapObject.h` | 790 | Shim: forwards to `swift/shims/HeapObject.h` |
| `stdlib/public/SwiftShims/swift/shims/HeapObject.h` | 11605 | **HeapObject layout + ARM64 pointer/tag masks** |
| `stdlib/public/SwiftShims/swift/shims/RefCount.h` | 56953 | **InlineRefCounts bit layout** |
| `stdlib/public/SwiftShims/swift/shims/SwiftStddef.h` | 2234 | Support include of the above |
| `stdlib/public/SwiftShims/swift/shims/System.h` | 9823 | Support include (pointer-width/target constants) |
| `include/swift/ABI/System.h` | 790 | Shim: forwards to shims/System.h |
| `include/swift/Runtime/HeapObject.h` | 40974 | Runtime heap-object APIs (retain/release internals) |
| `include/swift/Runtime/Config.h` | 32475 | **SWIFT_CLASS_IS_SWIFT_MASK definition** |
| `include/swift/Runtime/Metadata.h` | 47961 | Runtime metadata APIs |
| `include/swift/Runtime/ExistentialContainer.h` | 3681 | **Existential container layouts** |
| `include/swift/ABI/Metadata.h` | 209772 | **TargetMetadata / ClassMetadata / descriptors** |
| `include/swift/ABI/MetadataValues.h` | 119994 | **Kinds, flags, NumWords_ValueBuffer** |
| `include/swift/AST/ProtocolConformance.h` | 54062 | AST-level conformance (compiler, not runtime layout) |
| `include/swift/SILOptimizer/Utils/Existential.h` | 6313 | The only `Existential.h` under `include/swift/` — SIL optimizer utility, **not** runtime ABI |

Important naming reality check:

- There is **no** `swift/ABI/Existential.h` on `main`. Runtime existential
  metadata structs live in `ABI/Metadata.h` (`TargetExistentialTypeMetadata`
  etc.) and container layouts in `Runtime/ExistentialContainer.h`.
- `AST/ProtocolConformance.h` describes compiler AST conformance objects.
  The runtime byte layout is `TargetProtocolConformanceDescriptor` in
  `ABI/Metadata.h:2881`.

## ARM64 assumptions used below

- Pointer size 8, `StoredPointer`/`StoredSize` 8 bytes, little-endian.
- Header fields annotated `__ptrauth_*` in C++ are pointer-authenticated on
  real Apple hardware. A pure-Rust simulator that does not use PAC should
  store plain untagged pointers in those slots (and mask auth bits when
  reading foreign binaries). Offsets are unaffected by PAC.
- "Canonical pointer P" = the metadata pointer stored in objects / returned
  by the runtime. The allocation ("full metadata") starts *before* P —
  see §3. This is the single most common Swift-ABI mistake.

## 1. HeapObject (instance header)

`stdlib/public/SwiftShims/swift/shims/HeapObject.h:47-53,128-136`

| Offset | Size | Field |
|---:|---:|---|
| +0 | 8 | `metadata` — pointer to heap metadata (§3/§4); doubles as ObjC `isa` |
| +8 | 8 | `refCounts` (`InlineRefCounts`) — **pure-Swift objects only** |
| — | — | Header total **16 bytes** on 64-bit (`SWIFT_ABI_HEAP_OBJECT_HEADER_SIZE_64`, static_assert `sizeof(HeapObject)==2*sizeof(void*)`) |

- The `refCounts` member is documented as the members "not shared by a
  standard Objective-C instance" (H:40-43): an ObjC-backed Swift object
  (NSObject subclass) carries only the 8-byte metadata/isa word; its
  refcounting is the ObjC runtime's, with `metadata` serving as `isa`.
- Embedded-runtime variant (not used by iOS apps): `embeddedRefcount`
  uintptr at +8 instead (H:73).

### InlineRefCounts bits (u64 at object+8)

`RefCount.h:241-284` (64-bit offsets), `:785-795` (initialization)

| Bits | Field | Notes |
|---:|---|---|
| 0 | PureSwiftDealloc | 1 = dealloc without ObjC runtime callout |
| 1..31 | UnownedRefCount | 31 bits |
| 32 | IsDeiniting | |
| 33..62 | StrongExtraRefCount | visible strong count = this + 1 (`RefCount.h:888,999`) |
| 63 | UseSlowRC | 1 = side-table encoding (below) |

- **New object**: `RefCountBits(strongExtra=0, unowned=1)` →
  word = `0b11` = **3** (`RefCount.h:786-787,445-448`).
- **Immortal**: low 32 bits all 1, StrongExtra=2, UseSlowRC=1 →
  `(1<<63) | (2<<33) | 0xFFFF_FFFF` (`RefCount.h:412,433-438`).
  `isImmortal` test: low32 == mask-full, and (strict form) bit63 set
  (`RefCount.h:388-394`).
- **Side-table encoding** (UseSlowRC=1, not immortal): bits 0..61 =
  `sideTablePtr >> 3`, bit62 = SideTableMark=1, bit63 = 1
  (`RefCount.h:277-284,458-461`).
- Weak/unowned counts beyond the inline field live in the side table
  (`HeapObjectSideTableEntry`); getting a weak count with no side table
  and not immortal is 0 by construction in a fresh Rust allocator —
  encode your own side table or saturate, but keep the bit layout above
  for binary compatibility with real binaries.

## 2. Kind word and metadata bounds

- Every metadata's first word at the address point is `Kind`
  (`ABI/Metadata.h:265-285`). For class metadata this word is instead the
  metaclass ISA pointer (ObjC interop); for non-class metadata it is the
  `MetadataKind` enumeration.
- `TargetMetadataBounds` (`ABI/Metadata.h:239-259`, stored out-of-line in
  descriptors, not in metadata itself): `NegativeSizeInWords` (u32),
  `PositiveSizeInWords` (u32); address-point offset from allocation start
  = `NegativeSizeInWords * 8`.

## 3. Full-metadata prefix (before the canonical pointer)

`ABI/Metadata.h:143-205,534-586`

Heap metadata (classes and other heap types), prefix = 24 bytes.
Canonical pointer P points at `Kind`/ISA word:

| Address | Field |
|---|---|
| P-24 | `layoutString` (type layout string pointer) |
| P-16 | `destroy` (HeapObjectDestroyer function pointer) |
| P-8 | `ValueWitnesses` (value witness table pointer) |
| P+0 | `Kind` / metaclass ISA (see §4) |

Non-heap type metadata (struct/enum/etc.), prefix = 16 bytes:
`layoutString` at P-16, `ValueWitnesses` at P-8, `Kind` at P+0.

Caveat from the headers (M:563-568,850): an ObjC class object viewed as
heap metadata has **no** such prefix — `asFullMetadata()` is only valid
for true Swift type metadata. Distinguish with the Data bit in §4.

## 4. Class metadata at the address point (ObjC-interop variant)

`ABI/Metadata.h:835-920` (base + interop) and `:938-997` (class fields);
`ClassFlags` is `enum class : uint32_t` (`MetadataValues.h:412`).

| Offset | Size | Field |
|---:|---:|---|
| +0 | 8 | ISA word: metaclass pointer for classes (Kind slot) |
| +8 | 8 | `Superclass` (null for root class) |
| +16 | 8 | `CacheData[0]` (runtime-owned, ObjC-compatible cache) |
| +24 | 8 | `CacheData[1]` |
| +32 | 8 | `Data` — low bits select class kind; **bit 1 (`SWIFT_CLASS_IS_SWIFT_MASK` = 2 on Apple platforms, `Runtime/Config.h:156-158`) set ⇒ true Swift type metadata** (`isTypeMetadata()`, M:913-919). Legacy/non-Apple uses bit 0; `setAsTypeMetadata()` flips bits 0-1 (M:1170-1188) |
| +40 | 4 | `Flags` (ClassFlags word) |
| +44 | 4 | `InstanceAddressPoint` (bytes before address point; 16 for pure Swift, 8 for ObjC-backed) |
| +48 | 4 | `InstanceSize` (total instance bytes incl. header) |
| +52 | 2 | `InstanceAlignMask` |
| +54 | 2 | `Reserved` |
| +56 | 4 | `ClassSize` (metaclass instance size) |
| +60 | 4 | `ClassAddressPoint` |
| +64 | 8 | `Description` (pointer to class context descriptor; null = artificial subclass) |
| +72 | 8 | `IVarDestroyer` (function pointer or null) |
| +80… | — | Trailing members: superclass members first (recursively), then parent-metadata reference, generic args, tabulated vtable entries (M:999-1004) — variable layout, not fixed offsets |

Layout is deliberately ObjC-`class`-compatible in its first five words
(isa/superclass/cache/vtable/data ↔ Kind/Superclass/CacheData/Data):
compare §4 with the ObjC class dump in
`../stremio_bundle/stremio_symbols_map.json` (467 classes).

## 5. Struct/enum (value) metadata

`ABI/Metadata.h:1355-1362`: `Kind` at +0, `Description` (signed pointer
to value-type context descriptor) at +8. Generic arguments, if any,
trail after the fixed part. Value witnesses/layout are reached via the
§3 prefix, never at positive offsets.

## 6. Context descriptors (in `__swift5_types` etc.)

`ABI/Metadata.h:3137-3142,3222-3225`; kinds in
`ABI/MetadataValues.h:1992-2023`.

| Offset | Size | Field |
|---:|---:|---|
| +0 | 4 | `Flags` — `kind = Flags & 0x1F` (low 5 bits) |
| +4 | 4 | `Parent` (relative int32 → parent context descriptor) |
| +8 | 4 | `Name` (relative int32 → NUL-terminated name string) — Module, Protocol and all type descriptors (Class=16, Struct=17, Enum=18 … Type_Last=31) |

Kinds: Module=0, Extension=1, Anonymous=2, Protocol=3, OpaqueType=4,
Class=16, Struct=17, Enum=18 (19..31 nominal-type range).
Relative-pointer semantics used by the Stremio extractor: target address
= address of the pointer field itself + signed int32 value. Stremio's
`__swift5_types` entries are int32 relative pointers to these descriptors
(1043 entries: 295 Class / 575 Struct / 173 Enum — see symbols map).

## 7. Existential containers

`Runtime/ExistentialContainer.h:22-33,78-94`;
`NumWords_ValueBuffer = 3` (`ABI/MetadataValues.h:46`).

Opaque (non-class-bounded) existential, ARM64:

| Offset | Field |
|---:|---|
| +0 | `Buffer` (3 words = 24 bytes inline value storage) |
| +24 | `Type` (existential type metadata pointer) |
| +32… | witness table pointers, in protocol order |

Class-bounded existential: contained object pointer at +0 (8 bytes),
witness tables at +8…. Weak/unowned variants wrap the same slot with
weak/unowned reference semantics.

## 8. Protocol conformance descriptor (runtime layout)

`ABI/Metadata.h:2881-2926`, `ConformanceFlags` (`MetadataValues.h:814`,
u32-based). Fixed prefix in declaration order, all relative slots are
4-byte int32 offsets from their own field address:

| Offset* | Field |
|---:|---|
| +0 | `Protocol` (relative → protocol descriptor) |
| next | `TypeRef` (type reference; interpretation by `Flags` type-reference kind, `MetadataValues.h:552-578`) |
| next | `WitnessTablePattern` (relative → witness table / pattern) |
| next | `Flags` (ConformanceFlags, u32) |

\*Exact byte offsets depend on `TargetTypeReference`'s stored width,
whose definition is in a support header not fetched here; the field
*order* above is normative from M:2916-2926. Trailing objects follow the
fixed part (generic requirements, resilient witnesses, etc.).

## 9. ARM64 heap-object pointer masks

`stdlib/public/SwiftShims/swift/shims/HeapObject.h:174-201` selects the
`__arm64__`/64-bit branch: `SwiftSpareBitsMask`,
`ObjCReservedBitsMask` (+ `ObjCReservedLowBits`), and bridge-object tag
bits come from `SWIFT_ABI_*` constants parameterized in the shims'
`System.h`. For a non-PAC Rust simulator: store plain pointers; when
*reading* real iOS binaries, mask spare/tag bits using those constants
before dereferencing (the constants themselves are in the fetched
`System.h` chain — grep `SWIFT_ABI_ARM64` there).

## Rust implementation checklist (from these offsets)

1. Allocator returns 16-byte-header objects for pure Swift classes,
   8-byte-header (isa-only) for ObjC-backed classes; `InstanceSize` /
   `InstanceAddressPoint` in class metadata must match what you allocate.
2. Initialize word+8 to `3` for new pure-Swift objects; implement
   retain/release on bits 33..62 (+1 visible), bit32 deiniting, bit63
   slow path; immortal objects use the §1 immortal encoding.
3. Metadata allocation must reserve the §3 prefix *before* the canonical
   pointer returned in `HeapObject.metadata`; `destroy` at P-16 is what
   your deallocator calls.
4. Class metadata: set `Data` bit1 on Apple targets, `InstanceSize` at
   +48 is the authoritative allocation size for `swift_allocObject`.
5. When parsing real binaries (e.g. Stremio `__swift5_types`), relative
   int32 pointers are field-relative — see §6.
