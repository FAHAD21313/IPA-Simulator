# ADR-0001 — Baseline native execution contract

- **Status:** accepted (implemented and verified on Linux; Windows
  prologue compile-checked, execution unverified)
- **Date:** 2026-12-10 · **Milestone:** 2 (vertical slice)

## Problem

The translator needs a stable guest↔host boundary before any block cache,
register allocator, or callout design exists. Choices made now (state
layout, arg registers, memory addressing) constrain all three.

## Constraints

- Must run generated code directly (no per-instruction interpreter calls).
- Must be implementable identically on SysV and Win64 ABIs from one lowering.
- Must keep precise architectural state (regs, NZCV, pc) readable by the
  host at every exit (callbacks, diagnostics, deopt points later).
- Baseline must stay simple enough to verify exhaustively in this cycle.

## Alternatives considered

1. **Memory-resident guest state + internal convention** (selected):
   `GuestState` struct passed by pointer; prologue pins state/mem/mem_va in
   callee-saved rbx/r12/r13; scratch rax/rcx/rdx/r8–r11 clobbered.
2. Full Win64/SysV ABI per block (guest x0.. in ABI arg registers):
   rejected for the baseline — doubles lowering variants per OS and couples
   the contract to host ABI churn before a callout design exists.
3. Guest registers pinned to fixed host registers from day one: rejected;
   directive §10 forbids committing to a universal mapping without
   benchmark evidence, and allocation is Milestone 3.

## Selected design

As in `docs/architecture/translation.md`: `extern "system"` block fn
`(state, mem_base, mem_va) -> x0`, `#[repr(C)] GuestState` with NZCV packed
N=8/Z=4/C=2/V=1, base-relative unchecked guest addressing under an explicit
caller invariant, RFLAGS capture with ARM-subtract carry inversion.

## Correctness implications

- State is always materialised at block exit — diagnostics and the
  interpreter oracle can inspect/modify it between blocks.
- Unchecked addressing is the contract's sharp edge: validity is the
  caller's invariant until the fast-engine milestone adds fault recovery.
  Blocks the translator cannot prove in-range must not be translated yet.
- Carry inversion, cond≥14 unconditional, RET Rn=31→x30 all mirror the
  reference interpreter (`isa::condition_holds`, `cpu.rs` RET handling) and
  are unit-tested.

## Performance implications

Memory-resident guest registers cost load/store traffic per guest
instruction (measured within ~12% of an equivalent compiled-Rust loop on
the loop-sum workload, `docs/performance/`). The contract leaves room for
Milestone-3 residency: nothing in the ABI prevents allocating guest regs
to host regs inside a block and spilling at exits.

## Risks

- Windows execution of generated code unverified (no host this cycle).
- Unchecked accesses: a translator bug can corrupt host memory. Mitigated
  by slice scope (hand-verified blocks), loud unsupported errors, and the
  interpreter remaining the default IPA driver.

## Validation method

Byte-exact encoder tests; decoder tests; 10 native-execution tests
(hello-shape, loop, memory, sign-extension, flags taken/not-taken, CSEL,
MOVK/MOVN/SP, loud errors); `bench-native` output-equality assertions;
independent GNU objdump disassembly of emitted bytes.

## Revisit when

Block chaining/callouts land (Milestone 3): the contract will grow a
block-enter/block-exit protocol and possibly a resident-register variant.
Any change must keep `GuestState` layout versioned explicitly.
