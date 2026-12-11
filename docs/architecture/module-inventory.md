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

## Technical debt register (post-refactoring)

- **D1** — Dual modelled-import dispatch tables (interpreter + engine).
  Mitigated by loader-owned semantics. Unify only with parity validation.
- **D2** — `loader.rs` Swift-metadata cluster (~700 lines: metadata
  records, witness tables, `String(describing:)` machinery) still in the
  parent. Candidate `loader/swift_meta.rs` extraction next time the area
  is touched for behavioural work.
- **D3** — `translator.rs` FP-helper and SIMD-helper clusters still in
  the parent file (~1,700 lines combined). Same extraction pattern as
  `ldst.rs` when next touched.
- **D4** — Architecture docs were stale (cycle-2 era); updated in this
  cycle (`overview.md`, `dependency-graph.md`, this inventory).
- **D5** — Linux execution not validated in the development environment
  (Windows host). Preservation is by construction + cfg isolation;
  native Linux validation remains owed (directive §15).
- **D6** — Workspace/crate split (directive §4 target tree) deferred
  until module boundaries are proven stable (ADR-0007).

## Post-refactoring sizes (HEAD after Cycle-15 steps 1–7)

| File | Lines (approx.) |
|---|---|
| `loader.rs` | 5,842 |
| `cpu.rs` | 5,027 |
| `translator.rs` | 3,983 |
| `translator/engine.rs` | ~1,980 |
| `loader/threads.rs` | 863 |
| `loader/objc.rs` | 520 |
| `cpu/ui_launch.rs` | 368 |
| `translator/ldst.rs` | 362 |
| `cpu/scheduler.rs` | 102 |
| `translator/engine/scheduler.rs` / `ui_launch.rs` | ~90 / ~310 |

Files still >1,000 lines are justified cohesive cores (`step()`/
`run_trace` interpretation loop, Mach-O loading + Swift metadata in
`loader.rs`, `translate_instr` lowering algorithm, decoder, encoder,
generated tables) — see ADR-0007 revisit conditions.
