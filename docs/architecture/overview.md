# Architecture overview

Status vocabulary (directive §24): **implemented** = code exists,
**verified** = executed with checked results, **experimental** = exists but
not yet proven at production depth, **planned**, **unsupported**.

## Current tree (single crate, pre-workspace)

```
app/src/
  main.rs       CLI (inspect/run/bench-native), mode wiring
  package.rs    IPA(ZIP) -> bundle + main/framework executables      [verified]
  macho.rs      Mach-O/fat parser                                    [verified]
  loader.rs     image loading, fixups/binds/rebases, trampolines,
                guest memory re-export, modelled runtime state       [partial]
  loader/guest_memory.rs  flat guest memory + stack reserve layout   [verified]
  loader/threads.rs       guest threading subsystem: registry, TLS,
                          errno, mutex/condvar/join/semaphores,
                          shared modelled_sync_call dispatch         [verified]
  loader/objc.rs          modelled ObjC runtime core (objc_msgSend)  [verified]
  loader/swift_meta.rs    Swift metadata/witness/strings/errors      [verified]
  loader/uikit.rs         UIKit modelling (screen/device/traits/
                          key window/UIColor/UIFont)                 [verified]
  loader/foundation.rs    Foundation bridging (Data/NSString/NSArray)[verified]
  loader/darwin.rs        Darwin services (runloop/GCD/dyld/clocks/
                          env/os_log/sysctl)                         [verified]
  loader/graphics.rs      GraphicsState + shared CG/CA types         [verified]
  loader/core_graphics.rs CoreGraphics modelling (CGImage/contexts)  [verified]
  loader/quartz_core.rs   QuartzCore (CALayer tree + flattening)     [verified]
  loader/core_text.rs     CoreText (fonts/attributed strings/lines)  [verified]
  cpu.rs        reference A64 interpreter + trace/import dispatch    [verified as reference]
  cpu/policy.rs return policies + implemented-symbol table (286)     [verified]
  cpu/ui_launch.rs        interpreter UIKit launch lifecycle         [verified]
  cpu/scheduler.rs        interpreter guest-thread scheduling        [verified]
  isa.rs        A64 semantic helpers (shared by both backends)       [verified]
  isa_tables.rs GENERATED decode-name table (diagnostics only)
  arm64/        structured semantic decoder (translator frontend)    [verified, slice]
  translator.rs ARM64->x86-64 lowering core + GuestState             [verified, slice]
  translator/state.rs     GuestState + register cache                [verified]
  translator/ldst.rs      load/store lowering helpers                [verified]
  translator/fp.rs        scalar FP lowering helpers                 [verified]
  translator/simd.rs      Advanced SIMD lowering                     [verified]
  translator/engine.rs    DynEngine: discovery/cache/dispatcher      [verified]
  translator/engine/scheduler.rs  engine guest-thread scheduling     [verified]
  translator/engine/ui_launch.rs  engine UIKit launch lifecycle      [verified]
  translator/bench.rs  bench-native harness                          [verified]
  x86_64/       custom encoder + executable memory (Win/Linux)       [verified, slice]
  window.rs     Win32/GDI host window (Windows only)                 [implemented]
  window_x11.rs X11 host window (Linux only, behind window cfg)      [implemented]
  window_stub.rs no-window stub for other platforms (same API)       [verified]
  font.rs       pure-Rust TrueType rasterizer                        [verified]
  report.rs     text/JSON output                                     [verified]
  error.rs      structured errors + exit codes                       [verified]
  profile.rs    DeviceProfile: device identity/geometry source       [verified]
```

Decomposition rationale, audit findings, duplication register, and
deferred extractions: `docs/decisions/ADR-0007-module-decomposition.md`
and `docs/architecture/module-inventory.md`.

The parts above marked *partial* are analysed in `ENGINEERING_AUDIT.md`
(repo root; snapshot in `docs/ENGINEERING_AUDIT.md`). This cycle did not
restructure `cpu.rs`/`loader.rs` (behaviour-preserving decomposition is
begun — new code lands in small single-responsibility modules — and the
full split is tracked as Milestone 1 work in `docs/roadmap/`).

## Execution model today

```
IPA file
  -> package::load_package            (ZIP in memory, plist)
  -> macho::MachO::parse (main+fw)    (fat arm64 slice, cryptid gate)
  -> loader::load_images              (flat guest Vec, chained fixups fmt6/1,
                                       legacy binds/rebases, trampoline island,
                                       framework arenas, software W^X freeze)
  -> Interpreter (cpu.rs)             reference backend; run | run --trace
       import events -> host shims (141 symbols) / identity / zero policies
       ZERO-PROGRESS WATCHDOG bounds dispatch loops (ADR-0003)
     XOR (new, not yet the IPA driver):
  -> translator::translate_block      baseline native backend (slice)
       arm64::decode -> translator lowering -> x86_64::CodeBuffer
       -> ExecMem (RW -> RX, W^X) -> direct native execution
```

The interpreter remains the reference/diagnostic backend (directive §6).
The translator slice is verified on synthetic blocks and benchmarked
(`bench-native`); driving LOADED IPA code through it (block discovery,
cache, callouts) is Milestone 3/4 work — see `translation.md`.

## Module boundaries (acyclic)

- `arm64` depends on `isa` helpers only (bitmask decode, sign-extend).
- `x86_64` depends on nothing in the crate.
- `translator` depends on `arm64`, `x86_64`, and (bench only) `cpu`/`loader`/`macho`.
- `cpu`/`loader`/`macho`/`package`/`report` do **not** depend on `translator`
  or `x86_64` (the native engine must not be contaminated by compatibility
  logic, directive §4; conversely the reference path is untouched).
- `window`/`window_stub` sit behind `crate::window` (cfg alias in `main.rs`).

## Verified baseline (compatibility preservation)

Recorded before this cycle's changes by `ENGINEERING_AUDIT.md` §9 and
reproduced after them (`docs/IMPLEMENTATION_REPORT.md` §5): unit tests
20/20 (with LFS assets), spec cases 70/74 byte-identical (3 GUI cases need a
real Windows window; 1 golden is stale by the project's own record),
Stremio `run` first import `_malloc` @1,052 instructions, trace counts
unchanged. This cycle adds 22 tests (42 total) and changes no golden.

## Cycle-2 update (2026-12-11)

- Root virtual workspace (`/Cargo.toml`, single member `app`); lockfile at root.
- Extracted modules: `loader::guest_memory`, `cpu::policy`, `translator::state`,
  `translator::tests`, `translator::engine` (+ `engine/tests.rs`).
- New engine stack: `translator::engine::DynEngine` (discovery, cache,
  chaining via `CodeArena` linkage slots, dispatcher, import callouts),
  driven by `GuestProcessCtx` (one `LoadedImage`) + per-run `GuestState`.

## Cycle-15 refactoring update (2026-12-11)

Behaviour-preserving decomposition completed (ADR-0007 steps 1–7, one
commit each, validated per step: 113/113 tests + identical Stremio
native endpoint statistics): `loader::threads`, `loader::objc`,
`cpu::ui_launch`, `cpu::scheduler`, `translator::engine::scheduler`,
`translator::engine::ui_launch`, `translator::ldst`. Parent modules
remain storage/ownership roots; children own behaviour. By this cycle
both backends drive the IPA (`run` interpreter trace mode and
`run --native` DynEngine) with native/interpreter parity at the
current endpoint (guest tokio panic during core init;
`docs/PROJECT_STATUS.md` §5). Remaining large files are justified
cohesive cores — see `module-inventory.md` debt register (D1–D6).

## Cycle-16 cleanup update (2026-12-11)

Second structural pass (ADR-0007 steps 8–13 + explicit imports + D1
shared dispatch), each step validated (113/113 tests, byte-identical
Stremio endpoint statistics in both backends, `fallback_count 0`):
`loader::swift_meta` (Swift metadata/witness/strings/errors),
`loader::uikit`, `loader::foundation`, `loader::darwin` (+ guest-memory
ownership contract in `guest_memory.rs`), `translator::fp`,
`translator::simd`. All extracted submodules now use explicit import
lists instead of `use super::*`. The pthread/semaphore import cluster
is dispatched through one shared implementation
(`LoadedImage::modelled_sync_call` in `loader::threads`); remaining
dispatch-table duplication and the attr-detach-state divergence are
tracked as debt D1. Performance record:
`docs/performance/cycle16-bench.md`.

## Cycle-17 ownership update (2026-12-11)

`LoadedImage` is no longer a monolithic state container: image-loading
state (guest memory, binds, trampolines, dyld images, heap) stays in
the parent, while seven cohesive components own their state —
`threading`, `swift`, `objc`, `foundation`, `ui`, `darwin`, `graphics`
(each a `loader::<module>::<Comp>State`, borrowed through
`LoadedImage`). Graphics is split by framework (`core_graphics` /
`quartz_core` / `core_text` over shared `GraphicsState`). Framework
selector handling moved out of the central `objc_msg_send` into
per-framework dispatch functions in their owning modules
(`foundation_msg_send`, `uikit_msg_send`, `quartz_msg_send`,
`darwin_msg_send`); the central function keeps generic ObjC behaviour
only. Synchronisation dispatch returns the typed `SyncOutcome` enum.
Known semantic defects are recorded separately in
`semantic-defects.md` (SD-1..SD-7); none were changed behaviourally.
Remaining loader/cpu responsibilities and debt D1–D8:
`module-inventory.md`. Performance:
`docs/performance/cycle17-bench.md`.
