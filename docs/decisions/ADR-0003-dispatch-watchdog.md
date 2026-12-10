# ADR-0003 — Zero-progress watchdog for import dispatch

- **Status:** accepted (implemented; containment verified on the real
  sample; root cause still open)
- **Date:** 2026-12-10 · **Milestone:** 0 (containment, directive §23)

## Problem

`run_trace` could loop forever on stub events with zero executed guest
instructions between them (saved-x30 self-return defect,
`ENGINEERING_AUDIT.md` §11 R2). The 10M instruction limit never fires
(nothing executes), the events vector grows until allocation failure
aborts the process (reproduced: 3.3 GiB RSS, SIGABRT).

## Constraints

- Do not skip instructions, fabricate returns, or move the guest PC to
  escape (directive §23).
- Preserve collected trace output on failure (existing behaviour).
- No change for legitimate runs (all 74 spec cases must still pass).

## Alternatives considered

1. **Zero-progress counter** (selected): consecutive stub events with an
   unchanged `executed` count are tallied; above 4,096 the run stops with
   `stop_reason: dispatch-loop`, exit 5, and a loud PC+symbol message.
2. Cap total stored events: punishes legitimate long traces and does not
   distinguish progress from spinning.
3. Fix only the root-cause writer once found: correct long-term, but the
   loop must be contained *now* regardless of which guest/host bug feeds it.

## Selected design

Alternative 1 (`MAX_ZERO_PROGRESS_STUBS = 4096` in `cpu.rs`). Legitimate
zero-progress chains are a handful long (host-frame jumps straight to a
trampoline); 4,096 is unreachable by any legitimate path known in the
codebase, and the events retained at stop are bounded by the threshold
plus real progress events.

## Correctness implications

None for progressing executions (counter resets whenever an instruction
executes between stub events). The stop is a loud execution error with the
collected trace printed, matching the existing error model.

## Performance implications

Two integer compares per import event; nothing on instruction paths.

## Risks

A future legitimate pattern could chain >4,096 zero-progress imports
(e.g. deep trampoline-to-trampoline forwarding). If that appears, raise
the constant with a test; the failure mode is a loud stop, not corruption.

## Validation method

Stremio deep trace (`--max-calls 1000000000`): now stops at
`calls: 248084, instructions_executed: 7049988`, exit 5,
`dispatch loop detected at pc 0x10222d160 (__tlv_bootstrap)`,
2.4 s / 635 MB RSS — versus abort at 3.3 GiB before. The instruction count
matches the audit/SPEC prediction (~7.05M), confirming the watchdog fires
exactly where execution stops progressing. Spec replay unchanged (70/74).

## Revisit when

The saved-x30 root cause is pinned (SPEC watchpoint plan): keep the
watchdog permanently as belt-and-braces; its cost is negligible and the
failure it prevents is process abort.
