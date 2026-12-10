# Roadmap — after cycle 2 (dynamic engine foundation)

Entry state: Gates B–E pass at slice scope (see
`docs/IMPLEMENTATION_REPORT.md`); Gate A is partial (workspace +
extractions done, `cpu.rs`/`loader.rs` bodies still large); Gate F:
Linux verified, Windows compile-checked only.

## Next: Stremio through the dynamic engine (primary target)

- Expand decoder/lowering coverage driven by Stremio trace analysis:
  FP/SIMD families in NodeMobile/MobileVLCKit initializers (the
  interpreter's `step()` families are the checklist), pair transfers,
  pre/post-index forms, extended-register ADD/SUB, more load/store
  forms (register-offset, literal), CCMP.
- Expand engine import subset from the interpreter's 141-symbol table
  by dynamic frequency on Stremio traces (histogram first: which
  symbols, how many calls, in the first 10M instructions now reachable
  thanks to the ADR-0004 fix).
- Run Stremio entry point through `DynEngine` (initializers included)
  and record: blocks compiled, cache behaviour, dispatcher entries,
  callouts, first unsupported stop. Iterate until Stremio's own code
  (not just initializers) executes natively to first frame.
- Raise/replace the interpreter's 10M instruction cap for deep traces
  (configurable budget) so Stremio progress is measurable past it.
- Continue decomposing `cpu.rs` (interpreter core vs trace driver vs
  import dispatch) and `loader.rs` (objc/swift/capture) behind tests.

## Milestone 3 completion — fast engine

- Register allocation/residency beyond the single-entry cache
  (liveness-driven, benchmark-gated per ADR-0001 revisit rules).
- Indirect-branch target cache (BTB) and return chaining; measure
  dispatcher-entry reductions on call/indirect workloads.
- Segmented arenas / cross-arena linking; batched publication epochs.
- Windows-host native run (test + bench + one GUI spec case).

## Milestone 4 — end-to-end product path

- Engine as the `run` driver (interpreter retained as reference for
  unsupported blocks with explicit accounting, per directive §6/§11
  reporting: translated vs fallback vs unsupported counts).
- Launcher/runner process separation with structured IPC (§15/§20);
  Linux GUI backend (Wayland-first) behind `crate::window`.
- Guest threading model design (per-thread GuestState already exists;
  arena publication must become thread-safe — see ADR-0005 revisit).

## Milestone 5/6 — adaptive + compatibility/graphics

- Optimizing tier and persistent cache only with measured wins and the
  §12 trust rules (no unvalidated cached code execution).
- Runtime-bridge strategy decision (audit Q6) before deeper fabrication.
- Vulkan-oriented graphics (§19); media/networking services (§18).

Acceptance for each step: existing tests + spec goldens green (or
documented regeneration), bench recorded under `docs/performance/`,
no silent fallbacks added, no interpreter fallback in paths claimed
as native.
