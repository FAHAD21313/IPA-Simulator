# Roadmap — next milestones after this cycle

Entry state: Milestone 0 (containment + reproducible builds) and the
Milestone 2 vertical slice are done (see `docs/IMPLEMENTATION_REPORT.md`).
Milestone 1 is *begun* (new code in small modules; `cpu.rs`/`loader.rs`
split not yet performed). Prioritised next work:

## M1 completion — decomposition (behaviour-preserving)

- Split `loader.rs` by responsibility: `guest_memory`, `fixups`,
  `objc` (fabricated classes + msgSend), `swift` shims, `capture`
  (CG/CA models), `runloop_dispatch`. Split `cpu.rs`: interpreter core
  (`step`), trace driver, import dispatch table.
- Behaviour gate: 42 unit tests + 74 spec cases byte-identical before/after.
- Then root Cargo workspace (`apps/`, `crates/`) once module boundaries
  are proven — not before (directive §4: no empty crates).

## M0 residual — R2 root cause (blocks deep IPA traces)

- Watchpoint the saved-x30 stack slots during the Stremio deep trace
  (plan in `ENGINEERING_AUDIT.md` §11 R2 / SPEC phase-36 note) and fix the
  writer. Containment (ADR-0003) stays permanently.

## M3 — fast execution engine (next performance gate)

- Block discovery from loaded images + translation cache keyed by
  (image identity, guest VA, code version); direct block chaining.
- Register allocation: start from liveness over the baseline IR-less
  lowering; measure residency gains on loop/memory workloads before
  committing to a scheme (directive §10).
- Lazy NZCV (materialise only at conditional consumers/exits).
- Callouts from native code to runtime helpers with the ADR-0001 contract
  extended (arg/result registers, clobber sets).
- Native execution on Windows (real host run, `ExecMem` Windows path).

## M4 — end-to-end IPA through the translator

- Driver: translated blocks for image code with interpreter fallback for
  unsupported blocks (instrumented, directive §6), callbacks via host
  frames replaced by native callouts.
- Small valid graphical IPA (synthetic fixture first, then a hello-world
  class IPA) running in its own window via the translator; launcher
  process separation (§20) after the runner path works headless.

## M5/M6 — adaptive + compatibility/graphics expansion

- Optimizing tier + persistent code cache (§12) only with measured wins.
- Runtime-bridge strategy decision (audit Q6) before deeper fabrication.
- Vulkan-oriented graphics (§19); Linux GUI backend (§15/§20).

Acceptance for each step: existing tests + spec goldens green (or goldens
regenerated with a documented reason), bench recorded under
`docs/performance/`, no silent fallbacks added.
