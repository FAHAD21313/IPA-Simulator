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

---

# Cycle 3 addendum — FP/SIMD lowering, genuine Stremio execution, budgets

| | |
|---|---|
| Baseline (cycle start) | HEAD `b40fda1` (after stack-reserve `8a120d4`, CLI/native `a2cc9aa`, Batch A decoder `b40fda1`) |
| Host | Linux x86-64, Intel i7-1065G7, rustc/cargo 1.98.1 (pinned) |
| Gates | **A partial · B pass · C pass · D pass · E pass (Stremio init scope) · F partial** (§C7) |

## C1. FP scalar + SIMD lowering (Batch B/C)

- Decoder: FP DP1/DP2/DP3, FP convert, FP mov-imm, SIMD copy,
  modified-immediate, logical, three-same, misc (narrow/widen/round/
  convert), compare-zero families, with synth encoders.
- Lowering: scalar FP through SSE scalar ops with explicit
  rounding-mode handling; SIMD as lane loops over 128-bit guest state
  with upper-lane zeroing; `FCVTL`/`FCVTN` half↔single via generated
  scalar expansion (no F16C dependency, subnormals handled);
  `UCVTF` 64-bit via sign-split; `SCVTF`/`FCVTZ*` family.
- Bugs found by executing real Stremio code natively and fixed:
  - `roundss/roundsd` encoder used F3/F2 prefixes; canonical encoding
    is `66 0F 3A 0A/0B` — the wrong prefix was a guest-triggered
    SIGILL in generated code. Pinned with assembler-verified bytes.
  - FP/SIMD lowering arms clobber GPR scratch (`rax/rcx/rdx/r8`) for
    immediates/masks/lane staging without telling the register
    cache; a stale resident then forwarded a wrong address (KSPlayer
    `MOVI` case). FP/SIMD arms now invalidate the cache, `TBZ/TBNZ`
    invalidates its `rcx` staging explicitly; regression test added.
  - Widening `FCVT` (Q=1): engine implements architecturally correct
    upper-source-lane → dest-lane mapping. The interpreter's
    widening destination offset differs (recorded deviation; engine
    follows ARM semantics, verified by lane-exact unit test).
  - `lower_simd_misc` unsupported errors now carry the real guest
    word (diagnostics previously reported word 0).

## C2. Stremio through `DynEngine` — genuine execution to guest abort

`run --native Stremio-2.1.4-29-plain.ipa` now executes natively
(fallback_count 0) through **1,317 compiled blocks, 600,784 weighted
instructions, 51,483 import callouts**, reaching the guest's own
`Nod: Assertion '(null)' failed` path in NodeMobile initialisation,
printing its backtrace, and terminating via guest `_abort`
(outcome `guest _exit(134)`). This is genuine guest execution of the
crash path, **not** successful app startup: the app does not reach
its UI. Earlier in the cycle the same binary stopped at
`unsupported import ___cxa_atexit` after 23 blocks.

Engine import coverage added (explicit arms; anything else still
stops loudly as `UnsupportedImport`): `__next_prime`, memmove,
strcmp/strncmp, memcpy_chk, sscanf, mach_timebase_info,
sysctlbyname, availability check, bzero, ObjC retain identity
family, pthread family (single-threaded invariant below), getpid,
getpagesize, strchr/strrchr/memchr/memcmp/strdup/strcpy/strncpy/
strcat, printf family over the new pure `format_guest_printf`
(register-resident variadic args only — stack-passed varargs are a
documented limitation), fflush/puts/fputs/putchar/fwrite,
`backtrace` (real guest FP-chain walk), `dladdr`, cos/sin(cosf/sinf),
`__cxa_atexit/__cxa_finalize/_atexit`, libc++ iostream
ctor/dtor/`sentry` lifecycle (sentry marks itself good; virtual
streambuf dispatch for guest-owned streams is **not** claimed),
`pthread_getspecific` (no keys modelled, reads NULL), `_abort`.

Recorded simplifications (interpreter parity where it exists):
pthread lock/unlock are no-ops over zero-initialised storage and
`cond_wait` returns (spurious wakeup) under the engine's
single-threaded invariant — no guest thread can contend or signal.
`_pthread_setspecific`/`pthread_key_create` remain unsupported.

## C3. Instruction budget gate (EXIT_BUDGET, ADR-0006)

Chained blocks previously bypassed dispatcher budgets entirely: a
loop carried by native chaining never re-entered the dispatcher.
Engine blocks now emit a gate at the post-prologue entry (where both
dispatcher entries and chained edges land) that subtracts the
block's instruction count from `state.budget_remaining` and exits
`EXIT_BUDGET` before executing a block that would cross the budget.
Executed instructions never exceed the budget; under-execution at
the boundary is < 64 instructions. `run --native
--max-instructions 100000` on Stremio trips the gate; unbounded runs
are instruction-identical to pre-gate runs. CLI `--max-instructions`
now maps to this budget (previously mapped, incorrectly, to
dispatcher block entries; the 100M block-entry containment remains).

## C4. Loader changes

- Segment protection follows the Mach-O `initprot` write bit; the
  `__DATA_CONST` name heuristic is dropped (dyld's post-relocation
  DATA_CONST mprotect is not modelled — deviation documented in
  code). This matches the spec fixtures, which use `__DATA_CONST`
  as RW scratch (`initprot=3`), and real segments all carry
  `initprot=3` for DATA_CONST. Verified: Stremio native outcome is
  byte-identical before/after.
- 1 MiB headroom mapped above the initial stack pointer for dyld
  aux/scratch data guest initialisers touch.
- libc++ `basic_string::insert` (3 forms) and `erase` (2 forms);
  `executable_name` accessor for `dladdr`.

## C5. Verification (exact commands)

```
cargo test -p ipa-simulator                                   # 70 passed
cargo fmt -p ipa-simulator -- --check                         # clean
cargo clippy -p ipa-simulator --all-targets                   # 10 bin warnings (baseline b40fda1: 13)
cargo build --release -p ipa-simulator
./target/release/ipa-simulator bench-native                   # §C6, verification PASS
cargo check -p ipa-simulator --target x86_64-pc-windows-gnu   # passes (compile only)
# spec replay (LFS audit copy, 74 cases): 70/74
```

Spec replay: 58 goldens regenerated after a normalizing verifier
proved every diff address-only (disjoint-stack addresses, e.g.
`sp 0x100108000 → 0x111300000`; exit codes and all non-address bytes
unchanged). Remaining failures: 3 GUI cases need a real host window
(Linux stub environment) and `run-stremio-exit-text`, a pre-existing
stale golden verified failing identically at baseline `cbbe7d8`
(both baseline and current first external is `_malloc` at 1,052
instructions; the golden expects `_objc_opt_self` first).

## C6. Performance

- `bench-native`: legacy slice native 2.86×10⁹ guest instr/s,
  interpreter 3.63×10⁷ instr/s, 78.7× speedup, translation+publish
  median 8.9 µs, verification PASS (all three counts agree).
- Engine matrix unchanged: multiblock chained dispatcher entries 7
  vs 202 unchained; warm medians sub-microsecond for memory loops.
- No Stremio throughput claim beyond the executed init path (§C2
  counts are exact run statistics, not rates).

## C7. Acceptance gates (cycle 3)

| Gate | Verdict | Evidence |
|---|---|---|
| A Architecture | **Partial** | As cycle 2; `cpu.rs`/`loader.rs` cores still large |
| B Dynamic translation | **Pass** | FP/SIMD lowering + native tests; Stremio init executes 1,317 blocks |
| C Chaining performance | **Pass** | Dispatcher 7 vs 202 entries; warm-path medians in bench |
| D Correctness | **Pass** | 70 unit tests, spec replay 70/74 explained, budget-gate test |
| E IPA integration | **Pass (Stremio init scope)** | Real Stremio IPA → native init → guest abort path, fallback 0. Full app/UI execution not reached |
| F Portability | **Partial** | Linux executed; Windows compile-checked only (`docs/WINDOWS_VERIFICATION.md`) |

## C8. Deferred / limitations (explicit)

- **Arena segmentation**: single 8 MiB arena remains a loud hard
  limit (compile stops with an error outcome, never silent
  corruption). Multi-segment arenas are the next engine milestone.
- **Register cache beyond 1 entry**: deferred deliberately. Residency
  is almost always in `rax`, so a second entry sharing the host
  register is useless; noting loads (not just stores) would be
  unsound without per-arm invalidation on in-place ALU ops.
- **BTB / return chaining**: no measurement warrants it yet
  (indirect bench: 25 dispatcher entries over the loop).
- Engine `dispatch_once`/`dispatch_async` guest-callback frames
  (interpreter has host-frame machinery; engine has none yet) —
  not reached on the current Stremio path; will stop loudly.
- Windows execution unverified (no Windows host available);
  workflow in `docs/WINDOWS_VERIFICATION.md`.
- Known interpreter↔engine deviations recorded during prior cycles
  (engine follows ARM semantics): widening-FCVT destination,
  FNMADD/FNMSUB fused-negation handling, EXTR mask, SQXTUN
  signedness. Interpreter goldens are unaffected (interpreter code
  unchanged this cycle).

Commits this cycle are local only (not pushed), in logical stages:
encoder → translator FP/SIMD → tests → loader → engine imports →
goldens → budget gate → style → docs.

---

# Cycle 4 addendum — NodeMobile init divergence hunt + Linux GUI

| | |
|---|---|
| Baseline (cycle start) | HEAD `e45fe96` (cycle 3 end) |
| Host | Linux x86-64, i7-1065G7, DISPLAY=:0 (also verified under Xvfb :99) |
| Gates | **A partial · B pass · C pass · D pass · E partial (init advanced) · F partial+** (§D5) |

## D1. First-divergence fixes (all via native-vs-interpreter import-sequence diffing)

Import-sequence differential (symbol + x0 per callout, identical for
50,600+ imports before the first fix below) localized five distinct
bugs, each fixed at the mechanism (no assertion bypasses, no
fabricated results; zero interpreter fallback preserved):

1. **Data/class bind slots never materialized** (`6deeaff` predecessor
   `9acbc3e`): chained bind slots retain raw fixup bits; engine
   native loads read them directly while the interpreter intercepts
   via `bind_load_value`. First victim `std::cerr` (missing 64 B
   alloc shifted all later heap allocations by 0x40). Loader now
   materializes data/class binds at load like function binds.
2. **Shifted-register ADD/SUB treated Rn/Rd=31 as SP when S=0.**
   Architecturally X31 is ZR in the shifted form (SP exists only in
   immediate/extended forms — verified against clang encodings).
   `neg w0,w19` in `_uv_mutex_init` computed SP−w19, tripping
   NodeMobile's `CHECK_EQ(uv_mutex_init)` into `node::Assert`.
   Same bug class fixed for ADD/SUB-immediate Rn load (translator
   loaded SP unconditionally; interpreter imm+extended loaded SP
   even for flag-setting forms).
3. **SBFM/UBFM opc swapped in BOTH backends** (`37a7772`): SBFM is
   opc=00, UBFM opc=10 (clang-verified). SXTB/ASR zero-extended
   instead of sign-extending. NodeMobile's std::string SSO check
   (`sxtb` on the 0x80 size byte) took the short-string path,
   corrupting unordered_map hash inputs and failing
   `OptionsParser::Implies` CHECKs in both backends identically.
   This was the root cause of the original NodeMobile assertion.
4. **FCCMP operand clobber**: condition evaluation wrote Rax/xmm0
   before operands were loaded, comparing condition bits.
5. **Darwin variadic ABI**: printf family + sscanf read x2–x7;
   Darwin arm64 passes variadic args on the stack. Fixed via
   `darwin_varargs` (shared loader helper) in both backends;
   `node::Assert` messages now print correctly. Also ported all
   engine deterministic import arms to the interpreter so its
   trace is a valid oracle (previously Zero-policy stubs masked
   divergences, e.g. `_memcmp` always returning "equal").
6. **Exclusive/CAS lowering** (LDXR/STXR refcount loops) and
   **defined-symbol bind resolution** (LC_SYMTAB: vague-linkage
   local statics bind to their real VAs, not zeroed allocations;
   `__shared_weak_count` refcount modelling, decrement-only).

## D2. Stremio native progress

`run --native Stremio-2.1.4-29-plain.ipa`: **3,240 blocks compiled,
690,663 weighted instructions, 54,853 callouts, fallback_count 0**,
then stops at the next genuine guest CHECK:
`OptionsParser<PerProcessOptions>::Implies` — `(it) != (options_.end())`
(node_options-inl.h:142), i.e. a map find miss in PerProcessOptions
registration (same class as the EnvironmentOptions failure fixed by
the SBFM fix; the exact missing key for the chained-entry call site
is the current open item — the logged dispatched call for
`[has_policy_integrity_string]` finds its key, the failing call
entered via a chained edge). This is a real guest assertion on a
shared runtime path (both backends now agree), not bypassed.

## D3. Linux GUI window (X11)

New `window_x11.rs` backend (direct libX11 FFI, no new crates;
Win32 unchanged, stub retained for other platforms). The window is
created **before** guest initializers run and kept responsive via
an engine pump hook (`EngineConfig.pump`, every 512 dispatcher
entries) plus pumps between initializers; `--window-smoke` holds
it briefly after the run. Verified on Xvfb and the host display:
800×600 window titled `Stremio · com.stremio.pal · v2.1.4 (29)`
appears during native init. Text ops are not rasterized on Linux
yet (fills/geometry track guest layers); guest frames still depend
on the UI import path (`UIApplicationMain` delegate launch), which
the engine does not yet implement (loud `UnsupportedImport`).

Launch (visible window on Linux):
`ipa-simulator run --native --gui [--window-smoke] Stremio-2.1.4-29-plain.ipa`

## D4. Verification

```
cargo test -p ipa-simulator                                   # 77 passed
cargo fmt -p ipa-simulator -- --check                         # clean
cargo clippy -p ipa-simulator --all-targets                   # 10 bin warnings (baseline b40fda1: 13)
cargo build --release -p ipa-simulator
./target/release/ipa-simulator bench-native                   # verification PASS
cargo check -p ipa-simulator --target x86_64-pc-windows-gnu   # passes (compile only)
# spec replay (LFS audit copy under Xvfb): 73/74
```

Spec replay improved 70/74 → **73/74** under Xvfb (GUI cases now
create a real X11 window and pass; 12 address-only goldens
regenerated for defined-symbol allocation shifts, normalizer-
verified). Only pre-existing stale `run-stremio-exit-text` remains.
Without a display, the 3 GUI cases fail environmentally as before.

## D5. Acceptance gates (cycle 4)

| Gate | Verdict | Evidence |
|---|---|---|
| A Architecture | **Partial** | As before; shared varargs/iostream helpers consolidated in loader |
| B Dynamic translation | **Pass** | Exclusives/CAS, SBFM/UBFM correctness, FCCMP; 3,240 Stremio blocks |
| C Chaining performance | **Pass** | Bench matrix unchanged (§C6) |
| D Correctness | **Pass** | 77 unit tests, spec replay 73/74 (Xvfb), differential import-sequence parity |
| E IPA integration | **Partial** | Stremio init advanced to PerProcessOptions CHECK; full app/UI not reached |
| F Portability | **Partial+** | Linux GUI executed (X11); Windows compile-checked only |

## D6. Remaining blocker (exact)

`OptionsParser<PerProcessOptions>::Implies` CHECK `(it) != (options_.end())`
at node_options-inl.h:142 — a just-registered option key is not
found by the subsequent Implies find in PerProcessOptionsParser
construction. Next step: trap the failing find's key (its call
entered via a chained edge) by disabling chaining for the find
block or logging at the insert side, then fix the underlying
registration/hash path. No assertion is bypassed; execution stops
loudly at the guest CHECK with fallback_count 0.

Commits this cycle are local only (not pushed), in logical stages:
binds/SP-ZR/exclusives → defined symbols → FCCMP/varargs/parity →
GUI X11 → goldens → SBFM swap → shared_weak_count → docs.

## Cycle 5 (Windows native hang root-caused and fixed)

### Symptom
Native (DynEngine) Stremio on Windows hung nondeterministically: chained
runs timed out in/around the MobileVLCKit trig-loop blocks
(0x102a1ad80/0x102a1ad94/0x102a1ae64); compiled block bytes, slot values
and the import prefix were identical across hang/success runs. Replacing
the engine HashMaps with BTreeMap had masked the hang (20/20), pointing
away from map iteration and toward a host-side corruption or ABI issue.

### Capture (in-process watchdog, since removed)
An env-gated watchdog thread sampled the engine thread on stagnation
(suspend + GetThreadContext) and dumped RIP/registers/stack/GuestState
plus the HashMap control-byte array. Findings across runs:
- Guest pc frozen at 0x102a1ae64 right after block 0x102a1ad94 exited
  fallthrough; budget essentially untouched (1999926/2000000).
- Host RIP looped in DynEngine::run inside the inlined hashbrown find
  for cache.get(&0x102a1ae64) (key in rsi): the EMPTY-group check
  (pcmpeqb xmm1, xmm7 against a 0xFF broadcast held in callee-saved
  xmm7 by the Rust compiler) never fired, so probing wrapped forever.
- The control-byte array itself was healthy (EMPTY bytes present,
  mirror group intact) -- the comparison constant was wrong, not the table.

### Root cause
Win64 ABI: xmm6-xmm15 are callee-saved. The FP/SIMD lowering stages
operands through them (FpCompare via xmm7, load_v128 high halves via
xmm8, sign-op constants via xmm6/xmm7) under an internal convention that
only promised preservation of rbx/r12/r13. Translated blocks therefore
clobbered the dispatcher's callee-saved XMM file; the next hashbrown
find compared control bytes against FP garbage instead of 0xFF and
probed forever. SysV (Linux) marks all XMM caller-saved, which is why
upstream Linux runs never hung. BTreeMap masked it by changing
register allocation in 
un.

### Fix (general, no app-specific behaviour)
- 	ranslator/state.rs: emit_xmm_saves / emit_xmm_restores --
  prologue reserves 160 bytes and stores xmm6-xmm15; epilogue (legacy
  return path and the shared arena exit stub, now generated via
  CodeBuffer instead of a hand-written byte string) restores them.
  Entry-disp (chained edges) stays after the saves, so chained cycles
  still pay only the budget gate per block.
- Retained register-cache correctness fixes from the diagnosis:
  FpDp2/FpDp3/FpCompare join the scratch-clobber invalidate set;
  div/shift and mul-high invalidate rcx/rdx residency; stores to a
  discarded ZR invalidate the host register instead of forwarding
  stale scratch; flag capture invalidates r8/r9/r10 as well.
- Regression test 	ranslated_block_preserves_callee_saved_xmm
  (sentinels in xmm6-xmm15 across a block built from the trig-loop
  FP encodings). Verified it fails/crashes with the saves disabled.
- All temporary diagnostics removed (watchdog, gate-log helper,
  slack/heap canaries, EXEC/PROBE prints, NO_CHAIN toggle);
  pc_to_label/CodeBuffer labels restored to HashMap (cache/pending
  were HashMap throughout -- map type was never the cause).

### Verification (this machine, Windows, rustc 1.98.1)
- Chained native Stremio: 10/10 deterministic to the documented
  PerProcessOptions CHECK (guest _exit(134), 3240 blocks, ~0.6s).
- cargo test: 78/78 pass. cargo fmt --check: clean.
- cargo clippy --all-targets -- -D warnings: clean (also fixed the
  10 pre-existing Windows warnings and 3 test-target lints in isa.rs).
- 
ust-anything spec check: fmt/test/unsafe (78 uses)/placeholders
  gates pass; clippy gate passes. Remaining failures are the
  pre-existing golden approvals (58 changed since approval from the
  disjoint-stack cycle, CRLF-vs-LF recording differences, and the
  stale run-stremio-exit-text stub-import order) -- re-approval is a
  user step, unchanged by this cycle (trace outputs unaffected).
- ench-native: PASS (66.0x vs interpreter on the synthetic workload).

### Next blocker (unchanged, now precisely located)
OptionsParser<PerProcessOptions>::Implies CHECK as in D6, still stops
loudly (fallback_count 0). Trap data captured this cycle:
NodeMobile guest base 0x108c00000 (verified: BL at guest 0x10a205724
targets 0x10a5f8028, the observed final dispatch pc); noreturn abort
wrapper at file offset 0x1605700; CHECK call site returns to offset
0x16054f0; guest frame chain ret sites 0x16054f0 <- 0x16566b8 <-
0x1655c30 <- 0x16642b0. Next step: breakpoint the dispatcher at the
CHECK call site (guest 0x10a2054ec), dump this/key and the guest
options map buckets, and compare the registered key bytes against the
searched key to isolate insert-vs-find divergence.

## Cycle 6 (PerProcessOptions CHECK resolved; native Stremio advances into didFinishLaunching)

### The CHECK: root cause (libc++ SSO size encoding)
Differential tracing (dispatcher traps at Implies entry/find-return,
guest map walk) showed the options map held truncated keys
(`--verify-base-objects` stored as `--verify-b`, flag byte 20 with
10 content bytes) alongside correctly-encoded ones, so the find for
`--verify-base-objects` missed and the guest CHECK aborted.
Root cause: our libc++ std::string model used `size<<1` in the SSO
size byte; guest ctors in NodeMobile store the RAW element count
(e.g. `strb w21,[sp,#0x1f]` with w21 = strlen result, no shift, and
find-side readers decode the raw byte). Modelled string copies
therefore halved guest-built keys on write (mixed encodings in one
map). Fix: `cpp_string_read_raw`/`cpp_string_write_raw` use the raw
count (bit 7 = is_long) at +23 (char) / +20 (wchar). Regression test
`cpp_string_model_uses_raw_size_byte` (guest-encoded fixture +
modelled round-trips). Both backends share the model; interpreter
trace mode now also passes the CHECK (clean `_exit(0)`).

### Native continuation work (all general semantics, both backends)
- Generic guest-callback stack in DynEngine (sentinel x30) replacing
  per-import ad-hoc jumps: `pthread_once` (Darwin layout, state byte
  at +8, host-side done set), `dispatch_once_f`, UIApplicationMain
  delegate launch (Swift (ptr,len) name in x4/x5 or NSString in x3;
  the interpreter's begin_ui_main was ported to the engine).
  Regression fixture test `engine_pthread_once_runs_init_exactly_once`.
- Engine import parity: ported the interpreter's modelled dispatch
  surface (~90 symbols: ObjC/Swift bridges, CFRunLoop/CF/CG/CT,
  dispatch queues, `objc_msgSend` incl. FP args and pointSize,
  NSLocalizedString key fallback, Array->NSArray bridging with
  count/objectAtIndex:, NSProcessInfo operatingSystemVersion sret
  struct, `swift_getObjCClass*`, allocObject/initStaticObject/
  getWitnessTable/getType*, allocateBufferUninitialized, TLV,
  Locale, MainActor, task executor checks).
- libSystem batch: `dlsym` (defined symbols -> slid VA, imports ->
  island trampoline/data slot, else NULL; RTLD_DEFAULT search-all),
  `mach_absolute_time`/`mach_continuous_time`, `gettimeofday`,
  `clock_gettime`, `time`, `nanosleep`, `usleep`, `__cxa_guard_*`,
  Mach semaphores (single-threaded counts), `pthread_rwlock_*`,
  `__chkstk_darwin` probe no-op, `malloc_size`, `getenv/setenv/
  unsetenv` (guest environ store), `os_log_create` + disabled
  logging family, `swift_allocError`, `swift_willThrow`/
  `swift_getErrorValue` (identity), `swift_release` (no-op),
  `swift_isUniquelyReferenced` (modelled refcount word check),
  `swift_instantiateGenericMetadata` (template -> record).
- ISA completeness found by execution: BIC/BICS/ORN/EON logical
  shifted-register forms (N bit) in decoder + translator (regression
  `bics_flags_and_inverted_operand`), and integer DP1-source
  RBIT/REV16/REV32/REV64/CLZ/CLS in decoder, interpreter (isa
  reference `dp1_source`), and translator (SWAR + lzcnt lowering;
  regression `dp1_source_ops_translate`).
- Win64 callee-saved RSI preservation (found via crash capture:
  FP-compare lowering clobbers GPR RSI with absolute-value masks;
  the dispatcher resumed with RSI = FP bit pattern 0x8000... and
  faulted). Prologue/epilogue now also save RSI/RDI (regression
  `translated_block_preserves_callee_saved_rsi_rdi`). Same latent
  class as the cycle-5 XMM bug.
- Protocol witness tables: modelled tables now carry a synthetic
  no-op trampoline in entries (real metadata IMP resolution is not
  modelled; calls return 0 like other modelled no-ops).

### Verification (Windows, rustc 1.98.1)
- Chained native Stremio: deterministic stop at the new blocker
  below (4260 blocks, fallback_count 0, ~1.2s), down from the
  cycle-5 CHECK stop (3240 blocks).
- Interpreter trace Stremio: clean exit 0 (56,429 calls) — passes
  the CHECK and the delegate-launch path without the native fault.
- GUI on Windows: `--native --gui --window-smoke` shows the host
  window (title/subtitle splash "Stremio · com.stremio.pal ·
  v2.1.4 (29)") during guest execution, screenshot-verified;
  guest layer content is still empty at that point (see blocker).
- `cargo test`: 83/83. fmt/clippy (-D warnings, all targets)/
  unsafe (80 uses)/placeholders gates pass. Spec golden failures
  remain the pre-existing approval set (CRLF recording + changed
  approvals + stub-import order), unchanged by this cycle.
- `bench-native`: PASS.

### Next blocker (exact)
Native-only divergence in AppDelegate's error-handling path during
`application:didFinishLaunchingWithOptions:`: after a thrown error
is caught, guest code calls `_swift_getErrorValue`, then formats the
error (`String(describing:)` via protocol witness dispatch at
main-app 0x491854). Our witness entries return 0 without writing
the String sret result, and the subsequent
`_swift_allocError`/`_swift_willThrow`/`_swift_getErrorValue` chain
leaves the error object's metadata field unreadable as modelled, so
guest code calls through `[metadata+0x10]` = 0x2ca000000063
(packed Mach-O header fields of the image base mistaken for a
metadata pointer) and faults loudly (`guest memory fault`,
fallback_count 0). Interpreter trace mode exits 0 through the same
region, so the divergence is in modelled return values along this
path (witness/String sret and error-box layout), not in translated
code. Next step: model Swift error-box layout faithfully
(allocError payload copy + value/type pair in registers) and/or
resolve witness entries for `CustomStringConvertible.description`
to a modelled String-producing trampoline, then re-diff native vs
interpreter register state at the _swift_getErrorValue site
(main-app 0x238840).

#### Cycle 6 follow-up: native ABI audit + error-path characterisation

- Full native ABI preservation audit (found by crash-RIP capture via
  an unhandled-exception filter, since removed): FP-compare lowering
  clobbers Win64 callee-saved RSI as a GPR scratch for absolute-value
  masks (`mov_imm rsi` + `movq_gpr_xmm rsi`), corrupting the
  dispatcher's live RSI across block calls (observed fault with
  rsi = FP bit pattern 0x8000...). Prologue/epilogue now also save
  RSI/RDI (regression `translated_block_preserves_callee_saved_rsi_rdi`).
  RBP/R14/R15 are only ever used as XMM aliases, never GPR destinations.
- Differential import-sequence tracing (native vs interpreter trace):
  sequences are identical for 56,427 calls. Divergence is only at
  UIApplicationMain itself: the interpreter's begin_ui_main fails to
  find/enter the delegate IMP (ShowNow path) and exits 0, while the
  native engine launches the real IMP and executes deep into
  didFinishLaunching. The native run is the more faithful one; its
  stop is in Swift error handling (below), not a translator defect.
- Error-path evidence: `_swift_allocError` receives
  (x0=error type metadata 0x100e6d018, x1=payload object, x8=static
  buffer) from the String(describing:) witness thunk (main-app
  0x491854); `_swift_willThrow`/`_swift_getErrorValue` are modelled
  as identity, but guest catch code expects the Swift error-box
  layout where the value pointer passed to handlers has its type
  metadata at [value-8] (`ldur x12,[x22,#-8]`). Our allocError box
  (metadata at +0) does not match that expectation, so the catch
  path calls through [metadata+0x10] = packed Mach-O header fields
  (0x2ca000000063) and faults loudly (fallback_count 0).
  Witness entries for String-returning requirements do NOT fabricate
  results (an earlier empty-String sret write was removed): entries
  return 0 and leave sret buffers untouched, so the thunk's
  allocError path and the downstream garbage call fault loudly
  instead of silently succeeding.
- Next step remains: implement the Swift error-box layout faithfully
  (allocError payload copy, value/type register pair at landing
  pads, getErrorValue extraction) and resolve witness entries for
  CustomStringConvertible.description to a String-producing
  modelled IMP, then re-diff native vs interpreter at the
  _swift_getErrorValue site (main-app 0x238840).

## Cycle 7 (Swift error-box + witness instantiation; native Stremio completes didFinishLaunching catch path)

- Swift error ABI implemented from swift-6.0.3 sources
  (`ErrorObject.h`, `Error.h`): `swift_allocError(type, conformance,
  value, isTake)` returns the BoxPair in x0/x1 with the Darwin
  ObjC-bridged layout (40B SwiftErrorHeader, type@+40,
  errorConformance@+48, hashable fields zero, payload tail-copied at
  +72 aligned to the type alignment from its value-witness size/
  align-mask); `swift_getErrorValue` writes the
  `ErrorValueResult{value,type,conformance}` out-struct on both the
  native (payload pointer) and bridged-NSError (scratch) paths;
  `_swift_errorRetain`/`_swift_errorRelease` modelled. Regression
  `swift_error_box_roundtrip`.
- Witness tables are now built from real guest conformance
  descriptors: `prepare_witness_table` parses the protocol
  (RelativeIndirectablePointer), NumRequirements, pattern
  (RelativeDirectPointer, absolute rebased entries copied verbatim),
  flags (generic/resilient/conditional/pack tails), applies
  resilient-witness overrides, and — when the GenericWitnessTable
  requires instantiation — jumps to the guest instantiator through
  the sentinel callback stack (interpreter parity via
  `FrameCompletion::WitnessReady`). The fabricated `_simulator_witness_noop`
  entries and trampoline are removed. Regression
  `witness_table_from_conformance_pattern`.
- Next fault (trap-evidenced): a guest wrapper called the value
  witness `[metadata-8]+0x10` (initializeWithCopy) through our
  fabricated `metadata_record`, where `[meta-8]` was a template, not
  a VW table — control jumped into the heap
  (`pc 0x1012e7ff0`). Fixed properly: single symbolic nominal
  typerefs resolve to the *real* canonical metadata by calling the
  descriptor's guest access function (small-int request, complete
  state; sentinel callback preserves guest x0 and caches per
  descriptor), and `Sg`-wrapped typerefs
  (`Optional<Nominal>`, demangler-proven) wrap the payload in
  modelled optional metadata (kind 0x202, EnumImpl single-payload
  layout: tag byte at payloadSize when the payload has no extra
  inhabitants) whose 8 value witnesses are generic modelled
  trampolines (bitwise payload+tag copy/take, tag get/store; destroy
  is a no-op in the leak-managed heap). Regression
  `optional_metadata_vw_and_describing`.
- `_swift_getTypeByMangledNameInContext` is reached via the guest
  lazy-accessor slow path (even/odd cache-slot decode in guest code
  at main 0x1df03c); the ObjC `So...C` extraction and
  fabricated-record fall-back for other typerefs are unchanged and
  remain documented models, not product behaviour for real types.
- `_`$sSS10describingSSx_tclufC` (`String(describing:)`, args value
  pointer + type metadata, returns String pair) modelled from real
  reflection data: enum case names from field-descriptor records
  with the tag read under the empty-enum layout, nominal type names
  from descriptors, scalar stdlib decoding (Int/UInt/Bool/Float/
  Double/String) for fabricated records, optional unwrapping via
  the tag byte, and Swift small-string (<16B) / heap pair encoding.
  Struct/class values without scalar decoding render as their type
  name (fields are not reflected) — a documented partial model.
- Result: chained native Stremio now runs *through* the
  didFinishLaunching error path (witness `isInitialized` true →
  `serializedData` → `BinaryEncodingError` throw → catch →
  getErrorValue → VW copy → String(describing:) → os_log → release)
  and exits cleanly: `guest _exit(0)`, 4,523 blocks, 740,306
  weighted instructions, `fallback_count 0`. GUI window verified
  visible on Windows (host splash only; no guest layers yet — the
  delegate returns before window creation, below).
- Next blocker (precisely characterised): `LaunchParameters`
  (SwiftProtobuf `Message`; fields `unknownFields`, `_clientInfo:
  Optional<ClientInfo>`, `_osVersion: Optional<Version>`,
  `_modelIdentifier`/`_systemLanguage: Optional<String>`)
  serialization throws `BinaryEncodingError.missingRequiredFields`
  because a required field of the modelled value is empty (its
  source is a modelled Foundation/UIKit value); the delegate catches
  it, logs the description, and returns, after which the modelled
  `UIApplicationMain` returns and the guest exits. Pinpointing the
  empty required field (trap dump at the encode entry
  main 0x3a2a1c shows the stack value; field offsets from the
  descriptor vector `[0,16,88,128,144]`) and modelling
  `UIApplicationMain` runloop/window creation are the next cycle's
  work toward the first genuine guest frame. All temporary trap
  diagnostics were stripped before commit.
- Gates: `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings`, `cargo test` 86/86 (3 new regressions above), unsafe
  audit (81 occurrences, all with `// SAFETY:`), zero
  `todo!`/`unimplemented!`.

## Cycle 8 (requiredSize root cause: Swift 6 String layout; Data storage model; dyld/TLS/arena infrastructure)

Official references consulted this cycle are recorded in
`docs/TECHNICAL_REFERENCES.md` (SwiftProtobuf INTERNALS +
Message+BinaryAdditions + BinaryEncodingError, Swift 6.0.3
StringObject, Apple UIKit launch sequence).

- Re-diagnosis of the cycle-7 blocker: the generated
  `isInitialized` witness actually returned **true**; the throw
  came from the *size guard* in `serializedBytes`
  (`requiredSize >= 0x7fff_ffff` reuses
  `BinaryEncodingError.missingRequiredFields` per upstream
  source). Trap accounting at the size-visitor witness entries
  showed `_modelIdentifier` (field 3) inflating the accumulated
  size to ~4.3e9: the guest size visitor read the String *buffer
  pointer* as the count. Root cause: our modelled String
  producers returned the pre-Swift-6 `(buffer, count)` pair order,
  while the guest binary uses the Swift 6.0.3 `_StringObject`
  layout `(_countAndFlags, _object)` (verified in
  `StringObject.swift` and against guest code at main
  `0x460f54`/`0x11240`). An empty-looking value was therefore not
  an absent field — it was a mis-encoded present field; no
  required-field validation was bypassed.
- Systemic fix: `swift_string_pair`, `string_from_utf8_repairing`,
  `bridge_string`, `bridge_to_objective_c`, `decode_string_at/
  pair` and the `Locale.preferredLanguages` element now use the
  Swift 6 layout (small: inline bytes split word0/word1-low with
  discriminator+count in word1's top byte, `0xE` ASCII / `0xA`
  non-ASCII, count bits 56..59; heap: count+flags in word0,
  immortal-literal object `(ptr-32)|0x8000...` in word1; foreign:
  bridged NSString). `UIApplicationMain` delegate-name decoding
  in both backends uses the same pair decode (previously
  `(ptr,len)`), which also fixes the interpreter's ShowNow
  divergence for this call shape. Regressions:
  `swift_string_pair_layout_v6`.
- Foundation `Data` storage model: `__DataStorage` metadata
  accessor, `init(length:)`, `init(bytes:length:copy:deallocator:offset:)`,
  and `_bytes`/`_offset`/`length` getters — with the guest-proven
  convention that getters take self in **x20** (every guest call
  site loads the masked storage pointer into x20 immediately
  before the call; x0 holds stale Bool results). `Data` bridges
  both ways (`_bridgeToObjectiveC` decoding inline/storage forms,
  `_unconditionallyBridgeFromObjectiveC` wrapping modelled
  NSData), `_StringObject.sharedUTF8`, `initWithBytes:length:`
  and `initWithBytes:length:encoding:` in `objc_msg_send`
  (signature widened with arg3/arg4; NSString/NSData modelled
  instance size 32), `_sel_registerName` (interned identity),
  `_sel_getName`, `_objc_getClass` (binds + external classes,
  nil for unknown), `_swift_dynamicCastObjCClass` (class-name
  equality + known mutable subclasses), and `_dyld_image_count`/
  `header`/`vmaddr_slide`/`name` over the recorded image list.
  Regression: `data_storage_bridge_and_dyld_images`.
- Existential typerefs (`_p`/`_pSg` suffixes, e.g.
  `Optional<any ExtensionMap>` from SwiftProtobuf extensions
  code) resolve to modelled existential metadata (40-byte
  container, optional tag at +40) with generic VW trampolines
  instead of the fabricated-record fall-back whose `[meta-8]`
  was a template, not a VW table (heap-pc fault).
- TLS: `__tlv_bootstrap` now follows dyld semantics — stores the
  block at descriptor+16 and replaces the thunk (+0) with a
  modelled fast-thunk trampoline instead of overwriting the
  thunk with the storage pointer (second thunk call faulted into
  the heap). Regression `tlv_fast_thunk_and_selector_interning`.
- Engine arena: linkage tail enlarged to 256 KiB, code arena to
  16 MiB, and a dispatcher-boundary **arena flush** (cache clear
  + cursor reset past the epilogue stub) when near either limit,
  so unbounded guest execution cannot die with "linkage slots
  exhausted". Regression `arena_flush_recompiles_cleanly`.
- Result: chained native Stremio now serializes LaunchParameters
  successfully (accumulated size 40 bytes: ClientInfo 18 +
  Version 8 + model/system strings), bridges the Data, and runs
  deep through Firebase/Rust startup code before returning from
  `didFinishLaunching`: `guest _exit(0)`, 4,815 blocks, 743,117
  weighted instructions, `fallback_count 0`. A guest Rust panic
  seen en route (`initWithBytes:length:` nil from objc2) was
  fixed at the modelled-selector layer; the secondary gimli
  backtrace panic it triggered is recorded as the remaining
  `__Unwind_RaiseException` loud failure (no guest unwinder yet).
- Still open for the first genuine guest frame: modelled
  `UIApplicationMain` currently returns right after the delegate
  IMP (no willFinishLaunching call, no run-loop pumping, no
  window/scene creation), so the host window still shows only
  the splash. Per Apple’s launch-sequence documentation the
  next cycle implements the post-launch run-loop turns and
  window creation for this legacy (non-scene) app.
- Gates: `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings`, `cargo test` 90/90 (4 new regressions above), unsafe
  audit (81 occurrences, all with `// SAFETY:`), zero
  `todo!`/`unimplemented!`, all TEMP trap diagnostics stripped.

## Cycle 9 (virtual iOS environment + application lifecycle)

Official references consulted this cycle are recorded in
`docs/TECHNICAL_REFERENCES.md` (Apple iPhone 18 Pro tech specs,
identifier/build verification sources, UIScreen/UIWindowScene/
CFRunLoop/DispatchQueue.main/safeAreaInsets documentation).

- Centralized `DeviceProfile` (`app/src/profile.rs`), independent
  of translator and host: product name/identifier
  (`iPhone19,7`, verified), OS (iOS 27.2 build 24B119, verified),
  logical points 440x956, native pixels 1320x2868, scale 3.0,
  120 Hz, orientation, safe-area insets. Selectable via
  `--device-profile iphone18promax` (unknown names are a usage
  error); stored on `LoadedImage` as the single source of truth.
  Reported identity is distinguished from implemented
  capabilities throughout (profile describes; loader implements).
- Profile wired into every modelled identity surface:
  `sysctlbyname` (`hw.model` = identifier, `hw.machine` = arch,
  `kern.osversion` = build), `NSProcessInfo`
  `operatingSystemVersion` {27,2,0} + `...VersionString`,
  `__availability_version_check` against the profile version,
  `UIScreen` (`mainScreen` singleton, `bounds`/`nativeBounds`
  sret geometry, `scale`/`nativeScale` FP returns,
  `maximumFramesPerSecond`, `traitCollection` size classes),
  `UIDevice` (`currentDevice`, name/model/systemName/
  systemVersion/idiom/orientation), and `UIView.safeAreaInsets`
  from the profile. Regressions:
  `device_profile_identity_and_window`, profile unit tests.
- `Info.plist` scene manifest parsed in `package.rs`
  (`has_scene_configurations`, default delegate class) and
  threaded into the loaded image. No speculative hardware
  simulation added.
- Real modelled lifecycle in both backends (engine stage
  machine + interpreter `UiStage` frames, behaviour-identical):
  `application:willFinishLaunchingWithOptions:` (Bool-gated) →
  `application:didFinishLaunchingWithOptions:` (Bool-gated) →
  scene configuration/connect when the manifest declares
  configurations (`application:configurationForConnectingScene:session:`,
  `scene:willConnectToSession:options:` with modelled
  window-scene/session/options objects) → root-view-controller
  appearance (`viewDidLoad`/`viewWillAppear:`/`viewDidAppear:`)
  when a key window with a root exists → bounded main-run-loop
  pumping (due CF timers, main-queue blocks, dispatch_after,
  with a virtual media clock advanced to the next due time when
  idle; GUI mode polls the host window and finishes on close).
  Legacy apps (no scene configurations, like the sample)
  follow the delegate-only path per Apple's launch sequence.
- Window creation tracking in the modelled ObjC layer:
  `initWithFrame:` (frame from FP args), `initWithWindowScene:`,
  `setRootViewController:`/`rootViewController`,
  `makeKeyAndVisible` (+ `UIApplication.keyWindow`/`windows`/
  `delegate`), `UISceneConfiguration initWithName:sessionRole:`
  (+ modelled `delegateClass`).
- Host viewports derive from the profile on both backends:
  Win32 initial client size fits the profile aspect (via
  `AdjustWindowRectEx`), X11 initial size likewise; painting
  maps guest points → host pixels through
  `DeviceProfile::host_transform` (uniform scale, centered
  letterbox), independent of host DPI/zoom/resize. The sample
  window now opens at the profile's portrait aspect.
- Result: native and interpreter executions are behaviourally
  identical again (56,729 stub calls and clean
  `guest _exit(0)` in both; native 4,815 blocks, 743,117
  instructions, `fallback_count 0`). The host window shows the
  correct profile aspect with guest-point coordinate mapping,
  but still renders only the host splash: the guest delegate
  returns without committing visible CALayer content in this
  run, so the first genuine guest frame remains the next
  milestone (root-view hierarchy construction inside the guest
  IMP / SwiftUI hosting path). `__Unwind_RaiseException` remains
  an explicit loud failure.
- Gates: `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings`, `cargo test` 95/95 (profile unit tests +
  identity/window regression), unsafe audit (81, all
  `// SAFETY:`), zero `todo!`/`unimplemented!`, all TEMP trap
  diagnostics stripped.

## Cycle 10 - persistent lifecycle, scene connection, real guest IMP dispatch

- Scene-based lifecycle is now adopted whenever the
  `UIApplicationSceneManifest` key is present, even without
  `UISceneConfigurations` (the sample's manifest declares
  `UIApplicationSupportsMultipleScenes: False` only). The
  configuration selector is the corrected
  `application:configurationForConnectingSceneSession:options:`
  (not `:session:`), and the delegate class is captured from
  the returned `UISceneConfiguration` object.
- Interactive pump is persistent and event-driven: GUI mode
  blocks in 16 ms slices and finishes only on host-window
  close; deterministic mode keeps the bounded virtual-clock
  drain from cycle 9. `UIApplicationMain` never returns
  during normal execution in interactive mode.
- Root cause found: neither backend ever dispatched
  `objc_msgSend` to real guest IMPs - modelled selectors were
  the only path, so guest method bodies (`init`, setters,
  view-controller construction) silently returned 0/nil. Both
  backends now walk the receiver's class method lists first
  and execute guest IMPs as callbacks (engine
  `GUEST_IMP_PRESERVE_X0` marker; interpreter
  `FrameCompletion::PreserveX0`), falling through to modelled
  selectors for system classes. A generic modelled `init*`
  arm returns the receiver for system-class initializers
  whose allocation already happened in `objc_alloc`.
- Modelled imports added as guest evidence demanded them:
  `_objc_autoreleaseReturnValue`,
  `_swift_dynamicCastClassUnconditional`, `_swift_once`
  (both backends), `_swift_bridgeObjectRetain_n`,
  `_swift_getObjectType`, the Foundation URL metadata
  accessor (generic VW modelled-metadata helper),
  `_StringGuts.grow` (reallocation preserving contents and
  count under the Swift 6 pair layout) and `String.append`.
- `UIColor.colorNamed:...` now returns a modelled `UIColor`
  instead of nil: components are extracted from Assets.car
  rendition records (20-byte name field, u32 data offset at
  +32, validated color-space + RGBA payload) when validation
  succeeds, with a documented system-colour approximation as
  fallback (the app runs in dark style). Exact CARArchive
  payload-base resolution for every rendition remains
  backlog. `CGColor` and `getRed:green:blue:alpha:` read the
  stored components back.
- Result: the guest `Stremio.SceneDelegate`
  `scene:willConnectToSession:options:` IMP now executes its
  real body and creates a key window. Root-view-controller
  construction then routes through the guest's
  `CoreInitializationErrorViewController`, whose
  `init(nibName:bundle:)` is an unimplemented-initializer
  trap (`__swift_stdlib_reportUnimplementedInitializer`,
  strings verified in the binary), reached at call-site
  pc 0x100b65b5c. Native stops with the loud
  unsupported-import failure at the stub (0x100b93b4c);
  `blocks_compiled: 4993`, `callouts: 56845`,
  `instructions_weighted: 743828`, `fallback_count: 0`.
  The interpreter in GUI window-smoke mode reaches the
  identical endpoint with exactly 56,845 calls (last call
  `__swift_stdlib_reportUnimplementedInitializer` from
  0x100b65b5c, then the guest BRK), so backend parity holds
  at the new endpoint. Without the GUI HostWindow policy the
  interpreter still returns from modelled `UIApplicationMain`
  immediately (cycle-9 policy) and the guest exits `_exit(0)`
  after 56,429 calls.
- The first genuine guest frame is therefore not yet
  reached: the window exists but its root is the guest's
  core-initialization error view controller, so the next
  investigation is why core initialization fails upstream
  (a nil/error verdict inside the guest startup path) rather
  than window or pump mechanics. `__Unwind_RaiseException`
  remains an explicit loud failure.
- Gates: `cargo fmt --check`, `cargo clippy --all-targets
  -- -D warnings`, `cargo test` 96/96 (new
  `string_append_and_grow` regression), no new `unsafe`
  added this cycle (existing `// SAFETY:` audit unchanged),
  zero `todo!`/`unimplemented!`, all TEMP trap diagnostics
  stripped.

## Cycle 11 - tracing the core-initialization failure to its root causes

- Recovered the guest's actual error by trapping the catch
  block's `String.append` (inout self is in x20, not x8 - see
  below): `Core initialization failed with error: Other
  error: System language is required`. The embedded
  stremio-core version was identified from guest cargo
  checkout paths as v0.69.2 (commit `087dbe0...`, apple-
  upstream); `EnvError::Other` formats exactly that string.
- Root-cause chain for the language error: the Swift config
  (machine `arm64`, language `en-US`, OS 27.2.0 - all correct)
  was bridged to `NSData` correctly, but modelled
  `initWithData:` fell through to the generic init arm and
  produced an EMPTY `NSData`, so Rust deserialized an empty
  config and reported the language missing. Two modelled
  bugs compounded it: `class_name` never dereferenced the
  isa word (all instance class guards, including `NSData`
  length/bytes, were dead), and `initWithData:` had no arm
  at all. Both fixed; `initWithData:` now copies bytes+len.
- `_objc_msgSendSuper2` semantics fixed in both backends per
  Apple objc4 (`objc-msg-arm.s`): Super searches from
  super->class inclusive, Super2 starts at
  super->class->superclass. This was the proximate cause of
  the cycle-10 trap (the error VC's `super.init` found its
  own unimplemented-initializer IMP).
- `String.append` / `_StringGuts.grow` inout-self pointer is
  x20 (proven at guest call sites; cycle-10 used x8 and
  silently no-oped). Both backends corrected.
- CSINC semantics fixed in translator lowering and
  interpreter (ARM pseudocode: `cond ? Rn : Rm+1`); both had
  swapped operands (translator also dropped the increment).
  This corrupted Rust std `Timespec::new` validation once
  `clock_gettime` started succeeding.
- Modelled `__error` (persistent errno cell, `EINVAL` set on
  unknown clock ids) and `_strerror_r` (Darwin texts);
  `clock_gettime` accepts Darwin ids 0..=8 (guest std passes
  8); DMB/DSB/ISB decode as Hint in translator and
  interpreter; interpreter logical-shifted-register mask
  fixed (`0x1F00_0000`) so ROR/ASR forms execute.
- Result: the core-initialization error path is cleared -
  no `TRAPERR`, no ErrorVC construction. Execution proceeds
  through Rust core init into std thread machinery and ends
  at a guest memory fault in Thread-clone code (pc
  0x100b4cac0) where a struct field overwritten with a
  `tv_nsec` value is dereferenced as a pointer under modelled
  stack/TLS history. Native and interpreter agree exactly
  (56,723 calls, same fault pc, `fallback_count 0`). The
  first genuine guest frame is still pending; the next
  investigation is the modelled stack/TLS history divergence
  in std thread creation. `__Unwind_RaiseException` remains
  an explicit loud failure when reached.
- Gates: `cargo fmt --check`, `cargo clippy --all-targets
  -- -D warnings`, `cargo test` 101/101 (new barrier-decode,
  CSINC translator+interpreter, `initWithData:` copy, and
  clock-id regressions), no new `unsafe`, zero
  `todo!`/`unimplemented!`, all TEMP traps stripped.

## Cycle 12 - exact corruption trace at 0xb4cac0; clock enum; barrier distinction

- First corrupting write isolated by interpreter watchpoint:
  `str x8,[sp,#0x110]` at 0xb3e1ec stores the clone struct's
  `+0x60` qword (tv_nsec u32 in low half, padding bytes
  +0x64..+0x67 never written by the clone constructor -
  watchpoint-proven zero in modelled stack) into the source
  struct's `+0x50` field. The Thread-clone callee then
  dereferences `+0x50` as an Arc counter pointer under the
  RandomState-TLS-initialized branch (TLS descriptor
  0xf25120, init flag byte at block+0x10 legitimately 1;
  verified against dyld `threadLocalHelpers.s` and std
  `thread/local.rs` lazy-init semantics).
- Stack ownership verified: branch2 executes after frame
  teardown (sp = entry-0x60), so its `[sp+0xc0]` stores are
  the guest-intended in-place update of the builder struct
  (x23 == sp+0xc0 by construction). On iOS the padding slot
  contains UIKit-era stack leftovers forming a mapped
  heap-like address (benign increment, no fault); modelled
  stack slots above guest-main were never written (modelled
  lifecycle pushes no guest frames), so the formed address
  is the bare tv_nsec value and faults. This is a modelled
  stack-history divergence in uninitialized-padding reads;
  no fabricated fix was applied.
- Clock model corrected to Apple's exact `clockid_t` enum
  (Libc `sys/_time.h`): {0 REALTIME, 4 MONOTONIC_RAW,
  5 MONOTONIC_RAW_APPROX, 6 MONOTONIC, 8 UPTIME_RAW,
  9 UPTIME_RAW_APPROX, 12 PROCESS_CPUTIME_ID,
  16 THREAD_CPUTIME_ID}; other ids fail with EINVAL.
- DMB/DSB/ISB now decode as a distinct `Decoded::Barrier`
  (translator + interpreter), lowered as nop only under the
  current single-threaded execution model with the
  limitation documented for any future concurrent guest
  execution (ARM DDI0487).
- Gates: fmt/clippy clean, `cargo test` 101/101, no new
  `unsafe`, zero `todo!`/`unimplemented!`, TEMP traps
  stripped. Parity unchanged: 56,723 calls in both backends
  to the same fault pc 0x100b4cac0, `fallback_count 0`.
  Next: modelled UIKit stack-history fidelity for std
  thread creation, then the first genuine frame.

## Cycle 13 - AND-SP root cause (refutes cycle-12 hypothesis); permute; thread spawn probe

- Correction: the cycle-12 "UIKit stack-leftovers" hypothesis
  was wrong (a valid Arc pointer cannot depend on stack
  garbage). The actual corruption mechanism, found by
  auditing SP-adjusting instructions against the ARM spec:
  the guest prologue's `and sp, x9, #~0x7f` was discarded in
  BOTH backends - translator `LogicalImm` lowering used
  `sp_aware=false` and the interpreter used `set_reg_zr`
  unconditionally, so the 0x920-byte guest frame never
  allocated and callee locals overlapped the caller struct.
  Fixed per ARM pseudocode (verified for AND/ORR/EOR
  immediate): `Rn=31` is ZR in all forms; `Rd=31` is SP
  (zero-extended) for AND/ORR/EOR (opc 0,1,2) and ZR for
  ANDS. Regression tests in translator slice, interpreter,
  and decode suites. The 0xb4cac0 fault is cleared.
- Embedded Rust toolchain identified as
  nightly-aarch64-apple-darwin from guest std source paths;
  `Timespec::new` Apple compensation and `Nanoseconds`
  niche behaviour match current rust std sources consulted.
  ThreadInner clone layout/discriminants reconstructed from
  the disassembly and std thread sources.
- SIMD ZIP1/ZIP2/UZP1/UZP2/TRN1/TRN2 implemented generally
  (decode ordered ahead of the SIMD-copy EXT template,
  which otherwise captures size=0 permute encodings) in
  translator lowering and interpreter execution.
- Modelled `_posix_memalign` and GCD dispatch semaphores
  (create/signal/wait with documented single-threaded
  never-block deviation, mirroring Mach semaphore modelling).
- `pthread_attr_*` modelled as zero-initializing no-ops;
  `pthread_create` allocates a handle without running the
  start routine (documented pending mechanism). Both
  backends reach the std spawn trampoline
  (start 0x1006e4ca0); native then spins to the instruction
  budget awaiting spawned-thread work (callouts 56,785).
  Cooperative modelled threads (per-thread stacks/TLS with
  suspend/resume at modelled blocking points) is the next
  required mechanism toward the first genuine frame.
- Gates: fmt/clippy clean, `cargo test` 106/106, no new
  `unsafe`, zero `todo!`/`unimplemented!`, TEMP traps
  stripped, `fallback_count 0`.

## Cycle 14 - cooperative guest threading runtime (both backends); ADVVSIMDExpandImm + budget-gate loop fixes

- General guest threading runtime implemented in the loader
  (single source of truth shared by both backends):
  thread registry with handles, start routine/arg, detached
  flag, exit value; per-thread stacks carved below the 64MiB
  main reserve; per-thread TLS blocks keyed by
  (descriptor, handle); per-thread errno cells; mutex /
  condvar / join / dispatch-semaphore blocking state machines
  with ownership/token transfer on wake and deterministic
  rotation (main, then creation order).
- Engine scheduler: per-thread `ThreadCtx` snapshots of
  `GuestState` + callback stack + UI-launch state; quantum
  enforced through the existing per-block budget gate
  (`EXIT_BUDGET`, `THREAD_SLICE_INSTRS=100000`), blocking
  modelled calls suspend via `pending_block`, thread exit via
  a sentinel at address 0 with a `ThreadExit` completion.
- Interpreter scheduler mirrors the engine: per-thread
  `InterpCtx` snapshots (regs/vec/sp/pc/flags/host frames),
  quantum by executed-instruction delta in `run_trace`,
  blocking switches, `ThreadExit` frame completion,
  `TraceStop::Deadlock` for no-runnable-thread. Policy table
  grows 280 -> 286 implemented symbols (mutex/cond/join/
  self/equal/detach/exit wired to loader outcomes).
- New modelled imports in both backends: full
  `_pthread_mutex_*` / `_pthread_cond_*` (incl. timedwait),
  `_pthread_join`, `_pthread_detach`, `_pthread_self`,
  `_pthread_equal`, `_pthread_exit`, `_pthread_threadid_np`,
  `_pthread_setname_np`/`_pthread_getname_np`,
  `_dispatch_semaphore_*`, `_posix_memalign`,
  `__tlv_atexit` registration of TLS destructors (invocation
  at thread exit is the documented pending mechanism).
- Fix (found via hashbrown probe spin in std Thread-clone):
  AdvSIMDExpandImm was wrong in BOTH backends for
  cmode=1110/op=1 - that encoding is the per-bit-replicated
  64-bit MVNI form (each imm8 bit expands to a 0xFF byte),
  not an 8-bit lane; and MVNI inversion applies AFTER
  expansion within the element width. `movi v2.2d,#-1`
  (word 0x6f07e7e2) produced V2=0 instead of all-ones, so the
  hashbrown control-byte probe never saw an EMPTY group.
  Shared spec-exact `crate::isa::expand_simd_imm` now serves
  translator and interpreter.
- Fix (found via engine quantum integration test): the
  engine budget gate was bypassed by in-block loops. Label 0
  was marked after the gate, so a self-branch (or any loop
  header at block start) jumped straight to the first
  instruction and spun in host code forever, never reaching
  `EXIT_BUDGET` - latent since the gate was introduced.
  Label 0 now binds at the block entry (before the gate),
  and mid-block backward targets get their own gate that
  fallthrough jumps over (exit resumes at the header PC).
  Regression: `engine_self_branch_respects_budget`.
- Endpoint: both backends now actually run spawned threads.
  Native: 56,827 callouts, `fallback_count 0`, ends at the
  guest Rust panic `Cannot start a runtime from within a
  runtime` (tokio-1.52.1 multi_thread scheduler) raised on
  the main thread during core init ->
  `__Unwind_RaiseException` unsupported at pc 0x100b9399c
  (loud failure, as designed). Interpreter parity:
  56,831 calls / 1,176,285 instructions to the same panic
  (memory fault at 0x100b74c68 when the unmodelled unwind is
  attempted). The nested-`block_on` divergence (some modelled
  primitive returning Ready synchronously where real async
  IO would pend) is the next investigation; first genuine
  guest frame still pending.
- Tests: 113/113 pass (7 new: loader TLS/errno isolation,
  mutex block/wakeup, join+semaphore handoff, engine and
  interpreter spawned-thread-under-quantum integration,
  engine self-branch budget).
- Gates: fmt/clippy (`-D warnings`) clean, every `unsafe`
  carries `// SAFETY:`, zero `todo!`/`unimplemented!`, TEMP
  traps stripped, `fallback_count 0`.

## Cycle 15 - controlled architectural refactoring (behaviour-preserving decomposition)

Per `docs/MASTER_ARCHITECTURE_DIRECTIVE.md` §4/§5/§17-§18/§24 and the
owner's refactoring-before-compatibility instruction. Full audit:
`docs/architecture/module-inventory.md`; decision record:
`docs/decisions/ADR-0007-module-decomposition.md`. Architecture docs
`overview.md`/`dependency-graph.md` were stale (cycle-2 era) and are
updated; `docs/PROJECT_STATUS.md` source map updated.

- Audit findings: `loader.rs` 7,180 lines (loading+memory+ObjC+Swift
  metadata+UIKit+CG/CA+threading+libc), `cpu.rs` 5,455 (interpreter+
  dispatch+UI lifecycle+runloop+scheduler), `translator.rs` 4,330,
  `engine.rs` 2,337. `arm64/mod.rs` (decoder), `isa.rs`, `x86_64/mod.rs`,
  `window.rs` retained whole as cohesive cores (directive §5);
  `isa_tables.rs` (22,170) generated/exempt.
- Duplication register (documented, mitigated by loader-owned
  semantics, unification deferred as debt D1): modelled-import dispatch
  tables in interpreter `run_trace` and engine `handle_import`;
  scheduler snapshots per backend over the shared loader registry;
  UI-launch stage machines mirrored per backend. `cpu.rs`
  sign_extend/width_mask wrappers audited as 1-line delegations to
  `isa::` (retained intentionally).
- Experimental remnants kept and labelled: `LowerMode::Legacy` legacy
  translator API (tests/bench only), `window_stub` platform stub
  (ADR-0002), bounded guest-trace diagnostics (§23).
- Undocumented assumptions documented in the inventory: barrier-nop
  soundness under cooperative scheduling, 100k quantum/rotation,
  TLS-destructor pending mechanism, Mach semaphore non-blocking
  deviation, modelled stack layout, dispatch-semaphore timed-wait
  immediate-timeout semantics, `__Unwind_RaiseException` loud failure.
- Seven extraction commits (structural only, one subsystem each,
  public paths preserved via re-exports, visibility widened only to
  `pub(super)` where the parent calls in):
  1. `loader/threads.rs` (863 lines): registry types, errno/TLS,
     mutex/condvar/join, Mach+dispatch semaphores.
  2. `loader/objc.rs` (520): modelled `objc_msgSend` core.
  3. `cpu/ui_launch.rs` (368): interpreter UIKit launch lifecycle.
  4. `cpu/scheduler.rs` (102): interpreter thread scheduling.
  5-6. `translator/engine/scheduler.rs` + `ui_launch.rs`.
  7. `translator/ldst.rs` (362): load/store lowering helpers.
  Resulting sizes: loader.rs 5,842; cpu.rs 5,027; translator.rs 3,983;
  engine.rs ~1,980. Remaining >1,000-line files are justified cohesive
  cores or tracked debt (D2 Swift-metadata cluster, D3 FP/SIMD helper
  clusters, D6 deferred workspace split).
- Validation **after every extraction**: `cargo test --release`
  113/113 pass; Stremio native endpoint byte-identical statistics
  (outcome `__Unwind_RaiseException` pc 0x100b9399c, callouts 56,827,
  instructions_weighted 748,052, blocks_compiled 5,340,
  `fallback_count 0`) — no measurable performance regression.
  Linux: not executed in this Windows environment; preserved by
  construction (no cfg-boundary crossings, pure module moves) and
  recorded as owed validation (directive §15, debt D5). No Windows
  behaviour changed.
- Endpoint unchanged: guest tokio nested-runtime panic during core
  init (see Cycle 14 / PROJECT_STATUS §5). Roadmap resumes from the
  Tokio blocker next (evidence audit of synchronous modelled
  completions on the init path), as a *separate behavioural* cycle.
- Gates: fmt/clippy (`-D warnings`) clean, 113/113 tests, every
  `unsafe` with `// SAFETY:`, zero `todo!`/`unimplemented!`, TEMP
  traps absent, `fallback_count 0`.

## Cycle 16 - second structural pass: Swift/Foundation/UIKit/Darwin separation, FP/SIMD split, shared sync dispatch

Continued architectural cleanup (ADR-0007 steps 8-13 + explicit
imports + debt D1) before resuming compatibility expansion. No
behavioural changes; every step validated (113/113 tests + identical
Stremio endpoint statistics in both backends:
native callouts 56,827 / weighted 748,052 / fallback 0; interpreter
56,831 calls / 1,176,285 instructions / same fault pc). Performance
record: `docs/performance/cycle16-bench.md` (bench-native PASS;
native/interpreter 80.6x on the synthetic workload; endpoint counters
byte-identical before/after proves no regression). Linux: still not
executed in this Windows environment — preserved by construction
(pure moves, no cfg crossings), recorded as owed validation (D5).

- `loader/swift_meta.rs` (1,162 lines, debt D2 resolved): symbolic
  typeref decoding, metadata records/instantiation, value witnesses,
  witness tables, nominal naming + `String(describing:)`, relative
  pointers, native error boxes, allocation stamps,
  `swift_dynamic_cast_*`. Loader.rs 5,841 -> 4,777 at that step.
- `loader/uikit.rs`: UIScreen/UIDevice/traits, key-window bookkeeping,
  UIColor asset colours, `make_uifont`.
- `loader/foundation.rs`: Swift Data<->ObjC bridging, selector
  registration, modelled NSString, NSArray snapshots.
- `loader/darwin.rs`: CFRunLoop, CF timers/displaylinks, GCD queues,
  dyld image enumeration, mach/wall/media clocks, cxa guards, process
  env, os_log, sysctlbyname. Guest-memory ownership contract now
  documented (`guest_memory.rs` header + `darwin.rs`): `LoadedImage`
  solely owns `GuestMemory`; subsystems/backends borrow through it.
- `translator/fp.rs` + `translator/simd.rs` (debt D3 resolved):
  scalar FP helpers and Advanced SIMD lowering extracted;
  SIMD->FP dependency explicit (`super::fp::{...}`). translator.rs
  3,983 -> 2,245 lines (lowering core `translate_instr` retained).
- Explicit imports: all Cycle-15/16 submodules now use explicit
  `use super::{...}` lists (broad `use super::*` eliminated;
  unused-import fallout pruned). Ownership boundaries are visible
  at each file head.
- Debt D1 (partial): new `LoadedImage::modelled_sync_call` +
  `is_modelled_sync_symbol` in `loader/threads.rs` — single
  implementation of the 40-symbol synchronisation cluster used by
  both backends, replacing duplicated match arms in `run_trace` and
  `handle_import` (Blocked -> result 0 in-helper; suspension stays
  backend-driven). Stale "single-threaded engine invariant" comment
  removed. Found-and-deferred divergence (documented, not changed):
  `_pthread_attr_setdetachstate/getdetachstate` — interpreter no-ops
  (always joinable 0), engine stores/returns the modelled value;
  convergence is a behavioural fix for a later cycle. Remaining
  dispatch-table duplication tracked in `module-inventory.md` (D1/D7).
- Sizes after Cycle 16: loader.rs 3,864; cpu.rs 4,938; translator.rs
  2,245; engine.rs 1,916; swift_meta.rs 1,162; simd.rs 1,284;
  threads.rs 988; darwin.rs/fp.rs 515; objc.rs 520. Remaining >1,000
  files are justified cohesive cores (see inventory).
- Architecture docs updated (`overview.md` source map,
  `dependency-graph.md`, `module-inventory.md` D1-D7,
  `PROJECT_STATUS.md`); SPEC Phase-48.
- Endpoint unchanged: guest tokio nested-runtime panic during core
  init. Next: behavioural cycle resuming the Tokio blocker
  investigation (evidence gathered: outer `enter_runtime` on main,
  init future reaches nested `block_on` in its first poll without
  ever pending — see PROJECT_STATUS §6).
- Gates: fmt/clippy (`-D warnings`) clean, 113/113 tests, every
  `unsafe` with `// SAFETY:`, zero `todo!`/`unimplemented!`, TEMP
  traps absent, `fallback_count 0`.

## Cycle 17 - ownership pass: LoadedImage decomposed into state-owning components, graphics framework split, typed sync outcomes

Third structural pass (ADR-0007 steps 14-17 + typed outcomes),
focused on genuine subsystem ownership rather than file moves.
Every step validated: 113/113 tests, byte-identical Stremio endpoint
statistics in both backends (native 56,827 callouts / 748,052
weighted / fallback 0; interpreter 56,831 / 1,176,285, verified by
full GUI trace run at Cycle-16 values). Before/after benchmarks:
`docs/performance/cycle17-bench.md` (translation+publish 8.4us
unchanged; native 4.99e9 -> 4.85e9 instr/s and engine cold medians
within run-to-run noise; verification PASS throughout). Linux:
preserved by construction, execution still owed (D5).

- `ThreadState` (`loader/threads.rs`): 24 threading fields moved
  off flat `LoadedImage` into an owned component (registry,
  errno/TLS, mutex/condvar/join/semaphores, scheduler handoff).
- `GraphicsState` (`loader/graphics.rs`) + framework split:
  `core_graphics.rs` (CGColor/CGImage/CGContext),
  `quartz_core.rs` (CALayer tree, transactions, `flatten_nodes`),
  `core_text.rs` (CTFont/CTLine/attributed strings); CF data/string/
  dictionary methods to `darwin.rs`. Shared captured-geometry types
  (DrawOp/CgImage/CgContext/CaNode/FlatRect/FlatOp, affine helpers)
  live in `graphics.rs`.
- `SwiftState`, `ObjcState`, `FoundationState`, `UiState`,
  `DarwinState` components own their former flat fields; UIKit host
  facts (`has_scene_configurations`, scene delegate name, Assets.car)
  now behind accessors/setters in `loader::uikit` used by `main.rs`
  and both backends. `LoadedImage` retains image-loading state only
  (memory, binds, trampolines, dyld images, heap, profile) plus the
  seven components. Guest-memory ownership unchanged and explicit
  (sole owner `LoadedImage`, borrowed access).
- Framework selector dispatch extracted from central
  `objc_msg_send` into `foundation_msg_send` / `uikit_msg_send` /
  `quartz_msg_send` / `darwin_msg_send` in their owning modules
  (verbatim arm blocks, previous precedence preserved by composing
  handlers before the generic match); the centre keeps generic ObjC
  behaviour (alloc/init/retain/release/class, frame/bounds sret,
  init-prefix fallback). objc.rs: 520 -> 169 lines.
- Typed execution outcomes: `modelled_sync_call` returns
  `Option<SyncOutcome>` (`Completed(code)` | `Blocked`) instead of
  collapsing Blocked to magic 0; both backends map explicitly
  (interpreter still suspends via pending_block afterwards).
- Independence preserved: translator core (`translator.rs`, `fp.rs`,
  `simd.rs`, `ldst.rs`, `state.rs`) imports only `arm64`/`x86_64`
  (verified by grep — no loader/framework references); interpreter
  `step()` semantics untouched (reference backend).
- Semantic defects recorded separately in
  `docs/architecture/semantic-defects.md` (SD-1 rwlock no-ops,
  SD-2 timed-wait immediate expiry, SD-3 TLS destructor/block
  limits, SD-4 pthread attr detach divergence, SD-5 Mach semaphore
  waits, SD-6 barrier-nop caveat, SD-7 unmodelled unwind). No
  behavioural fix attempted in this structural cycle.
- Remaining-responsibility audit for `loader.rs` (2,942 lines:
  Mach-O loading proper, libc/libcpp words, class fabrication,
  stub resolution, DataStorage glue D8) and `cpu.rs` (4,960:
  interpreter core + run_trace dispatch) in `module-inventory.md`;
  architecture docs + dependency graph updated to actual ownership.
- Endpoint unchanged: guest tokio nested-runtime panic during core
  init. Next: behavioural cycle (Tokio blocker; SD-2/SD-4 are
  recorded suspects to revisit with evidence).
- Gates: fmt/clippy (`-D warnings`) clean, 113/113 tests, every
  `unsafe` with `// SAFETY:`, zero `todo!`/`unimplemented!`, TEMP
  traps absent, `fallback_count 0`.

## Cycle 18 - specification-driven ARM64 atomic correctness (CAS/CASP/exclusives)

Behavioural cycle correcting confirmed shared defects found by
independent review of `cfc5537`, against ARM DDI0487 pseudocode
(CAS, CASB, CASP, LDXP, LDAR/STLR pages consulted directly).
Correct semantics were given precedence over endpoint preservation;
the Stremio endpoint in fact did not move (see below).

- **CAS result register (both backends):** the loaded value was
  written to Rt; DDI0487 writes it to **Rs**, zero-extended to
  regsize (32 for 8/16/32-bit forms, 64 for 64-bit), Rt holding the
  desired value unchanged. Fixed in interpreter (`cpu.rs`) and
  translator (`translator.rs`, incl. register-cache bookkeeping:
  writeback now notes Rs residency). Decoder CAS classification no
  longer excludes Rs=31 (XZR is a valid compare register; writeback
  discarded). CASB/CASH (size 00/01) share the CAS path with
  1/2-byte compare/store and correctly masked operands.
- **Exclusive pair decoding:** size=2 now means 32-bit elements,
  size=3 means 64-bit elements (was inverted: 0->4). Sizes 00/01
  for pairs are reserved (decoder `Reserved`, interpreter
  unsupported). CASP classification corrected per spec
  (o2=0,o1=1,Rt2=11111, bit31=0, even Rs/Rt else UNDEF; Rt2!=11111
  with o2=1 is reserved) and implemented in both backends (was
  rejected/misclassified as pair-exclusive). o2=1,o1=0 recognised
  as the LDAR/STLR family (Rs=Rt2=11111 required): plain
  load/store with no reservation or status — the guest executes
  LDARB on the init path (word `0x08dffe88`), which initially
  misclassified as reserved and moved the endpoint to 54,779
  callouts until the LDAR/STLR classification was added; endpoint
  then restored byte-identically (below).
- **Exclusive monitor:** cooperative threading invalidated the old
  always-succeed assumption. Implemented per-thread reservations
  over a 128-byte granule: load-exclusive (incl. LDAXR/LDXP) sets
  the reservation; store-exclusive succeeds only on granule match
  (clearing it, no store + status 1 on failure); CLREX (new
  `Decoded::Clrex`, exact-word decode ahead of the barrier mask)
  clears it; any guest-thread switch clears all reservations
  (engine `save_ctx`/`load_ctx`, interpreter `save_ctx`/`load_ctx`)
  — an implementation-defined monitor policy permitted by DDI0487
  that also deterministically covers cross-thread interfering
  stores under cooperative scheduling. State lives in
  `GuestState.excl_reservation` (tagged granule|1) and the
  interpreter's per-thread snapshot.
- **Interpreter quantum defect found by the interference test:**
  the slice-expiry switch required `host_frames.is_empty()`, but
  spawned threads always carry their ThreadExit sentinel frame,
  so a spinning spawned thread could never be preempted. The gate
  now switches when every live frame is a ThreadExit completion
  (UiStage/DispatchOnce frames still block switching).
- **Tests (11 new, 124 total, all passing):** specification-derived,
  not parity-only — CAS32 success/failure (Rs writeback, Rt
  untouched, memory semantics), CASB byte compare + zero-extended
  writeback, CASP64 pair compare/store/writeback, LDXR/STXR success
  vs CLREX failure, LDXP/STXP 32- and 64-bit element sizes with
  zero-extension, deterministic cross-thread interference
  (flag-coordinated quantum switch + interfering store => STXR
  status 1 and no store) in both backends, and decoder
  classification/reserved-encoding tests. Pre-existing
  `exclusive_ldxr_stxr_refcount_loop` still passes under strict
  reservations.
- **Endpoint (honest report):** unchanged in both backends after
  the LDAR/STLR classification fix — native: unsupported
  `__Unwind_RaiseException` pc `0x100b9399c`, 56,827 callouts,
  748,052 weighted, `fallback_count 0`; interpreter (full GUI
  trace re-run): 56,831 calls / 1,176,285 instructions, memory
  fault pc `0x100b74c68`. (Mid-cycle, the corrected CASP/LDAR
  classification briefly moved the native endpoint to an
  undecodable word at 54,779 callouts until LDARB was classified
  correctly; final state is the byte-identical baseline.)
- **Recorded, not fixed (per instructions):** SD-8..SD-17 in
  `docs/architecture/semantic-defects.md` — Darwin ETIMEDOUT=60
  (code returns Linux 110; `strerror_r` table mixes Linux
  numbering), PTHREAD_CREATE_JOINABLE=1/DETACHED=2 constants,
  `pthread_attr_getdetachstate` u64-vs-int write, host-thread
  guest sleep, premature once-completion marking, CGRect/
  UIEdgeInsets HFA-vs-sret returns, fixed 64-byte TLS blocks +
  process-global pending Swift metadata, fixed guest heap with
  no-op free, unvalidated native memory-protection enforcement,
  deterministic CCRandomGenerateBytes PRNG.
- Gates: fmt/clippy (`-D warnings`) clean, 124/124 tests, zero
  fallback in all runs, no TEMP traps.

## Cycle 18.1 - corrective pass: CLREX CRm mask, CASP/LDXP size discrimination, CAS32 mask width

Focused corrections from the independent review of `d8e152d`
(architecture preserved, zero fallback, no unrelated work):

- **CLREX decoding:** both backends recognised only imm=0
  (`0xD503305F`). CLREX carries a CRm immediate in bits[11:8]
  (default 15 -> `0xD5033F5F`); decode now masks
  `(word & 0xFFFFF0FF) == 0xD503305F` in `arm64::decode` and the
  interpreter's step loop (checked before the barrier space,
  whose mask CLREX also matches). Decoder test covers all 16
  immediates; the engine CLREX-failure test now uses the default
  imm=15 encoding.
- **CASP vs LDXP classification:** size bits are now consulted
  before Rt2: with o1=1,o2=0 and size>=2 the encoding is
  LDXP/STXP even when Rt2=31 (XZR is a legal second register);
  CASP requires size<2 (bit31=0) with Rt2=11111. The Cycle-18
  "CASP bit31 set" test was itself wrong (that word is a legal
  LDXP pair) and is corrected to positive pair assertions in
  both sizes, plus reserved-encoding asserts for size<2 pairs.
  Interpreter raw decode mirrors the same discrimination.
- **x86-64 mask width (critical):** CAS32/CASP32 masking used
  `alu_imm(And, …, 0xFFFFFFFF, OpSize::Q)`; the encoder emits
  sign-extended imm32, i.e. an all-ones 64-bit mask that never
  clears the upper half — compare operands with garbage upper
  bits wrongly failed. Fixed to 32-bit ANDs (zero-extending)
  at both sites. Full `alu_imm` audit: remaining sites use
  representable or sign-intended immediates (granule masks
  -128/-2 via imm8, shift masks 63/31, `OpSize::D` sites in
  ldst/state helpers, positive imm32 masks); no silent
  truncation anywhere (encoder still emits `(imm as i32)` —
  callers now only pass fitting values).
- **Exclusive-monitor audit (documented, policy retained):**
  granule matching (128B, size-independent), per-thread slots
  with conservative switch-clearing (spec-permitted spurious
  failure; covers cross-thread interference deterministically),
  failed-STXR retention, CAS non-interaction, and unsupported
  cases (granule-straddling pairs, alignment faults,
  liveness under adversarial quanta) recorded in
  `semantic-defects.md` ("Exclusive-monitor policy" section).
- **Tests (4 new, 128 total):** CAS32 and CASP32 with garbage
  upper-32 bits in Rs/Rs+1 (engine), CAS32 mirror (interpreter),
  LDXP/STXP with Rt2=XZR; decoder classification suite updated.
  All assert architectural results (memory + result slots +
  status), with independently computed instruction words from
  the DDI0487 encoding diagrams — not backend parity alone.
- **Endpoint:** unchanged byte-identically (native 56,827
  callouts / 748,052 weighted / fallback 0 at pc `0x100b9399c`;
  interpreter 56,831 / 1,176,285 at pc `0x100b74c68`, the latter
  re-verified by full GUI trace run in Cycle 18). Post-cycle
  bench: native 5.31e9 instr/s synthetic, verification PASS.
- **Recorded for the integer pass (SD-18):** ADDS/SUBS immediate
  operand Rn=31 is read as ZR instead of SP when setting flags
  in both backends (translator.rs AddSubImm lowering,
  cpu.rs ADD/SUB immediate) — see `semantic-defects.md`.
- Gates: fmt/clippy (`-D warnings`) clean, 128/128 tests, zero
  fallback, no TEMP traps, no unrelated compatibility work.

## Cycle 19 - specification-driven integer ISA correctness audit

Per-family audit of every implemented integer family across
decoder, interpreter, translator and x86-64 encoder, against
DDI0487 pseudocode (consulted directly: ADDS immediate/extended,
CAS/CASB/CASP, LDXP, LDAR/STLR, CCMP/CCMN register+immediate,
MOVZ). Commits are per family. Final state: 144/144 tests,
`fallback_count 0`, endpoint unchanged in outcome (below).

| Family | Spec anchors | Defects found | Corrections |
|---|---|---|---|
| ADD/SUB imm + extended (SD-18) | ADDS imm/ext pseudocode: Rn=31 is SP in all forms | Rn read as ZR when flag-setting in both backends (imm + extended) | Always SP-aware Rn load (`ded15c1`); CMP-SP + ADDS-extended tests both backends |
| ADD/SUB shifted | No SP operand (Rn/Rd=31 are ZR); ROR reserved | Decoder accepted ROR; interpreter executed it | Decoder + interpreter now reject ROR for AddSub shifted; imm3>4 extended reserved in decoder |
| ADC/SBC/ADCS/SBCS | AddWithCarry semantics | **Entirely unimplemented** (loud unsupported) | Implemented in decoder (`AddSubCarry`, imm6!=0 reserved), translator (Consumer flag class — carry is an input, so pending flags materialise before the carry read; explicit CF setup via STC; SBC borrow = !C; `flags_pending=Some(sub)` for ARM-C capture), interpreter (i128-exact carry/overflow). Tests: carry-in consumption, ADCS carry-out to CSEL, SBC borrow both polarities (`a44f426`) |
| CCMP/CCMN | o2 bit10 must be 0; taken=compare, else imm4 NZCV | bit10 unvalidated (decoder + interpreter) | Reserved/unsupported added; taken/not-taken/imm paths tested both backends (`d3a7bf3`) |
| CSEL family | CSINC cond?Rn:Rm+1 etc. | None (test-encoding confusion only: synth op2=1 is CSINC) | Audit-clean; covered by new CSEL-consuming tests |
| Logical imm/shifted | decode_bit_masks validity; imm6<32 for W | Interpreter accepted imm6>=32 for W shifted forms (masked silently) | Interpreter guards added (`4eeffa2`); decoder already reserved them |
| MOVZ/MOVN/MOVK | XdOrXZR dest; hw<=1 for W | None | Audit-clean (MOVN 32-bit inversion + zero-extend verified; MOVK keep-mask correct) |
| SBFM/BFM/UBFM | N==sf, opc!=3, imm<datasize; sign-fill above field | Translator SBFM sign-fill shifted by datasize (x86 masks count to 0 -> all-ones fill) | Explicit zero mask at boundary + SBFIZ full-width test (`4eeffa2`) |
| EXTR | N==sf, imms<datasize | W-form imm0 leaked upper bits (both backends); interpreter pattern rejected all 32-bit EXTR | Zero-extend imm0 path both backends; interpreter pattern widened to decoder mask (`4eeffa2`) |
| Shifts (imm/var) | amount masked to width-1 (variable); imm via bitfield aliases | None | Audit-clean (translator ANDs count 63/31 then shift-by-CL; interpreter isa::shifted_operand masks identically) |
| DP1 RBIT/REV/CLZ/CLS | opcode/width reservations in decoder | None | Audit-clean; REV64/CLS boundary test added |
| Multiply / multiply-high | Ra=31 for SMULH/UMULH; wide forms | None | Audit-clean (translator mulhi via full mul -> RDX; isa smulh/umulh batch-verified vs i128) |
| Division | div-by-zero -> 0; INT_MIN/-1 wraps | Translator SDIV32 overflow path copied sign-extended 64-bit INT_MIN into W result | D-size mov (zero-extend) on overflow path; UDIV/SDIV guards + boundary tests both backends (`4eeffa2`) |
| Extensions / 32-bit writeback | W writes zero-extend | Covered by EXTR/SDIV fixes above | Existing SXTB/UXTB and width tests pass |
| NZCV / lazy flags | Producer/Consumer/Clobberer classes | ADC/SBC needed Consumer (carry input) — fixed with implementation | emit_cond_true all 16 conditions verified against isa::condition_holds semantics |

- **Interpreter quantum defect (found by the Cycle-18 interference
  test, fixed in Cycle 18):** spawned threads always carry a
  ThreadExit sentinel frame, so the old `host_frames.is_empty()`
  quantum gate meant a spinning spawned thread could never be
  preempted. The gate now switches when every live frame is a
  ThreadExit completion.
- **Endpoint (honest):** native same outcome/callouts/pc (56,827
  callouts, fallback 0, pc `0x100b9399c`); instructions_weighted
  reads 748,056 vs the long-standing 748,052 (+4, deterministic
  across repeated runs now — modelled wall-clock timers make the
  last few instructions load-sensitive; outcome unchanged).
  Interpreter:
  same stop (memory fault pc `0x100b74c68`, 56,831 calls) with
  instructions_executed 1,176,285 -> 1,176,353 (+68) — the
  quantum-gate fix lets spawned threads be preempted, slightly
  changing interleaving before the same endpoint. No other change.
- **Exclusive-monitor documentation corrected (per review):**
  `semantic-defects.md` no longer claims SCTLR_EL1.A=0 permits
  unaligned atomics, nor that retaining the reservation after a
  failed STXR is architecturally justified; both are recorded as
  implementation choices/limitations for the memory-model audit.
- **New tests:** 16 (128 -> 144), all specification-derived with
  independent expected values (boundary, overflow, carry,
  SP/ZR, nonzero upper bits), not parity-only.
- Gates: fmt/clippy (`-D warnings`) clean, 144/144 tests, zero
  fallback, Windows behaviour preserved; Linux preserved by
  construction (no platform code touched), execution still owed.

## Cycle 19.1 - corrective pass: EXTR order, REV32-64, logical-immediate validity, encoding validation

Focused fixes from the independent review of `4b2e688` (no unrelated
compatibility work; architecture and translator/interpreter
independence preserved):

- **EXTR operand order (`5eef7db`):** both backends extracted from
  the wrong concatenation direction. Correct DDI0487 operation is
  `(Rm >> lsb) | (Rn << (datasize-lsb))` with lsb=0 yielding Rm;
  inputs are masked to datasize first (W forms no longer leak
  upper X bits). The interpreter also rejected every 32-bit EXTR
  (pattern demanded N=1); widened to the decoder mask. New tests
  use distinct Rn/Rm at shifts 0/1/8/31 (W) and 1/63 (X) with
  garbage upper bits — the reviewer's example
  EXTR W3,W1,W2,#8 (W1=0x11223344, W2=0x55667788 -> 0x44556677
  class) is covered in both backends; the pre-existing translator
  test that encoded the reversed expectation is corrected.
- **REV32 64-bit form (`0318d5c`):** REV32 Xd,Xn is valid and
  reverses bytes within each 32-bit half independently. Decoder
  no longer rejects opcode 2 with sf=1; translator gained the
  sf=1 SWAR steps; `isa::dp1_source` gained the sf opcode-2 arm
  (swap at u32 width before widening/shifting — an initial
  precedence bug in the new arm was caught by the test).
  Reviewer example 0x0123456789ABCDEF -> 0x67452301EFCDAB89
  asserted in engine and interpreter.
- **Logical-immediate validity (`9ceb0b2`):** `decode_bit_masks`
  now rejects S == levels (all-ones element) per the DecodeBitMasks
  pseudocode, kept distinct from bitfield mask generation. The
  exhaustive isa batch test (all 16,384 N/immr/imms/datasize
  combinations) compares against an independent reference
  construction updated with the same spec rule. Two older Rd=31
  logical-immediate tests used imms=63 (the now-reserved all-ones
  encoding) while intending #~0x7f; corrected to imms=56, the
  valid encoding that actually produces that mask — so the SP
  writeback regression they guard is now genuinely exercised.
- **MOV-wide interpreter validation + extended fixed bits
  (`9ceb0b2`):** interpreter rejects hw>1 for sf=0 MOVZ/MOVN/MOVK
  (matching decoder); decoder and interpreter reject ADD/SUB
  extended encodings with bits[23:22] != 00 instead of executing
  them as extended ops. Tests assert decoder Reserved and
  interpreter UnsupportedInstruction outcomes.
- **Exclusive-monitor audit (documentation):** policy and
  unsupported cases are recorded in `semantic-defects.md`
  (granule matching, per-thread slots with conservative
  switch-clearing retained, failed-STXR retention as an
  unspecified implementation choice, CAS non-interaction,
  granule-straddling pairs, alignment faults unmodelled without
  any SCTLR_EL1.A=0 claim, liveness caveat) for the memory-model
  audit. No monitor behaviour changed in 19.1.
- **Endpoint (honest):** native outcome/callouts/pc unchanged
  (56,827 callouts, pc `0x100b9399c`, weighted 748,056,
  fallback 0); blocks_compiled 5,340 -> 5,341 (+1, deterministic
  across repeated runs — one additional compiled block on the
  path under the corrected classifications). Interpreter
  (full GUI trace re-run): same stop pc/calls
  (56,831 / fault `0x100b74c68`), instructions_executed
  1,176,353 (unchanged from Cycle 19). Bench: verification
  PASS, native 5.65e9 instr/s synthetic (noise band vs Cycle 19).
- **Recorded, not fixed:** remaining limitations stay in
  `semantic-defects.md` (SD-1..SD-17 minus resolved SD-18);
  no complete-integer-ISA-conformance claim is made. FP/SIMD
  work has not begun.
- Gates: fmt/clippy (`-D warnings`) clean, 149/149 tests, zero
  fallback, no TEMP traps.

## Cycle 20 - floating-point correctness: fused multiply-add, FPCR/FPSR state, SIMD lane aliasing

Specification-driven FP audit against DDI0487 (incl. C5.2.8 FPCR,
C5.2.10 FPSR, D23.3 system-move template) and the Intel SDM (VFMADD
encodings), in incremental per-family commits:

- **SABD/UABD/SABA/UABA (`19a122d`):** translator SABD saturated
  the difference (wrong: `|-128 - 127|` in i8 is 0xFF, not 127),
  UABD never subtracted, and the saturating-accumulate forms were
  missing. All four corrected in both backends (signed ordering via
  cmov + element-width subtract; saturating accumulate with
  max/min clamps), with saturation-boundary tests.
- **Genuinely fused FMA (`1841371`, `591e57f`):** the translator
  previously emitted separate mul + add/sub (double rounding) AND
  had the wrong sign forms for FMSUB/FNMADD/FNMSUB against the
  DDI0487 DP3 formulation (operand1 negated iff o1 != o0, addend
  negated iff o1). The interpreter's fused path used a
  result-negation formulation with the same sign errors. Now:
  hardware `VFMADD213SS/SD` (new VEX encoder in `x86_64/mod.rs`,
  opcode verified against the Intel SDM) when
  `std::is_x86_feature_detected!("fma")` — capability is detected,
  never silently assumed; otherwise a software single-rounding
  sequence (f32 via exact f64 pipeline; f64 via Dekker
  two-product/two-sum, see SD-23 for the documented fallback
  boundary). Vector FMLA/FMLS use the same per-lane fused helper
  (FMLS negates operand1). Distinguishing tests: `(1+2^-12)^2 -
  (1+2^-11)` fused = 2^-24 vs unfused 0 (scalar S, vector lane,
  interpreter), Dekker D case `(1+2^-28)^2 - (1+2^-27)` = 2^-56
  under the forced software path, FNMSUB sign case. One older
  translator test that encoded the wrong FNMSUB semantics was
  corrected to the specification value. Native
  `instructions_weighted` moved 748,056 -> 748,130 with the sign
  corrections (same outcome/callouts/pc/blocks/fallback).
- **FP architectural state (`fpcr`/`fpsr`):** `GuestState` gains
  `fpcr`/`fpsr` appended after `excl_reservation` (offsets stable;
  reset value modelled 0 — the manual leaves most fields UNKNOWN on
  warm reset). New `Decoded::FpSysReg` decodes MRS/MSR to FPCR/FPSR
  only (S3_3_C4_C4_0/1 in the D23.3 template, checked after
  Hint/CLREX/Barrier which share the prefix); every other
  system-register move remains a loud decode error. Writes mask to
  `isa::FPCR_WRITABLE_MASK` (0x07C8BF07) / `FPSR_WRITABLE_MASK`
  (0x0800009F): RES0 bits and the AArch64 RAZ/WI Stride/Len fields
  read as zero. The interpreter mirrors this with a raw-word arm
  (Rt=31 is XZR both directions) and per-thread snapshot fields in
  `InterpCtx`; the engine preserves the pair automatically via
  whole-`GuestState` `ThreadCtx` clones.
- **Translator MXCSR synchronisation:** the block prologue saves
  the host MXCSR (new slot in the XMM save area, grown 160 -> 176
  bytes; slots at +160 host save, +164 scratch) and programs MXCSR
  from the guest FPCR; label 0 (the entry_disp/chaining point)
  captures MXCSR flags into `state.fpsr` then re-syncs, so chained
  blocks and internal backward edges keep correct rounding and
  cumulative flags; both epilogues (legacy return and the engine's
  shared stub, via the folded `emit_xmm_restores`) merge flags and
  restore the host MXCSR — no guest rounding/flush state leaks
  into host Rust code between blocks. Mapping: RMode ->
  MXCSR.RC with the ARM->x86 bit permutation (RN00->00, RP01->10,
  RM10->01, RZ11->11), FZ -> FTZ, FZ|FIZ|AH -> DAZ, AH forces RN
  (alternate-handling model, C5.2.8). MSR to FPCR re-syncs
  immediately (capture first); MRS of FPSR merges first so
  same-block reads observe the block's own FP events. Interpreter
  FPSR accumulation covers IOC/DZC/OFC/IXC (incl. FRINTX) with
  trap-enable suppression of cumulative bits. Limitations are
  recorded as SD-19 (interpreter rounding/flush, DN in both
  backends), SD-20 (no FP traps; translator capture ignores
  trap-enable suppression), SD-21 (interpreter subset), SD-22
  (QC never set).
- **SIMD lane-aliasing audit (real defects found and fixed):**
  `lower_simd_permute` loaded/stored lane-by-lane directly in
  guest memory, so ZIP/UZP/TRN with Rd==Rn or Rd==Rm read
  already-overwritten source lanes (reproduced: ZIP1 Rd==Rn gave
  `[0,10,10,11,10,12,11,13]` instead of `[0,10,1,11,2,12,3,13]`).
  REV64/REV32/REV16 (misc) had the same flaw, as did the
  upper-half narrowing forms (SQXTN2 family) and FCVTN-Q, which
  write destination lanes ahead of unread source lanes. Fixes
  stage sources before any store: permute stages Rn/Rm into GPR
  pairs (R8/R9, R10/R11) with staged-lane extraction; REV stages
  Rn; narrowing stages Rn into R10/R11 (the clamp sub-arms use
  R8/Rcx); FCVTN stages D lanes in xmm8/xmm9 via `movsd_load`
  (the same SSE-load pattern as scalar FCVT). Audited-safe
  without change: EXT (already GPR-staged), DUP/INS element ops
  (host-register staged), per-lane three-same including
  MLA/MLS/SABA/UABA (own lane read before written), pairwise
  three-same and SADDLP/UADDLP (output lane i written only after
  source lanes 2i/2i+1 are consumed), horizontal reductions (all
  lanes read before the single store), FCVTL widening
  (consumption order). Long three-same (SADDL etc.) remains
  unimplemented in the translator and fails loudly rather than
  computing incorrectly. Regression tests cover Rd==Rn, Rd==Rm
  and Rd==Rn==Rm for permute, REV64/16 Rd==Rn, SQXTN2 Rd==Rn and
  FCVTN Rd==Rn.
- **FRINT/compare spot audits:** FRINTN ties-to-even verified in
  both backends (2.5 -> 2, 3.5 -> 4); interpreter FRINTX signals
  IXC where FRINTN does not. FCMP/FCCMP NaN yields unordered NZCV
  (0,0,1,1) + IOC; FMAXNM/FMINNM numeric-operand selection was
  already covered and re-verified.
- **Endpoint (honest):** native unchanged — outcome unsupported
  import `__Unwind_RaiseException` at pc `0x100b9399c`, callouts
  56,827, blocks_compiled 5,341, weighted 748,130, fallback 0.
  Interpreter (full GUI trace re-run): same stop (memory-fault
  `0x100b74c68`), same calls 56,831, instructions_executed
  1,165,345 (was 1,176,353 at Cycle 19.1; the delta comes from
  the Cycle-20 SABD/FMA value corrections altering FP results on
  the init path — the guest-visible stopping point is identical).
- Gates: fmt/clippy (`-D warnings`) clean, 165/165 tests
  (11 added: decoder sysreg encodings, interpreter masking/flag
  events incl. trap suppression, translator directed rounding
  RP-vs-RN + FPSR capture + FRINTN, engine entry/epilogue capture,
  MXCSR encoder bytes, 4 aliasing families), zero fallback.

## Cycle 20.1 - corrective pass: SABA/UABA wrapping, pairwise lanes, FPSR write semantics, FMAX/FMIN zeros, Dekker bounds

Focused fixes from the independent review of `9afc4cf` (no Tokio/
unwind or unrelated compatibility work; architecture preserved):

- **SABA/UABA wrapping (`c614f3a`):** accumulation is element-width
  wrapping arithmetic, not saturating (reviewer example: UABA
  acc=250, |20-10|=10 -> 4). Both backends' clamp logic removed;
  both test suites' saturating expectations corrected (with
  wrap-triggering accumulator lanes: SABA 100+255 -> 99, UABA
  250+28 -> 22). The same arms carried the defect-4 cache bug
  (below). SD-22 corrected: SABA/UABA removed from the
  QC-producing list (they never saturate).
- **GPR cache contamination (`c614f3a`):** the SABA/UABA arms
  called `ctx.cache.note_store(rd, ...)` with a VECTOR register
  number, fabricating GPR residency for Xn. Removed (those were
  the only two note_store sites in FP/SIMD lowering; audited:
  remaining note_store sites are all genuine GPR destinations).
  Regression test: SABA V0 followed by ADD X0,X0,X1 must read the
  real X0 (0x2A+7=0x31), with the wrapped vector lane checked too.
- **Pairwise lanes (`96d753f`):** FADDP/FMAXP/FMINP/FMAXNMP/
  FMINNMP vector forms (and integer ADDP/SMAXP/SMINP, same loop
  shape) iterated only half the destination lanes and switched
  source at the quarter point. Now every lane is produced
  (0..half from Rn pairs, half.. from Rm pairs), sources staged
  before stores (xmm8.. for FP lanes, GPR pairs for integer) so
  Rd==Rn/Rm aliasing is safe, and 64-bit forms zero the upper
  destination half. Reviewer example: FADDP.4S [1,2,3,4] +
  [10,20,30,40] = [3,7,30,70]. Scalar three-same FADDP in the
  generic path computed FABD |a-b|; split so variant 0 adds
  (FABD is variant 1). The separate scalar-pair encoding class
  (asisdpair) remains loud-unsupported in both backends
  (pre-existing; reviewed scope was the vector variants).
- **FPSR write semantics (`f19f966`):** MSR FPSR replaced
  `state.fpsr` but left accumulated hardware MXCSR flags live, so
  the next merge (MRS / label-0 capture / epilogue) resurrected
  cleared exceptions. MSR FPSR now re-syncs MXCSR set-only
  (flags cleared, no merge) after storing the masked value.
  Regression coverage: same-block (FDIV 1/0 -> DZC -> MSR XZR ->
  MRS 0 -> new FDIV accumulates again), chained-block,
  dispatcher-exit (epilogue merge), and guest-thread-switch
  (spawned thread stores MRS result 0 to its cell while main
  spins under quantum switching).
- **FMAX/FMIN signed zeros + NaN rules (`58af39a`):** direct SSE
  MAXSD/MINSD keep the destination zero sign, contradicting
  DDI0487 C3.8.9 (opposite-signed zeros -> +0 for max, -0 for
  min, order-independent). `emit_fp_maxmin` now classifies
  operand bits in GPRs: both-zero with differing signs forces
  the ARM zero; NaN selection implements the full rule (numeric
  forms return the numerical operand for a single quiet NaN but
  propagate quieted NaN for signaling/both-NaN; non-numeric
  forms propagate the first NaN quieted) instead of copying
  sNaN payloads unquieted. Interpreter `fp_max`/`fp_min`
  rewritten identically (previously returned a constant NaN for
  non-numeric and the other operand for signaling numeric
  cases). Raw-bit tests in both backends (scalar D/S both zero
  orders, sNaN/qNaN numeric + non-numeric, vector lane).
  AH=1 max/min selection remains AH=0 semantics (SD-19).
- **Encoder defect found via the NaN work (`58af39a`):** 8-bit
  `emit_rm` forms addressing SPL/BPL/SIL/DIL emitted no REX, so
  e.g. `setcc sil` encoded as `setcc dh` (legacy high-byte
  register). `emit_rm` now forces a bare REX for B-size
  reg/rm operands in regs 4..7; byte-exact unit tests added.
  This affected only the new NaN-flag code (all pre-existing
  setcc callers used Rax/Rcx, which encode correctly bare).
- **Dekker/software-FMA audit (this commit):** the f64 fallback
  guard admitted operands up to 1e300, but the Dekker splitter
  S*x overflows above 2^996 (~6.7e299) and the product itself
  overflows for e.g. 1e200*1e200 - both produced NaN/garbage
  instead of the unfused fallback; denormal multiplicands were
  also unguarded. Guards tightened: multiplicands finite with
  |op| in [1e-150, 1e150] or zero, addend finite |c| <= 1e300
  (inside: splitter <= 1e158, product <= 1e300, two-sum <=
  2e300, no denormal multiplicands). Boundary tests: huge
  product -> +inf via fallback, splitter-range -> plain finite
  product, huge*tiny -> ~0, denormal -> exact bits, in-bounds
  Dekker case unchanged. SD-23 rewritten: neither software path
  is universally correctly rounded (f32 pipeline is RN-only
  equivalent and can double-round under directed rounding;
  Dekker transformations assume RN; residual a_lo*b_lo
  underflow caveat in-bounds). No full FPCR-to-MXCSR equivalence
  is claimed (SD-19 amended for AH max/min).
- **FCVTN staging investigation (evidence, no invented cause):**
  Cycle 20 left one unexplained observation: a temporary
  GPR-staged FCVTN variant appeared to leave `cvtsd2ss` without
  effect while the `movsd_load` form worked. Cycle 20.1
  re-investigation: (1) capstone disassembly of the generated
  block for every variant showed correct encodings
  (`mov r10,[rbx+0x110]; mov rax,r10; cvtsd2ss xmm0,xmm0;
  mov [rbx+0x168],eax`); (2) guest-level probe (FMOV GP->D via
  FpConv, then scalar FCVT) converts GPR-loaded doubles
  correctly; (3) the plain `movsd_load` arm re-tested in
  isolation converts correctly (lane2 = 0x40400000) with lane3
  showing exactly the aliasing-predicted corruption (0x3F800002
  from the overwritten D1 low word). Conclusion: no encoder
  defect in any FCVTN variant and no harness defect reproduced;
  the earlier probe anomaly (which also involved a since-fixed
  test preset error in its first runs) could not be reproduced
  under controlled conditions and its cause remains
  undetermined. The shipped FCVTN keeps the xmm8/xmm9
  `movsd_load` staging (same pattern as scalar FCVT), verified
  by the aliasing regression test.
- **Endpoint (honest):** native unchanged - outcome unsupported
  import `__Unwind_RaiseException` at pc `0x100b9399c`, callouts
  56,827, blocks_compiled 5,341, weighted 748,130, fallback 0.
  Interpreter (full GUI trace re-run): same stop (memory-fault
  `0x100b74c68`), same calls 56,831, instructions_executed
  1,165,345 (identical to Cycle 20 final).
- Gates: fmt/clippy (`-D warnings`) clean, 176/176 tests
  (11 added across the five defects), zero fallback.

## Cycle 21 - memory architecture, memory management and atomic semantics

Baseline audit first (`docs/architecture/memory-baseline.md`, recorded
at `cde93fa` before any representation change: flat Vec span layout,
ownership/pointer-lifetime invariants, allocation paths, per-backend
access-enforcement matrix, bench/endpoint baselines). Subsystems
landed incrementally, endpoints revalidated after each:

- **Permission model (`f2db85b`):** per-4KiB-guest-page bitmap
  (R=1/W=2/X=4, host-page-independent) built at load completion:
  segment initprot bits, `__DATA_CONST` read-only after relocation
  (dyld post-relocation mprotect, previously unmodelled), heap and
  stack reserve RW, trampoline island RX, gaps unmapped. Interpreter
  enforces fetch-X, load-R, store-W over full footprints
  (cross-page and overflow safe, no partial writes on fault).
- **Translator enforcement (`b06d0ab`, SD-16 closed):** inline
  bitmap checks in every engine ld/st/pair/exclusive lowering
  (CAS needs R|W), no host callouts on the fast path; legacy blocks
  remain the documented unchecked test-harness contract. Caught a
  pre-existing test whose guest stored back into its RX `__TEXT`
  buffer (invalid under correct permissions) - moved to an RW heap
  buffer.
- **Backing/JIT lifetime (`a40ffd4`):** load-time `shrink_to_fit`
  makes the span Vec capacity-exact and post-freeze `ensure_end`
  panics loudly instead of reallocating stale host pointers -
  stability is structural, not conventional. Guest writes to
  executable pages mark a dirty range in translated stores; the
  dispatcher (loop-top and label-0 entry, covering chained slot
  edges) flushes the block cache before executing stale code.
  Residual limitation: a store followed by a forward intra-block
  branch to already-translated instructions in the same block
  executes stale code until block exit (documented at the check).
  Host JIT W^X (`exec_mem`) untouched.
- **Guest heap (`d4d45cc`, SD-15 closed):** reusable first-fit
  free-list allocator with splitting/coalescing over a dedicated
  12 MiB arena; internal runtime allocations keep the separate
  4 MiB bump region (structural separation - guest free of internal
  pointers is ignored safely). calloc overflow-checked, realloc
  shrink-in-place/grow-by-move with failure preservation,
  16-byte alignment, header-tracked `malloc_size`, exhaustion ->
  NULL (fixed-arena capacity policy; no span growth). Found and
  fixed en route: free-list successor reads used word0 (size)
  instead of word1 (next) for block links - truncated alloc walks
  and left dead blocks linked after coalescing (Stremio endpoint
  regressed to callout 49369, restored to bit-identical counters
  after the uniform-layout fix). Deterministic 4000-op shadow-model
  stress + targeted coalesce/unlink regression.
- **Thread stacks (`e06609d`):** 4 KiB permission-cleared guard
  page below every spawned thread stack and below the main stack;
  overflow faults in both backends at the exact pc instead of
  corrupting neighbours. 16-byte top alignment retained.
- **Atomics/memory model (`6299524`):** against DDI0487 B2.12/C6.2 -
  any store-exclusive attempt while reserved transitions the local
  monitor to Open (Cycle-18 retain-on-failure was spec-wrong);
  MonitorsPass is range-cover over the 128-byte granule (in the
  DDI0487 4-2048B granule range); load-exclusive/CAS/LDAR/STLR
  require natural alignment (fault otherwise), store-exclusive
  faults only when the monitors pass (chosen latitude, status 1
  otherwise); pair stores pre-validate full footprints (no partial
  pair writes on fault). Context-switch clearing documented as
  B2.12.4 exception-return semantics; forward-progress argument
  (B2.12.5 + quantum rotation) recorded. SD-6 rewritten with the
  precise cooperative-model statement (single active observer =>
  nop barriers sound; prerequisites for any future parallel
  execution listed). No parallel guest execution introduced.
- **Darwin memory APIs (`205a47d`):** `_mmap`/`_munmap`/`_mprotect`/
  `_vm_allocate`/`_vm_deallocate`/`_vm_protect` over a 64 MiB guest
  VA window carved at the stack-reserve bottom (thread stacks now
  carve above `stack_limit`): first-fit VA allocation over the
  bitmap, zero-filled pages, MAP_FIXED/hint handling, ENOMEM/
  EINVAL/ENODEV contract, Mach kern returns with page-rounded
  size out-params. File-backed mappings remain loud ENODEV.
  (None are reached on the Stremio path to the current endpoint.)
- **Endpoint (honest):** identical to Cycle 20 final in both
  backends - native outcome `__Unwind_RaiseException` at
  `0x100b9399c`, callouts 56,827, blocks 5,341, weighted 748,130,
  fallback 0; interpreter memory-fault `0x100b74c68`, calls 56,831,
  executed 1,165,345.
- **Performance (raw, same machine; baseline in memory-baseline.md):**
  bench-native verification PASS; reference interpreter synthetic
  53.4M -> 41.4M instr/s (-22%, the interpreter now pays fetch-X and
  per-access bitmap checks); engine matrix warm medians comparable
  (random-memory 0.5->0.6us, indirect-branch 0.7->0.8us,
  call-return 4.4->4.8us) except sequential-memory (0.4us -> 176us):
  that harness stores back into its own code page every iteration,
  correctly triggering a full block-cache flush per store since
  Cycle 21 - a harness artefact (real guest code does not store to
  its text page), not a workload regression. Native Stremio wall
  1.12s -> 1.34s (+20%: inline perm checks + label-0 dirty check
  per block entry); weighted instruction count unchanged.
  Peak RSS not separately instrumented this cycle (span is
  preallocated zero pages; bitmap adds ~0.5 MiB host-side).
- Gates: fmt/clippy (`-D warnings`) clean, 191/191 tests
  (15 added: bitmap units, interpreter/engine perm faults, SMC
  invalidation, backing stability, heap basic+stress+coalesce,
  stack guards both backends, atomic alignment/clearing both
  backends, mmap window semantics), zero fallback.

## Cycle 21.1 - corrective pass on the Cycle-21 Darwin memory APIs

Independent review of the as-committed Cycle-21 shims found the
Mach VM surface spec-wrong in several load-bearing ways. All
corrections below are behaviour changes to guest-visible semantics;
endpoints revalidated after each step (see below).

- **Mach VM ABI (`743e754`):** `_vm_allocate` is
  `(task, addr*, size, flags)` with size BY VALUE. As committed it
  read the size through a pointer and wrote the rounded size back
  through X2 - any real guest calling it corrupted state. Corrected
  in both backend dispatchers with true in/out semantics:
  `VM_FLAGS_ANYWHERE` (0x0001) first-fits anywhere in the window;
  fixed (flags without it) allocates exactly at the hint
  (guest-page rounded down; `VM_FLAGS_OVERWRITE` 0x4000 replaces,
  otherwise KERN_NO_SPACE); the allocated VA is written through
  `addr*` only (size 0 writes 0 there and returns
  KERN_INVALID_ARGUMENT, matching XNU's `*address = 0`). Task
  arguments are validated against a new modelled `_mach_task_self`
  token (`SIM_TASK_TOKEN`; 0 also accepted as self), else
  KERN_INVALID_TASK (16). Audited `_vm_deallocate` and `_vm_protect`
  independently (previously both funnelled into the POSIX cores):
  `vm_protect` honours `set_maximum` (sets the max vector and
  clamps current protections to it) and otherwise requires the new
  protection to be a subset of every page's maximum, failing with
  KERN_PROTECTION_FAILURE and changing nothing; size 0 succeeds
  for both (XNU sanitizer semantics). Default protection for fresh
  `vm_allocate`/`mmap` entries is modelled RWX with max RWX.
- **Mach error constants:** named XNU codes verified against
  `references/05-darwin-xnu/xnu/osfmk/mach/kern_return.h` -
  KERN_SUCCESS 0, KERN_INVALID_ADDRESS 1, KERN_PROTECTION_FAILURE
  2, KERN_NO_SPACE 3, KERN_INVALID_ARGUMENT 4, KERN_INVALID_TASK
  16. The Cycle-21 core returned 2 for invalid-argument and 4 for
  no-space (both wrong, guest-visible). POSIX shims
  (`mmap`/`munmap`/`mprotect`) keep errno (EINVAL 22, ENOMEM 12,
  ENODEV 19); the two namespaces are now cleanly separated in the
  cores (`munmap_range`->errno vs `vm_deallocate_range`->kern over
  one `unmap_core`).
- **Mapping state vs permissions:** the bitmap byte gained a
  `PROT_MAPPED` bit distinct from R/W/X, plus a parallel
  max-protection bitmap seeded from Mach-O `maxprot` (newly parsed
  in `macho.rs`). As committed, a PROT_NONE mapping was
  indistinguishable from an unmapped hole and could be silently
  reallocated; `mmap_alloc` now scans for unmapped pages only.
  `mprotect`/`vm_protect` validate every page is mapped BEFORE
  mutating (they cannot create mappings in holes). Stack guard
  pages now clear mapped+max as well as RWX (a test caught them
  left mapped-only). Guard/reserved regions and the
  window-exterior remain non-allocatable (window confinement kept).
- **Complete-footprint helpers:** `read_u32`/`read_u64`/
  `read_bytes` previously checked only the start page (via
  `offset()`); all now check the full `[va, va+len)` footprint.
  `read_cstring` is page-aware and stops (None) at the first
  inaccessible page instead of scanning across it (4096-byte cap
  preserved; unterminated-string-at-guard test). All
  `mmap`/`munmap`/`mprotect`/`vm_*` arithmetic (`pages*PAGE`,
  `addr+span`, range ends) uses checked operations - overflow
  lengths/addresses produce defined guest errors (EINVAL/ENOMEM/
  KERN_INVALID_ARGUMENT), never host panics or wraps; failed
  cross-page writes leave memory untouched (tested).
- **Bug found by the new tests:** `mmap_alloc` reset its candidate
  run start on every guest-page-aligned page, so allocations
  longer than one guest page could never fit. Fixed to only start
  a run when none is active.
- **Dynamic exec permissions / JIT coherence:** the engine fetch
  gate no longer consults the static load-time `exec_ranges`:
  `in_exec_range` checks the CURRENT bitmap X bit whenever the
  bitmap is built (legacy list remains only as the no-bitmap
  fallback and for `dladdr` reporting). Instruction fetch in both
  backends goes through new `read_u32_exec` (requires X, not R -
  executable-only pages fetch correctly, data reads still need
  R). Removing X (`mprotect`/`vm_protect`/`munmap`/`vm_deallocate`/
  MAP_FIXED) sets `GuestMemory::code_dirty` (in `set_range_prot`
  X-clear) and host-path writes to executable pages set it too
  (`note_host_code_write` in `write_bytes`/`write_u64`); the engine
  dispatcher consumes it at loop-top and flushes the arena, so no
  stale block executes after X removal or host patching. Adding X
  makes pages executable immediately (blocks compile on demand).
  Translated-store dirty marking now checks X on BOTH the first
  and last touched pages (was first only). Host JIT W^X
  (`x86_64/exec_mem.rs`) untouched. Residual limitation, unchanged
  and documented at the label-0 check: a translated store followed
  by a forward intra-block branch to already-translated code in
  the same block executes stale until block exit (bounded by one
  block). Host/import paths exit to the dispatcher, so they are
  covered.
- **mmap contract + guest page size:** flags are validated
  (unknown bits -> EINVAL; MAP_SHARED|MAP_PRIVATE both set ->
  EINVAL; only the known Darwin set accepted); file-backed
  requests (fd != -1 without MAP_ANON) stay loud ENODEV; a
  misaligned hint is now rounded DOWN (Darwin semantics) instead
  of EINVAL. `DeviceProfile` gained `page_size` (16384, A17+
  iPhones) as the single source of guest-visible page size: the
  loader seeds `GuestMemory::guest_page` from the profile, all
  API rounding/alignment (`mmap` len/hint, `munmap`/`mprotect`/
  `vm_*` alignment, `vm_allocate` rounding) uses it over the finer
  4 KiB bitmap, and `_getpagesize` (was hard-coded 4096), new
  `_sysconf(_SC_PAGESIZE)` and `_host_page_size(task, *size)`
  shims report it. Policy list 295 -> 298 symbols. (Verified by
  grep: no other page-size reporting APIs were shimmed.)
- **Capacities (documented, not redesigned):** fixed guest-visible
  capacities are now stated in `semantic-defects.md` (SD-15
  residual): 12 MiB guest malloc arena, 4 MiB internal bump, 16 MiB
  heap window total, 64 MiB mmap/vm window, 256 MiB stack reserve.
  SD-15 is resolved for reuse, NOT general growth. Exhaustion:
  guest malloc -> NULL, mmap -> ENOMEM, vm_allocate ->
  KERN_NO_SPACE, internal bump -> NULL/`None`. No
  backing-allocator redesign this pass.
- **Performance (`56b3613`):** the bench "sequential-memory"
  workload stored back into its own executable page, so its
  post-Cycle-21 176.1us warm median measured flush-per-store, not
  memory throughput. Split into (a) `sequential-data` on a
  separate RW stack buffer - warm median 0.4-0.8us over 3 trials
  (vs 0.6us random-memory warm, comparable; the 0.4us pre-Cycle-21
  figure is restored as a memory-path number, not a flush number)
  - and (b) `smc-invalidate`, genuine self-modifying code
  (32-bit patch store over the next target instruction each
  iteration; 201 block compiles per 100-iteration run - the bench
  stats line shows 402 cumulative over cold+warm - because every
  iteration correctly flushes + recompiles; cold/warm ~17-22ms,
  x0=500 asserted in bench and in the new
  `engine_smc_patch_cycle21_1` test - a 64-bit patch store was
  caught zeroing the following instruction word and corrected to
  a 32-bit store). Allocator throughput added:
  malloc64+touch+free median 6.1-7.3ms per 100k ops
  (~14-16M ops/s), calloc zeroing/realloc preservation verified
  in-bench. Cold medians (block-compile costs) are in the
  bench-native report (multiblock ~300us, seq-data ~120-170us).
  Stremio wall: native median 1.28s over 5 runs (1.22-1.38s;
  Cycle 21: 1.34s, pre-C21: 1.12s - within run noise of Cycle 21),
  interpreter 0.84s single run. Sampled peak working set (10ms
  polling): native ~510MB, interpreter ~528MB. Interpreter
  synthetic throughput 48.9-53.3M instr/s, speedup 77-90x over 3
  trials (single-trial variance is high on this host; no
  correctness checks were weakened for perf).
- **Endpoints (verified live at this HEAD, both backends):**
  unchanged from the Cycle-22 WIP checkpoint - native guest
  `_exit(134)`, callouts 56,831, blocks_compiled 5,365, weighted
  748,318, fallback 0 (Cycle-21.1 changes did not move the guest
  path; the shims under repair are not reached before the
  endpoint); interpreter `exit` 134, calls 56,831,
  instructions_executed 1,165,344. The guest tokio panic still
  terminates via the checkpointed host unwinder; whether the
  panic itself is legitimate guest behaviour or an
  emulator-defect symptom remains the open Cycle-22 question.
- Gates: fmt/clippy (`-D warnings`) clean, 200/200 tests
  (9 added: mmap/vm core semantics incl. PROT_NONE reservation,
  overflow args and 16KiB alignment; footprint/cstring helpers;
  `_vm_allocate` ABI through real dispatch in BOTH backends;
  dynamic-exec X add/remove both backends; host-write-to-X
  invalidation; SMC patch), zero `todo!`/`unimplemented!`, zero
  TEMP traps, fallback_count 0.

## Cycle 22 - DWARF unwinding validated (checkpoint bugs found and fixed)

Resumed from the `8bab779` checkpoint after the Cycle-21.1 review
conditions (max-protection enforcement in `mprotect`/`vm_protect`
per XNU `vm_map_protect` first pass; `vm_allocate` out-pointer
pre-validation with rollback; SD-24 mmap limitations) landed as
`43791a4`. The checkpointed unwinder had never been regression
tested, and `exit(134)` alone was not evidence of correct
unwinding - the new suites below proved that warning apt by
finding three checkpoint defects before any Stremio conclusion
was drawn:

- **Indirect decoding dropped:** `read_encoded` masked the
  encoding byte with `0x70` and then tested the indirect bit on
  the masked value, so `DW_EH_PE_indirect` (0x80) was never set:
  personality pointers resolved to the GOT slot address itself,
  classified Guest, and every frame stayed transparent. Fixed to
  test the raw encoding byte.
- **Phantom LSDA:** FDE augmentation parsing decoded an LSDA
  pointer even when the augmentation length was 0, interpreting
  CFI bytes as an LSDA address for LSDA-less frames. Fixed to
  decode only when `auglen > 0`.
- **CIE_pointer conventions:** Mach-O stores the positive
  backward distance (field − CIE; verified byte-for-byte on the
  shipped binary: FDE at offset 20 carries CIE_pointer 24 to the
  CIE at 0), DWARF signed form stores the negative. The parser
  now accepts whichever resolves to a known CIE; the fixture
  builder emits the Mach-O form. With these fixes the real sample
  indexes **9,105 FDEs / 208 CIEs** (asserted in
  `real_stremio_eh_frame_indexes_thousands_of_fdes`), matching the
  pre-checkpoint zword counts.
- **Native typed catches (exact-match subset):** previously typed
  catches never matched any exception. Native (`CLNGC++` class)
  exceptions now match a typed catch by typeinfo object identity
  or by `std::type_info` name equality, reading the thrown type
  from the corpus-pinned LP64 `__cxa_exception` layout
  (`cxa_exception.h`: header at +96, `exceptionType` at +16, i.e.
  `exc-80`; name pointer at typeinfo+8). Derived-to-base
  `can_catch`, pointer adjustments and native exception-spec
  lists remain unsupported (SD-25).
- **Synthetic regression suites (16 tests):** a builder
  (`loader::unwind::synthetic`) emits a `zPLR` CIE (0x9B indirect
  pcrel-sdata4 personality via GOT slot, 0x1B LSDA/FDE encodings),
  three fp-based frames (thrower / cleanup / handler) with preset
  stack, guest landing-pad code and LSDA callsite/action/type
  tables. Loader-level tests assert CFI stepping (offset and
  `DW_CFA_expression` x19 restore), phase-1 `private_2` handler-SP
  recording, cleanup-pad installation (x0/x1/x19/SP/x29/x30),
  `_Unwind_Resume` continuation to the handler pad, catch-all,
  typed match by name and by identity, typed mismatch and foreign
  typed (END_OF_STACK with registers untouched and no pad run),
  foreign exception-spec stop (ttype −1), guest/missing
  personality transparency, forced-unwind FatalAbort, and
  unknown-PC END_OF_STACK. Both backends additionally EXECUTE the
  fixtures end-to-end: cleanup pad records ttype/x19/exc and a
  sequence counter proves cleanup-before-handler ordering in the
  engine and the interpreter; typed mismatch is observed in guest
  code as `URC_END_OF_STACK` at the thrower.
- **Endpoints (honest):** counters are bit-identical to the
  checkpoint in both backends (native `_exit(134)` 56,831
  callouts / 5,365 blocks / 748,318 weighted / fallback 0;
  interpreter exit 134, 56,831 calls, 1,165,344 executed) - now
  with a precise interpretation: the guest `_write` ×3 + `_abort`
  imports still execute AFTER `_Unwind_RaiseException` returns,
  proving the search genuinely exhausts (END_OF_STACK returned to
  the guest, which aborts itself) rather than terminating via the
  FatalAbort path. No modeled handler is found on this stack
  because the guest-defined Rust personality frames are
  transparent (SD-25). Whether the tokio panic itself is
  legitimate guest behaviour or an emulator-defect symptom is
  still **undetermined** - per review sequencing, Darwin
  threading/synchronization/TLS correctness comes next, before
  attempting to resolve it. No panic suppression, no fabricated
  success.
- Gates: fmt/clippy (`-D warnings`) clean, 217/217 tests
  (16 unwinder tests + 1 mprotect-max test over the 200-test
  Cycle-21.1 baseline; `test_install_trampoline` now allocates
  distinct 16-byte slots for multi-trampoline fixtures), zero
  fallback. Supported/unsupported mechanism scope is recorded
  precisely in SD-25 and the `unwind.rs` module doc.

## Cycle 23 - independent conformance infrastructure + critical ISA/host-safety corrections

Inputs: the independent audit bundle (135-file manifest verified
locally 135/135), `findings.csv` (122 entries reconciled to
`c26e9cf`) and `RECONCILIATION.md`, integrated as permanent
development-only fixtures under `app/tests/conformance/` with
provenance (`PROVENANCE.md`: oracle sources, seeds
`random.seed(7)` word sample + xorshift64 `0x123456789ABCDEF1`
differential schedule, LLVM 18.1.3 classification; `results/` and
raw LLVM I/O excluded as regenerable).

- **Phase A (`aa58b29`):** permanent `#[cfg(test)]` runners
  adapted from the audit probes: golden cases through interpreter,
  legacy translator and engine against the independent Python
  reference model (interpreter parity is never the oracle);
  197-record divergence replay parity tracker; 25 shim cases;
  decoder-validity over 34,033 unallocated words; driver-tracked
  INT-02 corpus test; subprocess-isolated crash probes
  (`run_crashes.py`). Known failures are tracked BY FINDING ID in
  `expected_failures.json` - runners fail on BOTH unexpected
  failures and unexpected passes, so nothing is silently skipped.
  Baseline reproduced exactly before production changes (golden
  passes: translator 1/18, interpreter 3/18, engine 1/18; divergences
  193 DIFF + 4 PANIC; decoder accepts 2,257/34,033; interpreter
  executes 1,256/34,033; crash driver: erase panic, printf abort,
  legacy 9/9 access violations). QA-04's Win64-invalid RSI/RDI
  preservation test rewritten onto R12/R13 (callee-saved on both
  ABIs; RSI/RDI are SysV argument registers and Win64-volatile,
  untestable at a call boundary; RBX is LLVM-reserved for asm).
  NEW-01: the real-sample unwinder test now skips explicitly with
  a message when Git-LFS objects are not pulled.
- **Phase B (`3034528`, `800ee65`, `b4ed454`):**
  - ISA-01: modified-immediate guard tightened to the full
    template (bits23:19=0, bit10=1); shift-by-immediate and
    by-indexed-element encodings are no longer executed as
    MOVI/MVNI. New `SimdShiftImm` (right group, SRI/SLI, SHL,
    saturating SQSHL/UQSHL/SQSHLU, narrowing SHRN family, long
    SSHLL/USHLL, scalar+vector) and `SimdByElem` (integer
    MUL/MLA/MLS/long/SQDMULH family, FP FMUL/FMULX/FMLA/FMLS S/D)
    implemented in decoder, translator and interpreter;
    unsupported sub-forms stop explicitly.
  - ISA-02/03/04: `AdvSIMDExpandImm` rewritten to the spec table
    (MSL `(imm8<<8)|0xFF` / `(imm8<<16)|0xFFFF`; 16-bit ORR/BIC
    element widths), MVNI inversion moved to callers, ORR/BIC
    immediate now read-modify-write the destination (was
    overwrite); interpreter modimm `op` read from bit29 (was 23).
  - ISA-05: Q=0 destination upper-half zeroing fixed at integer
    three-same, FP compare, FP three-same and five FP-misc tails.
  - ISA-06: INS (element) source is the Rn field, not the imm5
    field the decoder copied into `rm` (silent no-op for byte
    lanes).
  - ISA-07: `half_to_f64` subnormal exponent corrected
    (1023+e-14; was exactly 2x low); `f64_to_half` shift computed
    in i32 (was `43 - e as u32` wrap: debug panic, release
    accidentally correct - QA-07 divergence closed in both
    profiles). Translator/engine still reject `fcvt s,h` (G18)
    explicitly as unsupported (ISA-09).
  - INT-03: shift-by-register amount is the signed low byte of
    the shift lane in both backends (translator byte load;
    interpreter i8 lane clamped to +-127, eliminating the
    shift-by-128 host panic).
  - Latent bugs found en route: `load_staged_lane` AND-mask
    imm32 sign-extension (0xFFFFFFFF no-op leaked hi-pair bits);
    long shift forms are dest-128 with Q selecting the source
    half; two pre-existing tests used spec-invalid MOVI words
    (bit10=0) accepted only by the old loose guard.
- **Phase C (`8c7ada4`, `fed0280`, `11e4620`):**
  - MEM-05: guest malloc/realloc size arithmetic checked
    (overflow -> NULL, original preserved; was debug panic /
    release bogus small allocation).
  - LIBC-04: `erase(pos, npos)` saturating end computation
    (was host panic in both profiles).
  - LIBC-03: sscanf length modifiers hh/h/(none)/l/ll store
    1/2/4/8 bytes (was 8 bytes for any modifier - `%hd`
    corrupted 6 bytes past the destination).
  - LIBC-02: printf width/precision clamped (1 MiB field cap,
    4096 float precision - core::fmt itself panics above its
    bound) so hostile guest formats cannot abort the host.
  - JIT-01: legacy `TranslatedBlock::execute` is now
    `pub unsafe fn` with the caller contract spelled out; all
    four in-tree call sites audited with SAFETY comments. The
    9 audit crash words remain subprocess unsafe-contract
    demonstrations (driver-classified), not safe-API reachable.
- **Audit corpus after fixes (reported separately by class):**
  golden fixed cases: G01-G17 pass in every applicable backend
  (G18 interpreter passes; translator/engine explicitly
  unsupported). Remaining golden failure: none applicable.
  Decoder: unallocated accepted 2,257 -> 2,050 (derived baseline
  file; audit TSV untouched). Interpreter unallocated executed:
  1,256 -> 879 (driver-tracked). Divergences replay: 197 -> 83
  keys (114 resolved, 0 added; interp panics eliminated).
  Shim failures remaining (out of Cycle-23 scope, tracked):
  LIBC-01 printf divergences (5), LIBC-06 strerror (5),
  MEM-08 posix_memalign semantics (2), LIBC-08 utf8 repair (1),
  MEM-04 out-of-window hint (1). Host crashes: loader classes
  all PASS gracefully (driver); legacy-block words SIGSEGV only
  under the documented unsafe contract.
- **Endpoints (honest):** native `guest _exit(134)` with callouts
  56,831 -> 56,832, weighted 748,318 -> 748,347, blocks 5,365,
  fallback 0; interpreter exit 134, calls 56,832, executed
  1,165,406. Both backends moved identically (+1 callout) as
  corrected semantics execute previously misdecoded instructions
  on the init path; same stop, not a restored bug.
- **Verification:** 231 tests pass in release AND debug profiles
  (+1 driver-tracked ignored INT-02 corpus, run green via
  driver); fmt/clippy (`-D warnings`) clean; zero fallback.
  Linux execution was unavailable on this host (no WSL) - noted
  honestly; the new asm register test uses R12/R13 (callee-saved
  on both SysV and Win64).
