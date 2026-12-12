# ipa-simulator

A Windows compatibility layer, written entirely in Rust, whose long-term goal is to run
iOS IPA applications natively on Windows (no full-device emulation): a Mach-O loader,
a Darwin-to-Win32 translation layer, and clean-room reimplementations of Apple's
Objective-C runtime and frameworks (Foundation, then UIKit).

This spec covers **phase 1** (load + interpret to the first external call) and
**phase 2** (`run --trace`: keep executing past imported calls, recording each one).
Later phases (window/UI) reuse the same crates.

## CLI

```
ipa-simulator inspect [--json] <ipa>
ipa-simulator run [--json] [--trace] [--max-calls <n>] [--gui] [--window-smoke] <ipa>
```

For `run`, `--json`, `--trace`, `--max-calls <n>`, `--gui` and `--window-smoke` may appear in any order after the
subcommand and before the path; each at most once. `--max-calls` requires `--trace` and
a positive integer. `--gui` requires `--trace`; `--window-smoke` requires `--gui`.
For `inspect`, only `--json` (immediately after the subcommand) is
accepted. `inspect` prints bundle and Mach-O facts and exits. `run` loads the main
executable and executes it (below) until the first external call, then prints that call
and exits 0; with `--trace` it instead follows the phase-2 rules below.

Inputs: one `.ipa` file path. No stdin. Phase-1 test target, already downloaded:
`samples/Stremio-2.1.4-29-plain.ipa` (Stremio 2.1.4 build 29, `com.stremio.pal`,
88,270,094 bytes, main binary 16,992,648 bytes, ARM64, iOS 15.0+, `cryptid=0`,
`LC_MAIN` entryoff `0x1d87f0`).

## `inspect` output

Text (default), exactly these lines in this order:

```
bundle: <CFBundleIdentifier>
executable: <CFBundleExecutable>
version: <CFBundleShortVersionString> (<CFBundleVersion>)
minimum_os: <MinimumOSVersion>
arch: arm64
entry_point: 0x<hex, no padding>
crypt_id: <int>
linked_libraries:
  <one linked-library install name per line, Mach-O load-command order>
embedded_frameworks:
  <name, e.g. KSPlayer>            (alphabetical, only the executable members of
  ...                               Payload/*.app/Frameworks/*.framework/)
```
or the single line `embedded_frameworks: (none)` when there are none.

JSON (`--json`): pretty-printed (2-space indent) object plus a trailing newline, keys
in this order: `bundle_id`, `executable`, `version`, `build`, `minimum_os`, `arch`,
`entry_point` (hex string), `crypt_id` (int), `linked_libraries` (strings, load-command
order), `embedded_frameworks` (objects `{"name": ..., "size": <executable bytes>}`,
alphabetical by name).

## `run` behaviour (phase 1)

1. Unpack the IPA in memory, read `Info.plist`, take the main executable named there.
2. Parse its Mach-O (a fat file's `arm64` slice is used; phase 1 does not run
   embedded frameworks).
3. Load segments at their preferred `vmaddr` (`__PAGEZERO` is not mapped and faults on
   access). Apply dyld chained fixups: walk each segment's chain pages, resolve rebase
   entries to absolute VAs (preferred base ⇒ identity), and record every bind entry as
   `got_va -> (symbol, library install name)`. Legacy `LC_DYLD_INFO(ONLY)` bind/lazy-bind
   opcodes are also resolved into the same map.
4. Start the pure-Rust ARM64 interpreter (behind a `CpuBackend` trait; a JIT replaces it
   later) directly at `LC_MAIN` — dyld initializers are **not** run in phase 1.
   Initial state: `x0..x30 = 0`, `NZCV = 0`, `lr = 0`,
   `sp = align_up(last_segment_vm_end, 0x1000) + 0x100000` (a 1 MiB descending stack
   lives directly below it), `pc = __TEXT.vmaddr + LC_MAIN.entryoff`.
5. The interpreter implements the A64 subset needed on the path (pair load/store with
   pre/post-index, `mov` register/immediate, `add/sub` immediate, `adrp/adr`,
   `bl/b/ret`, unsigned `ldr/str`, `cmp`, conditional/unconditional branches), and
   fails on anything else (exit 5, below). It stops after 10,000,000 executed
   instructions.
6. **First external call** = the interpreter is about to fetch an instruction whose
   address lies in the main executable's `__stubs` section, or it fetches an `svc`.
   For a stub, the symbol is resolved by decoding the stub's `adrp`+`ldr` pair to its
   GOT slot and looking the slot up in the bind map from step 3 (`<unknown>` for both
   symbol and library when the slot is not in the map). The stub's own instructions are
   never executed; the branch that reached it counts as executed, an `svc` does not.

`run` output, stub kind (text):

```
first_external_call:
  kind: stub-import
  symbol: <symbol>
  library: <install name>
  stub: 0x<stub address>
  pc: 0x<address of branch into stub>
  instructions_executed: <int>
  x0: 0x<hex>   (likewise x1..x7)
  sp: 0x<hex>
  lr: 0x<hex>
```

`svc` kind replaces `symbol`/`library`/`stub` with the single line
`immediate: 0x<svc immediate>`. With `--json` the same data is one pretty object with
keys `kind`, then (`symbol`, `library`, `stub`) or (`immediate`), then `pc`,
`instructions_executed`, `registers` (`x0`..`x7` hex strings), `sp`, `lr`.
All hex is lowercase without padding. Predicted Stremio result (verified by
disassembling the real binary): symbol `_objc_opt_self`, library
`/usr/lib/libobjc.A.dylib`, stub `0x100b941f4`, pc `0x1001d8810`,
x0 `0x100f03620`, `instructions_executed: 8`.

## Phase 2: `run --trace`

Trace mode executes like `run`, except that reaching an imported stub does not stop
the run:

- Each stub arrival is recorded (snapshot at arrival, branch counted as executed,
  exactly as in phase 1), then `x0` is set to 0 and execution resumes at `lr`.
  Returning 0 is a placeholder, not an implementation of the imported function.
- `--max-calls <n>` (default 100) caps the number of recorded stub calls. When the
  cap is reached the run stops immediately after recording that call.
- An `svc` is recorded as a final event and stops the run (it is not returned from).
- The 10,000,000-instruction limit still applies.
- Every run ends with a `stop_reason`: `max-calls`, `svc`, `unsupported-instruction`,
  `memory-fault`, or `instruction-limit`. The first two exit 0; the last three also
  print the usual phase-1 error line to stderr and exit 5 — but the trace collected
  so far is still printed to stdout in all cases.

Text output, exactly:

```
trace:
  1. stub-import <symbol> (<library>)
     stub: 0x<hex>
     pc: 0x<branch pc>
     x0: 0x<hex>   (likewise x1..x7)
     sp: 0x<hex>
     lr: 0x<hex>
  2. svc 0x<immediate>
     pc: 0x<hex>
     x0: 0x<hex>   (likewise x1..x7)
     sp: 0x<hex>
     lr: 0x<hex>
stop_reason: <reason>
calls: <number of recorded events, svc included>
instructions_executed: <int>
```

JSON output is one pretty object: `calls` (each entry `index`, `kind`, then for stubs
`symbol`/`library`/`stub` or for svc `immediate`, then `pc`, `registers` {x0..x7},
`sp`, `lr`), then `stop_reason`, `instructions_executed`.

Predicted Stremio trace with `--max-calls 3`: `_objc_opt_self` (pc `0x1001d8810`),
then `_objc_opt_self` again (same pc, sp `0x101213fa0`), then
`_$ss11CommandLineO10unsafeArgvSpySpys4Int8VGSgGvgZ` (pc `0x1001d8708`,
sp `0x101213fb0`); `instructions_executed: 28`.

## Phase 3: trace return policies

Trace-mode stub returns are no longer always 0. A built-in table keyed by exact
symbol name decides the `x0` value set before resuming at `lr` (no other register,
flag, memory or stack effect; this is a return-value placeholder, not a real
implementation of the function):

- `identity` (return `x0` unchanged): `_objc_retain`, `_objc_retainAutorelease`,
  `_objc_retainAutoreleaseReturnValue`, `_objc_retainAutoreleasedReturnValue`,
  `_objc_autorelease`, `_swift_retain`, `_swift_retain_n`, `_swift_bridgeObjectRetain`.
- `zero` (return 0): everything else, including `_objc_release`, `_objc_storeStrong`,
  `_swift_release`, `_swift_bridgeObjectRelease`, `_objc_opt_self` and all
  `objc_msgSend*` variants.

Each recorded stub event gains a `return_policy` field (`identity` or `zero`:
text line after the header line, JSON key after `library`); `svc` events never
return and have no such field. Limits are unchanged (10,000,000 instructions;
`--max-calls` default 100, raised manually for deeper traces). Non-trace `run`
is unchanged.

Predicted Stremio trace with `--max-calls 9`: the phase-2 first three calls (all
`zero`), then `_$ss11CommandLineO4argcs5Int32VvgZ` twice, `_swift_getObjCClassFromMetadata`,
`_NSStringFromClass`, `_objc_retainAutoreleasedReturnValue` (`identity`, x0 still 0
on this path), and
`_$sSS10FoundationE36_unconditionallyBridgeFromObjectiveCySSSo8NSStringCSgFZ`;
`instructions_executed: 39`.

## Phase 4: `_exit` never-return policy (trace only)

In trace mode, the exact symbol `_exit` never returns:

- Its record carries `return_policy: never-return`, then the run stops with
  `stop_reason: exit`, nothing on stderr, and the host process exits with
  `(x0 & 0xFF)` taken at arrival.
- The `_exit` event is included in `calls` but does not count toward
  `--max-calls`; the never-return check wins over the cap for that event.
- Every other symbol — including `_abort` and other never-return functions —
  keeps its phase-3 policy. Non-trace `run` is unchanged.

Predicted Stremio trace (default `--max-calls 100`): the phase-3 calls 1–9, then
`_objc_release` (pc `0x100022050`), the Swift `UIApplicationMain` wrapper
(pc `0x1001d875c`), `_swift_bridgeObjectRelease` (pc `0x1001d8768`), and finally
`_exit` (pc `0x1001d8770`, x0 0) — `stop_reason: exit`, host exit 0,
`instructions_executed: 56`.

## Phase 5: host window at `UIApplicationMain` (trace + `--gui`)

With `--gui`, trace mode opens a real host window when the guest calls the exact
Swift symbol `_$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF`:

- That record's `return_policy` is `host-window` (instead of `zero`); it counts
  toward `--max-calls` like other returning stubs, and the window action runs on
  return unless the cap stops at that event.
- The window is drawn from scratch with Win32/GDI in Rust: dark portrait frame,
  accent bar, the bundle executable as title and
  `<bundle_id> · v<version> (<build>)` as subtitle. It is a host startup frame,
  not guest UIKit views (those need the stdlib/frameworks implemented later).
- Interactive `--gui` pumps messages until the user closes the window, then
  returns 0 to the guest. `--window-smoke` (test mode) pumps a bounded number of
  frames, closes the window itself, then returns 0.
- If window creation fails, the trace stops with `stop_reason: host-window-failed`,
  the usual error line on stderr, exit 5, and the collected trace on stdout.
- Without `--gui` the symbol keeps its phase-3 `zero` policy; non-trace `run`
  never opens a window.

Predicted Stremio `--gui --window-smoke` trace: identical to the phase-4 exit
trace except call 11 (`UIApplicationMain`) carries `host-window`.

## Phase 6: real `_objc_opt_self` (trace only)

`_objc_opt_self` gets a real host implementation in trace mode (policy
`implemented`); every other symbol keeps its phase-3/4 policy.

The guest argument points to a class struct (`isa` at +0, `superclass` at +8,
`cache` at +16, `vtable` at +24, `data` at +32, low two bits are flags).
The implementation validates that shape (non-zero `isa`, masked `data`
pointer whose `name` field at +24 reads a valid C string) and then:

- Superclass: if the bind map has an `_OBJC_CLASS_$_<Name>` entry for the
  superclass slot, fabricate (or reuse by name) an external class for `<Name>`
  and write its address into the slot.
- Cache: if the cache slot is zero or unmapped, allocate 32 zero bytes and
  write the address into the slot.
- Return the class pointer unchanged. On any validation failure return 0.

Fabricated external classes live in a guest heap reserved directly above the
stack top (16 MiB, bump-allocated, initially zero; the stack top itself is
unchanged from earlier phases). Allocation order per class is fixed:
name bytes (align 8), `class_rw_data` (72 bytes; `instanceSize` 8 at +8,
name pointer at +24), metaclass rw (72 bytes; `instanceSize` 40 at +8, same
name), metaclass (40 bytes; `isa` = itself, `data` = its rw), class
(40 bytes; `isa` = metaclass, `data` = its rw). External classes are cached
by name, so repeated calls are idempotent.

Predicted Stremio effect: calls 1–2 (`_objc_opt_self`) carry `implemented`,
the superclass slot is patched to a fabricated `UIResponder` class, and
call 6 (`_swift_getObjCClassFromMetadata`) sees x0 = the class pointer
`0x100f03620` instead of 0. Instruction counts are unchanged.

## Phase 7: real `CommandLine` getters, `_swift_getObjCClassFromMetadata`, `_NSStringFromClass`

Four more symbols get real trace-mode implementations (policy `implemented`):

- `_$ss11CommandLineO10unsafeArgvSpySpys4Int8VGSgGvgZ` (`unsafeArgv`):
  allocates (once, cached) a guest `char**` whose first entry points at the
  bundle executable name from `Info.plist`, followed by a null entry.
- `_$ss11CommandLineO4argcs5Int32VvgZ` (`argc`): returns 1 once the argv
  array above exists, otherwise 0.
- `_swift_getObjCClassFromMetadata`: validates the phase-6 class shape and
  returns the pointer unchanged on success, 0 on failure.
- `_NSStringFromClass`: validates the class, fabricates/reuses an external
  `NSString` class, allocates a 32-byte object
  (`isa` at +0, class-name `char*` at +8, byte length at +16) and returns it.

Predicted Stremio effects: call 3 (`unsafeArgv`, x0 = class pointer) returns
an argv array at heap `0x101214118`; calls 4–5 (`argc`) see that array then
return 1; call 6 returns the class pointer; call 7 (`_NSStringFromClass`)
sees the class pointer and returns an object at heap `0x101214218`; call 11
(`UIApplicationMain`) sees x0 = 1 (argc) and x1 = the argv array.

## Phase 8: real `_unconditionallyBridgeFromObjectiveC`

The Foundation bridge symbol
`_$sSS10FoundationE36_unconditionallyBridgeFromObjectiveCySSSo8NSStringCSgFZ`
gets a real trace-mode implementation (policy `implemented`):

- Input `x0` is an NSString object in the phase-7 layout
  (`isa` at +0, name `char*` at +8, byte length at +16). It is validated
  (non-zero isa, length matches the C string) and the bytes are copied to a
  fresh guest-heap buffer.
- The Swift String result is returned as its two words: `x0` = buffer
  pointer, `x1` = byte count. On validation failure both words are 0.

Predicted Stremio effect: call 9 returns the copied `AppDelegate` buffer at
heap `0x101214238` with count 11, so call 11 (`UIApplicationMain`) sees
x4 = that buffer and x5 = 11, and call 12 sees x0 = 11. Counts unchanged.

## Phase 9: real `_objc_msgSend` / `_objc_msgSendSuper2`

Both symbols get real trace-mode dispatch (policy `implemented`):

- The selector is the C string at `x1`; an unreadable/empty selector
  returns 0. A nil receiver returns 0 for every selector.
- `alloc`: the receiver is a class; allocate `instanceSize` bytes from its
  `class_rw_data` (fallback 8), zeroed, with `isa` = the class, and return
  the object. `init`, `autorelease`, `retain`: return the receiver.
  `release`: return 0. `class`: return the receiver's `isa` word.
  Any other selector returns 0.
- `_objc_msgSendSuper2` (and `_objc_msgSendSuper`) takes an `objc_super`
  struct pointer in `x0`; the receiver is its first field, then the same
  dispatch applies.
- Struct/floating-point returns are not modelled; they read as 0.

## Phase 10: real `UIApplicationMain` delegate launch (trace + `--gui`)

When the guest calls Swift's `UIApplicationMain` under `--gui`, the host now
launches the delegate before showing the window:

- The delegate class name is read from the Swift String pair (`x4` buffer,
  `x5` byte count) and looked up in the class registry (guest classes
  registered by `_objc_opt_self`, fabricated external classes).
- A `UIApplication` object and the delegate object are allocated in the
  guest heap (sizes from their `class_rw_data`).
- The IMP for `application:didFinishLaunchingWithOptions:` is found by
  walking the delegate class's method list (relative flag `0x80000000`
  with 12-byte entries whose name offsets land on selref slots, or
  absolute 24-byte entries) up the superclass chain. Execution then jumps
  to that IMP with `x0` = delegate, `x1` = selector string,
  `x2` = the `UIApplication` object, `x3` = 0, and a sentinel return
  address of 0. The interpreter's own loop executes the IMP (trace records
  inside it count normally); when the IMP returns to the sentinel, the
  saved caller state is restored, the host window is shown, and
  `UIApplicationMain` then returns 0 to the guest (its result when the
  run loop ends; the IMP's leftover registers are not its result).
- If the delegate class or its IMP is not found, the phase-5 behaviour
  applies unchanged (show the window, return 0). Without `--gui` nothing
  changes (the symbol returns 0 immediately, as before).

## Phase 11: bind-slot trampolines

Guest code often loads a function pointer directly from a GOT/bind slot and
calls it, bypassing `__stubs`. Those slots hold chained-bind encodings in
memory, so calling through them faults. Phase 11 resolves them:

- At load, every bind slot whose symbol is not a known data symbol
  (`_OBJC_CLASS_$_`, `_OBJC_METACLASS_$_`, `_OBJC_PROTOCOL_$_`,
  `_OBJC_IVAR_$_` prefixes, or an `empty_cache` symbol) is assigned a
  trampoline address in a reserved island directly above the guest heap
  (`stack_top + 16 MiB`, 16 bytes per slot, in slot-address order).
- An 8-byte guest load from a bind slot is intercepted: function slots
  return their trampoline address; class/metaclass data slots return a
  fabricated external class (metaclass where requested); other data slots
  return 0. Host-side reads (e.g. `_objc_opt_self` patching) still see the
  raw slot contents and the bind map.
- Control reaching a trampoline address is treated exactly like a
  `__stubs` arrival in both run modes: the event's `stub` is the
  trampoline address and its symbol/library come from the bind map, then
  the usual policy for that symbol applies.

## Phase 12: atomics and ARM64E chained fixups (quality foundations)

Two general, reusable pieces — no app-specific shortcuts:

- **Atomic/exclusive instructions.** The load/store-exclusive class
  (`STLR/LDLAR/LDAR`, `STXR/LDXR` and acquire variants, pair forms, and
  `CAS`) is implemented with its architectural semantics in the current
  single-threaded guest model: loads/stores access guest memory at the
  right size, `CAS` compares against `Rs` and stores only on equality
  returning the old value, and exclusive stores always succeed with
  status 0 because no other guest thread can interleave. Ordering bits
  are no-ops under sequential execution and must be revisited if guest
  threads are ever added.
- **Chained fixups pointer format 1 (ARM64E).** In addition to format 6
  (`PTR_64_OFFSET`), format 1 entries decode as: unauthenticated rebases
  reconstruct the full VA from `target:43|high8`; authenticated rebases
  resolve to `image_base + target` (auth diversity/key bits are stripped
  at load, guest pointers are canonical unauthenticated VAs in this ABI
  model); binds (authenticated or not) record `ordinal` in the bind map.

## Phase 13: bitfield moves, EXTR, and real `dispatch_once_f`

General A64 completeness, no app-specific shortcuts:

- **Bitfield moves** (`SBFM`/`BFM`/`UBFM` immediate, including their
  `ASR/LSR/LSL/SXT*/SBFX/UBFX/SBFIZ/UBFIZ/BFI/BFXIL` aliases) implemented
  with the architectural extract/insert/sign-extend semantics per form.
- **EXTR** (and its `ROR` immediate alias) implemented as the combined
  shift-or-extract across the two source registers.
- **`dispatch_once_f`** (libSystem) implemented for real in trace mode
  (policy `implemented`): when the once token at `x0` is not
  `u64::MAX`, the work function at `x2` is executed on the guest via the
  trampoline frame with `x0` = context (`x1`), its return is discarded,
  the token is then stored as `u64::MAX`, and the call returns 0. A done
  token returns 0 immediately. An unreadable token is a memory fault.
  The work pointer may itself be a trampoline address; the main loop
  then records that imported call normally and completes the once.

## Phase 14: ADD/SUB extended register

The extended-register forms of add/subtract (`UXTB/UXTH/UXTW/UXTX` and
`SXTB/SXTH/SXTW/SXTX` operand extension by `option`, then an immediate
left shift of 0–4 by `imm3`) are implemented with their architectural
semantics, including flag updates for the `S` variants and the SP-aware
`Rn`/`Rd` register file (`x31` is the stack pointer for both operands;
the extending source register reads as zero at index 31). Shift amounts
above 4 are reserved and fail as unsupported instructions.

## Phase 15: availability check and type-by-mangled-name

- `__availability_version_check` (policy `implemented`): `x0` is a count
  and `x1` points to that many `{platform, packedVersion}` pairs
  (`packedVersion = major<<16 | minor<<8 | patch`, as constructed by
  guest code on its stack). Entries for other platforms are ignored;
  iOS entries (platform 2) must all be at most the emulated iOS 17.0.0.
  An unreadable array reads as 0.
- `_swift_getTypeByMangledNameInContext` and
  `_swift_getTypeByMangledName` (policy `implemented`): the mangled name
  bytes (`x0`, length `x1`) are scanned for an Objective-C type encoding
  `So<decimal-length><name>C`; on a match the fabricated external class
  for `<name>` is returned (for ObjC-imported types the Swift type
  metadata is the ObjC class itself). Other types return a cached
  64-byte zeroed metadata record allocated from the guest heap (keyed by
  the exact name bytes) — fields stay zero until real metadata
  instantiation lands, but the record is mapped memory, not null.

## Phase 16: logical immediates, FP/SIMD scalar transfers, ObjC class metadata

- **Logical immediate** (`AND/ORR/EOR/ANDS` with bitmask immediates) is
  implemented with the architectural `DecodeBitMasks` algorithm
  (element size from the highest set bit of `N:~imms`, rotation by
  `immr`, replication across the register width), including flag
  updates for `ANDS`.
- **FP/SIMD scalar unsigned/unscaled/register-offset transfers**
  (byte through quadword, including `STR/LDR Q` 128-bit forms) operate
  on a 128-bit vector register file with zero-extending loads, in the
  same addressing modes as their GPR counterparts.
- `_swift_getObjCClassMetadata` is implemented like
  `_swift_getObjCClassFromMetadata`: shape-validated pass-through of
  the class pointer, 0 on invalid shapes.

## Phase 17: Swift-aware bind classification, data-binding storage, witness tables

- **Symbol classification** for bind slots follows the Swift mangling
  grammar: `_$s`/`_$S` symbols whose names end in a function suffix
  (`FZ`, `FTq`, `Tq`, `Ma`, `vgZ`, `vsZ`, `WZ`, or `F`) are functions;
  all other Swift symbols (protocol descriptors ending `P`, witness
  tables ending `WP`, metadata variables, globals) are data. ObjC
  class/metaclass/protocol/ivar and empty-cache symbols stay data.
- **Data bind loads** (8-byte) allocate and cache 64 bytes of backing
  storage per slot on first use and return its address, instead of 0;
  class/metaclass symbols fabricate classes as before, and ivar-offset
  symbols still read as integer 0.
- **`_swift_getWitnessTable`** (policy `implemented`): with both
  arguments mapped, returns a cached 32-byte witness-table allocation
  keyed by `(protocol, type)`; null or unmapped arguments return 0.

## Phase 25: unified Swift HeapObject layout

(Superseded for pure-Swift objects by phase 36's canonical
metadata@+0 / refcounts@+8 words; the historical layout was:)

All host-fabricated heap objects share the canonical Swift layout:
16-byte allocation header with the fast-refcount word at `base+0`
(strong count 1, encoded `1 << 32`) and the `isa` metadata pointer at
`base+8`; object fields follow at `base+16`. This applies to
`_swift_allocObject` (isa stamped at +8), `_ArrayBuffer` (count at
+16, bridged capacity word at +24, elements at +32, refcount stamped
at +0), and
`NSString` objects (`isa` at +0, refcount at +8, name pointer at +16,
byte length at +24 — the CFRuntimeBase-shaped layout the bridge
reads). Type-metadata records keep their distinct prefix layout
(template word at `record-8`, phase 23).

## Phase 19: real `_swift_allocObject`

`_swift_allocObject(metadata, size, alignMask)` (policy `implemented`)
allocates `size + 16` zeroed bytes from the guest heap (alignment
`alignMask + 1` clamped to [8, 4096]), stamps the fast-refcount word
at `base+0` and the metadata pointer at `base + 8` (the object `isa`
slot; guest code then populates fields from `base + 16`), and returns
the base. A zero metadata pointer returns 0.

## Phase 20: conditional select family

`CSEL/CSINC/CSINV/CSNEG` (including `CSET/CINC/CINV/CNEG` aliases) are
implemented with their architectural semantics, truncated to the
destination width: `CSEL` picks `Rn` or `Rm` by the condition;
`CSINC` picks `Rm` or `Rn + 1`; `CSINV` picks `Rn` or `~Rm`;
`CSNEG` picks `Rn` or `-Rm` (the register named first is taken when
the condition holds for `CSINV`/`CSNEG`, and the unincremented second
source for `CSINC`).

## Phase 21: SIMD vector moves/logical, pair transfers, `sysctlbyname`

- **MOVI/MVNI vector immediate** with the scattered `imm8` fields
  (bits 18–16 and 9–5), honouring `cmode` lane shapes (byte-replicated
  for `1110`, shifted immediates for the other documented modes);
  the FP-immediate `cmode=1111` form remains unsupported and fails
  loudly.
- **Vector logical** (`AND/BIC/ORR/ORN/EOR/EON`, three-same template)
  over the full 128-bit register (or low 64 bits when `Q=0`).
- **FP pair load/store** (`STP/LDP` with `V=1`) for 32/64/128-bit
  elements in offset, pre- and post-index modes.
- **`sysctlbyname`** (policy `implemented`): reads the name string,
  serves `hw.machine` (`"arm64"`), `hw.model`, `hw.ncpu`, `hw.memsize`
  and `kern.osversion` with dyld size-query semantics (null buffer
  returns the needed size via `oldlenp`; a short buffer returns -1 with
  the needed size stored; unknown names return -1).

## Phase 22: real `_allocateBufferUninitialized`

`Array._allocateBufferUninitialized(minimumCapacity)` (policy
`implemented`) allocates an `_ArrayBuffer` heap object in guest memory:
16-byte refcount/isa header, count word (0) at +16, bridged capacity
word `(capacity << 1) | 1` at +24, elements at +32. The element size
is read from the element metadata at `x1` (`instanceSize` word at
+0x30, falling back to 8 when zero); the total allocation is
`32 + capacity * elementSize`. A zero metadata pointer returns 0.

## Phase 23: metadata record prefix + instantiation trampoline

Type-metadata records returned by `_swift_getTypeByMangledNameInContext`
for non-ObjC types are now allocated with the Swift metadata layout
guest code relies on: an 8-byte prefix word immediately before the
record points at a 16-byte template struct whose `+8` field holds a
trampoline address for `_swift_instantiateGenericMetadata` (a synthetic
island entry assigned at load). Guest wrappers load `[record-8]`, then
call `[template+8]`; that arrival is recorded like any trampoline stub
(policy `zero` for the synthetic symbol in trace mode). ObjC-type
returns (fabricated external classes) are unchanged.

## Phase 24: real `_swift_initStaticObject`

`_swift_initStaticObject(object)` (policy `implemented`) stamps the
static strong refcount word (`1 << 32` in the fast-refcount encoding)
at `object` and returns the object pointer unchanged; a null object
returns 0.

## Phase 26: Swift stdlib data globals + Foundation singleton batch

Integrated runtime unit (batch, not per-crash patches):

- `__swiftEmptyArrayStorage` (libswiftCore data global) is classified
  as data and its backing storage is populated as the canonical empty
  `_ArrayBuffer`: static refcount at +0, `isa` = fabricated
  ArrayBuffer type metadata at +8, count 0 at +16, bridged capacity
  word 1 at +24.
- `_ArrayBuffer` allocation uses the canonical layout of phase 22
  (count at +16, `(capacity << 1) | 1` at +24).
- `objc_msgSend` implements `+[NSUserDefaults standardUserDefaults]`:
  on the `NSUserDefaults` class it returns a cached singleton instance
  (allocated once with `isa` = the class); other receivers return 0
  for this selector.
- Type-metadata records for non-ObjC types share one cached-record
  helper (template prefix at `record-8`, instantiation trampoline at
  `template+8`).

## Phase 27: generated A64 decode table (batch ISA codegen)

The official AARCHMRS `Instructions.json` (local copy in
`spec/isa_ref/`, generated/verified by `verify_isa.py`) is turned
into a compact static decode table by
`python spec/isa_ref/gen_isa_tables.py`, which writes
`app/src/isa_tables.rs` (4429 A64 `Instruction.Instruction` leaf
encodings as `(mask, value, name)`, sorted by descending mask
specificity; the JSON is never embedded in the binary). Mask/value
derivation follows the documented rule: character `i` of each
encoding `value` string maps to bit `start+width-1-i`; `0`/`1` are
fixed bits, `x` is don't-care. `isa::decode_instruction(word)`
returns the first matching entry name; the env-gated guest trace
prints it. A batch unit test verifies all 4429 entries against
several don't-care fills plus the README cross-checks
(`ADD_64_addsub_imm` mask/value, `LDR_64_ldst_immpost` mask/value).
Execution semantics remain the hand-written families in `cpu.rs`
(operations pseudocode is stubbed in the BSD JSON subset); the
generated table is the identification layer for all A64 encodings.

## Phase 28: symbolic-reference types, CCMP/divide/multiply, bridges, TLS

Batch closures from guest-trace analysis:

- `_swift_getTypeByMangledNameInContext` decodes binary typeref
  streams: symbolic references (kind 0x01 direct / 0x02 indirect,
  i32 offset added to the payload field address) resolve to nominal
  descriptors (indirect targets via the bind map's descriptor
  symbols, e.g. `_$ss23_ContiguousArrayStorageCMn`; direct targets
  via the descriptor name field at +8). The decoded type name
  (`Nominal<Args...>`) keys the cached metadata record, whose
  pattern field count (2 + generic argument count) is stamped at
  +0x10 for guest instantiation helpers.
- Conditional compare `CCMP/CCMN` (register and immediate forms)
  with architectural condition/imm4-flag semantics; data-processing
  2-source `UDIV/SDIV/LSLV/LSRV/ASRV/RORV` (divide-by-zero yields
  zero, `INT_MIN/-1` wraps); multiply family `MADD/MSUB`,
  `SMADDL/SMSUBL`, `UMADDL/UMSUBL`, `SMULH/UMULH`.
- `_bridgeToObjectiveC` (Swift String -> NSString) for small-string
  and heap forms into the canonical NSString layout;
  `+[NSUserDefaults standardUserDefaults]` singleton with empty
  store semantics for `stringForKey:`/`objectForKey:`/numeric and
  collection getters (nil/0); `Locale.preferredLanguages` returning
  a one-element `_ArrayBuffer<String>` (`en-US`).
- `__tlv_bootstrap`: allocates the TLS storage block (zeroed) for a
  descriptor, stores its pointer in the descriptor slot, and
  returns it; later guest loads from bootstrapped slots observe the
  storage pointer instead of the bootstrap sentinel trampoline.

## Phase 29: import classification + CFRunLoop unit

- All 2851 unique Mach-O bind symbols of the sample binary are
  classified into integrated units in `spec/IMPORTS.md` (regenerate
  with `python app/spec/classify_imports.py`): libobjc, libswiftCore
  C API, Swift mangled libraries, CoreFoundation/Foundation/UIKit/
  QuartzCore/CoreGraphics C APIs and external classes, libSystem/
  dispatch/dyld, and other frameworks. The implemented subset is
  read from `IMPLEMENTED_SYMBOLS` in `cpu.rs`.
- CFRunLoop unit (policy `implemented`): `CFRunLoopGetMain` /
  `CFRunLoopGetCurrent` return one cached 32-byte main-run-loop
  object; `CFRunLoopAddSource`/`AddTimer`/`RemoveSource` track
  source counts; `CFRunLoopStop` arms a one-shot stopped result;
  `CFRunLoopWakeUp` arms a handled-source result;
  `CFRunLoopRunInMode(mode, timeout, afterSources)` returns
  2 (stopped) once after Stop, 4 (handled source) once after
  WakeUp, otherwise pumps host thread messages for a bounded
  slice (timeout capped at 50 ms per turn in this
  single-threaded host model) and returns 3 (timed out), or 1
  (finished) when a quit message was pumped. `CFRunLoopRun`
  repeats turns until a non-timeout result (bounded to three
  timed-out turns). The timeout double is read from FP register
  d0 per AAPCS64.

## Phase 30: libSystem memory/random/write + UTF-8 repair

- `malloc`/`calloc`/`realloc` over the guest heap with size
  tracking for copies (`free` is a no-op in the bump model);
  `CCRandomGenerateBytes` fills the buffer from a deterministic
  SplitMix64 stream and returns 0 (-4300 on unwritable buffer);
  `write(fd, buf, count)` forwards to host stdout/stderr and
  returns the byte count (-1 on unreadable buffer).
- `String._fromUTF8Repairing(_:)`: validates the byte buffer as
  UTF-8 and replaces invalid sequences with U+FFFD, returning
  `(heap buffer, byte count, repairs_made)` in x0/x1/x2.

## Phase 31: first-frame render path (QuartzCore capture + host raster)

- FP conversion family: `FMOV` (general, both directions,
  single/double) and float<->integer conversions (`SCVTF/UCVTF`,
  `FCVTN/P/M/Z/A` signed and unsigned) with architectural
  rounding modes and saturation; fixed-point scale forms remain
  unsupported (loud failure).
- QuartzCore capture unit: `CGColorCreateDeviceRGB`/`GenericRGB`/
  `SRGB` allocate color objects with stored components;
  `CGColorGetComponents` writes them out; `CGColorGetRed/Green/
  Blue/Alpha` return values in d0. `CATransactionBegin/Commit/
  Flush` track transaction depth and mark the tree dirty.
  `objc_msgSend` captures view/layer state: `layer` (associated
  CALayer per view, frame/background mirrored), `setFrame:` /
  `setBounds:` / `setPosition:` (CGRect/CGPoint in d0-d3),
  `setBackgroundColor:` / `setBorderColor:` (x2),
  `setContents:` (x2), `setOpacity:` / `setCornerRadius:` /
  `setBorderWidth:` (d0), `setHidden:` (x2 BOOL),
  `setNeedsDisplay` (dirty), `addSublayer:`/`addSubview:`(+insert
  variants, x2 child), `removeFromSuperview`/`Superlayer`,
  and `frame`/`bounds` sret getters (x8).
- Rendering: at window show time the captured tree is flattened
  (`flatten_visible`: parent offsets accumulated, opacity
  multiplied, view-owned layers skipped, hidden subtrees culled)
  and software-rasterized into the host window over the startup
  background (solid rects blended by effective alpha; contents
  without a color render as light gray). Host input events
  (mouse button / key) increment a pending counter consumed by
  `CFRunLoopRunInMode` as a handled-source result (4).

## Phase 32: CGImage/bitmap-context/CoreText capture + cooperative pump

- CoreGraphics capture unit: `CGDataProvider` (from data or
  CFData) with `CGDataProviderCopyData` returning a fresh CFData;
  `CFDataCreate/GetLength/GetBytePtr` and
  `CFStringCreateWithCString/GetLength` over host-side stores;
  `CGImageCreate` (provider images) and
  `CGImageCreateWithImageInRect`, with width/height/bits getters;
  `CGBitmapContextCreate` contexts recording operations
  (fill color via `CGContextSetRGBFillColor` /
  `SetFillColorWithColor`, `FillRect`, `ClearRect`,
  `DrawImage`, CTM translate/scale/rotate/concat and
  save/restore stacks), materialized by
  `CGBitmapContextCreateImage`.
- CoreText capture: `CTFontCreateWithName`,
  `CFAttributedStringCreate`, `CTLineCreateWithAttributedString`,
  and `CTLineDraw` recording text operations (string, size,
  current fill color, current transform origin) into the context.
- `CGAffineTransformMakeTranslation/Scale/Rotation/Concat`
  write matrices to the sret buffer (x8);
  `_CGAffineTransformIdentity` data storage is populated with the
  identity matrix; `CACurrentMediaTime` returns elapsed host time
  in d0; `CFRelease` is a no-op.
- Flattening expands image/context operations recursively into
  absolute `FlatOp` fills/text (depth-capped), and the host
  window draws them (blended fills, GDI text at recorded size).
- Cooperative interleaving: the first guest run-loop turn in
  `--gui` mode shows the host window and snapshots layers;
  later turns refresh the snapshot when the guest committed
  (`CATransaction`/draw ops marked dirty), pump host messages
  for a bounded slice, and report host input events as
  handled-source results. `show_and_pump` now reuses the same
  shown window (create-once via `show_window`).

## Phase 33: cooperative guest-runloop interleaving

After the delegate IMP returns (or immediately on the
`ShowNow` path), the interpreter enters a cooperative loop
between the suspended guest return point and the host window:

- Each slice pumps host messages for 16 ms, refreshes the
  layer snapshot when the guest committed state, and jumps to
  the next due guest callback via a sentinel trampoline frame
  (`UiTick` completion discards the callback result and resumes
  the suspended state): due `CFRunLoopTimer` C callbacks
  (info in x0, rescheduled by interval or consumed) and due
  60 Hz `CADisplayLink` target/selector IMPs.
- Smoke mode bounds the loop to 30 slices then destroys the
  window and resumes the guest; interactive mode pumps until
  the window closes. `CFRunLoopRunInMode` also fires a due
  timer directly (frame jump, then returns handled-source 4).
- `CFRunLoopTimerCreate` / `CADisplayLinkCreateWithTarget`
  allocate captured objects; `addToRunLoop:forMode:`, `start`,
  `stop`, and `setPaused:` (msgSend) toggle display-link
  activity; `CFRunLoopAddTimer` activates its timer.

## Phase 34: libdispatch + Swift Concurrency executor unit

- Queues: `dispatch_get_main_queue` / `dispatch_get_global_queue`
  return cached singleton queue objects;
  `dispatch_queue_create(label, attr)` creates a queue
  (concurrent when attr is the
  `__dispatch_queue_attr_concurrent` value).
- Blocks: `dispatch_async` on the main queue enqueues onto a
  FIFO drained by run-loop turns (RunInMode/coop slices);
  other async/sync submissions and `dispatch_async_f`/
  `dispatch_sync_f` execute the block invoke pointer
  (offset +16) immediately via a sentinel frame in this
  single-threaded host model. `dispatch_after` inserts a
  deadline block fired by run-loop/coop turns.
  `dispatch_time` computes absolute monotonic nanoseconds;
  `dispatch_release` is a no-op. Block execution restores the
  caller state afterwards (UiTick), except blocks fired from
  `CFRunLoopRunInMode`, which then return handled-source (4).
- Swift Concurrency: `MainActor` metadata accessor returns a
  cached type-metadata record; `MainActor.shared` and
  `unownedExecutor` return one cached executor singleton;
  `swift_task_isCurrentExecutor` is true exactly for that
  singleton (the only executor in this model);
  `swift_task_reportUnexpectedExecutor` is a no-op reporter.

## Phase 35: multi-image embedded framework loading

`run` now loads embedded framework executables
(`Payload/*.app/Frameworks/*.framework/<name>`, read by
`package::load_package` into `framework_binaries`) alongside the
main executable:

- Each framework image is relocated with a slide into an arena
  above the trampoline island (1 MiB-aligned cursors after a
  reserved 1 MiB island span; exceeding the island span is a
  loud malformed-binary error). Segment bytes land at
  `vmaddr + slide`; chained fixups (formats 6 and 1) and legacy
  dyld binds resolve slots at slid addresses, and rebase values
  gain the slide. All images' binds merge into one map (slots
  are VA-distinct) feeding the shared trampoline island, and
  every image's `__stubs` range participates in stub-arrival
  detection (`in_stub_range`).
- The `LC_MAIN` entry point remains the main executable's.
  Framework initializers run since phase 36.

## Phase 36: image initializers, legacy rebases, libc++ string/libSystem units, canonical HeapObject, official fonts

Dyld image initializers now run before `LC_MAIN` in dyld order
(embedded frameworks in linked-library order, then the main
image), collected from `__init_offsets` (falling back to
`__mod_init_func`) and executed through `InitDone` sentinel
frames in both run loops. Closing the MobileVLCKit initializer
in batches completed the remaining FP/SIMD execution families
(three-same integer/compare, FP three-same and DP1/DP2/DP3,
scalar/vector FMOV immediates, the ASIMDMISC block including
FCVTN/FCVTL, scalar CNT, and ASIMDALL reductions) and fixed the
`SCVTF`/`UCVTF` shape rule (the integer width comes from `sf`,
the float width from `ftype`, independently).

Legacy `dyld_info` rebase streams are now applied for images
without chained fixups (e.g. NodeMobile): all opcode forms,
including `DO_REBASE_ADD_ADDR_ULEB` as rebase-once-then-advance
by the ULEB step (verified against the NodeMobile stream, which
only parses fully under that reading). This slides internal
pointers such as vtables that previously stayed at preferred
addresses.

A libSystem/libc++ batch landed with canonical semantics:
`std::__1::__next_prime` (deterministic Miller–Rabin over u64,
`isa::next_prime_u64`, batch-tested against known primes and
strong pseudoprimes); `memcpy`/`memmove`/`memset`/`bzero`/
`__memcpy_chk` returning the destination, `strlen`/`strcmp`/
`strncmp`; `cos`/`sin`/`cosf`/`sinf`; a `sscanf` subset;
`mach_timebase_info` (1:1); and a single-threaded pthread
mutex/cond no-op model. The libc++ `std::string` model covers
char and wide strings (`to_string` via the `x8` sret,
constructors, `assign`/`append`/`push_back`/`operator=`,
`c_str`/`data`/`size`/`length`/`empty`/`compare`, `resize`)
using the layout verified against guest inline string code:
short strings keep bytes at +0 with the shifted size byte at
+23 (char) or +20 (wide); long strings store data at +0, size
at +8, and capacity at +16 with bit 63 set; the flag is the
sign of the byte at +23. Guest lengths are chunk-copied and
capped so no guest-controlled value can force a huge host
allocation (an observed 32 GiB allocation failure traced back
to the self-return loop documented below, not to these paths,
which are guarded regardless).

Fabricated Swift heap objects now use the official HeapObject
layout everywhere (`spec/apple_ref/swift_abi/`): metadata at
+0, `InlineRefCounts` at +8 — word 3 for new objects
(strongExtra=0, unowned=1), the immortal
`(1<<63)|(2<<33)|0xFFFFFFFF` word for statics
(`_swift_initStaticObject`, `__swiftEmptyArrayStorage`). This
corrects `_swift_allocObject`, `_allocateBufferUninitialized`,
`Locale.preferredLanguages`' array buffer, and the CFRunLoop
singleton; synthetic fixtures were updated to the canonical
words.

Text rendering uses a pure-Rust TrueType engine (`src/font.rs`:
cmap format 4/12, `glyf` simple+composite outlines, winding
rasterization) over the official iOS font bundle in
`spec/apple_ref/fonts/`: SF Arabic is embedded (glyf), SF Pro
loads from the bundle at runtime, with per-character fallback
between them (CoreText-style). `CTFont*`/`CFAttributedString`
font resolution and `UIFont` class methods (`systemFontOfSize:`,
`boldSystemFontOfSize:`, `monospacedSystemFontOfSize:weight:`,
`fontWithName:size:`, `pointSize`) feed the font kind/size into
recorded text ops, and the host window rasterizes flattened
layers through a full framebuffer (alpha-blended rects and
glyph coverage) instead of GDI text.

### Status at the phase-36 stopping point (diagnosed, partly fixed)

Progress measurements (release binary, Stremio sample): plain
`run` stops at the first external call (`_malloc` inside the
MobileVLCKit initializer, 1052 instructions). Trace runs reach
100K calls / 2.44M instructions cleanly. Two further defects
were diagnosed and fixed generally:

- **Segment write protection.** Guest memory was one flat
  writable buffer, so a stray guest `memcpy` silently corrupted
  code/data. `GuestMemory` now records dyld-style read-only
  ranges (`__TEXT`, `__DATA_CONST`, `__LINKEDIT`, and segments
  whose `initprot` lacks the write bit) and enforces them after
  loading (`freeze_protection`, with a stack-window exemption
  because our flat layout places the stack over the tail of
  `__LINKEDIT`). Illegal guest writes now fault loudly with pc
  and address instead of corrupting silently.
- **C++ data-bind classification.** `is_data_symbol` now covers
  Itanium data entities (`__ZTV`/`__ZTI`/`__ZTS`/`__ZTT`
  vtables/typeinfo, `__ZGV` guard variables, `__ZGR` reference
  temporaries, non-lambda `__ZZ` function-local statics, and
  `__ZN...E<member>E` static data members with no argument
  list). Previously such slots returned island trampoline
  addresses, so guest code zeroing a static object wrote into
  the trampoline island (found via NodeMobile's
  `_ZGVN3ada22url_search_params_iter...5EMPTYE` guard and its
  `_ZN...5EMPTYE` object).

One defect remains open and blocks deep trace runs (~244K
calls / ~7.05M instructions in both GUI and non-GUI trace
modes, reproducible in release):

- **Self-return dispatch loop.** Execution reaches a NodeMobile
  function epilogue (`RET` at guest `0x10a5b1858`) whose stack
  slot for x30 contains an island trampoline address
  (`0x10222d160`/`0x10222d1c0`). The `RET` lands on the
  trampoline, dispatch returns to `lr` (the same trampoline
  address), and the stub event repeats forever with zero
  stepped instructions — the instruction limit never triggers
  because no instruction executes, and the resulting events
  vector balloons (observed ~22 GiB RSS, then a 32 GiB stdout
  string allocation failure in `trace_text`). Evidence so far:
  the epilogue stack slots for x20/x30 hold consecutive island
  addresses while the paired slots (x19/x29) are intact;
  preceding calls are `_strlen`, `_memcpy` (dst descending the
  stack by 0x150 per recursion level, len 7), `__ZdlPv`,
  `_getpid`, `_strchr`; guest memory itself is *not* corrupted
  (file bytes match). The writer that plants island addresses
  into the two stack slots was not yet pinned: candidates are
  a guest `memcpy` overrun into the live frame or a host
  dispatch writing through a mis-modeled pointer. Next step is
  a targeted watchpoint on the exact slot addresses
  (`[sp+0x10]`/`[sp+0x20]` writes via both `write_bytes` and
  `write_u64`, printing the writing pc), then fix the root
  mis-modeling — not the symptom.

Spec status at stop: `spec check` reports 73/74 approved cases
passing (fmt/clippy/test/unsafe/placeholder checks all ok).
The only failing case is `run-stremio-exit-text`, whose
expected stdout predates initializer-first execution (first
call is now `_malloc` in the MobileVLCKit initializer instead
of `_objc_opt_self`); it needs the same regeneration +
re-approval already applied to `run-stremio-text`,
`run-stremio-trace-text`, `run-stremio-trace-policy-text`, and
`run-stremio-gui-smoke-text`, plus the two HeapObject fixtures
(`run-hello-init-static-text`, `run-hello-heap-object-text`)
updated to the canonical words. Full Stremio GUI operation
has not been observed yet: deep traces still stop at the
self-return loop above, before any Stremio-drawn frame.

## Errors and exit codes

One line on stderr, never a panic (in trace mode an execution error still prints
the collected trace to stdout first). Exit codes: `0` success
(`inspect` done, `run` reached the first external call, or trace stopped at
`max-calls`/`svc`); `2` usage/IO;
`3` invalid IPA package; `4` unsupported binary; `5` execution stopped abnormally.

| Case | Exit | stderr (exact) |
|---|---|---|
| Bad usage (no/unknown subcommand, missing/extra/duplicate arg, misplaced or duplicated flag, `--max-calls` without `--trace`, missing/invalid/non-positive `--max-calls` value, `--gui` without `--trace`, `--window-smoke` without `--gui`) | 2 | `usage: ipa-simulator <inspect\|run> [--json] [--trace] [--max-calls <n>] [--gui] [--window-smoke] <ipa>` |
| Input unreadable/missing | 2 | `ipa-simulator: <path as given>: <io error>` e.g. `No such file or directory (os error 2)` |
| Not a readable ZIP (corrupt or encrypted variant) | 3 | `ipa-simulator: <path>: not a readable IPA package (corrupt ZIP or encrypted variant)` |
| No `Payload/*.app` bundle with `Info.plist` + executable | 3 | `ipa-simulator: <path>: no app bundle (Payload/*.app) with Info.plist and executable found` |
| Main file not Mach-O | 4 | `ipa-simulator: <executable>: not a Mach-O binary` |
| Wrong CPU (thin non-arm64, or fat with no arm64 slice) | 4 | `ipa-simulator: <executable>: unsupported CPU type 0x<8 hex digits> (expected arm64)` |
| Encrypted Mach-O (`cryptid != 0`) | 4 | `ipa-simulator: <executable>: encrypted Mach-O (cryptid <n>) is not supported` |
| Unsupported instruction | 5 | `ipa-simulator: unsupported instruction 0x<8 hex digits> at pc 0x<hex>` |
| Guest memory fault | 5 | `ipa-simulator: memory fault at pc 0x<hex> accessing 0x<hex>` |
| Instruction limit | 5 | `ipa-simulator: instruction limit exceeded (10000000) at pc 0x<hex>` |

Restriction: in a fat binary, an `arm64` slice is used when present; the reported CPU
type in errors is the first slice's type otherwise.

## Out of scope

- Any window or UIKit rendering (later phase).
- Full application execution of the embedded frameworks
  (`NodeMobile`, `KSPlayer`, `MobileVLCKit`, `StremioServer`):
  they are loaded, relocated, and their dyld initializers run
  (phase 36), but app-level execution beyond initialization is
  still being closed in tracing batches.
- Implementing any imported function (libSystem, libobjc, Foundation, UIKit, …):
  phase 1 only detects and reports the first one; trace mode returns a policy
  placeholder (phase-2 zero, phase-3 table) with no side effects and does not
  implement SVC semantics either.
- A full A64 implementation — only the subset in `run` step 5; the rest is exit 5.
- JIT compilation; the interpreter is deliberately first for correctness.
- Decrypting FairPlay/AltStore-PAL encrypted packages.

## Plan

1. IPA unpack + `Info.plist` + Mach-O parse/inspect (CLI cases).
2. Guest memory + segment loading + chained fixups/bind map.
3. Pure-Rust A64 interpreter subset behind `CpuBackend`, starting at `LC_MAIN`.
4. Import-stub/SVC detection: stop + report at first external call.
5. Error cases: encrypted IPA, corrupt/missing input, wrong arch, unsupported
   instruction, instruction limit.
6. Trace mode: record each stub call, return 0, resume at `lr`.
7. `--max-calls` cap, SVC-as-final-event, and stop-reason summary.
8. Preserve collected trace on execution errors (stdout trace + stderr line, exit 5).
9. Built-in trace return-policy table (retain family identity, everything else zero)
   with a per-record `return_policy` field.
10. `_exit` never-return policy in trace mode: `stop_reason: exit`, host exit
    code `(x0 & 0xFF)`, not counted toward `--max-calls`.
11. Host window (Win32/GDI from scratch) at `UIApplicationMain` under
    `--trace --gui`, with bounded `--window-smoke` auto-close for tests.
12. Real `_objc_opt_self` in trace mode: validate the guest class struct,
    fabricate/reuse external superclass classes and an empty cache in a guest
    heap above the stack, return the class pointer (policy `implemented`).
13. Real `CommandLine.unsafeArgv`/`argc` over a fabricated guest argv,
    `_swift_getObjCClassFromMetadata` (shape-validated pass-through), and
    `_NSStringFromClass` allocating a documented 32-byte string object.
14. Real `_unconditionallyBridgeFromObjectiveC`: validate the phase-7
    NSString layout, copy its bytes to the guest heap, return buffer+count
    in `x0`/`x1`.
15. Real `UIApplicationMain` under `--gui`: resolve the delegate class by
    the Swift-String name in `x4`/`x5`, allocate app+delegate objects, and
    trampoline into `application:didFinishLaunchingWithOptions:` in the
    interpreter loop (sentinel return restores the caller, then the window
    shows). Missing delegate/IMP falls back to phase-5 behaviour.
16. Bind-slot trampolines: function bind slots resolve (on guest 8-byte
    loads) to a reserved island above the heap; arriving there is a stub
    event with the slot's symbol. Data-classified slots resolve to
    fabricated classes or 0 instead.
17. Atomic/exclusive instruction family with architectural single-thread
    semantics (CAS compare-and-swap, exclusive status success), and
    chained-fixups format 1 (ARM64E) including authenticated entries
    canonicalised at load.
18. Bitfield-move family (`SBFM/BFM/UBFM` with all aliases) and `EXTR`
    with architectural extract/insert semantics, plus a real
    `dispatch_once_f` (token check, work execution via trampoline frame,
    token completion store).
19. ADD/SUB extended-register forms with all eight extend options and
    `imm3` shifts, SP-aware operands, and flag-setting variants.
20. Real `__availability_version_check` over packed guest version arrays
    (emulated iOS 17.0.0) and ObjC-type extraction for
    `_swift_getTypeByMangledNameInContext` returning fabricated classes.
21. Logical-immediate DecodeBitMasks, FP/SIMD scalar load/store over a
    128-bit vector register file, and `_swift_getObjCClassMetadata`
    shape-validated pass-through.
22. Swift-mangling-aware bind classification (function suffixes vs data
    symbols), per-slot backing storage for data binds, and a cached
    `_swift_getWitnessTable` allocation keyed by (protocol, type).
23. Real `_swift_allocObject`: `size + 16` zeroed heap allocation with
    the metadata pointer stamped at `base + 16`, honouring the alignment
    mask; zero metadata returns 0.
24. Conditional-select family (`CSEL/CSINC/CSINV/CSNEG` and aliases)
    with architectural pick/increment/invert/negate semantics.
25. SIMD vector subset (MOVI/MVNI immediates, vector logical ops,
    FP pair transfers) over the 128-bit vector file, and a real
    `sysctlbyname` with size-query semantics for common `hw.*` keys.
26. Real `_allocateBufferUninitialized`: `_ArrayBuffer` layout
    (header, count at +16, bridged capacity word at +24, elements at
    +32) sized by the element metadata's `instanceSize`.
27. Metadata-record prefix layout for `getType` results: template
    pointer at `record-8`, instantiation trampoline at `template+8`,
    so guest instantiation wrappers can call through it.
28. Real `_swift_initStaticObject`: stamps the static fast-refcount
    word at the object and returns it unchanged (null returns 0).
29. Generated A64 decode table (4429 leaf encodings) from official
    AARCHMRS JSON via `gen_isa_tables.py`, verified by a batch unit
    test over all entries and don't-care fills.
30. Symbolic-reference typeref decoding for `getType` (nominal names
    from descriptor binds/direct descriptors, pattern field count),
    `CCMP/CCMN`, 2-source divide/variable-shift, and multiply
    families (`MADD`..`UMULH`) with architectural semantics.
31. `_bridgeToObjectiveC`, `NSUserDefaults` singleton + empty-store
    getters, `Locale.preferredLanguages`, and `__tlv_bootstrap`
    TLS storage allocation.
32. Full bind classification into `spec/IMPORTS.md` and the
    CFRunLoop unit (main-loop singleton, source/timer bookkeeping,
    stop/wakeup one-shot results, bounded message pumping).
33. libSystem `malloc`/`calloc`/`realloc`/`free`,
    `CCRandomGenerateBytes`, `write`, and real
    `String._fromUTF8Repairing` with U+FFFD replacement.
34. FP convert/move family, QuartzCore capture (CGColor,
    CATransaction, CALayer/UIView state via msgSend), flattened
    software rasterization into the host window, and host input
    events feeding RunInMode handled-source results.
35. CGImage/bitmap-context/CoreText capture with recorded draw
    operations expanded at flatten time, affine transform
    makers, and cooperative guest-runloop/host-window
    interleaving (show on first turn, refresh on commit).
36. Cooperative UI pumping after the delegate IMP: host message
    slices interleaved with due timer/display-link guest
    callbacks (sentinel frames), smoke-bounded or until closed.
37. Multi-image loading: embedded frameworks relocated above
    the trampoline island with slid fixups/binds, merged bind
    map and per-image stub ranges.
37. libdispatch unit (main/global/created queues, async/sync/
    after block execution via sentinel frames, main-queue FIFO
    drained by run-loop turns) and Swift Concurrency MainActor
    executor (`shared`/`unownedExecutor` singleton,
    `isCurrentExecutor`).
15. Real `objc_msgSend` dispatch over guest classes: `alloc` (sized by
    `instanceSize`, `isa` stamped), `init`/`retain`/`autorelease` identity,
    `release` zero, `class` returns `isa`, nil/unknown returns 0;
    `msgSendSuper2` unwraps its `objc_super` first field.
38. Dyld image initializers before `LC_MAIN` in dyld order
    (frameworks in linked-library order, main image last), the
    remaining FP/SIMD execution families (ASIMDMISC incl.
    FCVTN/FCVTL, scalar misc, ASIMDALL reductions), legacy
    `dyld_info` rebase application, the libc++/libSystem batch
    (`__next_prime`, string/memory/math helpers, `std::string`
    char+wide model, pthread no-op model), canonical HeapObject
    words (metadata@+0, refcounts@+8), and official-font text
    rendering (embedded SF Arabic + runtime SF Pro, pure-Rust
    glyf rasterizer, framebuffer host window).

## Decisions

- [x] Target app type for the MVP: UIKit GUI app
- [x] How ARM64 runs on this x86_64 Windows host: pure-Rust interpreter first, behind a `CpuBackend` trait (JIT later)
- [x] Phase-1 test app: Stremio 2.1.4 (29) plain IPA from `dl.strem.io` (the AltStore PAL variant is encrypted and unusable off an Apple device)
- [x] Phase-1 success criterion: loader + interpreter runs until the first external call, then stops and reports it
- [x] CLI shape: two subcommands, `inspect` and `run`, each taking `[--json] <ipa>`
- [x] Output format: readable text by default, `--json` for automation; exit codes 0/2/3/4/5 as tabled above
- [x] "First external call": arrival at a `__stubs` address (branch counts as executed) or an `svc` fetch (svc not counted); reports kind, symbol/library or immediate, stub/pc, x0–x7, sp, lr, executed count
- [x] Start directly at `LC_MAIN`; dyld initializers are not run in phase 1
- [x] Errors: single-line stderr messages and distinct exit codes exactly as tabled above
- [x] Phase-2 CLI: `run --trace` (combinable with `--json`, flags in any order before the path)
- [x] Phase-2 bound: `--max-calls <n>` with default 100; reaching it stops successfully
- [x] Phase-2 SVC: recorded as the final event and stops the run (never returned from)
- [x] Phase-2 records: full per-call snapshot (symbol/library/stub/pc, x0–x7, sp, lr) plus stop-reason summary
- [x] Phase-2 on execution error: collected trace still printed to stdout, phase-1 error line to stderr, exit 5
- [x] Phase-3 policies: built into trace mode by exact symbol name; retain/autorelease family returns x0 unchanged, everything else (including release, opt_self, msgSend) returns 0
- [x] Phase-3 limits unchanged: 10,000,000 instructions, `--max-calls` default 100 raised manually for deeper traces
- [x] Phase-3 records: every stub event carries `return_policy` (`identity`/`zero`); svc events have none
- [x] Phase-4 never-return: exact symbol `_exit` only, trace mode only, recorded as `never-return`, stops with `stop_reason: exit` and host exit `(x0 & 0xFF)`, not counted toward `--max-calls`
- [x] Phase-5 host window: exact Swift `UIApplicationMain` symbol, trace + `--gui` only, `host-window` policy; `--window-smoke` auto-closes deterministically; window failure stops with `host-window-failed` (exit 5) preserving the trace
- [x] Phase-6 `_objc_opt_self`: trace-only real implementation over a guest heap above the stack; superclass/cache slots patched from the bind map, external classes fabricated once by name, invalid shapes return 0
- [x] Phase-7 Swift stdlib/Foundation bridges: `unsafeArgv`/`argc` over a cached guest argv (executable name only), `_swift_getObjCClassFromMetadata` pass-through on valid class shape, `_NSStringFromClass` allocating `{isa, name*, length}` objects
- [x] Phase-8 NSString→Swift String bridge: validated copy to a guest-heap buffer, returned as `(buffer, byte count)` in `x0`/`x1`, zeros on invalid input
- [x] Phase-9 `objc_msgSend`/`msgSendSuper2`: selector dispatch in guest memory for `alloc`/`init`/`retain`/`autorelease`/`release`/`class`, nil and unknown selectors return 0
- [x] Phase-10 `UIApplicationMain` launch: delegate resolved by name from the registry, guest IMP for `application:didFinishLaunchingWithOptions:` executed via a sentinel trampoline inside the trace loop, window shown after it returns
- [x] Phase-11 bind trampolines: guest loads from function bind slots return island addresses above the heap and dispatch as stub events from both run modes; data slots fabricate classes or read 0
- [x] Quality rule (user correction): production semantics for general ABIs/formats, reusable across apps; unimplemented things fail loudly, trace placeholders are diagnostic-only, never product behaviour
- [x] Phase-12 atomics + ARM64E fixups: exclusive/acquire/release/CAS family under a documented single-thread model, and chained pointer format 1 with auth stripping at load
- [x] Phase-13 CPU completeness + `dispatch_once_f`: full bitfield-move semantics (extract/insert/sign-extend forms) and EXTR, plus token-checked once execution through the trampoline frame with completion store
- [x] Phase-14 ADD/SUB extended register: all extend options (zero/sign, byte/half/word/full) with `imm3` shift, SP-aware operands, and S-variant flags
- [x] Phase-15 dyld/Swift availability + type lookup: packed-version array comparison against emulated iOS 17.0.0, and ObjC type extraction from canonical mangling returning fabricated classes (0 when no ObjC type encodes)
- [x] Phase-16 CPU/FP completeness: logical-immediate DecodeBitMasks, FP/SIMD scalar transfers over a 128-bit vector file, and `_swift_getObjCClassMetadata` pass-through
- [x] Phase-17 bind classification + witness tables: Swift function-suffix classification for `_$s` symbols, cached 64-byte backing storage for data binds (ivar offsets still read 0), and a cached `_swift_getWitnessTable` allocation
- [x] Phase-18 guest trace + type metadata records: env-gated (`IPA_SIM_GUEST_TRACE`) ring-buffer instruction trace printed on trace errors, and cached zeroed metadata records for non-ObjC types from `_swift_getTypeByMangledNameInContext` instead of null
- [x] Phase-19 `_swift_allocObject`: heap allocation of `size + 16` zeroed bytes with alignment-mask handling and the metadata `isa` stamped at `base + 16`
- [x] Phase-20 conditional select: `CSEL/CSINC/CSINV/CSNEG` with architectural pick/increment/invert/negate semantics for all aliases
- [x] Phase-21 SIMD + sysctl: MOVI/MVNI vector immediates, vector logical ops, FP pair transfers, and `sysctlbyname` size-query semantics for `hw.machine`/`hw.model`/`hw.ncpu`/`hw.memsize`/`kern.osversion`
- [x] Phase-22 `_allocateBufferUninitialized`: `_ArrayBuffer` layout (header/`isa`, count at +16, bridged capacity word at +24, elements at +32) sized from the element metadata
- [x] Phase-23 metadata prefix + instantiation trampoline: `getType` records allocated behind a template pointer whose `+8` field is a synthetic `_swift_instantiateGenericMetadata` trampoline, matching guest wrapper loads at `[record-8]`/`[template+8]`
- [x] Phase-24 `_swift_initStaticObject`: stamps the static fast-refcount word (`1 << 32`) at the object and returns it unchanged
- [x] Phase-27 generated A64 decode table: 4429 entries from official AARCHMRS JSON via codegen, batch-verified; JSON not embedded in the binary
- [x] Phase-28 batch closures: symbolic-reference `getType` decoding, `CCMP/CCMN`, divide/variable-shift and multiply families, `_bridgeToObjectiveC`, `NSUserDefaults` singleton/empty getters, `Locale.preferredLanguages`, `__tlv_bootstrap` TLS storage
- [x] Phase-29 bind classification (`spec/IMPORTS.md`, 2851 symbols) + CFRunLoop unit (singleton main loop, source bookkeeping, stop/wakeup semantics, bounded pumping)
- [x] Phase-30 libSystem memory/random/write family and `String._fromUTF8Repairing` (U+FFFD replacement, repairs flag)
- [x] Phase-31 first-frame render path: FP convert/move family, CGColor/CATransaction/CALayer capture, flattened rasterization to the host window, host input events into the run loop
- [x] Phase-32 CGImage/bitmap-context/CoreText capture (recorded ops expanded at flatten), affine makers, cooperative runloop/window interleaving
- [x] Phase-33 cooperative UI pumping: timer/display-link guest callbacks between host message slices, RunInMode timer firing, smoke-bounded slices
- [x] Phase-34 libdispatch + Swift Concurrency: queue singletons/creation, block execution (async/sync/after, main-queue FIFO), MainActor executor singleton and isCurrentExecutor
- [x] Phase-35 multi-image framework loading: slid segment/fixup/bind relocation above the island arena, merged binds, per-image stub ranges
- [x] Phase-37 native determinism fix (cycle 5): Win64 callee-saved xmm6-xmm15 preservation in translated blocks (prologue/epilogue saves), register-cache invalidation batch (FpDp2/Dp3/Compare scratch, div/shift/mul rcx-rdx, ZR-discard, flag-capture r8-r10); chained Stremio deterministic 10/10 to the PerProcessOptions CHECK; regression test 	ranslated_block_preserves_callee_saved_xmm
- [x] Phase-38 CHECK resolution + native continuation (cycle 6): libc++ SSO raw-size fix (guest keys no longer truncated on modelled copies; PerProcessOptions Implies CHECK passes in both backends), generic sentinel callback stack (pthread_once/dispatch_once_f/UIApplicationMain delegate launch in DynEngine), full interpreter->engine import parity port (~90 symbols), DP1-source (RBIT/REV/CLZ/CLS) + BIC/BICS decoder/lowering, Win64 RSI/RDI preservation, witness-table modelled entries, Mach semaphore/__cxa_guard/os_log/time/env families; GUI window verified visible on Windows; next blocker: Swift error-box + witness String(describing:) dispatch in didFinishLaunching error path (native memory fault, fallback 0)
- [x] Phase-39 Swift error-box/witness/metadata (cycle 7): Darwin ObjC-bridged error box (72B header, BoxPair x0/x1, payload copy via VW size/align, native+bridged getErrorValue), witness tables instantiated from real guest conformance patterns (generic instantiator + resilient overrides via sentinel callbacks; fabricated noop entries removed), symbolic nominal typerefs resolved to real canonical metadata via guest descriptor access functions, modelled Optional<Nominal> metadata + generic VW trampolines, String(describing:) from reflection data (enum case names/tags, scalar stdlib decode, small-string pairs); chained native Stremio completes the didFinishLaunching catch path and exits guest _exit(0) (4523 blocks, fallback 0); next blocker: empty required LaunchParameters field makes SwiftProtobuf serialization throw BinaryEncodingError.missingRequiredFields (delegate catches/logs/returns), then UIApplicationMain runloop/window modelling for the first guest frame
- [x] Phase-40 String-layout root-cause + Data/dyld/TLS/arena (cycle 8): Swift 6.0.3 _StringObject pair layout (_countAndFlags first) across all modelled String producers/consumers (the cycle-7 "missing field" was the serializedBytes size guard tripping on a pointer-as-count string, not isInitialized); __DataStorage model with x20-self getters + Data bridges both ways; existential typerefs (_p/_pSg) modelled; dyld TLS fast-thunk replacement semantics; _dyld_image_* enumeration; sel_registerName interning; _objc_getClass/_sel_getName/_swift_dynamicCastObjCClass; initWithBytes:length(:encoding:) modelled selectors; engine arena flush at dispatcher boundaries (linkage/code exhaustion); chained native Stremio serializes LaunchParameters (40 bytes) and runs through Firebase/Rust startup to guest _exit(0) (4815 blocks, fallback 0); next: UIApplicationMain run-loop pumping + window creation for the first guest frame (__Unwind_RaiseException remains a loud failure)
- [x] Phase-41 virtual device profile + lifecycle (cycle 9): centralized DeviceProfile (iPhone 18 Pro Max / iPhone19,7 / iOS 27.2 24B119 / 440x956pt / 1320x2868px / scale 3 / 120Hz, values verified against Apple specs + identifier/build sources; --device-profile CLI) as single source of truth for sysctl/ProcessInfo/availability/UIScreen/UIDevice/safe-area identity; Info.plist scene-manifest parsing; modelled UIApplicationMain lifecycle in both backends (willFinish/didFinish Bool gates, scene configuration/connect when declared, root-VC appearance, bounded run-loop pumping with virtual media-clock advance); UIWindow tracking (initWithFrame/root VC/key window); profile-derived host viewport + guest-point->host-pixel transform on Win32 and X11; native+interpreter parity (56729 calls, guest _exit(0), fallback 0); host window at profile aspect but still splash-only - first genuine guest frame remains next (__Unwind_RaiseException still a loud failure)
- [x] Phase-42 persistent lifecycle + real guest IMP dispatch (cycle 10): scene-based lifecycle adopted on UIApplicationSceneManifest presence (even without UISceneConfigurations, as in the sample); corrected configuration selector application:configurationForConnectingSceneSession:options: with delegate-class capture from the returned configuration; persistent event-driven pumping in interactive GUI mode (blocking 16ms slices, finishes only on window close; deterministic mode unchanged bounded drain); real guest IMP dispatch through _objc_msgSend/_objc_msgSendSuper(2) in both backends (guest method lists walked before modelled selectors) so SceneDelegate scene:willConnectToSession:options: executes its actual body and creates a key window; generic modelled init* returns the receiver for system classes; modelled _objc_autoreleaseReturnValue, _swift_dynamicCastClassUnconditional, _swift_once, _swift_bridgeObjectRetain_n, _swift_getObjectType, URL metadata accessor, _StringGuts.grow and String.append; UIColor colorNamed: resolved from Assets.car rendition records (validated colorspace+RGBA) with a documented system-colour fallback, plus CGColor/getRed:green:blue:alpha: on modelled UIColor; native+interpreter GUI parity at exactly 56845 calls ending at the guest CoreInitializationErrorViewController init(nibName:bundle:) unimplemented-initializer trap (__swift_stdlib_reportUnimplementedInitializer; native loud unsupported-import failure, fallback 0); first genuine guest frame still pending - the guest routes root construction through its core-initialization error view controller, whose upstream failure is the next investigation (__Unwind_RaiseException still a loud failure)
- [x] Phase-43 core-init failure traced + semantics fixes (cycle 11): recovered guest error "Core initialization failed with error: Other error: System language is required" (stremio-core v0.69.2, embedded commit 087dbe0); fixed _objc_msgSendSuper2 lookup start (superclass of super->class per Apple objc4, both backends); fixed CSINC semantics in translator lowering + interpreter (cond ? Rn : Rm+1 per ARM pseudocode - was swapped, corrupting std Timespec::new validation); fixed class_name isa dereference (modelled instance guards were dead, incl. NSData length/bytes); implemented NSData initWithData: copy semantics (was generic-init no-op leaving empty config that failed Rust language validation); String.append/_StringGuts.grow inout-self pointer x8->x20 (proven at guest call sites); modelled __error errno cell + _strerror_r (Darwin texts); clock_gettime accepts Darwin ids 0..=8 with EINVAL on unknown; DMB/DSB/ISB barriers decode as Hint in translator+interpreter; interpreter logical-shifted-register mask fixed (ROR/ASR forms); native+interpreter parity at 56723 calls ending in std Thread-clone machinery guest memory fault (pc 0x100b4cac0, modelled stack/TLS-history divergence under investigation) - core-init error path cleared, first genuine frame still pending; __Unwind_RaiseException remains loud failure when reached
- [x] Phase-44 fault-at-0xb4cac0 corruption trace + clock/barrier corrections (cycle 12): first corrupting write isolated by watchpoint (str x8,[sp,#0x110] at 0xb3e1ec storing clone+0x60 qword = tv_nsec u32 + never-written padding into source struct +0x50, then std Thread-clone dereferences it as Arc counter under the RandomState-TLS-init branch); stack ownership verified (branch2 stores target the builder struct at callee sp+0xc0 after frame teardown - guest-intended in-place update); TLS semantics verified against dyld threadLocalHelpers.s + std thread/local.rs (descriptor key@+8/offset@+12, guest LazyLock-style init flag byte legitimately 1); padding slot proven never written in modelled stack (zero) vs UIKit-era leftovers on iOS - modelled stack-history divergence, no fabricated fix applied; clock_gettime corrected to Apple's exact enum {0,4,5,6,8,9,12,16} (8=CLOCK_UPTIME_RAW) with EINVAL elsewhere; DMB/DSB/ISB decoded as distinct Decoded::Barrier (nop only under current single-threaded model, documented limitation for future concurrent execution); native+interpreter parity unchanged at 56723 calls to the same fault pc, fallback 0; first genuine frame still pending on modelled UIKit stack-history fidelity in std thread creation (SUPERSEDED by Phase-45)
- [x] Phase-45 AND-SP root cause + permute/thread-spawn progress (cycle 13): REFUTES the Phase-44 stack-leftovers hypothesis - a valid Arc pointer never depended on stack garbage; the modelled corruption was AND-immediate SP handling: `and sp,x9,#~0x7f` frame alignment was discarded in BOTH backends (translator store_guest sp_aware=false; interpreter set_reg_zr), so the 0x920 guest frame never allocated and branch2 stores overwrote the caller struct. Corrected per ARM pseudocode verified both backends: logical-imm Rn=31 is ZR in all forms, Rd=31 is SP (zero-extended) for AND/ORR/EOR (opc 0,1,2), ZR for ANDS - with translator+interpreter regression tests. Rust toolchain identified as nightly-aarch64-apple-darwin (embedded std paths; Timespec::new/Nanoseconds behaviour matches current rust std sources). SIMD ZIP1/ZIP2/UZP1/UZP2/TRN1/TRN2 permute implemented generally in translator+interpreter (decode ordered ahead of SIMD-copy EXT template). Modelled _posix_memalign and GCD dispatch semaphores (create/signal/wait, single-threaded documented deviation). pthread_attr_* modelled; pthread_create allocates a handle WITHOUT running the start routine (documented pending mechanism): guest reaches std spawn trampoline (start 0x1006e4ca0) in both backends then spins awaiting spawned-thread work (native presub-budget spin, callouts 56785) - cooperative modelled threads (per-thread stacks/TLS/suspend-resume) is the next required mechanism; first genuine frame still pending, fallback_count 0
- [x] Phase-46 cooperative guest threading runtime + MOVI/budget-gate fixes (cycle 14): loader-owned thread registry shared by both backends - per-thread stacks (carved below 64MiB main reserve), TLS blocks keyed (descriptor, handle), errno cells; mutex/condvar (incl. timedwait)/join/dispatch-semaphore state machines with ownership transfer and deterministic rotation (main, then creation order); engine ThreadCtx snapshots + interpreter InterpCtx snapshots with 100k-instruction quantum (engine via existing budget-gate EXIT_BUDGET, interpreter via executed delta), ThreadExit sentinel completion, TraceStop::Deadlock; policy 280->286 implemented symbols; modelled _pthread_join/_detach/_self/_equal/_exit/_threadid_np/_setname_np/_getname_np/_dispatch_semaphore_*/_posix_memalign/__tlv_atexit (TLS destructor invocation at thread exit pending). AdvSIMDExpandImm corrected in both backends via shared spec-exact isa::expand_simd_imm (cmode=1110/op=1 per-bit 64-bit form; MVNI inversion post-expansion) - movi v2.2d,#-1 had produced V2=0, spinning std Thread-clone hashbrown probe forever. Latent engine defect fixed: in-block loops bypassed the budget gate (label 0 bound after the gate) and spun host-side indefinitely; label 0 now binds at block entry and mid-block backward targets carry their own gate (regression engine_self_branch_respects_budget). Both backends now run spawned threads to a new endpoint: guest tokio nested-runtime panic "Cannot start a runtime from within a runtime" during core init - native callouts 56827 fallback_count 0 ending loud at unsupported __Unwind_RaiseException (pc 0x100b9399c), interpreter parity 56831 calls/1176285 instrs to the same panic; async Ready/Pending divergence is the next blocker, first genuine frame still pending
- [x] Phase-47 Cycle-15 architectural refactoring (behaviour-preserving decomposition per MASTER_ARCHITECTURE_DIRECTIVE §4/§5/§17-§18, ADR-0007): full-tree audit (docs/architecture/module-inventory.md - oversized modules, duplicated dispatch/scheduler mechanisms register D1, mixed responsibilities, experimental remnants labelled, undocumented assumptions now documented: barrier-nop cooperative-scheduling soundness, 100k quantum, TLS-dtor pending mechanism, Mach semaphore deviation, modelled stack layout); seven structural extraction commits validated individually (113/113 tests + identical native endpoint stats callouts 56827/weighted 748052/fallback 0 after every step): loader/threads.rs (registry/TLS/errno/mutex/condvar/join/semaphores), loader/objc.rs (objc_msgSend core), cpu/ui_launch.rs, cpu/scheduler.rs, translator/engine/scheduler.rs, translator/engine/ui_launch.rs, translator/ldst.rs; public paths preserved via re-exports, visibility only pub(super); parent modules remain storage roots; arm64 decoder/isa/translator translate_instr retained whole as cohesive cores; architecture docs (overview/dependency-graph) and PROJECT_STATUS source map updated from stale cycle-2 state; debt register D1-D6 (dual dispatch tables, Swift-metadata + FP/SIMD clusters deferred, Linux validation owed D5, workspace split deferred D6); endpoint unchanged (tokio nested-runtime panic), roadmap resumes at Tokio blocker as next behavioural cycle
- [x] Phase-48 Cycle-16 second structural pass (ADR-0007 steps 8-13 + imports + D1): loader/swift_meta.rs (Swift metadata/witness/strings/error boxes - debt D2 resolved), loader/uikit.rs, loader/foundation.rs, loader/darwin.rs (runloop/GCD/dyld/clocks/env/sysctl + guest-memory ownership contract: LoadedImage sole owner of GuestMemory, borrowed access only), translator/fp.rs + translator/simd.rs (debt D3 resolved; SIMD->FP explicit super::fp imports); all extracted submodules now use explicit import lists (broad use super::* eliminated); debt D1 partially resolved - 40-symbol pthread/semaphore cluster unified into LoadedImage::modelled_sync_call/is_modelled_sync_symbol in loader/threads.rs used identically by interpreter run_trace and engine handle_import (Blocked->0 in-helper, suspension backend-driven from pending_block), stale single-threaded comment removed; documented-not-changed divergence _pthread_attr_setdetachstate/getdetachstate (interpreter no-ops vs engine stores value) deferred to a behavioural cycle with remaining dispatch duplication (D1/D7 in module-inventory.md); every step validated 113/113 tests + byte-identical endpoint stats both backends (native 56827 callouts/748052 weighted/fallback 0; interpreter 56831 calls/1176285 instrs same fault pc) - no measurable perf regression (bench PASS 80.6x synthetic, docs/performance/cycle16-bench.md); Linux preserved by construction, execution owed (D5); endpoint unchanged (tokio nested-runtime panic), behavioural Tokio cycle next
- [x] Phase-49 Cycle-17 ownership pass (genuine subsystem ownership, ADR-0007 steps 14-17): LoadedImage decomposed - parent retains image-loading state only (guest memory, binds, trampolines, dyld images, heap, profile); seven owned components ThreadState/SwiftState/ObjcState/FoundationState/UiState/DarwinState/GraphicsState defined in their subsystem modules and borrowed through LoadedImage (guest-memory ownership explicit: sole owner LoadedImage, borrowed access; UIKit host facts behind uikit accessors/setters); graphics split by framework (core_graphics/quartz_core/core_text over shared GraphicsState in loader/graphics.rs; CF data/string/dictionary to darwin.rs); framework selector handling moved out of central objc_msg_send into foundation/uikit/quartz/darwin msg_send dispatchers in owning modules (verbatim arms, precedence preserved; centre keeps generic ObjC only, objc.rs 520->169 lines); sync dispatch returns typed SyncOutcome enum (Completed/Blocked) at both backends; translator core verified independent of framework compatibility (imports only arm64/x86_64), interpreter step() semantics untouched; semantic defects recorded separately (docs/architecture/semantic-defects.md SD-1 rwlock no-ops, SD-2 timed-wait immediate expiry, SD-3 TLS destructor/block limits, SD-4 pthread attr detach divergence interpreter-vs-engine, SD-5 Mach semaphore non-blocking waits, SD-6 barrier nop cooperative-only, SD-7 unmodelled unwind) - none changed behaviourally; remaining loader.rs/cpu.rs responsibilities audited (loader 2942: Mach-O loading/libc words/class fabrication/D8 DataStorage glue; cpu 4960: interpreter core + run_trace dispatch); before/after bench recorded (docs/performance/cycle17-bench.md: endpoint stats byte-identical every step, bench medians within noise, verification PASS); architecture/dependency-graph updated to actual ownership; endpoint unchanged, behavioural Tokio cycle next
- [x] Phase-50 Cycle-18 specification-driven ARM64 atomic correctness (DDI0487 CAS/CASB/CASP/LDXP/LDAR pseudocode): CAS result register corrected in BOTH backends - loaded value writes back to Rs zero-extended (regsize 32/64), Rt (desired) unchanged (was Rt in cpu.rs + translator.rs incl. cache note_store target); CAS classification no longer excludes Rs=31/XZR; exclusive pair element sizes corrected (size=2 -> 32-bit elements, size=3 -> 64-bit; 00/01 reserved) in arm64 decode + interpreter raw decode; CASP classification corrected (o2=0,o1=1,Rt2=11111, bit31=0, even Rs/Rt else reserved) and IMPLEMENTED in both backends (was unsupported/misclassified as pair-exclusive); o2=1,o1=0 recognised as LDAR/STLR family (Rs=Rt2=11111 required, plain load/store no reservation/status - guest LDARB word 0x08dffe88 initially misclassified reserved moving endpoint to 54779 callouts, fixed -> endpoint restored); exclusive monitor implemented for cooperative threading: per-thread 128-byte-granule reservation (GuestState.excl_reservation tagged |1 / interpreter Option), load-exclusive sets, store-exclusive succeeds only on match (failed STXR writes nothing, status 1), CLREX new Decoded::Clrex clears (exact-word ahead of barrier mask), successful STXR/STXP clears, any guest-thread switch clears all (engine+interpreter schedulers; implementation-defined policy documented); interpreter quantum defect found+fixed (spawned ThreadExit sentinel frame blocked quantum switching - now switches when all frames are ThreadExit); 11 specification-derived regression tests (CAS32 success/fail Rs-writeback+Rt-untouched, CASB byte+zero-extended writeback, CASP64 pair, LDXR/STXR success vs CLREX fail, LDXP/STXP 32/64 sizes, deterministic cross-thread interference in both backends, decoder classification/reserved) - 124/124 pass; endpoint byte-identical both backends (native 56827/748052 fallback0 same pc; interpreter 56831/1176285 same fault); additional reviewed defects RECORDED not fixed in docs/architecture/semantic-defects.md SD-8..SD-17 (Darwin ETIMEDOUT=60 vs 110 + Linux strerror table, PTHREAD_CREATE_JOINABLE=1/DETACHED=2, getdetachstate u64-vs-int, host-thread guest sleep, premature once marking, CGRect/UIEdgeInsets HFA-vs-sret, 64B TLS + global pending Swift metadata, fixed heap/no-op free, unvalidated native protections, deterministic CCRandom PRNG)
- [x] Phase-51 Cycle-18.1 corrective pass (review of d8e152d): CLREX decodes full CRm immediate space via mask (word & 0xFFFFF0FF)==0xD503305F (default imm=15 0xD5033F5F; was exact imm=0 only) in decoder + interpreter, all-16 decoder test; CASP-vs-LDXP classification corrected to consult size bits BEFORE Rt2==31 (size>=2,o1=1,o2=0 is LDXP/STXP incl. Rt2=31/XZR legal; CASP only size<2+Rt2=11111+even regs; earlier CASP-bit31 test was wrong and is corrected to positive pair asserts) in decoder + interpreter raw decode; CRITICAL x86 mask defect fixed: CAS32/CASP32 compare masking used alu_imm And Q with imm 0xFFFFFFFF (sign-extended to all-ones mask) -> now 32-bit AND zero-extending, with full alu_imm caller audit (all other sites representable/sign-intended: granule -128/-2 imm8, shift masks 63/31, OpSize::D sites; encoder unchanged, no silent truncation); regression tests with garbage upper-32 expected regs (CAS32+CASP32 engine, CAS32 interpreter), LDXP/STXP XZR-second-register, CLREX imm=15 execution - 128/128 pass; exclusive-monitor audit documented (128B granule matching, per-thread slots + conservative switch clearing retained, failed-STXR retention, CAS non-interaction, unsupported: granule-straddling pairs/alignment faults/adversarial liveness) in semantic-defects.md; ADDS/SUBS Rn=31-as-ZR flag defect recorded as SD-18 for the subsequent integer pass (both backends located, NOT fixed here); endpoint byte-identical both backends, fallback 0
- [x] Phase-52 Cycle-19 specification-driven integer ISA audit (DDI0487 per-family, commits per family): SD-18 FIXED - ADD/SUB immediate + extended Rn=31 is SP in all forms incl flag-setting (verified ADDS imm/ext pseudocode), both backends (was ZR when S=1); decoder reserves ADD/SUB extended imm3>4 and shifted-register ROR, interpreter mirrors; ADC/SBC/ADCS/SBCS IMPLEMENTED from scratch (decoder AddSubCarry imm6-reserved, translator Consumer-class carry materialisation + explicit CF via STC + SBB borrow inversion + flags_pending=Some(sub), interpreter i128-exact carry/overflow) - was entirely unimplemented; CCMP/CCMN o2 bit10 validation added (decoder+interpreter), taken/not-taken paths audited correct, CSEL/CSINC/CSINV/CSNEG audited clean all implementations; SDIV32 overflow path zero-extension fix (was full sign-extended Q mov), SBFM sign-fill datasize-shift guard, EXTR32 imm0 masking both backends + interpreter EXTR pattern widened to decoder mask (32-bit EXTR was rejected), interpreter imm6>=32 W-shift guards; audits clean with locations: logical imm/shifted, MOVZ/MOVN/MOVK (XdOrXZR/Rd=31 discard per pseudocode), multiply/multiply-high (div guards already correct: div0->0, INT_MIN/-1 wrap), DP1 RBIT/REV/CLZ/CLS, variable shifts (count masking), extensions/32-bit writeback, NZCV lazy-flag Producer/Consumer completeness, emit_cond_true all 16 conditions; 16 new specification-derived tests (144 total) with boundary/overflow/carry/SP-ZR/nonzero-upper values, not parity-only; exclusive-monitor documentation corrected (no claim that SCTLR_EL1.A=0 permits unaligned atomics or that failed-STXR retention is architecturally justified - both recorded as implementation choices for the memory-model audit); endpoint: native same outcome/callouts/pc (56827, weighted 748056 vs 748052 baseline - modelled-timer load sensitivity, fallback0), interpreter same stop pc/calls with instructions 1176285->1176353 (+68 from quantum-gate fix interleaving, honestly reported); fallback 0
- [x] Phase-53 Cycle-19.1 corrective pass (review of 4b2e688): EXTR operand order corrected in both backends ((Rm>>lsb)|(Rn<<(datasize-lsb)), imm0 yields Rm, inputs masked to datasize; interpreter pattern widened so 32-bit EXTR decodes; distinct-operand tests W/X shifts 0/1/8/31/63 with garbage uppers, pre-existing reversed-expectation test corrected); REV32 64-bit form implemented (decoder accepts opcode2 sf=1, translator SWAR steps at Q width, isa dp1_source opcode2 arm with u32-swap-before-widening) with reviewer example asserted both backends; DecodeBitMasks rejects S==levels per pseudocode (all-ones element reserved), exhaustive 16384-combination batch oracle updated, two Rd31 logical-imm tests corrected from imms=63 (reserved) to imms=56 (true #~0x7f encoding); interpreter MOV-wide rejects hw>1 sf=0; ADD/SUB extended bits[23:22]==00 validated in decoder+interpreter; exclusive-monitor audit documented (granule matching, per-thread+switch-clear retained, failed-STXR retention as unspecified choice, CAS non-interaction, unsupported granule-straddle/alignment/liveness - no SCTLR A=0 claim); 149/149 tests, fallback 0; endpoint native outcome/callouts/pc/weighted unchanged (blocks_compiled 5340->5341), interpreter identical stop with 1176353 instructions; no FP/SIMD work begun, no complete-conformance claim
- [x] Phase-54 Cycle-20 floating-point correctness (DDI0487 FP chapters + Intel SDM VFMADD): SABD/UABD/SABA/UABA element-width absolute-difference semantics fixed both backends (no saturation of SABD difference, UABD actually subtracts, saturating-accumulate forms implemented); scalar+vector FMA genuinely fused in translator (VFMADD213SS/SD via new VEX encoder when std detects host FMA - never silently required - else software single-rounding: S via exact f64 pipeline, D via Dekker two-product/two-sum with documented fallback boundary SD-23) with DDI0487 DP3 sign forms corrected in BOTH backends (op1 negated iff o1!=o0, addend negated iff o1; translator was separate mul+add with wrong FMSUB/FNMADD/FNMSUB signs, interpreter result-negation likewise wrong) - distinguishing fused-vs-unfused tests S/vector/Dekker-D/FNMSUB; per-thread FPCR/FPSR architectural state (GuestState appended fields + interpreter InterpCtx, reset modelled 0 per UNKNOWN-on-reset fields): decoder Decoded::FpSysReg for MRS/MSR FPCR/FPSR only (S3_3_C4_C4_0/1, D23.3 template; all other sysreg moves stay loud errors), writes masked to writable fields (RES0/RAZ-WI read zero); translator MXCSR sync (block-entry capture+sync at label0, prologue host save+set, epilogue merge+restore in both epilogues via folded emit_xmm_restores - RMode->RC bit-permuted, FZ->FTZ, FZ|FIZ|AH->DAZ, AH forces RN; XMM save area 160->176 with MXCSR slots, host MXCSR never leaked into Rust code), MSR-FPCR immediate re-sync, MRS-FPSR merge-first; interpreter FPSR accumulation subset (IOC/DZC/OFC/IXC/FRINTX) with trap-enable suppression; SIMD lane-aliasing audit found+fixed real Rd==Rn/Rm corruption in ZIP/UZP/TRN permutes, REV64/32/16, upper-half narrowing (SQXTN2 family) and FCVTN-Q by staging sources before stores (audited-safe: EXT, DUP/INS, per-lane three-same, pairwise/SADDLP consumption order, horizontal reductions, FCVTL; long three-same stays loud-unsupported); FRINTN ties-to-even + FCMP NaN unordered/IOC audits; limitations SD-19 (interpreter rounding/flush, DN both backends), SD-20 (FP traps unimplemented, translator capture ignores trap suppression), SD-21 (interpreter FPSR subset), SD-22 (QC never set), SD-23 (Dekker fallback double-rounding boundary); 165/165 tests (+11), fallback 0; endpoint honest: native same outcome/callouts 56827/pc 0x100b9399c/blocks 5341, weighted 748056->748130 (FMA sign corrections); interpreter same stop pc 0x100b74c68/calls 56831, executed 1176353->1165345 (SABD/FMA value corrections on init path)
- [x] Phase-55 Cycle-20.1 corrective pass (independent review of 9afc4cf, pinned DDI0487M.d C3.8.9 + Intel SDM): (1) SABA/UABA accumulation corrected from saturating to WRAPPING element-width arithmetic in both backends (acc 250 + diff 28 -> 22; reviewer UABA example 250+|20-10| -> 4 pattern), test expectations corrected, SABA/UABA removed from SD-22 QC list; (2) FP pairwise (FADDP/FMAXP/FMINP/FMAXNMP/FMINNMP) + integer ADDP/SMAXP/SMINP produce EVERY destination lane (Rn pairs then Rm pairs; reviewer FADDP.4S [1,2,3,4]+[10,20,30,40]=[3,7,30,70]), sources staged before stores (alias-safe Rd==Rn/Rm/Rn==Rm), 64-bit forms zero upper half, scalar three-same FADDP split from FABD (plain add); scalar-pair class (asisdpair) remains loud-unsupported; (3) MSR FPSR replacement semantics: translator re-syncs MXCSR set-only after the write so stale hardware flags cannot resurrect cleared exceptions at MRS/label-0/epilogue merges - regression tests same-block/chained/dispatcher-exit/thread-switch; (4) removed bogus vector-rd GPR cache.note_store in SABA/UABA arms (only such sites; audited all FP/SIMD note_store uses) + Vn-write/Xn-read contamination regression test; (5) FMAX/FMIN ARM signed-zero (opposite-signed zeros -> +0 max / -0 min order-independent) and full NaN selection (numeric: numerical operand for single quiet NaN, quieted propagation for signaling/both; non-numeric: first NaN quieted) in both backends with raw-bit tests - SSE dest-sign behaviour special-cased via GPR bit classification; AH=1 max/min remains AH=0 semantics (SD-19); encoder defect found+fixed: 8-bit emit_rm on SPL/BPL/SIL/DIL emitted no REX (sil encoded as dh on setcc) - forced bare REX + byte-exact tests; Dekker guard audit: bounds tightened to multiplicands [1e-150,1e150]/zero + finite addend <=1e300 (old 1e300 bound admitted splitter overflow >2^996 and product overflow), boundary tests (inf via fallback, splitter-range finite product, denormal exact); SD-23 rewritten (software FMA not universally correctly rounded: f32 directed-rounding double-rounding, Dekker RN assumption, residual a_lo*b_lo underflow) + no full FPCR-to-MXCSR equivalence claimed; FCVTN staging anomaly investigated with capstone byte evidence + guest-level GPR-path probe + isolated movsd re-test (aliasing corruption exactly as predicted, no encoder/harness defect reproduced; cause undetermined, not attributed - recorded in report); 176/176 tests (+11), fallback 0; endpoints identical to Cycle-20 final (native 56827 callouts/748130 weighted/fallback 0 same pc; interpreter 56831 calls/1165345 executed same fault pc)
- [x] Phase-56 Cycle-21 memory architecture/management/atomics (DDI0487 B2.12/C6.2 + Mach-O/dyld protections): baseline audit recorded first (docs/architecture/memory-baseline.md: layout/ownership/lifetime invariants/allocation+access paths/perf baseline at cde93fa); per-4KiB-page guest permission bitmap (Mach-O initprot per segment, DATA_CONST read-only post-relocation, heap/stack RW, island RX, gaps unmapped) enforced equivalently in both backends - interpreter fetch-X/load-R/store-W full-footprint (cross-page/overflow, no partial writes), engine inline bitmap checks in all ld/st/pair/exclusive lowerings (no callouts), SD-16 closed; backing stability structural (capacity-exact Vec via shrink_to_fit at load + post-freeze ensure_end panics instead of reallocating stale host pointers); guest code-write invalidation via dirty-range marking in translated stores + dispatcher/label-0 flush (residual intra-block forward-branch limitation documented); reusable guest malloc arena (first-fit free-list, splitting+two-sided coalescing, 16B alignment, header sizes, calloc overflow check, realloc shrink/grow semantics, fixed 12MiB capacity -> NULL, internal runtime bump split into its own 4MiB region) replacing bump-only heap, SD-15 closed - free-list link-offset bug found via endpoint regression and fixed with regression+4000-op shadow stress tests; thread-stack guard pages (bitmap-cleared below every spawned stack + main-stack bottom); exclusives per DDI0487 B2.12: any STXR attempt while reserved clears local monitor (Cycle-18 retention was spec-wrong), MonitorsPass = range-cover over 128B granule (in 4-2048B range), alignment faults for LDXR-family/CAS/LDAR/STLR (STXR conditional-on-pass per C6.2.450), pair footprint pre-validation, context-switch clearing = B2.12.4 semantics, forward-progress argument (B2.12.5); SD-6 rewritten with precise cooperative single-observer model + parallel-execution prerequisites; Darwin _mmap/_munmap/_mprotect/_vm_allocate/_vm_deallocate/_vm_protect over a 64MiB VA window at stack-reserve bottom (first-fit bitmap allocation, zero-fill, MAP_FIXED/hints, Mach kern codes, file-backed ENODEV); literal loads remain loud-unsupported both backends; 191/191 tests (+15), fallback 0; endpoints identical to Cycle-20 final (native 56827/748130/fallback 0 same pc; interpreter 56831/1165345 same fault); perf raw: interpreter synthetic 53.4M->41.4M instr/s (new checks), engine warm medians ~noise except sequential-memory harness (176us: store-back into code page correctly flushes cache per iteration - harness artefact), native Stremio wall 1.12s->1.34s
- [x] Phase-57 Cycle-21.1 corrective pass (independent review of the as-committed Cycle-21 Darwin shims; XNU kern_return.h/vm_statistics.h/vm_map.c consulted in references/): _vm_allocate ABI corrected to (task, addr*, size VALUE, flags) in both dispatchers with ANYWHERE first-fit vs FIXED exact-hint semantics (hint rounded down to guest page), OVERWRITE replacement, KERN_NO_SPACE/KERN_INVALID_ARGUMENT/KERN_INVALID_ADDRESS distinction, task validation against new modelled _mach_task_self token (KERN_INVALID_TASK=16); Mach kern codes named and corrected everywhere (SUCCESS=0/INVALID_ADDRESS=1/PROTECTION_FAILURE=2/NO_SPACE=3/INVALID_ARGUMENT=4/vs POSIX errno kept separate), _vm_deallocate/_vm_protect audited (set_maximum sets max vector + clamps current, non-max prot must be subset of max else PROTECTION_FAILURE unchanged, size-0 succeeds); bitmap gains PROT_MAPPED (PROT_NONE mappings stay reserved, mmap_alloc scans unmapped only) + parallel max-protection vector seeded from Mach-O maxprot, mprotect/vm_protect validate mapped-ness before mutating, guard pages clear mapped+max; read_u32/u64/bytes complete-footprint checks, read_cstring stops at inaccessible pages, all mmap/vm arithmetic checked (overflow -> defined guest errors, never host panics/wraps, failed writes leave memory untouched); mmap_alloc run-start reset bug found by new tests (multi-guest-page allocations never fit) and fixed; dynamic exec unified on current bitmap X in both backends (read_u32_exec fetch requires X not R, engine in_exec_range bitmap-based with exec_ranges as no-bitmap fallback only), X removal + host writes flush via GuestMemory code_dirty consumed at dispatcher loop-top, translated-store dirty marking checks first AND last touched pages (residual intra-block forward-branch SMC limitation documented at label-0, host JIT W^X untouched); mmap flags validated (unknown/shared+private EINVAL, file-backed ENODEV), hint rounds down; guest page size 16384 from DeviceProfile.page_size is the single source for API rounding/alignment and _getpagesize/_sysconf(_SC_PAGESIZE)/_host_page_size reporting (bitmap keeps 4KiB granularity), policy list 295->298; fixed capacities documented (12MiB guest arena/4MiB internal bump/64MiB mmap window/16MiB heap window/256MiB stack reserve; SD-15 resolved for reuse NOT growth; exhaustion NULL/ENOMEM/KERN_NO_SPACE); bench split: sequential-data on separate RW stack buffer (warm 0.4-0.8us vs 176.1us flush-per-store artefact of the old code-page store workload) + dedicated smc-invalidate (201 compiles/100 patch iterations/run, ~17-22ms) + guest-heap allocator throughput (~14-16M malloc64+touch+free ops/s), Stremio walls native median 1.28s (C21 1.34s)/interpreter 0.84s, sampled peak WS native ~510MB/interpreter ~528MB; 200/200 tests (+9: core mmap/vm semantics incl PROT_NONE reservation+overflow+16K alignment, footprint/cstring, vm_allocate ABI both backends via real dispatch, dynamic-exec both backends, host-write invalidation, SMC patch), fallback 0; endpoints unchanged from Cycle-22 WIP checkpoint (native _exit(134) 56831 callouts/5365 blocks/748318 weighted/fallback 0; interpreter exit 134/56831 calls/1165344 executed)
- [x] Phase-58 Cycle-22 DWARF unwinding validation (Itanium C++ ABI EH + DWARF5 CFI + LLVM libunwind/libc++abi algorithms from corpus; resumpting checkpoint 8bab779 after Cycle-21.1 review conditions at 43791a4: mprotect/vm_protect enforce existing maximums per XNU vm_map_protect first pass - subset-of-current-max in both modes, set_maximum lowers never raises, mprotect EACCES - vm_allocate addr* pre-validated writable before allocation with rollback, SD-24 mmap limitations recorded): three checkpoint defects found by new tests and fixed - read_encoded dropped DW_EH_PE_indirect (masked 0x70 then tested 0x80) so personalities never dereferenced GOT slots; FDE LSDA decoded despite auglen=0 inventing pointers from CFI bytes; CIE_pointer now accepted in both Mach-O positive-backward-distance (verified on shipped binary) and DWARF signed forms - real sample indexes 9105 FDEs/208 CIEs (asserted); native typed catches implemented for exact matches only (thrown exceptionType from LP64 __cxa_exception at exc-80 per cxa_exception.h, matched by typeinfo identity or std::type_info name equality at +8; derived-to-base can_catch/adjustments/native exception-spec lists unsupported, SD-25); unsupported precisely: guest-defined personalities transparent (incl. guest Rust personality - why Stremio panic search exhausts), forced unwind FatalAbort, Resume_or_Rethrow dispatched as Resume, PAC-signed RA loud-fail, indirect LSDA type entries not dereferenced, aligned encoding/DW_OP_fbreg/unknown CFI ops fail loudly; 16 synthetic regression tests (loader: CFI parse/step incl DW_CFA_expression restore, two-phase private_2/cleanup-install/resume/handler-install with register+SP assertions, catch-all, typed match name+identity, typed mismatch/foreign-typed END_OF_STACK untouched, foreign exc-spec stop, guest/missing personality transparency, forced-unwind, unknown-pc; engine+interpreter guest-executed fixtures with cleanup-before-handler sequence counters and URC_END_OF_STACK observation in guest code; real-binary index counts) - exit(134) alone NOT treated as unwinding evidence; 217/217 tests (+17 incl mprotect-max), fallback 0; endpoints honestly unchanged (native _exit(134) 56831/5365/748318 - guest _write+_abort after Raise proves genuine END_OF_STACK return, not FatalAbort; interpreter exit 134/56831/1165344); tokio panic legit-vs-defect still undetermined - Darwin threading/TLS next before attempting resolution, no suppression/fabrication
- [x] Phase-59 Cycle-23 independent conformance infrastructure + critical ISA/host-safety corrections (audit bundle manifest verified 135/135; permanent conformance corpus under app/tests/conformance with PROVENANCE, findings register and expected_failures.json tracked by finding ID - runners fail on unexpected passes AND failures, interpreter parity never an oracle, crash probes subprocess-isolated via run_crashes.py; baseline reproduced exactly before production changes: golden translator 1/18 interp 3/18 engine 1/18, divergences 193+4, decoder accepts 2257/34033, interp executes 1256/34033; QA-04 callee-saved test corrected to R12/R13 for both ABIs, NEW-01 LFS skip explicit): ISA-01 modified-immediate guard tightened to full template (bits23:19=0,bit10=1) with new SimdShiftImm (right group/SRI/SLI/SHL/saturating/narrowing/long, scalar+vector) and SimdByElem (integer mul/div-long/SQDMULH + FP S/D) families in decoder+translator+interpreter, unsupported sub-forms explicit; ISA-02/03 AdvSIMDExpandImm spec table (MSL (imm8<<shift)|ones, 16-bit ORR/BIC widths), MVNI inversion to callers, ORR/BIC dest read-modify-write; ISA-04 interp modimm op from bit29; ISA-05 Q=0 upper-zeroing at int/FP/cmp/misc tails; ISA-06 INS-element source is Rn field not imm5; ISA-07 half subnormal exponent fix (1023+e-14) + f64_to_half shift-overflow wrap fix; INT-03 shift-by-reg amount = signed low byte both backends (interp -128 clamp kills host panic); latent fixes: load_staged_lane imm32 mask truncation, long forms dest-128/Q-source-half; Phase C: MEM-05 checked malloc/realloc sizes (NULL+preserved original), LIBC-04 erase(npos) saturating end, LIBC-03 sscanf hh/h/int/l widths 1/2/4/8, LIBC-02 printf width/prec caps (1MiB field, 4096 float prec), JIT-01 legacy execute() now unsafe fn with audited call sites; after: golden G01-G17 pass applicable backends (G18 interp passes, translator/engine explicit unsupported), decoder accepted 2257->2050 (derived baseline, audit TSV untouched), interp unallocated executed 1256->879, divergences 197->83 (0 added, panics gone), loader crash classes PASS in driver (legacy words remain unsafe-contract subprocess demos), shim remaining tracked failures LIBC-01/06/08+MEM-04/08 out of scope; 231 tests release+debug, fallback 0; endpoints honestly moved identically in both backends (+1 callout: native _exit(134) 56832/5365/748347, interp exit 134/56832/1165406) as corrected semantics execute previously misdecoded instructions; Linux unverified on this host (no WSL)
