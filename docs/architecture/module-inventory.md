# Module inventory & technical-debt audit (Cycle 15)

Audit of the full source tree before the Cycle-15 refactoring
(directive §5, §24). Sizes are handwritten lines at audit time
(HEAD `8322971`, pre-refactoring); `isa_tables.rs` is generated and
exempt per directive §5.

## Oversized / mixed-responsibility modules (audit findings)

| File | Lines | Finding | Action (Cycle 15) |
|---|---|---|---|
| `loader.rs` | 7,180 | Mach-O loading + guest memory + ObjC runtime + Swift metadata + UIKit modelling + CG/CA capture + threading + libc/libcpp words in one file | Extracted threading (`loader/threads.rs`), ObjC core (`loader/objc.rs`); Swift-metadata extraction deferred (see debt D2) |
| `cpu.rs` | 5,455 | Interpreter core + modelled-import dispatch + UIKit launch lifecycle + cooperative runloop + thread scheduler | Extracted UI launch (`cpu/ui_launch.rs`) and scheduler (`cpu/scheduler.rs`); `step()`/`run_trace` retained as cohesive interpretation core |
| `translator.rs` | 4,330 | Lowering core + ldst lowering + FP helpers + SIMD helpers | Extracted ldst cluster (`translator/ldst.rs`); FP/SIMD clusters deferred (debt D3); `translate_instr` retained whole (cohesive algorithm) |
| `translator/engine.rs` | 2,337 | Discovery/cache + chaining + dispatcher + import callouts + UI lifecycle + thread scheduler | Extracted scheduler + UI launch submodules |
| `arm64/mod.rs` | 1,674 | Structured decoder — single cohesive algorithm | Retained whole, justified (directive §5: do not fragment cohesive algorithms) |
| `isa.rs` | 1,094 | Shared A64 semantic helpers (bitmasks, flags, FP conversion, SIMD immediates, printer) | Retained whole, justified; cohesive reference-semantics library |
| `window.rs` | 807 | Win32 host window (cfg-isolated) | Retained; platform boundary already explicit (ADR-0002) |
| `x86_64/mod.rs` | 762 | Encoder — cohesive | Retained |
| `font.rs` | 683 | TrueType rasterizer — cohesive | Retained |
| `isa_tables.rs` | 22,170 | Generated decode-name table (diagnostics) | Exempt (generated) |

## Duplicated mechanisms (documented, mitigated, not yet unified)

- **Modelled-import dispatch exists twice**: the interpreter's giant
  match in `run_trace` (`cpu.rs`) and the engine's `handle_import`
  (`translator/engine.rs`) both dispatch the same ~286 symbols
  (`cpu/policy.rs` table). Semantics are funnelled into shared loader
  helpers (`LoadedImage` methods), so behaviour has one home; the
  *dispatch tables* remain duplicated because the backends have
  different return/suspension contracts (interpreter return policies vs
  engine callouts + scheduler switches). Unifying the tables without a
  behavioural change is possible but touches the two hottest paths;
  deferred as debt D1, to be done only with endpoint-parity validation.
- **Scheduler logic duplicated across backends** (`ThreadCtx` vs
  `InterpCtx` snapshots): unavoidable — state types differ; the shared
  truth (registry, rotation, wakeups) lives once in `loader/threads.rs`.
- **`sign_extend`/`width_mask`/`decode_bitmask` wrappers in `cpu.rs`**:
  audited — they are 1-line delegations to `crate::isa::*`, retained
  intentionally (zero semantic duplication; call-site churn not worth it).
- **UI launch lifecycle duplicated** (interpreter vs engine): same
  guest-side state in loader; backend stage machines kept separate
  (step 3/5/6 extractions make the mirrors explicit and adjacent).

## Experimental remnants (kept, labelled)

- `LowerMode::Legacy` + `TranslatedBlock` legacy API in
  `translator.rs`: used by tests/benchmarks only; production path is
  `LowerMode::Engine`. Retained as the synthetic-block reference.
- `translator/bench.rs`: benchmark harness (directive §22), kept.
- `window_stub.rs`: non-Windows/no-window platform stub (ADR-0002), kept.
- `guest_trace`/histogram diagnostics in `cpu.rs`: bounded (10k ring),
  kept per directive §23.

## Undocumented assumptions → now documented

| Assumption | Where documented |
|---|---|
| `Decoded::Barrier` (DMB/DSB/ISB) lowers to nop | Sound **only** under cooperative single-host-thread scheduling; recorded in `loader/threads.rs` module doc + code comment in `translator.rs`. Must be revisited before any true-parallel guest execution (directive §16) |
| 100k-instruction quantum, deterministic rotation (main, then creation order) | `loader/threads.rs` doc; engine `THREAD_SLICE_INSTRS`; interpreter `run_trace` slice check |
| TLS destructors registered via `__tlv_atexit` not yet invoked at thread exit | `loader/threads.rs` (`tlv_atexit` doc) — pending mechanism, does not affect non-exiting threads |
| Mach `semaphore_wait` never blocks (zero count returns success) | Documented deviation in `loader/threads.rs` (`semaphore_wait` doc), mirrors historical single-threaded modelling |
| Modelled stacks: 256MiB main reserve, 1MiB/thread below 64MiB headroom floor | `loader/guest_memory.rs` constants; `loader/threads.rs` (`thread_stack_alloc`) |
| Dispatch-semaphore timed waits return `Done(1)` immediately when no other thread is runnable | `loader/threads.rs` (`dispatch_semaphore_wait2` doc) — candidate contributor to the Tokio divergence, under investigation |
| `__Unwind_RaiseException` unmodelled → loud failure | `cpu/policy.rs` (excluded from implemented table), engine callout path; endpoint recorded in `docs/PROJECT_STATUS.md` §5 |

## Technical debt register (post-Cycle-16)

- **D1 (partially resolved; typed outcomes in Cycle 17)** — The
  40-symbol synchronisation cluster is dispatched through one shared
  implementation, `LoadedImage::modelled_sync_call` in
  `loader/threads.rs` (Cycle 16, `31c362c`), returning the typed
  `SyncOutcome` enum since Cycle 17 (`8924213`) instead of collapsing
  `Blocked` to a magic 0. Remaining duplication: the rest of the
  modelled dispatch tables (interpreter `run_trace` arms vs engine
  `handle_import`) still mirror each other over loader-owned
  semantics; unify incrementally per symbol cluster with parity
  validation. **Known behavioural divergence (recorded as SD-4 in
  `semantic-defects.md`):** `_pthread_attr_setdetachstate` /
  `_pthread_attr_getdetachstate` — interpreter no-ops vs engine
  store-and-return; convergence is a later behavioural fix.
- **D2 (resolved, Cycle 16)** — Swift metadata extracted to
  `loader/swift_meta.rs` (typeref decoding, metadata records,
  instantiation, value witnesses, witness tables, nominal naming +
  `String(describing:)`, relative pointers, native error boxes,
  allocation stamps, `swift_dynamic_cast_*`).
- **D3 (resolved, Cycle 16)** — FP helpers extracted to
  `translator/fp.rs`; SIMD lowering to `translator/simd.rs`
  (SIMD→FP dependency explicit via `super::fp` imports).
- **D7 (resolved, Cycle 17)** — QuartzCore/CoreGraphics/CoreText
  separated into `loader/quartz_core.rs`, `loader/core_graphics.rs`,
  `loader/core_text.rs` over the shared owned `GraphicsState`
  (`loader/graphics.rs`). `sel_get_name` remains in the parent
  (selector-name lookup adjacent to `sel_register_name`'s registry;
  candidate move to `loader/objc.rs`).
- **D8 (new)** — Swift `DataStorage`/main-actor metadata glue still
  resides in `loader.rs` (`data_storage_*`, `main_actor_metadata`);
  candidate move to `loader/foundation.rs`/`loader/swift_meta.rs`
  when next touched.
- **D4** — Architecture docs were stale (cycle-2 era); updated in this
  cycle (`overview.md`, `dependency-graph.md`, this inventory).
- **D5** — Linux execution not validated in the development environment
  (Windows host). Preservation is by construction + cfg isolation;
  native Linux validation remains owed (directive §15).
- **D6** — Workspace/crate split (directive §4 target tree) deferred
  until module boundaries are proven stable (ADR-0007).

## Cycle-17 audit: remaining `loader.rs` / `cpu.rs` responsibilities

After the ownership pass, `LoadedImage` retains only image-loading
state (guest memory, binds/symbols, stub ranges, heap cursor,
trampolines, dyld image list, profile) plus seven owned components:
`threading`, `swift`, `objc`, `foundation`, `ui`, `darwin`,
`graphics`. Remaining parent responsibilities, by design or debt:

- `loader.rs` (2,942 lines): Mach-O loading/fixups/binds/rebases
  (the loader proper), libc/libcpp modelled words (printf/sscanf/
  cpp-string), ObjC class fabrication helpers feeding `objc.rs`,
  stub resolution, host heap/env glue, and the Swift `DataStorage`/
  main-actor metadata glue (candidate move to `foundation.rs` /
  `swift_meta.rs`, debt D8). QuartzCore/CoreGraphics/CoreText
  method bodies now live in their own modules (Cycle 17).
- `cpu.rs` (4,960 lines): the reference interpreter core (`step()`
  instruction semantics — deliberately independent of the native
  translator for correctness verification, directive §6/§21),
  `run_trace` dispatch (modelled-import arms + scheduler switches),
  cooperative runloop helpers. A future `cpu/modelled.rs` split of
  the dispatch arms is possible but touches the hot path; deferred
  (debt D1 remainder) and must be endpoint-validated if attempted.
- Translator independence (directive §18): the translation core
  (`translator.rs`, `fp.rs`, `simd.rs`, `ldst.rs`, `state.rs`)
  depends only on `arm64`/`x86_64` — no framework/loader imports.
  The integration sits in `translator/engine.rs` (callouts into
  loader-owned semantics), which is the documented boundary.

## Post-refactoring sizes (HEAD after Cycle-17)

| File | Lines |
|---|---|
| `loader.rs` | 2,942 |
| `cpu.rs` | 4,960 |
| `translator.rs` | 2,245 |
| `translator/engine.rs` | 1,919 |
| `loader/swift_meta.rs` | 1,196 |
| `loader/threads.rs` | 1,099 |
| `loader/objc.rs` | 169 |
| `loader/darwin.rs` | 656 |
| `loader/foundation.rs` | 329 |
| `loader/uikit.rs` | 470 |
| `loader/graphics.rs` | 185 |
| `loader/core_graphics.rs` | 214 |
| `loader/quartz_core.rs` | 376 |
| `loader/core_text.rs` | 101 |
| `loader/guest_memory.rs` | ~200 |
| `cpu/ui_launch.rs` | 368 |
| `cpu/scheduler.rs` | 102 |
| `translator/ldst.rs` | 366 |
| `translator/fp.rs` | 515 |
| `translator/simd.rs` | 1,284 |
| `translator/engine/scheduler.rs` / `ui_launch.rs` | ~90 / ~310 |

Files still >1,000 lines are justified cohesive cores (`step()`/
`run_trace` interpretation loop in `cpu.rs`, Mach-O loading in
`loader.rs`, `translate_instr` lowering algorithm, decoder, encoder,
generated tables, and the two subsystem files `swift_meta.rs`/
`simd.rs` whose internal splits would fragment single algorithms) —
see ADR-0007 revisit conditions. All extracted modules use explicit
import lists instead of broad parent coupling (Cycle 16,
commit `61b7e22`; remaining `use super::*` occurrences are unit-test
modules and `exec_mem`'s internal platform variants).
