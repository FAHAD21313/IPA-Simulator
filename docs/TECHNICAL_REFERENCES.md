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

## Virtual device profile (cycle 9)

Default profile: iPhone 18 Pro Max, identifier `iPhone19,7`,
iOS 27.2 (build 24B119), 440x956 points, 1320x2868 pixels,
scale 3.0, ProMotion up to 120 Hz. Verified against:

- Apple, "iPhone 18 Pro and 18 Pro Max — Technical Specifications"
  <https://www.apple.com/iphone-18-pro/specs/>: 6.9-inch display,
  2868-by-1320-pixel resolution at 460 ppi, ProMotion adaptive
  refresh up to 120 Hz, iOS 27.
- Model identifier `iPhone19,7` = iPhone 18 Pro Max (global/C2
  variant): EveryMac iPhone 18 Pro Max (A3473) specs; DeviceAtlas
  iOS hardware identification table; The Apple Wiki firmware
  identifiers (iPhone19,3 US / iPhone19,7 elsewhere).
- iOS 27.2 RTM build 24B119 (26 Oct 2026): BetaWiki
  "iOS 27.2 build 24B119"; Apple Developer releases feed
  (developer.apple.com/news/releases). 24B119 is the public
  device build (a second same-day build 24B91020 is unlisted).
- Apple Developer Documentation (JSON endpoints):
  `uikit/uiscreen/bounds` (points, orientation-aware),
  `uikit/uiscreen/scale` / `nativebounds` / `nativescale`,
  `uikit/uiwindowscene` ("A scene that manages one or more
  windows"), `uikit/uiview/safeareainsets`,
  `dispatch/dispatchqueue/main`, `corefoundation/cfrunloop`,
  `uikit/about-the-app-launch-sequence` (main → UIApplicationMain
  → willFinishLaunching → didFinishLaunching → scene connect →
  run loop), `uikit/uiapplicationdelegate` (incl.
  `application(_:configurationForConnectingScene:session:)`).

Safe-area inset values (portrait 59/0/34/0, landscape
0/59/21/59) follow the Dynamic Island iPhone class values
documented for `UIView.safeAreaInsets` on current Pro Max
hardware; they are reported-identity values in the profile,
not simulated capabilities.

## Cycle 10 references

- Apple Developer Documentation (JSON endpoints):
  `uikit/uiapplicationmain` (`UIApplicationMain` never returns
  during normal execution; the app delegate callbacks and the
  run loop are driven by it),
  `uikit/transitioning-to-the-uikit-scene-based-life-cycle`
  (scene manifest declares scene support; the delegate
  supplies a `UISceneConfiguration` via
  `application(_:configurationForConnectingSceneSession:options:)`
  and the scene delegate builds its window in
  `scene(_:willConnectToSession:options:)`),
  `corefoundation/cfrunloop` (run-loop sources, timers,
  modes; blocking waits until work or a stop condition),
  `swiftui/uihostingcontroller` (hosting controller used to
  embed SwiftUI content in a UIKit hierarchy; consulted while
  following the guest's root-view-controller construction).
- Assets.car (compiled asset catalog) rendition records:
  48-byte records with a 20-byte name field, u16 fields, and a
  u32 data offset at +32, followed by the rendition payload
  (for colors: color-space i32 + RGBA components). Empirically
  validated against the sample catalog; see the cycle-10 note
  in `IMPLEMENTATION_REPORT.md` on the exact payload base
  still being backlog.

## Cycle 11 references

- Apple objc4 `runtime/Messengers.subproj/objc-msg-arm.s`
  (opensource-apple mirror): `_objc_msgSendSuper` searches
  from `super->class` inclusive ("the class to search"), while
  `_objc_msgSendSuper2` first loads `super->class->superclass`
  ("SUBCLASS of the class to search") before lookup.
- ARM A-profile A64 ISA (CSINC): pseudocode
  `if ConditionHolds(cond) then result = X[n] else result =
  X[m] + 1` (the increment is on the FALSE branch only).
- Swift stdlib `AssertCommon.swift`: `_unimplementedInitializer`
  prints "when an unimplemented initializer gets called by the
  Objective-C runtime" via
  `_swift_stdlib_reportUnimplementedInitializer` then traps.
- Apple Developer Documentation (JSON endpoints):
  `uikit/uiviewcontroller/init(nibname:bundle:)` (designated
  initializer; storyboards use init(coder:) instead).
- stremio-core v0.69.2 (embedded commit
  `087dbe0f504c9f37db5002894cd4270ec6dbcbad`, "Merge v0.69.2
  into apple-upstream", recovered from guest cargo-checkout
  paths): `src/runtime/env.rs` (`EnvError::Other` message
  format `Other error: {message}`), `src/models/ctx/error.rs`,
  `src/types/profile/settings.rs`.
- Rust std `library/std/src/sys/pal/unix/time.rs`
  (nightly-aarch64-apple-darwin toolchain in guest):
  `Timespec::now` unwraps `cvt(clock_gettime(...))` then
  `Timespec::new(tv_sec, tv_nsec).unwrap()`; `Timespec::new`
  Apple compensation and `InvalidData "invalid timestamp"`.
- Darwin/libSystem: `__error()` errno cell, `strerror_r`
  XSI semantics, clock ids 0..=8 (`sys/time.h`:
  REALTIME/VIRTUAL/PROF/MONOTONIC/UPTIME_RAW/
  MONOTONIC_RAW/MONOTONIC_RAW_APPROX/PROCESS_CPUTIME_ID/
  THREAD_CPUTIME_ID), barrier encodings DMB/DSB/ISB
  (CRn=0011 hint space).

## Cycle 12 references

- Apple libpthread (apple-oss-distributions/libpthread):
  per-thread stack/TLS allocation semantics consulted while
  verifying stack-frame ownership and per-thread storage.
- dyld `libdyld/threadLocalHelpers.s`: `__tlv_get_addr`
  (arm64) - key at descriptor+8, offset at +12, per-thread
  allocation via TPIDRRO_EL0 array, lazy
  `ThreadLocalVariables::instantiateVariable` on first use;
  fast thunk preserves all registers except x0/x16/x17.
- Rust std `library/std/src/thread/local.rs`: `LocalKey`
  lazy-initialization state layout consulted for the TLS
  init-flag byte traced in the faulting path.
- Libc `include/_time.h` `clockid_t` enum: REALTIME=0,
  MONOTONIC_RAW=4, MONOTONIC_RAW_APPROX=5, MONOTONIC=6,
  UPTIME_RAW=8, UPTIME_RAW_APPROX=9,
  PROCESS_CPUTIME_ID=12, THREAD_CPUTIME_ID=16.
- ARM A-profile A64 ISA (DDI0487): DMB/DSB/ISB barrier
  semantics and encodings; CSINC pseudocode (cycle 11).

## Cycle 13 references

- ARM A-profile A64 ISA (DDI0487)/AAPCS64: logical-immediate
  operand rules - `Rn=31` is ZR in all forms; `Rd=31` is SP
  (ZeroExtend) for AND/ORR/EOR immediate and ZR for ANDS
  (pseudocode: `if d == 31 then SP = ZeroExtend(result)`);
  CSINC pseudocode (cycle 11); SIMD ZIP/UZP/TRN permute
  element semantics.
- Apple "Writing ARM64 code for Apple platforms" + AAPCS64:
  stack pointer conventions (SP-aware instruction forms).
- Rust std (nightly-aarch64-apple-darwin toolchain embedded
  in guest; sources consulted at rust-lang/rust main, matching
  the guest's `Timespec::new` behaviour):
  `library/std/src/sys/pal/unix/time.rs`,
  `library/std/src/thread/local.rs` (LocalKey lazy init),
  `library/std/src/thread/mod.rs` (ThreadInner layout/clone
  for spawn), `core::num::niche_types::Nanoseconds`.
- Rust reference `type-layout.html` / `MaybeUninit`
  documentation for the clone-struct padding analysis.

## Cycle 18 references

- ARM A-profile A64 ISA (DDI0487) instruction pseudocode,
  consulted directly per instruction: CAS/CASA/CASL/CASAL
  (`X{regsize}(s) = ZeroExtend(data)` — loaded value returns in
  Rs, Rt is the conditionally-stored operand), CASB/CASH
  (8/16-bit forms, regsize 32 writeback), CASP/CASPA/CASPL/CASPAL
  (o2=0,o1=1,Rt2=11111, bit31=0, even Rs/Rt else UNDEF),
  LDXP/STXP (elsize = 32<<sz, size field 10/11), LDAR/STLR
  (o2=1,o1=0, Rs=Rt2=11111; plain acquire/release load/store),
  CLREX (clear exclusive monitor), exclusive-monitor semantics
  (`SetExclusiveMonitors` granule marking, implementation-defined
  spurious failure allowances). Mirror consulted:
  https://www.scs.stanford.edu/~zyedidia/arm64/ (CAS/CASB/CASP/
  LDXP/LDAR/STLR pages, 2026-03_rel).
- ARM DDI0602 / AAPCS64 (abi-aa): HFA (homogeneous floating-point
  aggregate) return rules cited for the recorded CGRect/
  UIEdgeInsets sret-vs-v0..v3 defect (SD-13, not fixed here).

## Cycle 14 references

- ARM A-profile A64 ISA (DDI0487), AdvSIMD modified-immediate
  pseudocode `AdvSIMDExpandImm(op, cmode, imm8)`: cmode=1110
  op=1 is the 64-bit per-bit-expanded form (imm8 bit b ->
  0xFF at byte b); op=1 (MVNI) inverts the expanded lane
  value within its element width. Implemented once in
  `crate::isa::expand_simd_imm`, shared by translator and
  interpreter.
- libpthread / dyld semantics for the cooperative thread
  runtime: pthread mutex ownership + timed waits,
  condvar signal/broadcast wake-one/wake-all handoff,
  `pthread_join` exit-value delivery, TLS block keying by
  (descriptor, thread) per dyld `threadLocalHelpers.s`,
  per-thread `errno` storage. Scheduling is deterministic
  cooperative rotation on a single host thread (quantum
  100k guest instructions via the translator budget gate /
  interpreter executed-delta), so `Decoded::Barrier`
  (DMB/DSB/ISB) remains a sound nop: guest threads never
  execute simultaneously.
- Tokio 1.52.1 `runtime/scheduler/multi_thread` (guest
  panic path "Cannot start a runtime from within a
  runtime"): `Runtime::block_on` context check - the
  divergence under investigation next cycle.

## Cycle 19/19.1 references

- ARM A-profile A64 ISA (DDI0487) instruction pseudocode consulted
  per family: ADD/SUB immediate/extended/shifted (SP operand1 rule),
  ADC/SBC carry pseudocode, CCMP/CCMN o2 bit, EXTR concatenation,
  REV/REV16/REV32, DecodeBitMasks (S == levels reserved),
  MOV-wide hw validation, SDIV/UDIV remainder rules.

## Cycle 20 references

- ARM DDI0487M.d (local corpus): C1 floating-point data-processing
  pseudocode (DP3 o1/o2 sign formulation for FMADD/FMSUB/FNMADD/
  FNMSUB; FMLA/FMLS accumulated forms), C5.2.8 FPCR field layout
  (AHP26 DN25 FZ24 RMode23:22 Stride21:20 FZ16(19) Len18:16
  IDE15 EBF13 IXE12 UFE11 OFE10 DZE9 IOE8 NEP2 AH1 FIZ0; RMode
  00 RN / 01 RP / 10 RM / 11 RZ; AH=1 alternate model: RN ignoring
  RMode + flush-in/out), C5.2.10 FPSR layout (QC27 IDC7 IXC4 UFC3
  OFC2 DZC1 IOC0; bits31:28 RES0 in AArch64), C5.2.8/C5.2.10
  "Accessing" encodings (FPCR S3_3_C4_C4_0, FPSR S3_3_C4_C4_1),
  D23.3 MRS/MSR template (bits31:22=1101010100, L=bit21,
  op0=bits20:19, op1=bits18:16, CRn=bits15:12, CRm=bits11:8,
  op2=bits7:5), floating-point exceptions chapter (cumulative-bit
  trap-suppression rules per FPCR.*E enables).
- Intel 64/IA-32 SDM vol.2 (local corpus, doc 325383-093):
  VFMADD213SS/SD encodings (VEX.LIG.66.0F38.W A9; W selects
  SS/SD), MXCSR layout (RC bits14:13: 00 RN/01 RD/10 RU/11 RZ;
  FTZ15, DAZ6, masks 11:7, flags 5:0) and LDMXCSR/STMXCSR
  (0F AE /2,/3) for the FPCR->MXCSR synchronisation mapping.
- AAPCS64 (abi-aa aapcs64.rst §SIMD and Floating-Point registers):
  FPSR/FPCR field summary (exception-control bits 8-12, rounding
  22-23, flush-to-zero 24, AH/FIZ 0-1; QC as Advanced-SIMD-only
  cumulative saturation bit).

## XNU Mach VM (local corpus `references/05-darwin-xnu`, Cycle 21.1)

- `xnu/osfmk/mach/kern_return.h` — kern_return_t constants
  (KERN_SUCCESS 0, KERN_INVALID_ADDRESS 1, KERN_PROTECTION_FAILURE
  2, KERN_NO_SPACE 3, KERN_INVALID_ARGUMENT 4, KERN_INVALID_TASK
  16).
- `xnu/osfmk/mach/vm_statistics.h` — VM_FLAGS_* values
  (ANYWHERE 0x0001, OVERWRITE 0x4000) and the
  VM_FLAGS_USER_ALLOCATE mask accepted from userspace.
- `xnu/osfmk/vm/vm_map.c` — vm_map_enter/vm_map_protect semantics:
  size/offset validation, fixed-vs-anywhere allocation,
  set_maximum max-vector handling, KERN_PROTECTION_FAILURE when
  current exceeds maximum.
- `xnu/osfmk/vm/vm_user.c` — mach_vm_allocate_external /
  vm_deallocate / vm_protect user entry points and flag filtering.
  (Semantics consulted; no code copied into the simulator.)

## Itanium C++ ABI exception handling + libc++abi (Cycle 22)

- `references/11-libc-libcpp/itanium-cxx-abi/abi-eh.html` —
  two-phase unwind protocol, personality actions
  (_UA_SEARCH_PHASE/_CLEANUP_PHASE/_HANDLER_FRAME/_FORCE_UNWIND),
  LSDA action-record semantics, foreign vs native exceptions.
- `llvm-project-llvmorg-19.1.7/libcxxabi/src/cxa_personality.cpp`
  — `scan_eh_tab` reference behaviour mirrored host-side: catch-all
  (null typeinfo) matches everything incl. foreign, typed catches
  never catch foreign exceptions, exception-spec stops foreign
  search, cleanup actions (ttypeIndex 0).
- `libcxxabi/src/cxa_exception.h` — LP64 `__cxa_exception` layout
  (reserve/referenceCount/exceptionType at +16 … unwindHeader at
  +96; thrown type at `_Unwind_Exception* - 80` for native
  exact-match typed catches).
- `libcxxabi/src/private_typeinfo.{h,cpp}` — `__shim_type_info`
  (name at +8) and `can_catch` dispatch (derived-to-base matching
  is NOT modelled host-side; exact identity/name only, SD-25).
- DWARF `.eh_frame` CFI (CIE `z` augmentations P/L/R, CIE_pointer
  conventions, DW_EH_PE encodings) as implemented in
  `loader/unwind.rs`; Mach-O arm64 encodings are
  pers 0x9B / lsda+fde 0x1B (verified on the shipped sample:
  9,105 FDEs / 208 CIEs indexed in tests).

## Earlier cycles (still load-bearing)

- Swift 6.0.3 `Metadata.h`/`ProtocolConformance.cpp` (witness
  instantiation), `RelativePointer.h` (relative/indirectable
  pointers), AARCHMRS ISA tables (generated decode table),
  Mach-O/dyld chained-fixup formats (`fixup-chains.h`).
