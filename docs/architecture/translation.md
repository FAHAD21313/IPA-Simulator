# Translation architecture — baseline slice (Milestone 2 vertical slice)

This document describes what exists **now** (verified) and the contract it
establishes. It is not a description of the completed engine (Milestones
3–5 add the block cache, register allocation, optimizing tier; see
`docs/roadmap/`).

## Pipeline (implemented)

```
guest words (+PCs) --arm64::decode--> Decoded (typed operands, validated)
                   --translator-----> x86_64::CodeBuffer (labels/fixups resolved)
                   --ExecMem::publish-> RX pages (W^X)
                   --execute--------> native run, results in GuestState
```

No interpreter calls are emitted. Unsupported encodings fail translation
loudly (`TranslateError::{Decode, Unsupported, BranchOutsideBlock}`) —
the slice never emits a fallback stub.

## Native execution contract (ADR-0001)

A translated block is:

```
extern "system" fn(state: *mut GuestState, mem_base: *const u8, mem_va: u64) -> u64
```

- SysV AMD64 (Linux): args in `rdi/rsi/rdx`. Windows x64: `rcx/rdx/r8`.
  The prologue moves them into callee-saved `rbx` (state), `r12` (mem base),
  `r13` (guest VA base), all preserved across the block.
- Host scratch contract: `rax, rcx, rdx, r8–r11` are clobberable caller-saved
  registers. No other host state is touched (no red-zone use, no x87/SSE).
- `GuestState` (`#[repr(C)]`): `x[31]` (@0), `sp` (@248), `nzcv` (@256,
  bits N=8 Z=4 C=2 V=1), `pc` (@264). On RET-exit `pc` := return address;
  on fallthrough/branch-to-end `pc` := block-end PC. Return value is `x0`.
- Guest memory access: `host = mem_base + (guest_va - mem_va)`, unchecked.
  **Caller invariant:** every access the block performs lies inside the
  supplied range. (Guest page-fault recovery for native code is the
  fast-engine milestone; the interpreter backend remains the safe path for
  untrusted/divergent blocks during development.)
- Flags: flag-setting ops capture host RFLAGS (`pushfq/pop r8`) into NZCV.
  ARM subtract carry is inverted vs x86 CF and corrected at capture
  (verified by test: CMP 5,6 → NZCV `0b1000`).
- Branch targets must resolve inside the block (or exactly to its end).
  Direct-link stores `x30 = pc+4` natively. RET (any Rn; Rn=31 mirrors the
  interpreter's x30 rule) exits the block.

## Decoder slice (`arm64::decode`)

Typed `Decoded` variants with validated fields: MovWide (reserved opc/hw
rejected), AddSubImm (shift field validated), LogicalImm (bitmask via
`isa::decode_bit_masks`), ShiftedReg logical/add-sub (shift<32 validated
for W forms), AddSubExtended *recognised* (lowering later), Csel family,
Adr/Adrp, Branch/BranchCond/CompareBranch/TestBranch, BranchReg
recognition, LoadStoreUnsigned/Unscaled (size/opc validity mirrored from
the interpreter's `scalar_io`), Hint. Everything else is a loud
`Unsupported`. Identification (this decoder and the generated name table)
stays separate from semantics (translator lowering vs interpreter `step`),
as directive §7 requires.

## Lowering notes (baseline choices, deliberately simple)

- Guest registers are memory-resident in `GuestState`; each instruction
  loads operands to scratch, operates, stores back. No allocation yet —
  register allocation/residency is Milestone 3, benchmark-driven (§10).
- Conditional evaluation materialises a boolean via NZCV bit tests
  (`emit_cond_true`, mirroring `isa::condition_holds`; cond ≥14 = true).
- CSEL family uses explicit taken/not-taken paths (no `cmov` yet — the
  encoder provides `cmovcc` for the optimizing tier).
- Loads/stores: unsigned-immediate and unscaled-offset forms, GPR only.
  FP/SIMD transfers and pre/post-index forms are decoded and rejected
  loudly by the translator until their lowering milestones.

## Encoder (`x86_64::CodeBuffer`)

Owned implementation: REX (W/R/X/B), ModRM/SIB with disp0/8/32 selection,
imm8/imm32 ALU forms, `movabs`, `movzx/movsx/movsxd`, shifts incl. `rol`,
`setcc/cmovcc`, push/pop, `pushfq/popfq`, rel32 label fixups (forward and
backward, range-checked). Byte-exact unit tests plus execution tests and
an independent objdump cross-check (`docs/performance/`).

## Executable memory (`x86_64::exec_mem`)

Linux: `mmap` RW anonymous → fill → `mprotect` RX → `munmap` on drop.
Windows: `VirtualAlloc` RW → fill → `VirtualProtect` RX +
`FlushInstructionCache` → `VirtualFree` on drop. Strict W^X throughout;
all `unsafe` isolated in this module. Windows path is compile-checked
(`cargo check --target x86_64-pc-windows-gnu`); native execution of the
Windows path is **not yet verified** (no Windows host in this cycle) —
tracked in the implementation report.

## What this slice does not do (explicit)

No block discovery from loaded images, no translation cache, no chaining,
no register allocation, no lazy flags, no SIMD/FP lowering, no callouts to
runtime helpers from native code, no persistent cache. Each is a named
later milestone (directive §25), not an omission by accident.

## Cycle-2 dynamic engine (implemented)

- **Discovery** (`engine::discover`): bounded (64 instrs), exec-range
  validated fetches from guest memory; stops at control transfers,
  SVC/undecodable words, and import targets.
- **Cache**: `HashMap<guest_pc, block>` in `GuestProcessCtx`-owning
  `DynEngine`; blocks live in one 8 MiB `CodeArena` (W^X epochs).
  No persistent cache yet (in-memory lifetime/invalidation first).
- **Chaining** (ADR-0005): boundary edges jump through RW linkage slots
  in the arena tail to post-prologue entry points; unresolved edges go
  to per-site exit stubs that return to the dispatcher with precise PC.
  Returns/indirect branches exit to the dispatcher (no BTB yet).
- **Dispatcher**: resolves imports (supported subset with loud
  `UnsupportedImport` otherwise — no zero fallback, no interpreter
  fallback), SVC stops, compile misses, and faults; stats record
  blocks/hits/misses/dispatcher entries/callouts.
- **Lazy NZCV**: flag captures materialise only at consumers, before
  clobbering ops, on taken edges, and at exits; dead flag writes are
  dropped. Flag capture preserves the result register (`push/pop rax`).
- **Register cache**: single-entry residency (guest reg ↔ host reg) with
  conservative invalidation (merge labels, condition evaluation,
  host-reg reuse). Full allocation/residency is Milestone 3 work.
- **Bounds-checked ld/st** in engine mode: native unsigned range check
  per access, `EXIT_MEMORY_FAULT` with exact guest PC on violation.
- **Contract evolution**: engine blocks take a 4th arg `mem_len` and
  return an exit code in rax (EXIT_NEXT/RETURN/INDIRECT/FAULT) with
  `state.pc` precise at every exit; legacy `translate_block` keeps the
  cycle-1 contract (returns x0) for the bench slice.
- **Budget gate** (ADR-0006): engine blocks emit a gate at the
  post-prologue entry subtracting the block's instruction count from
  `state.budget_remaining`; chained edges land on the gate, so
  budgets hold through chaining (`EXIT_BUDGET`).
- **FP/SIMD lowering** (cycle 3): scalar FP via SSE scalar ops; SIMD
  via lane loops over 128-bit guest state. FP/SIMD arms clobber GPR
  scratch (`rax/rcx/rdx/r8`) and invalidate the register cache.
  `FCVTL/FCVTN` half↔single use generated expansion (no F16C).
