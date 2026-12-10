# Implementation report — cycle 2: dynamic binary translation foundation

| | |
|---|---|
| Directive | `docs/MASTER_ARCHITECTURE_DIRECTIVE.md` + cycle-2 directive (dynamic engine + Stremio target) |
| Baseline (cycle start) | HEAD `cbbe7d8`; 42 unit tests pass; spec replay 70/74; `bench-native` reproduced (native 3.25×10⁹ instr/s that run). LFS-dependent font test skips explicitly when assets unfetched — not counted as validated. |
| Host | Linux x86-64, Intel i7-1065G7, rustc/cargo 1.98.1 (pinned) |
| Gates | **A partial · B pass · C pass · D pass · E pass (fixture scope) · F partial** (details §7) |

## 1. Baseline preservation (directive §1)

Recorded before changes: commit `cbbe7d8`, `cargo test` 42/42 (repo) and
42/42 (audit copy with LFS), spec replay 70/74 (3 GUI cases need a real
Windows window; 1 pre-existing stale golden `run-stremio-exit-text`),
`bench-native` reproduced. All preserved at cycle end (§5).

## 2. Source review findings acted on (§2 of directive)

- Flag capture clobbered the result register before store (ADDS/SUBS with
  rd≠31 stored garbage; only CMP paths were tested). Fixed with
  push/pop preservation + regression test in cycle commit `5da1569`.
- `load_int` bind interception returned trampoline values for stack
  slots coinciding with GOT VAs — the Stremio x30 root cause (§6).
- Chained edges initially targeted block prologues (arg-register
  clobber + stack imbalance) — fixed with post-prologue entry points.
- A missing fallthrough exit after internal conditional branches let
  execution fall off block ends — fixed and covered by tests.
- Temporary slice choices retained deliberately: memory-resident guest
  registers (cache is single-entry), unchecked legacy-mode addressing
  (engine mode is bounds-checked), per-site exit stubs (linkage design).

## 3. Architecture restructuring (Gate A — partial)

- Root virtual workspace (`/Cargo.toml`, member `app`); lockfile at root.
- Extractions (behaviour-preserving, tests after each):
  `loader::guest_memory`, `cpu::policy` (trace records + 141-symbol
  policy table), `translator::state` (GuestState, NZCV, conditions),
  `translator::tests`, plus new `translator::engine`.
- `cpu.rs` (4,119 lines: interpreter core + trace driver + dispatch) and
  `loader.rs` (~3,400 lines) were **not** fully split this cycle; their
  remaining decomposition is tracked in `docs/roadmap/`. No empty
  crates were created; dependency direction is documented in
  `docs/architecture/dependency-graph.md`.

## 4. Dynamic engine (Gates B, C, E)

- **Discovery** (`engine::discover`): ≤64-instruction blocks from guest
  memory, exec-range validated, terminators for direct/cond/call/ret/
  indirect/SVC/unsupported/import boundaries.
- **Cache**: `HashMap<guest_pc, block>` over one 8 MiB `CodeArena`
  (W^X epochs; 64 KiB always-RW linkage tail). No disk cache yet.
- **Chaining** (ADR-0005): `jmp [rip+slot]` edges to post-prologue
  entries; unresolved edges land on per-site exit stubs; slots relink
  in RW linkage memory without touching RX code.
- **Lazy NZCV** (ADR-0001 evolution): captures only at consumers,
  clobberers, taken edges, exits; dead flags dropped. **Register
  cache**: single-entry residency with conservative invalidation.
- **Bounds-checked ld/st** in engine mode (native unsigned check,
  `EXIT_MEMORY_FAULT` with exact PC); MADD/MSUB/SMADDL/UMADDL added.
- **Dispatcher**: imports (supported subset: malloc/calloc/realloc/
  free/memcpy/memset/strlen/write/_exit — loud `UnsupportedImport`
  otherwise, no zero-fallback), SVC stops, faults, budgets; stats for
  blocks/hits/misses/dispatcher entries/callouts/fallbacks (0).
- **Gate E fixture**: Rust-built synthetic IPA (Mach-O + `__stubs` +
  legacy binds + ZIP via the existing `zip` crate in tests) executes
  package→load→native blocks→`_malloc` import→store/load/cmp→
  multi-block chained loop→`_exit(7)`, with zero interpreter fallback;
  warm rerun proves cache reuse (0 new compilations).

## 5. Verification (exact commands, from repo root unless noted)

```
cargo test -p ipa-simulator                                   # 51 passed
cargo fmt --check                                             # clean
cargo clippy -p ipa-simulator --all-targets                   # 7 pre-existing warnings, 0 new
cargo build --release -p ipa-simulator
./target/release/ipa-simulator bench-native                   # §6 matrix, all outputs asserted
cargo check -p ipa-simulator --target x86_64-pc-windows-gnu   # passes (compile only)
# spec replay (audit copy with LFS assets, 74 cases): 70/74, identical to baseline
```

Spec replay failures are unchanged and explained: 3 GUI cases require a
real Windows window (Linux stub → `host-window-failed`), 1 stale golden
(`run-stremio-exit-text`, pre-existing). Interpreter deep trace on
Stremio now reaches the 10M instruction limit (336,175 calls) instead of
the dispatch loop (§6) — a strict improvement, no golden covered that
depth.

## 6. Stremio x30 root cause — resolved (directive §12)

**Cause:** NOT guest corruption and NOT an import implementation. The
guest stack, descending from a `stack_top` placed only 1 MiB above the
image end, reached VAs that are function bind (GOT) slots
(`0x100f25030`/`0x100f25048`, both `__tlv_bootstrap`). `load_int`
intercepted those loads and returned trampoline addresses instead of
the stack contents the prologue had just stored (watchpoint proof:
only prologue writes hit the slots, with correct values; epilogue
`LDP x30` then loaded the trampoline). Fix: materialise function bind
slots into guest memory at load and read them from memory (ADR-0004);
regression test included. Residual risk: data/class-bind interception
and stack-into-image collisions remain until the sparse-VM stack
mapping lands — documented in ADR-0004.

## 7. Acceptance gates

| Gate | Verdict | Evidence |
|---|---|---|
| A Architecture | **Partial** | Workspace + 5 extractions + engine modules; `cpu.rs`/`loader.rs` cores still large (roadmap) |
| B Dynamic translation | **Pass** | Discovery/cache/multi-block execution in tests + bench + fixture |
| C Chaining performance | **Pass** | Dispatcher 7 vs 202 entries (identical loop), warm/cold timings §8 |
| D Correctness | **Pass** | 51 unit tests, spec replay unchanged 70/74, fault/unsupported paths tested |
| E IPA integration | **Pass (fixture scope)** | Synthetic IPA end-to-end native, 0 fallback. Stremio through the *engine* not yet done |
| F Portability | **Partial** | Linux executed; Windows compile-checked only (no host this cycle) |

## 8. Performance (summary; full data in `docs/performance/`)

- Legacy slice bench: native 3.3–4.2×10⁹ instr/s, interpreter
  3.8–5.1×10⁷ instr/s (register-only loop), Rust equivalent
  5.7–7.5×10⁶ calls/s, translation median 5.4–8.2 µs.
- Engine matrix: multiblock cold ~60 µs / warm ~0.6 µs with chaining
  (dispatcher 7) vs 202 unchained; sequential/random memory cold
  ~20–26 µs; indirect ~46 µs cold with 25 dispatcher entries (no BTB
  yet); call/return 206 entries (returns exit to dispatcher by design).
- Synthetic workloads only — no Stremio-through-engine numbers exist
  yet and none are inferred.

## 9. Generated code

Legacy-slice bytes and the full annotated listing are in
`docs/performance/baseline-2026-12-10.md` (+ objdump text file);
`bench-native` reprints the hex every run (128 bytes, unchanged this
cycle — the slice lowering's output for loop-sum-200 is byte-identical,
lazy-flag/register-cache paths do not fire on that workload's shape).
Engine blocks are arena-relative and vary by layout; their disassembly
is reproducible via `IPA_SIM_ENGINE_DEBUG=1` compile logs.

## 10. Remaining limitations / unresolved

- Stremio through `DynEngine`: not yet run (decoder/import coverage is
  the blocker; interpreter remains the Stremio driver).
- Full `cpu.rs`/`loader.rs` decomposition; workspace crate split.
- Register allocation beyond 1-entry cache; BTB/return chaining;
  persistent cache (by design deferred).
- Windows execution unverified; Linux GUI is a loud-failing stub.
- Arena is single-threaded-epoch; 8 MiB arena is a loud hard limit.
- Data/class bind interception + stack-placement collision residual
  (ADR-0004 revisit conditions).
- Stale golden `run-stremio-exit-text`; `IMPORTS.md` count stale.

## 11. Next milestone

Stremio-through-engine coverage expansion (roadmap): histogram-driven
decoder/import expansion from the now-reachable deep traces, raise the
10M cap for measurement runs, then first-frame goal. In parallel:
Windows-host verification run.

Commits this cycle are local only (not pushed), in logical stages:
workspace/decomposition → translator fixes → LowerCtx → engine →
root-cause fix → docs.
