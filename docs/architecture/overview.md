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
  loader.rs     guest memory, fixups/binds/rebases, trampolines,
                fabricated runtimes, CG/CA capture models, msgSend   [partial]
  cpu.rs        reference A64 interpreter + trace/import dispatch    [verified as reference]
  isa.rs        A64 semantic helpers                                 [verified]
  isa_tables.rs GENERATED decode-name table (diagnostics only)
  arm64/        structured semantic decoder (translator frontend)    [verified, slice]
  translator.rs baseline ARM64->x86-64 lowering + GuestState         [verified, slice]
  translator/bench.rs  bench-native harness                          [verified]
  x86_64/       custom encoder + executable memory (Win/Linux)       [verified, slice]
  window.rs     Win32/GDI host window (Windows only)                 [implemented]
  window_stub.rs no-window stub for non-Windows (same API)           [verified]
  font.rs       pure-Rust TrueType rasterizer                        [verified]
  report.rs     text/JSON output                                     [verified]
  error.rs      structured errors + exit codes                       [verified]
```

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
- `cpu.rs` interpreter core and `loader.rs` runtime/capture bodies remain
  large by design this cycle; their further split is roadmap M1 work.
  The interpreter remains the IPA driver for `run`; the engine is used by
  `bench-native` and the Gate-E fixture test until M4 integration.
