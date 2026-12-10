# Implementation report — directive cycle 1 (Milestones 0 + 2 slice)

| | |
|---|---|
| Directive | `docs/MASTER_ARCHITECTURE_DIRECTIVE.md` (saved verbatim this cycle) |
| Baseline audit | `ENGINEERING_AUDIT.md` (repo root; snapshot `docs/ENGINEERING_AUDIT.md`) |
| Host | Linux x86-64, Intel Core i7-1065G7, rustc/cargo 1.98.1 (pinned) |
| Outcome | M0 containment + reproducible Linux builds **done**; M1 **begun** (module discipline, no big split yet); M2 **vertical slice done and verified on Linux**; Windows **compile-checked, not executed** |

## 1. What was implemented

### 1.1 M0 — containment of the runaway dispatch defect (directive §23)

- Zero-progress watchdog in `run_trace` (`app/src/cpu.rs`):
  `MAX_ZERO_PROGRESS_STUBS = 4096` consecutive import events with no
  executed guest instruction between them stops the run with
  `stop_reason: dispatch-loop`, exit 5, collected trace preserved, and a
  loud `dispatch loop detected at pc … (symbol)` error. New
  `TraceStop::DispatchLoop` variant. See ADR-0003.
- **Verified on the real sample:** `run --trace --max-calls 1000000000`
  previously aborted at 3.36 GiB RSS (audit §9.4); now stops cleanly at
  248,084 calls / 7,049,988 instructions in 2.36 s / 635 MB RSS, exit 5,
  loop symbol identified: `__tlv_bootstrap` at pc `0x10222d160`.
  Instruction count matches the SPEC/audit prediction (~7.05M) — the
  watchdog fires exactly where execution stops progressing.
- **Root cause not yet pinned** (which writer plants trampoline addresses
  into the saved-x30 slots). Containment is in place; the watchpoint
  investigation is tracked in `docs/roadmap/next-milestones.md`. No
  instruction skipping or PC fabrication was used to escape the loop.

### 1.2 M0 — reproducible cross-platform builds (directive §15)

- `window.rs` (Win32/GDI) is now compiled only on Windows; other platforms
  link `window_stub.rs` with the identical API (`show_window` → false →
  existing `host-window-failed` path). See ADR-0002.
- `rust-toolchain.toml` pins channel 1.98.1 (+rustfmt/clippy components).
- Font unit test detects an unfetched Git-LFS pointer and skips with an
  explicit message instead of a misleading panic (real bytes still assert).
- Result: `cargo test` **links and runs natively on Linux** (previously:
  link failure). Windows target type-checks (see §4).

### 1.3 M2 vertical slice — genuine native translation (directive §6–§9)

New modules, all owned Rust, no new dependencies:

| File | Lines | Contents |
|---|---:|---|
| `app/src/arm64/mod.rs` | ~605 | Structured semantic decoder: typed `Decoded` for MovWide, AddSubImm, LogicalImm, ShiftedReg, AddSubExtended (recognised), Csel, Adr/Adrp, all branch forms, BranchReg, LoadStoreUnsigned/Unscaled, Hint; reserved-field validation; loud `Unsupported`/`Reserved` errors; `synth` guest-word builders for tests/bench |
| `app/src/x86_64/mod.rs` | ~585 | Custom encoder: register/operand models, REX, ModRM/SIB (disp0/8/32), imm forms, `movabs`, ALU/shift/test, `movzx/movsx/movsxd`, `setcc/cmovcc`, stack ops, rel32 label fixups with range checks |
| `app/src/x86_64/exec_mem.rs` | 212 | `ExecMem`: RW→RX publication (Linux `mmap/mprotect`; Windows `VirtualAlloc/VirtualProtect/FlushInstructionCache`), strict W^X, drop reclamation |
| `app/src/translator.rs` | ~930 | `GuestState` contract (ADR-0001), block lowering (incl. NZCV capture with ARM-subtract carry inversion, conditional evaluation, CSEL, guest-memory addressing), `TranslatedBlock::execute` |
| `app/src/translator/bench.rs` | ~215 | `bench-native` harness (see §3) |

Lowering highlights (all covered by tests, §2):

- Internal calling convention: arg registers → callee-saved
  `rbx/r12/r13` (state/mem_base/mem_va) preserved across blocks;
  `rax/rcx/rdx/r8–r11` scratch. SysV and Win64 prologue variants.
- Flags via `pushfq/pop` capture → packed NZCV; subtract carry inverted
  (ARM C = NOT borrow; verified: CMP 5,6 → NZCV `0b1000`, CMP 5,5 →
  `0b0110`).
- Branches resolve only inside the block (or to its end); outside targets
  and indirect BR/BLR are loud translation errors, never stubs.
- FP/SIMD transfers and pre/post-index forms decode and are rejected
  loudly by the slice translator (later milestones).

### 1.4 Documentation (directive §24)

- Master directive saved verbatim: `docs/MASTER_ARCHITECTURE_DIRECTIVE.md`.
- Audit snapshot: `docs/ENGINEERING_AUDIT.md` (root copy retained).
- `docs/architecture/{overview,dependency-graph,translation,platform}.md`,
  `docs/decisions/ADR-0001…0003`, `docs/performance/baseline-2026-12-10.md`
  (+ raw bench output and objdump listing), `docs/roadmap/next-milestones.md`,
  root `README.md`, directory skeletons for the remaining directive §24 tree.

Not done this cycle (explicit): `cpu.rs`/`loader.rs` decomposition (M1)
beyond landing new code in small modules; Cargo workspace conversion;
launcher/GUI process separation; Linux GUI backend; dependency removal
(`plist/serde/zip` retained per directive §2 sequencing).

## 2. Tests (directive §21)

New tests (22): encoder byte-exact (8), decoder (4), native execution
(10: hello-shape MOVZ/ADD/RET, 16-iteration CBNZ loop, guest load/store,
LDRSB sign-extension, CMP+B.cond taken/not-taken with exact NZCV,
CSEL EQ, MOVK/MOVN/SP-aware ADD, loud errors for outside-block branch and
indirect BR). Total suite: **42 tests**.

| Command | Result |
|---|---|
| `cargo test` (repo, Linux; LFS not fetched) | **42 passed** (font test skips with explicit LFS message) |
| `cargo test` (audit copy with real LFS assets) | **42 passed** incl. real font parse/rasterize asserts |
| `cargo clippy --all-targets` | 7 bin warnings — **identical pre-existing set** to audit baseline (`isa.rs` test helpers, `loader.rs`, `macho.rs`, `font.rs` style lints); zero warnings from new code |
| `cargo fmt --check` | clean |
| `cargo check --target x86_64-pc-windows-gnu` | **passes** (compile-only; see §4) |

Existing interpreter/loader behaviour is untouched except the watchdog
and window cfg: the 20 pre-existing unit tests pass unchanged.

## 3. Benchmark harness and results (directive §22)

`ipa-simulator bench-native` — Rust-only harness, no external framework.
Workload `loop-sum-200` (603 guest instructions/call), output equality
asserted on every native call against the interpreter's instruction count
and the expected result; interpreter timed inside `run_trace` (load
excluded, no trace formatting); compiled-Rust equivalent loop protected
from LLVM closed-forming via `black_box`.

Final recorded run (full text: `docs/performance/bench-native-2026-12-10.txt`):

```
translated code size: 128 bytes
translation+publish (median of 50): 6.5 us
native translated: 4000613242 guest instr/s (1000000 calls in 0.151s)
reference interpreter: 40625458 guest instr/s (2000 run_trace calls, load excluded)
compiled-rust equivalent: 6834775 calls/s
native/interpreter speedup on this workload: 98.5x
verification: PASS
```

Repeated runs: native 3.1–4.0×10⁹ instr/s, interpreter 3.8–5.0×10⁷
instr/s (register-only loop; cf. ≈5×10⁶ instr/s marginal on the
import-dense Stremio trace in the audit — different workload, both
recorded), Rust equivalent 5.7–6.8×10⁶ calls/s, translation median
6.5–7.8 µs. Honest reading in `docs/performance/baseline-2026-12-10.md`:
the baseline lowering is within ~10–25% of the compiled-Rust loop on
this toy loop and ~two orders of magnitude faster than interpreting.
**No near-native claim is made for real workloads** — none were run
through the translator yet.

## 4. Generated code, disassembly, verification

`loop-sum-200` translates to **128 bytes** (hex and full listing in
`docs/performance/baseline-2026-12-10.md` / `native-loop-sum-200.objdump.txt`).
Independent cross-check with GNU objdump (development-only tool, not a
product dependency) confirms: prologue register pinning, movabs immediates,
loop body at `0x29` with `jne` back-edge, RET via x30 (offset 240) → pc
(offset 264), callee-saved restore, fallthrough exit. Native results are
asserted in tests for every block shape listed in §2.

## 5. Compatibility preservation report

Re-run after all changes (audit copy with LFS assets, release binary):

- Spec-case replay: **70/74 byte-identical** — exactly the audit baseline.
  Same 4 failures, same causes: 3 GUI cases need a real Windows window
  (stub returns `host-window-failed`, exit 5 — by design on Linux), and
  `run-stremio-exit-text` whose golden predates initializer-first execution
  (documented in SPEC; still stale, not regenerated this cycle).
- Stremio spot checks unchanged: `run` first import `_malloc` @1,052
  instructions; `--trace` 100 calls @7,750 instructions; deep trace now
  stops via watchdog at 248,084 calls / 7,049,988 instructions (§1.1).
- No golden was regenerated and no test was weakened (the font LFS skip
  only triggers on pointer bytes; with real assets all asserts run).

## 6. Windows / Linux verification status

| | Linux x86-64 | Windows x86-64 |
|---|---|---|
| Build | ✅ native `cargo build --release` | ⚠️ `cargo check --target x86_64-pc-windows-gnu` only |
| Tests | ✅ 42/42 native | ❌ not run (no Windows host, no mingw linker) |
| bench-native | ✅ executed | ❌ not run |
| ExecMem Windows path (`VirtualAlloc`…) | — | ⚠️ compile-checked; **execution unverified** |
| Win32 window path | stub (loud failure) | ⚠️ compile-checked; unverified at runtime |

First Windows-host task (roadmap): run `cargo test`, `bench-native`, and
one GUI spec case natively; record results under `docs/performance/`.

## 7. Known limitations

- Translator slice scope: no block discovery/cache/chaining, no register
  allocation (memory-resident guest regs), no lazy flags, no FP/SIMD
  lowering, no indirect branches, no callouts from native code, unchecked
  guest addressing under caller invariant (ADR-0001). The interpreter is
  still the IPA driver; `bench-native` and tests are the only native
  execution paths in the product today.
- Decoder slice covers the families in `arm64/mod.rs` doc comment;
  everything else is a loud unsupported error (by design).
- Linux has no GUI backend (`window_stub`): GUI traces fail loudly.
- `cpu.rs` (4,119 lines) and `loader.rs` (3,646) remain oversized;
  decomposition is M1 work (roadmap), begun only in the sense that all
  new code landed in ≤~600-line modules (translator.rs 932 lines incl.
  tests is the largest new file — one cohesive lowering + contract +
  tests; split when the block cache lands).
- Third-party crates (`plist`, `serde`, `serde_json`, `zip`) unchanged
  (directive §2: replacement must not precede the engine).
- Golden `run-stremio-exit-text` still stale (pre-existing).

## 8. Unresolved defects

1. **R2 root cause** (saved-x30 writer) — contained, not diagnosed.
   Next: stack-slot watchpoint per SPEC plan (`docs/roadmap/`).
2. Windows native execution of generated code — unverified (§6).
3. Stale spec golden `run-stremio-exit-text` — regenerate + re-approve
   (pre-existing, untouched this cycle).
4. `IMPORTS.md` implemented-symbol count stale (24 vs 141) — pre-existing.

## 9. Repository structure (after this cycle)

```
IPA-Simulator/
├── ENGINEERING_AUDIT.md            (audit; snapshot in docs/)
├── README.md
├── rust-toolchain.toml             (pin 1.98.1)
├── docs/
│   ├── MASTER_ARCHITECTURE_DIRECTIVE.md
│   ├── ENGINEERING_AUDIT.md
│   ├── IMPLEMENTATION_REPORT.md    (this file)
│   ├── architecture/  decisions/  performance/  roadmap/
│   └── specifications/  compatibility/   (skeletons)
├── app/
│   ├── Cargo.toml / Cargo.lock
│   ├── src/                        (+ arm64/, x86_64/, translator/, window_stub.rs)
│   └── spec/                       (unchanged; 74 cases)
└── samples/                        (unchanged; LFS)
```

Target directive §4 layout (`apps/`, `crates/`) is intentionally **not**
created yet: boundaries are being proven inside the single crate first
(directive §4: no empty crates / no fragmentation without stable seams).

## 10. Next prioritised milestone

**Milestone 1 completion + Milestone 3 entry**, in that order:
(1) behaviour-preserving split of `loader.rs`/`cpu.rs` behind the green
suite; (2) R2 root-cause watchpoint fix; (3) block discovery + translation
cache + direct chaining on top of the ADR-0001 contract, with the
interpreter kept as oracle; (4) first Windows-host native run.
Detail: `docs/roadmap/next-milestones.md`.

## 11. Exact commands used for verification

```
cd app
cargo test
cargo fmt --check
cargo clippy --all-targets
cargo build --release
./target/release/ipa-simulator bench-native
cargo check --target x86_64-pc-windows-gnu
# spec replay + Stremio checks: see docs/performance/ and §5
# disassembly: objdump -D -b binary -m i386:x86-64 <generated bytes>
```

Changes were committed locally in logical stages (docs → window cfg →
watchdog → native slice → docs/report). Nothing was pushed.
