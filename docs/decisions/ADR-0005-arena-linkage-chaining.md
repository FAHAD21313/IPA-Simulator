# ADR-0005 — Arena publication and linkage-slot block chaining

- **Status:** accepted (implemented and verified on Linux)
- **Date:** 2026-12-11 · **Milestone:** 3 (gate C)

## Problem

Direct block chaining needs a target address known when linking, without
violating strict W^X and without patching RX code. Per-block `ExecMem`
allocations give no rel32 range guarantee between blocks; patching RX
pages would require protect flips per link.

## Constraints

- Strict W^X at all times (code never writable while executable).
- Chained edge must not re-enter the Rust dispatcher.
- Unresolved targets must be safe to execute (never jump into garbage).
- Single-threaded dispatcher this milestone (concurrency design later).

## Alternatives considered

1. **One bump arena + RW linkage tail** (selected): all blocks are
   appended into one reservation; the reservation's tail (64 KiB) holds
   8-byte linkage slots and stays RW forever. Edges emit
   `jmp [rip+disp32]` to a slot (disp32 always in range inside one
   reservation). Slots initially point to a per-site exit stub in the
   arena (sets `state.pc`, returns EXIT_NEXT); when the target compiles,
   the dispatcher rewrites the slot — linkage memory only, no code
   patching, no protect flips for linking.
2. Code patching under RW epochs: also possible inside the arena, but
   couples linking to protect flips and complicates future concurrent
   publication. Deferred as a possible optimization (direct rel32
   edges) once epochs are batched.
3. Per-block allocations + slot page near each block: range guarantees
   unenforceable without a reservation.

## Selected design

- Arena: 8 MiB code prefix (RW during compile epochs, RX during
  execution) + 64 KiB linkage tail (always RW), one reservation
  (`CodeArena` in `x86_64/exec_mem.rs`).
- Shared epilogue stub at arena offset 0 (`pop r13/r12/rbx; ret`).
- Chained entry points are post-prologue (`entry_disp`): edges must not
  re-run the prologue (argument registers are clobberable scratch by then,
  and re-pushing would unbalance the exit pops — found by test segfault
  during development and fixed by the dual entry points).
- Conditional boundary edges: `jcc` to a local trampoline inside the
  block, which does `jmp [slot]`; not-taken path exits via fallthrough
  slot to the next PC.
- Returns and indirect branches exit to the dispatcher (no return
  prediction/BTB yet); measured in the bench matrix.

## Correctness implications

- Unresolved edge ⇒ exit stub ⇒ dispatcher with precise `state.pc`.
  No path executes uninitialised memory (the cycle-2 fallthrough-exit
  bug class — missing fallthrough after internal conditional branches —
  is covered by tests).
- Slot contents are only written by the dispatcher while no block runs
  (single-threaded invariant); code pages are never written while RX.

## Performance implications

Warm chained edges cost one indirect jump through a fixed RW slot
(predictable). Measured: multi-block loop dispatcher entries 7 (chained)
vs 202 (unchained) over 50 iterations; warm runs ~0.6 µs vs cold ~60 µs.

## Risks

- Arena exhaustion is a loud internal error (8 MiB); segmented arenas
  are roadmap work.
- Indirect/return edges still round-trip the dispatcher; a branch-target
  buffer is the natural next step if profiles demand it.

## Validation method

Engine tests: multi-block chaining stats (chained vs unchained
dispatcher entries), call/return loop, indirect branch, bounds fault;
bench matrix in `docs/performance/`.

## Revisit when

Concurrent execution or cross-arena linking is designed (Milestone 3+):
publication epochs and slot ownership must be re-specified for threads.
