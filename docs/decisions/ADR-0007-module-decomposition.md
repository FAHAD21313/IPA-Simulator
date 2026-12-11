# ADR-0007: Behaviour-preserving module decomposition of oversized files

Status: accepted · Cycle: 15 (architectural refactoring, before any
further compatibility expansion) · Directive basis: §4 (repository
architecture), §5 (source organisation), §17–§18 (loader/runtime
separation), §24 (documentation).

## Problem

`loader.rs` (7,180 lines) and `cpu.rs` (5,455 lines) had become
multi-responsibility modules (directive §5 explicitly requires splitting
`cpu.rs` and `loader.rs` by semantic responsibility), and
`translator.rs` (4,330) / `engine.rs` (2,337) mixed several subsystems.
This makes ownership unclear (directive §4/§5), review slow, and future
runtime work (Swift/ObjC/Darwin/threading separation per §18) risky.
The pre-existing architecture docs were stale (cycle-2 era).

## Constraints

- Preserve **all** existing functionality: no semantic changes, no
  rewrite of working subsystems, no speculative abstractions (§5).
- Structural refactoring and behavioural corrections must stay in
  separate commits (§5, owner instruction).
- No crate fragmentation: single binary crate, modules with
  crate-grade boundaries first (§4 "not an instruction to create empty
  crates"; "prefer a cohesive crate … over unnecessary fragmentation").
- Validation after **every** extraction: 113 tests pass, Stremio reaches
  the existing endpoint with identical statistics, `fallback_count 0`,
  no performance regression.
- Windows and Linux compatibility preserved: no platform-specific code
  moved across cfg boundaries; changes are pure Rust module moves.

## Alternatives considered

1. **Workspace split into many crates now** (directive §4 target tree).
   Rejected for this cycle: creates empty/speculative crates, high churn,
   and the directive itself warns against fragmenting before boundaries
   are stable. Deferred until module boundaries prove stable.
2. **Big-bang rewrite of loader/cpu into new files.** Rejected: violates
   "do not rewrite working subsystems" and is unverifiable.
3. **Incremental extraction of cohesive subsystems as child modules**
   (selected): move one subsystem at a time into a submodule file of the
   same parent module, keep public paths stable with re-exports, keep
   the parent as storage/ownership root.

## Selected design

Child-module extractions (same crate, `impl` blocks may live in child
modules and access parent-private fields):

| Step | Move | From → To | Size after |
|---|---|---|---|
| 1 | Thread registry types + errno/TLS + mutex/condvar/join + Mach & dispatch semaphores + `pthread_attr_init` | `loader.rs` → `loader/threads.rs` | 863 lines |
| 2 | Modelled `objc_msgSend` core (`objc_msg_send`, `alloc_object`, `lookup_class`, `find_imp`) | `loader.rs` → `loader/objc.rs` | 520 lines |
| 3 | Interpreter UIKit launch lifecycle (`begin_ui_main`, `ui_jump_interp`, `ui_finish_interp`, `ui_advance_interp`) | `cpu.rs` → `cpu/ui_launch.rs` | 368 lines |
| 4 | Interpreter thread scheduler (`save_ctx`/`load_ctx`/`switch_to_next`) | `cpu.rs` → `cpu/scheduler.rs` | 102 lines |
| 5 | Engine thread scheduler (`save_ctx`/`load_ctx`/`switch_to_next`) | `engine.rs` → `translator/engine/scheduler.rs` | — |
| 6 | Engine UIKit launch lifecycle (`ui_jump`/`ui_finish`/`ui_pump_once`/`ui_advance`) | `engine.rs` → `translator/engine/ui_launch.rs` | — |
| 7 | Load/store lowering helpers (masking, bounds, FP lane, `lower_ldst*`, `lower_pair`) | `translator.rs` → `translator/ldst.rs` | 362 lines |

Rules applied uniformly:

- Public item paths preserved (`pub use threads::{…}` in `loader.rs`;
  glob re-export for `ldst` helpers, call sites unchanged).
- Only the minimum visibility widening needed (`pub(super)` for entry
  points called from the parent module; `MutexState` → `pub(super)`).
- Storage types (`LoadedImage` fields, `ThreadCtx`, `UiLaunch`,
  `InterpCtx`) stay in the parent module — the parent remains the
  ownership root; children own behaviour, not storage.
- Each move is its own commit with full validation (see below).

## Rationale

Child modules give the §18 subsystem separation (threading, ObjC
runtime) inside the existing crate without dependency-graph churn:
acyclicity is preserved by construction (children depend on the parent
storage types only; the parent never depends on child behaviour beyond
method dispatch). Reviewable, bisectable, revertible per step.

## Correctness implications

None intended: pure moves. Verified per step by (a) full test suite,
(b) identical native endpoint statistics on Stremio (callouts 56,827;
instructions_weighted 748,052; blocks_compiled 5,340;
`fallback_count 0`), (c) unchanged interpreter behaviour (same suite).

## Performance implications

None expected or observed: identical `instructions_weighted` and
block/callout counts after every step; no code-path, inlining, or
layout change (same crate, same functions).

## Risks

- Visibility leaks: mitigated by widening only to `pub(super)`.
- Hidden cross-cluster references: surfaced at compile time per step.
- Doc churn masking real diffs: moves kept in separate commits;
  `git log --follow` preserves file history.

## Validation method (per extraction)

`cargo fmt`, `cargo test --release` (113/113), native Stremio run
comparing outcome pc + callouts + weighted instructions + fallback.
Linux: no Linux host available in the working environment; preservation
is by construction (no cfg-boundary crossings, no new platform APIs) —
recorded honestly in the cycle report rather than claimed.

## Conditions to revisit

- If a subsystem needs to be shared across binaries (launcher/runner
  split, directive §20) → promote that module to a crate then.
- If `loader.rs` Swift-metadata cluster is extracted (`swift_meta`),
  follow the same pattern (step 8 candidate, deferred: cohesive but
  currently accessed from many parent sites).
- `translator.rs` FP/SIMD helper clusters: same pattern when touched
  for behavioural work; `translate_instr` itself is a cohesive
  algorithm and is **not** split (directive §5).
