# ADR-0004 — Materialize function bind slots; end load interception for them

- **Status:** accepted (implemented; root cause proven by watchpoint in a
  scratch copy, fix verified on the real Stremio sample)
- **Date:** 2026-12-11 · **Milestone:** 0/12 root-cause fix (cycle 2)

## Problem

Deep Stremio traces died in a self-return dispatch loop at ~248k calls:
an epilogue `RET` landed on a `__tlv_bootstrap` trampoline whose `lr` was
the same trampoline, forever (contained by ADR-0003). The saved-x30 slot
read back a trampoline address although the prologue had stored the
correct return address — with no guest store in between.

Watchpoint evidence (scratch copy, not committed): writes to the two
affected stack slots were exactly the prologue stores with correct values
(`x20=0x10ad5de11`, `x30=0x10a2e1d14`); no later write occurred. Guest
trace showed the epilogue `LDP` loading trampoline values
`0x10222d150`/`0x10222d160`. Both addressed slots are *function bind
(GOT) slots* for `__tlv_bootstrap` (confirmed via `bind_load_value`
instrumentation: both slots resolve to that symbol).

## Root cause

1. The guest stack descends from `stack_top` (only 1 MiB above the last
   segment) and, under deep NodeMobile initialisation recursion, reaches
   VAs occupied by image bind slots in the flat memory span.
2. `load_int` intercepted *every* 8-byte load whose address matched a
   bind slot and returned the bind value (trampoline for function binds)
   instead of the memory contents — including epilogue `LDP`s of saved
   registers whose stack slots coincided with GOT slots.
3. `LDP x30` therefore loaded a trampoline; `RET` dispatched to it;
   dispatch "returned" to the same address (`lr` unchanged); loop.

Guest memory was never corrupted (consistent with SPEC's earlier finding
that file bytes matched): the *load path* lied.

## Constraints

- No golden/behaviour changes for legitimate GOT loads (values must stay
  identical: materialised trampoline addresses equal intercepted ones).
- Data/class binds keep lazy allocation semantics this cycle (their
  allocation order is observable in spec goldens).
- Minimal, reviewable change.

## Alternatives considered

1. **Materialize function binds + read from memory** (selected): write
   trampoline addresses into function bind slots at load; `load_int`
   skips interception for function binds. Data/class binds unchanged.
2. Materialize all binds + drop interception entirely: cleaner long-term
   (directive §17) but shifts heap allocation order (all classes/backing
   stores pre-allocated), perturbing golden heap addresses; deferred to
   the VM redesign where stack mappings are disjoint anyway.
3. Move the stack far above the image (separate reservation): the
   principled long-term fix (§10 VM work), but changes every stack/heap
   VA in outputs this cycle.
4. Guard `load_int` by checking the load isn't stack-relative: no
   reliable discriminator exists in the flat layout.

## Correctness implications

- Legitimate GOT loads read the same trampoline values as before.
- Stack slots coinciding with function bind slots now read back what was
  stored (faithful flat-memory semantics).
- Residual risk (documented): a descending stack can still *overwrite*
  GOT/data-bind slots in memory, and data/class bind interception can
  still return lazy values for stack-colliding addresses. Eliminating
  the collision class requires the separate-stack-mapping VM work;
  until then deep-recursion workloads carry this known limitation.

## Performance implications

Function-pointer loads become plain memory reads (no BTreeMap probe or
string clone on that path). No measurable regression anywhere.

## Validation method

- Regression test: sentinel written into a function GOT slot is observed
  by an interpreter guest load (`interpreter_reads_materialized_function_bind_memory`).
- Spec replay unchanged: 70/74 byte-identical (same 3 Windows-GUI
  environmental failures + 1 pre-existing stale golden).
- Real sample: deep trace passes the former loop point (7,049,988
  instructions / 248,084 calls) and runs to the 10M instruction limit at
  336,175 calls, pc `0x10a5eeb44`. The ADR-0003 watchdog remains as
  belt-and-braces.

## Revisit when

The sparse VM lands (separate stack mapping): then evaluate full bind
materialisation + interception removal for data/class binds too.
