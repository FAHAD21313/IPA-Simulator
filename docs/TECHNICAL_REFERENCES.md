# Technical references

Official technical references consulted for the specification-driven
implementation (pure-Rust clean-room; nothing here is linked or
copied into the simulator — these documents define the ABIs and
behaviours modelled in `app/src`). Recorded per cycle so future
refactoring can re-verify each modelled mechanism against its
source of truth.

## Swift runtime ABI (swift-6.0.3-RELEASE, swiftlang/swift)

- `stdlib/public/core/StringObject.swift` — `_StringObject` layout:
  word0 = `_countAndFlagsBits` (heap: count in low 48 bits, flags
  isASCII/isNFC/isNativelyStored/isTailAllocated in bits 60..63;
  small: first 8 inline bytes), word1 = discriminated object
  (heap: storage address biased by `nativeBias` 32 with
  discriminator nibble; small: remaining inline bytes plus
  discriminator/count in the top byte, `0xE0|count` ASCII /
  `0xA0|count` non-ASCII; foreign: bit60). Used to fix every
  modelled Swift String producer/consumer (previously reversed).
- `stdlib/public/runtime/ErrorObject.h`, `include/swift/Runtime/Error.h`
  — Darwin SwiftError box layout, `swift_allocError` BoxPair,
  `swift_getErrorValue` out-struct (cycle 7).
- `include/swift/ABI/Metadata.h`, `MetadataValues.h`,
  `ValueWitnessTable.h`, `include/swift/ABI/ValueWitness.def` —
  canonical metadata header (VW at meta-8), witness table layout,
  generic metadata patterns, value-witness order (cycle 7).
- `lib/Demangling/Demangler.cpp` — binary typeref grammar:
  symbolic references (kind 0x01 direct / 0x02 indirect),
  `Sg` = `Optional<...>` (`demangleStandardSubstitution`), `_`
  FirstElementMarker + `p` protocol-list type (existentials).

## SwiftProtobuf (apple/swift-protobuf, main)

- `Documentation/INTERNALS.md` — generated-code patterns: field
  storage templates, proto2/prot3 optional presence semantics
  (a field can *have a value* while being unset; `hasX` properties
  are distinct from Swift `Optional`), generated `isInitialized`
  (recursive required-field checks, short-circuited when no
  sub-object has required fields), visitor traversal machinery.
- `Sources/SwiftProtobuf/Message+BinaryAdditions.swift` —
  `serializedBytes(partial:options:)`: checks `isInitialized`
  first, then the `requiredSize < 0x7fff_ffff` guard, throwing
  `BinaryEncodingError.missingRequiredFields` for *both* failures
  (the size-overflow reuse is load-bearing evidence: a huge
  computed size throws the same error as a missing field).
- `Sources/SwiftProtobuf/BinaryEncodingError.swift` — case order
  (`anyTranscodeFailure` = 0, `missingRequiredFields` = 1), also
  matched against the guest binary's field descriptor.
- `Sources/SwiftProtobuf/Message.swift` — `Message` protocol
  requirements (init, protoMessageName, isInitialized,
  unknownFields get/set, decodeMessage, traverse, ...) used to
  map witness-table indices in the guest thunk.
- `Sources/SwiftProtobuf/Visitor.swift` — Visitor requirement
  order (singular String = req13 at table+0x70,
  singular Message = req16 at table+0x88, repeated String =
  req31), default forwarding implementations.
- `Sources/SwiftProtobuf/BinaryEncodingSizeVisitor.swift` —
  per-field size accumulation (`serializedSize`), string/repeated
  size formulas driven by `utf8.count`.
- `Sources/SwiftProtobuf/BinaryEncoder.swift` — encoder layout
  (`pointer`, `buffer`) and varint/tag serialization used by the
  guest encode path.

## Apple UIKit lifecycle

- <https://developer.apple.com/documentation/uikit/about-the-app-launch-sequence>
  — launch order: `main()` → `UIApplicationMain` (creates
  UIApplication + delegate) → `application(_:willFinishLaunchingWithOptions:)`
  → state restoration → `application(_:didFinishLaunchingWithOptions:)`
  → scene preparation / `scene(_:willConnectTo:options:)` → UI
  displayed, then run-loop life-cycle events. (Fetched via the
  documentation JSON endpoint
  `https://developer.apple.com/tutorials/data/documentation/uikit/about-the-app-launch-sequence.json`.)
- <https://developer.apple.com/documentation/uikit/uiapplicationdelegate>
  — delegate callbacks incl. will/didFinishLaunching returning
  `Bool`, scene-configuration vending. Basis for the next cycle's
  modelled `UIApplicationMain` run-loop/window work (the sample
  app has no scene manifest, so the legacy delegate path applies).

## Guest-evidence references (reverse-engineered from the sample binary)

- `objc2-foundation` 0.2.2 `src/string.rs` (`initWithBytes:length:encoding:`
  via `msg_send_id!`, panics on nil result) — the guest's Rust
  Foundation bindings; identified via the panic location string.
- Rust `backtrace` crate gimli symbolizer (`symbolize/gimli.rs`) —
  secondary panic during panic-hook backtrace capture; `__Unwind_RaiseException`
  remains an explicit loud failure in the simulator (no guest
  unwinder yet).
- dyld TLS descriptors (`tlv_descriptor { thunk, key, data }`):
  `__tlv_bootstrap` replaces the thunk with a fast thunk and
  stores the block in `data` (+16) — verified against guest code
  at main `0xb75da0`/`0xb75d38` and every `__DataStorage` getter
  call site (self passed in x20).
- Foundation `Data`/`__DataStorage` internals as observed in
  guest code: Data words (offset|count packed word0, storage
  pointer tagged by form in word1 bits 62..63), storage-form
  resolution in `withUnsafeBytes`, and the guest `Data(count:)`
  allocation sequence.

## Earlier cycles (still load-bearing)

- Swift 6.0.3 `Metadata.h`/`ProtocolConformance.cpp` (witness
  instantiation), `RelativePointer.h` (relative/indirectable
  pointers), AARCHMRS ISA tables (generated decode table),
  Mach-O/dyld chained-fixup formats (`fixup-chains.h`).
