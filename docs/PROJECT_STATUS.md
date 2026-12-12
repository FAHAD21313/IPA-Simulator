# Project Status — IPA-Simulator (handoff snapshot)

Snapshot date: 2026-12-12 · Branch: `main` · HEAD: Cycle-23 tip
(see `IMPLEMENTATION_REPORT.md` for the per-cycle commit history)
Remote: `https://github.com/FAHAD21313/IPA-Simulator.git`

This document records **all work completed**, the **exact point where
execution currently stops** in both backends, and the **next steps** to
resume from. It complements (does not replace) the per-cycle history in
`docs/IMPLEMENTATION_REPORT.md`, the references in
`docs/TECHNICAL_REFERENCES.md`, and the phase log in `app/spec/SPEC.md`.

---

## 1. What this project is

A complete, pure-Rust iOS IPA simulator that runs iOS ARM64/ARM64e IPA
applications natively on Windows/Linux x86-64 — no Apple code is linked
or embedded; all Darwin/ObjC/Swift/Foundation/UIKit behaviour is
clean-room modelled in Rust (`app/spec/apple_ref/` is reference-only).

Ultimate goal: display the **first genuine guest-generated frame** of the
sample app (Stremio) — actual guest-rendered pixels, not the host splash.
That frame has **not** been reached yet. The current endpoint is a guest
Rust/tokio panic during core initialization (Section 5).

Non-negotiable rules (enforced every cycle):

- Native backend must never fall back to the interpreter
  (`fallback_count` stays `0`).
- No fabricated return values, no seeded fake pointers, no forced
  branches, no patching guest code, no suppressing initializer traps.
  Unimplemented behaviour fails **loudly** with an explicit error.
- Every `unsafe` block carries a `// SAFETY:` justification.
- Zero `todo!`/`unimplemented!`, zero leftover diagnostic traps.
- Gates before every commit: `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Per-cycle updates to `docs/TECHNICAL_REFERENCES.md`,
  `docs/IMPLEMENTATION_REPORT.md`, and `app/spec/SPEC.md` (Phase-N).

## 2. Architecture (source map)

Workspace member `app`, pinned toolchain 1.98.1 (`rust-toolchain.toml`).

| Area | Files | Role |
|---|---|---|
| CLI / entry | `app/src/main.rs`, `app/src/report.rs` | subcommands (`run`, `inspect`, bench-native), execution reports |
| Mach-O loading | `app/src/macho.rs`, `app/src/package.rs` | IPA (zip) unpacking, Mach-O parse, segments, chained fixups, LC_SYMTAB binds |
| Loader + modelled imports | `app/src/loader.rs`, `app/src/loader/guest_memory.rs`, `app/src/loader/threads.rs`, `app/src/loader/objc.rs`, `app/src/loader/swift_meta.rs`, `app/src/loader/uikit.rs`, `app/src/loader/foundation.rs`, `app/src/loader/darwin.rs`, `app/src/loader/graphics.rs`, `app/src/loader/core_graphics.rs`, `app/src/loader/quartz_core.rs`, `app/src/loader/core_text.rs` | image loading (parent retains memory/binds/trampolines/dyld/heap only) + seven owned state components (`ThreadState`, `SwiftState`, `ObjcState`, `FoundationState`, `UiState`, `DarwinState`, `GraphicsState`) extracted Cycles 15–17 (ADR-0007); shared typed `SyncOutcome` sync dispatch |
| Reference interpreter | `app/src/cpu.rs`, `app/src/cpu/policy.rs`, `app/src/cpu/ui_launch.rs`, `app/src/cpu/scheduler.rs` | A64 interpreter; trace mode; per-thread contexts; return policies for modelled imports; UIKit launch lifecycle + thread scheduler extracted Cycle 15 |
| Native translator | `app/src/translator.rs`, `app/src/translator/state.rs`, `app/src/translator/ldst.rs`, `app/src/translator/fp.rs`, `app/src/translator/simd.rs` | ARM64→x86-64 lowering, register cache, budget gate, SIMD; load/store + FP + SIMD lowering extracted Cycles 15–16 |
| Dynamic engine | `app/src/translator/engine.rs`, `app/src/translator/engine/scheduler.rs`, `app/src/translator/engine/ui_launch.rs`, `app/src/translator/engine/tests.rs` | block cache, chaining via linkage slots, dispatcher, import callouts, **thread scheduler** + UI launch (extracted Cycle 15) |
| ISA helpers | `app/src/isa.rs`, `app/src/isa_tables.rs`, `app/src/arm64/` | decode tables, logical-immediate masks, shared `expand_simd_imm` |
| x86-64 encoder | `app/src/x86_64/` | instruction encoding, executable memory (`exec_mem.rs`, all `unsafe` isolated there) |
| Host window | `app/src/window.rs`, `app/src/window_stub.rs`, `app/src/window_x11.rs` | Win32/X11 viewport, render-layer snapshots, window smoke |
| Device identity | `app/src/profile.rs` | `DeviceProfile` — single source of truth for device identity/geometry/traits |

Guest image bases for the sample app: main binary `0x100000000`,
MobileVLCKit `0x102400000`, NodeMobile `0x108c00000`. Heap ≈ `0x1012e8xxx`,
island trampolines ≈ `0x1022xxxxx`, modelled main stack ≈ `0x11bceeXXX`.

## 3. Build, test, run

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test            # 231 tests (+1 driver-tracked ignored INT-02 corpus)

cargo build --release
# Native backend (DynEngine):
target\release\ipa-simulator.exe run --native --max-instructions 80000000 samples\Stremio-2.1.4-29-plain.ipa
# Reference interpreter (trace + GUI smoke):
target\release\ipa-simulator.exe run --trace --gui --window-smoke --max-calls N samples\Stremio-2.1.4-29-plain.ipa
```

Sample fixtures (IPA + fonts) are Git LFS objects — run `git lfs pull`
after cloning. Sample app facts: `Stremio.SceneDelegate` at `0x100f037c8`,
AppDelegate `0x100f03620`; embedded `stremio-core` is v0.69.2
(commit `087dbe0f504c9f37db5002894cd4270ec6dbcbad`) statically linked into
the main binary; guest Rust std thread-spawn trampoline start routine at
`0x1006e4ca0`.

## 4. Work completed — cycles 1–14 (43 commits on `main`)

| Cycle | Commit | Result |
|---|---|---|
| 1–3 | various | Mach-O loader, A64 interpreter, ARM64→x86-64 DynEngine (block cache, chaining, budget gate), deterministic import coverage to the genuine Stremio abort path; SBFM/UBFM opc swap fix; SP/ZR + exclusive first-divergence fixes |
| 4 | `056aeab` etc. | Clippy cleanup, bitfield goldens, cycle-4 report; `shared_weak_count` modelling in both backends |
| 5 | `c2d72ba` | Preserve Win64 callee-saved xmm6–xmm15 in translated blocks |
| 6 | `beff6c0` | libc++ SSO raw-size model resolves `PerProcessOptions` CHECK; native Stremio advances into `didFinishLaunching`; follow-ups preserve Win64 RSI/RDI, remove a fabricated witness write, characterize the Swift error-box blocker |
| 7 | `74a2e60` | Swift error-box, witness instantiation, real canonical metadata via access functions, Optional VW + `String(describing:)`; native completes the `didFinishLaunching` catch path (`_exit(0)`, fallback 0) |
| 8 | `5e9cac1` | Swift 6 String `(_countAndFlags, _object)` layout everywhere (size-guard root cause), `__DataStorage` model with x20-self getters, Data bridges, existential typerefs, TLS fast-thunk semantics, dyld image APIs; `LaunchParameters` serializes (40B); Stremio runs through Firebase/Rust startup to guest `_exit(0)` |
| 9 | `a15d677` | Centralized `DeviceProfile` (iPhone19,7 / iOS 27.2, verified) as identity/geometry/traits source of truth; profile-derived Win32+X11 viewports; modelled `UIApplicationMain` lifecycle (will/didFinish gates, scene connect, root-VC appearance, bounded run-loop pumping with virtual clock); parity 56,729 calls |
| 10 | `48f18a9` | Persistent `UIApplicationMain` lifecycle + scene connect on manifest presence; real guest IMP dispatch via `objc_msgSend`/`Super` in both backends — SceneDelegate `willConnect` body executes and creates a key window; modelled `_swift_once`, `_objc_autoreleaseReturnValue`, `_swift_dynamicCastClassUnconditional`, `_swift_getObjectType`, `_StringGuts.grow`, `String.append`; `UIColor colorNamed:` from Assets.car (documented fallback); parity 56,845 calls |
| 11 | `bc8995b` | Traced core-init failure to root causes and fixed: `_objc_msgSendSuper2` lookup start (objc4), CSINC semantics (ARM pseudocode), `class_name` isa deref, `NSData initWithData:` copy, `String.append`/`_StringGuts.grow` self in x20, `__error`/`_strerror_r`, `clock_gettime` Darwin ids, barrier hint decode, interpreter logical-shift mask. Recovered guest error: *"Core initialization failed with error: Other error: System language is required"*. Core-init error path cleared; parity 56,723 into std thread machinery |
| 12 | `b4aabcb` | Exact corruption trace at `0xb4cac0` (`str x8,[sp,#0x110]` at `0xb3e1ec`); `clock_gettime` corrected to Apple's exact enum `{0,4,5,6,8,9,12,16}` + EINVAL; `DMB/DSB/ISB` as distinct `Decoded::Barrier`. Cycle-12 "UIKit stack-leftovers" hypothesis later superseded by Cycle 13 |
| 13 | `f57a051` | **Root cause found:** AND-immediate SP handling discarded in both backends (`and sp,x9,#~0x7f` frame alignment lost, collapsing guest frames). Fixed per ARM pseudocode (Rd=31 SP zero-extended for AND/ORR/EOR, ZR for ANDS; Rn=31 ZR in all forms) with regression tests. SIMD ZIP/UZP/TRN permute family; `_posix_memalign`; GCD dispatch semaphores; `pthread_attr_*`; `pthread_create` handle probe — guest reaches std spawn trampoline (`0x1006e4ca0`) then spins awaiting spawned-thread work (native 56,785 callouts) |
| 14 | `8322971` | **Cooperative guest threading runtime in both backends** (details below) + AdvSIMDExpandImm fix + engine budget-gate loop fix. New endpoint: guest tokio nested-runtime panic (Section 5) |

### Cycle 14 in detail (current HEAD)

- **Loader thread registry** (single source of truth shared by both
  backends): `GuestThreadInfo` handles, start routine/arg, detached flag,
  exit value; per-thread stacks carved below the 64MiB main reserve
  (`next_thread_stack_top`); per-thread TLS blocks keyed by
  `(descriptor, handle)`; per-thread errno cells; mutex/condvar/join/
  dispatch-semaphore blocking state machines (`BlockKey`/
  `BlockOutcome`) with ownership/token transfer on wake; deterministic
  rotation (main first, then creation order).
- **Engine scheduler** (`translator/engine.rs`): per-thread `ThreadCtx`
  snapshots of `GuestState` + callback stack + `ui_launch`; 100,000
  instruction quantum (`THREAD_SLICE_INSTRS`) enforced through the existing
  per-block budget gate (`EXIT_BUDGET`); blocking modelled calls suspend
  via `pending_block`; thread exit via sentinel address 0 with
  `THREAD_EXIT_MARKER` completion.
- **Interpreter scheduler** (`cpu.rs`): mirrored `InterpCtx` snapshots
  (regs/vec_regs/sp/pc/flags/host_frames), quantum by executed-instruction
  delta in `run_trace`, blocking switches via
  `take_pending_block`/`take_pending_exit`/`take_resume_code`,
  `FrameCompletion::ThreadExit`, `TraceStop::Deadlock`.
- **Modelled imports added** (both backends; policy table 280 → 286):
  `_pthread_mutex_*`, `_pthread_cond_*` (incl. `timedwait`),
  `_pthread_join`, `_pthread_detach`, `_pthread_self`, `_pthread_equal`,
  `_pthread_threadid_np`, `_pthread_setname_np`/`_pthread_getname_np`,
  `_pthread_exit`, `_dispatch_semaphore_*`, `_posix_memalign`,
  `__tlv_atexit` registration (TLS destructor *invocation* at thread exit
  is still the documented pending mechanism).
- **AdvSIMDExpandImm fix** (both backends via shared
  `crate::isa::expand_simd_imm` in `isa.rs`): cmode=1110/op=1 is the
  per-bit-replicated 64-bit MVNI form (imm8 bit *b* → `0xFF` byte *b*);
  MVNI inversion applies **after** expansion, within the element width.
  `movi v2.2d,#-1` (word `0x6F07E7E2`) previously produced V2=0, so the
  hashbrown control-byte probe in std Thread-clone (`0xb3d95c`) never saw
  an EMPTY group and spun forever.
- **Budget-gate loop fix** (latent engine defect): label 0 was marked
  *after* the budget gate, so a self-branch / loop header at block start
  jumped straight to the first instruction, bypassed `EXIT_BUDGET`, and
  spun in host code forever (found by the engine quantum integration
  test). Label 0 now binds at block entry (before the gate); mid-block
  backward targets emit their own gate that fallthrough jumps over
  (exit resumes at the header PC). Regression:
  `engine_self_branch_respects_budget`.
- **New tests (113 total, all passing):** loader TLS/errno isolation,
  mutex block/wakeup, join + semaphore handoff, engine and interpreter
  spawned-thread-under-quantum integration, engine self-branch budget.

### Cycle 15 (architectural refactoring — completed before resuming the roadmap)

Controlled decomposition per `docs/MASTER_ARCHITECTURE_DIRECTIVE.md`
§4/§5/§17–§18, recorded in `docs/decisions/ADR-0007-module-decomposition.md`
with a full audit in `docs/architecture/module-inventory.md` (oversized
modules, duplicated mechanisms, mixed responsibilities, experimental
remnants, undocumented assumptions — now documented, debt register
D1–D6). Seven behaviour-preserving extraction commits, each validated
(113/113 tests + identical Stremio native endpoint statistics +
`fallback_count 0`): `loader/threads.rs`, `loader/objc.rs`,
`cpu/ui_launch.rs`, `cpu/scheduler.rs`, `translator/engine/scheduler.rs`,
`translator/engine/ui_launch.rs`, `translator/ldst.rs`. Architecture
docs (`overview.md`, `dependency-graph.md`) and this source map updated.
No behavioural change: the stopping point in Section 5 is unchanged.
Roadmap resumes from the Tokio blocker (Section 6) with Cycle 15b.

### Cycle 16 (second structural pass — completed)

Continued cleanup before any compatibility expansion (ADR-0007 steps
8–13 + imports + D1, each step validated with 113/113 tests and
byte-identical Stremio endpoint statistics in both backends):
`loader/swift_meta.rs` (Swift metadata/witness/strings/error boxes,
debt D2 resolved), `loader/uikit.rs`, `loader/foundation.rs`,
`loader/darwin.rs` (+ guest-memory ownership contract documented in
`guest_memory.rs`/`darwin.rs`), `translator/fp.rs` +
`translator/simd.rs` (debt D3 resolved). All extracted submodules now
use explicit import lists (no broad `use super::*`). Debt D1 partially
resolved: the 40-symbol pthread/semaphore cluster now dispatches
through one shared implementation (`LoadedImage::modelled_sync_call`
in `loader/threads.rs`) used by both backends; remaining dispatch
duplication and one found backend divergence
(`_pthread_attr_setdetachstate/getdetachstate`: interpreter no-ops,
engine stores — convergence is a behavioural fix for a later cycle)
are tracked in `module-inventory.md`. Performance record:
`docs/performance/cycle16-bench.md` (endpoint statistics identical
before/after every step; `bench-native` verification PASS, 80.6×
synthetic speedup vs interpreter). Endpoint unchanged (Section 5);
Tokio blocker investigation resumes next as a behavioural cycle.

### Cycle 17 (ownership pass — completed)

Third structural pass: genuine subsystem ownership, not file moves.
`LoadedImage` split into image-loading state (parent) + seven owned
components (`ThreadState`, `SwiftState`, `ObjcState`,
`FoundationState`, `UiState`, `DarwinState`, `GraphicsState`), each
defined in its subsystem module and borrowed through `LoadedImage`
methods/accessors (UIKit host facts behind
`has_scene_configurations()`/setters). Graphics split by framework
(`core_graphics`/`quartz_core`/`core_text` over `GraphicsState`).
Framework selector handling extracted from central `objc_msg_send`
into per-framework dispatchers in their owning modules; the centre
keeps generic ObjC behaviour only. Sync dispatch now returns the
typed `SyncOutcome` enum. Translator core verified independent of
framework compatibility (`translator.rs`/`fp`/`simd`/`ldst` import
only `arm64`/`x86_64`); interpreter `step()` semantics untouched.
Existing semantic defects recorded separately in
`docs/architecture/semantic-defects.md` (SD-1 rwlock no-ops, SD-2
timed-wait immediate expiry, SD-3 TLS destructor/block limitations,
SD-4 pthread attr detach divergence, SD-5 Mach semaphore waits,
SD-6 barrier-nop cooperative caveat, SD-7 unmodelled unwind) — none
changed behaviourally this cycle. Performance:
`docs/performance/cycle17-bench.md` (before/after; endpoint counters
byte-identical, bench medians within noise). Remaining loader/cpu
audit + debt D1–D8 in `module-inventory.md`. Endpoint unchanged
(Section 5); Tokio behavioural cycle resumes next.

### Cycle 18 (specification-driven atomic correctness — completed)

Behavioural fixes from independent review against DDI0487: CAS
writeback register corrected to Rs in both backends (was Rt);
exclusive-pair element sizes corrected (size 2 = 32-bit, size 3 =
64-bit); CASP classification corrected and implemented (was
unsupported/misclassified); LDAR/STLR family recognised (guest
LDARB on init path); exclusive-monitor reservations implemented
per-thread (128-byte granule, CLREX, failed-STXR-no-store,
switch clearing) in both backends; interpreter quantum-switch
defect for spawned threads found via the interference test and
fixed. 11 new specification-derived tests (124 total; 128 after the
Cycle-18.1 corrective pass: CLREX CRm mask, CASP/LDXP size-first
discrimination, CAS32/CASP32 32-bit mask fix + upper-bits tests).
Endpoint
byte-identical in both backends (full interpreter GUI trace
re-verified). Further reviewed defects **recorded, not fixed**:
SD-8..SD-18 in `docs/architecture/semantic-defects.md` (Darwin
ETIMEDOUT/strerror, detach-state constants + int write, host
sleep, premature once marking, HFA returns, TLS/heap limits,
protection validation, CCRandom PRNG, ADDS/SUBS Rn=31-as-ZR).
Architecture unchanged
(refactoring baseline preserved).

### Cycle 19 (specification-driven integer ISA audit — completed)

Per-family audit (DDI0487) across decoder/interpreter/translator/
encoder with fixes committed per family: SD-18 fixed (ADD/SUB
Rn=31 is SP incl. flag-setting forms, imm + extended, both
backends); ADC/SBC/ADCS/SBCS implemented from scratch (were
unimplemented); CCMP o2-bit validation; SDIV32 overflow
zero-extension; SBFM sign-fill boundary; EXTR32 imm0 masking +
interpreter EXTR pattern; interpreter imm6 guards. Clean audits
recorded per family in `IMPLEMENTATION_REPORT.md` (logical,
MOV-wide, multiply/multiply-high, DP1, shifts,
extensions/writeback, NZCV/lazy flags, conditional execution).
16 new specification-derived tests (144 total). Endpoint: native
byte-identical; interpreter same pc/calls with +68 executed
instructions from the quantum-gate fix (honestly reported).
Exclusive-monitor documentation corrected (no A=0 unaligned
claim, no failed-STXR-retention justification claim).

### Cycle 19.1 (corrective pass — completed)

Review fixes at `4b2e688`: EXTR operand order corrected in both
backends (distinct-operand tests both widths); REV32 64-bit form
implemented (decoder/translator/isa); DecodeBitMasks rejects
S==levels with exhaustive oracle coverage; interpreter MOV-wide
hw validation; ADD/SUB extended fixed-bits validation. Monitor
policy/documentation audited without behaviour change. 149/149
tests. Endpoint: native outcome/callouts/weighted/pc unchanged
(blocks_compiled +1); interpreter identical stop (1176353
instructions, full trace re-verified). FP/SIMD not begun.

### Cycle 20 (floating-point correctness — completed)

SABD/UABD/SABA/UABA element-width semantics fixed in both backends.
Scalar and vector fused multiply-add made genuinely fused in the
translator (VFMADD213 when the host reports FMA via std detection,
else a software single-rounding sequence: exact f64 pipeline for S,
Dekker double-double for D — SD-23) with DDI0487 DP3 sign forms
corrected in both backends (FMSUB/FNMADD/FNMSUB were wrong).
Per-thread FPCR/FPSR architectural state added (GuestState +
interpreter fields, MRS/MSR for FPCR/FPSR only, write masking to
writable fields); translator synchronises host MXCSR from FPCR at
block entry/label-0 and merges MXCSR flags back into FPSR at
entries, exits, MSR/MRS points with the host MXCSR saved/restored
around every block; interpreter accumulates an FPSR subset with
trap-enable suppression. SIMD lane-aliasing audit found and fixed
real Rd==Rn/Rm corruption in ZIP/UZP/TRN permutes, REV forms,
upper-half narrowing and FCVTN-Q (sources now staged before
stores). Limitations recorded as SD-19..SD-23. 165/165 tests.
Endpoint: native outcome/callouts/pc/blocks unchanged, weighted
748056 -> 748130 (FMA sign corrections); interpreter same
stop/calls, executed 1176353 -> 1165345 (same FP value corrections
on the init path).

### Cycle 20.1 (corrective pass — completed)

Independent-review fixes at `9afc4cf`: SABA/UABA accumulation
corrected to wrapping (both backends + tests; removed from SD-22
QC list); FP/integer pairwise produce every destination lane
(alias-staged, upper-half zeroing, scalar FADDP split from FABD);
MSR FPSR clears stale MXCSR flags (set-only re-sync) with
same-block/chained/exit/thread-switch regressions; bogus
vector-rd GPR cache notes removed; FMAX/FMIN ARM signed-zero and
full NaN-selection rules in both backends (raw-bit tests);
encoder setcc REX bug for SPL/BPL/SIL/DIL found and fixed;
Dekker bounds tightened ([1e-150,1e150] multiplicands) with SD-23
rewritten (software FMA not universally correctly rounded, no
full FPCR-to-MXCSR equivalence claim); FCVTN staging anomaly
investigated to evidence (no encoder/harness defect reproduced;
cause undetermined, recorded honestly). 176/176 tests. Endpoint
identical to Cycle 20 final in both backends (native weighted
748130; interpreter 1165345 executed, same stops).

### Cycle 21 (memory architecture/management/atomics — completed)

Baseline audit recorded first (`docs/architecture/memory-baseline.md`).
Guest permission bitmap (4 KiB pages; Mach-O initprot, DATA_CONST
read-only post-relocation, heap/stack RW, island RX, gaps unmapped)
enforced equivalently in both backends (interpreter fetch/load/store
+ engine inline checks; SD-16 closed). Backing stability structural
(capacity-exact Vec + loud post-freeze growth panic) and guest
code-write cache invalidation (dirty-range marking + flush).
Reusable guest malloc arena replaces bump-only heap (SD-15 closed;
free-list link bug found via endpoint regression and fixed).
Thread-stack guard pages. Exclusives aligned to DDI0487 B2.12
(clear-on-any-attempt, range-cover pass, alignment faults, SD-6
rewritten for the cooperative single-observer model). Darwin
mmap/vm_* shims over a 64 MiB VA window. 191/191 tests. Endpoints
identical to Cycle 20 final in both backends. Perf (raw): interpreter
synthetic 53.4M -> 41.4M instr/s (new checks), native Stremio wall
1.12s -> 1.34s; engine warm medians ~noise except the sequential
harness (store-back into its code page now correctly flushes).

### Cycle 21.1 (corrective pass on the Cycle-21 Darwin shims — completed)

Independent review found the as-committed Mach VM surface
spec-wrong: `_vm_allocate` treated size as a pointer (now
`(task, addr*, size VALUE, flags)` with ANYWHERE/FIXED/OVERWRITE
semantics and task validation vs the new `_mach_task_self` token),
kern codes were wrong (named XNU constants now: SUCCESS 0,
INVALID_ADDRESS 1, PROTECTION_FAILURE 2, NO_SPACE 3,
INVALID_ARGUMENT 4, INVALID_TASK 16; POSIX errno kept separate),
PROT_NONE mappings were indistinguishable from holes (new
PROT_MAPPED bit + parallel max-protection vector from Mach-O
maxprot; `vm_protect` set_maximum clamps), host read helpers
checked only the first touched page (complete-footprint checks +
page-aware `read_cstring` + checked arithmetic everywhere), and
engine fetch consulted load-time `exec_ranges` (now the current
bitmap X gate in both backends via `read_u32_exec`; X removal and
host writes flush via `code_dirty`; store dirty-marking checks
first AND last pages). Guest page size (16 KiB) now comes from
`DeviceProfile` for all API rounding/alignment and
`getpagesize`/`sysconf`/`host_page_size` reporting. Two bugs found
by the new tests: `mmap_alloc` run-start reset (multi-guest-page
allocations never fit) and guard pages left mapped-only. Fixed
capacities documented (SD-15: resolved for reuse, not growth;
12 MiB guest arena / 4 MiB internal bump / 64 MiB mmap window /
256 MiB stack reserve; exhaustion NULL/ENOMEM/KERN_NO_SPACE).
Bench split: sequential-data on RW stack buffer (warm
0.4-0.8us; the old 176us was a flush-per-store harness artefact)
+ dedicated SMC bench (~201 compiles per 100 patch iterations)
+ allocator throughput (~14-16M ops/s); Stremio native wall
median 1.28s (Cycle 21: 1.34s), sampled peak WS ~510MB native /
~528MB interpreter. 200/200 tests (+9). Endpoints unchanged from
the Cycle-22 WIP checkpoint in both backends (native
`_exit(134)` 56831/5365/748318 fallback 0; interpreter exit 134,
56831 calls, 1165344 executed) — see section 5.

### Cycle 22 (DWARF unwinding validation — completed)

Resumed from the `8bab779` checkpoint after the Cycle-21.1 review
conditions (`43791a4`: XNU max-protection enforcement in
`mprotect`/`vm_protect`, `vm_allocate` out-pointer pre-validation
with rollback, SD-24 limitations). The new regression suites found
three checkpoint defects (`exit(134)` alone was never evidence of
unwinding): indirect personality/LSDA pointers never dereferenced
(encoding bit masked out), phantom LSDA decoded from CFI bytes at
auglen 0, and CIE_pointer convention handling (now both Mach-O
positive-distance and DWARF signed accepted). Real sample indexes
9,105 FDEs / 208 CIEs (asserted). Native typed catches implemented
for exact matches only (typeinfo identity or name equality via
the LP64 `__cxa_exception` layout); guest personalities,
derived-to-base matching, forced unwind, PAC RA and other
unsupported mechanisms are enumerated in SD-25. 16 synthetic tests
(loader-level CFI/two-phase/cleanup/personality/typed-catch plus
guest-executed engine+interpreter fixtures) prove the mechanism
end-to-end (cleanup-before-handler ordering, URC observation in
guest code). Endpoints bit-identical (Raise genuinely returns
END_OF_STACK; guest aborts itself) — the guest Rust personality
stays transparent, and legit-vs-defect for the tokio panic remains
undetermined. 217/217 tests. Next per review sequencing: Darwin
threading/synchronization/TLS correctness, THEN the panic
determination below. No suppression or fabrication.

### Cycle 23 (conformance infrastructure + critical ISA/host-safety corrections — completed)

Independent audit bundle integrated as permanent conformance
infrastructure (`app/tests/conformance/`, manifest verified
135/135, expected failures tracked by finding ID in
`expected_failures.json` with both-direction failure detection;
crash probes subprocess-isolated). Baseline reproduced exactly
before fixes (golden 1/3/1 of 18 per backend). ISA-01..07 and
INT-03 corrected: SIMD shift-immediate/by-element families
implemented in all backends (never again executed as MOVI),
AdvSIMDExpandImm spec table + ORR/BIC dest semantics, interpreter
modimm op bit29, Q=0 upper zeroing, INS-element Rn source,
half-precision subnormal/overflow fixes, shift-by-register
low-byte amounts. Host safety: MEM-05 checked malloc sizes,
LIBC-04 erase(npos), LIBC-03 sscanf widths, LIBC-02 printf caps,
JIT-01 legacy execute now `unsafe`. After: golden G01-G17 pass
applicable backends (G18 interp only), decoder unallocated
accepted 2257->2050, interp executed 1256->879, divergences
197->83 (0 added), loader crash classes graceful. Remaining
tracked (out of scope): LIBC-01/06/08, MEM-04/08 shim failures;
ISA-08/09 decoder coverage. 231 tests. Endpoints moved
identically in both backends (+1 callout, same exit 134) from
corrected semantics - reported honestly, not restored.

Current verification state at HEAD: `cargo fmt --check` clean;
`cargo clippy --all-targets -- -D warnings` clean; `cargo test` 231/231 (+1 ignored driver-tracked);
73 `unsafe` blocks/fns all with `// SAFETY:` (no new `unsafe` in
Cycle 21.1); zero `todo!`/
`unimplemented!`; zero TEMP traps; `fallback_count 0`.

## 5. Exact stopping point (where execution ends now)

Both backends now **actually run spawned guest threads** and reach the
same new endpoint: a genuine guest Rust panic inside tokio during
`stremio-core` initialization on the **main thread**.

**Guest panic message** (string at file offset `0xca125e`, VA
`0x100ca125e`; location string `tokio-1.52.1/src/runtime/scheduler/multi_thread/mod.rs`
at file offset `0xbebf0f`):

> "Cannot start a runtime from within a runtime. This happens because a
> function (like `block_on`) attempted to block the current thread while
> the thread is being used to drive asynchronous tasks."

**Native backend endpoint** (`run --native`, verified Cycle 21.1):

```
outcome: guest _exit(134)
blocks_compiled: 5365
cache_hits: 112343
cache_misses: 5365
dispatcher_entries: 174539
block_entries: 117708
callouts: 56832
instructions_weighted: 748347
fallback_count: 0
```

(The host two-phase unwinder is now validated (Cycle 22): the
search genuinely exhausts and returns END_OF_STACK to
`_Unwind_RaiseException`, after which the guest prints and calls
`_abort` itself (events 56828–56831) — a returned search
exhaustion, not the FatalAbort path. The guest-defined Rust
personality is transparent in our model (SD-25), so no modeled
handler matches on this stack; weighted count was 748130 through
Cycle 21, +188 from the checkpointed unwinder path, unchanged
since. Whether the panic itself is legitimate guest behaviour is
still undetermined.)

**Interpreter endpoint** (`run --trace --gui --window-smoke`,
verified Cycle 21.1):
`stop_reason: exit`, `calls: 56832`,
`instructions_executed: 1165406`; exit code 134 via guest
`_abort`; stderr ends with
`fatal runtime error: failed to initiate panic, error 5, aborting`.
(Both backends now take the same checkpointed unwind to abort;
the guest-visible stopping point is identical.)

**Trace evidence chain** (interpreter trace, events 56782–56831):

- Event 56782: `_pthread_create` spawns the first tokio worker
  (start routine `0x1006e4ca0`, the std spawn trampoline).
- After that, **no stub import executes on the spawned worker's stack**
  before the panic — all events remain on main-thread stacks
  (sp ≈ `0x11bcee520` / `0x11bceda00` region).
- Events 56784–56792: main-thread std hashbrown/mutex guard cleanup.
- Events 56793–56796: TLS thunks + `__tlv_bootstrap(0x100f25048)`
  (tokio context TLS area).
- Event 56797: `_objc_getClass` begins panic/NSException formatting;
  events 56802–56810 copy the panic file path and message;
  events 56811–56823 build the `NSException`/log path;
  event 56827: `__Unwind_RaiseException`; event 56831: `_abort`.

**Working hypothesis** (to be proven next cycle): a modelled primitive
returns `Ready` synchronously where real async I/O would return
`Pending`, so the main thread polls the core-init future synchronously
all the way into a nested `block_on` call (which tokio forbids from
within a runtime context) instead of parking while the worker drives
the future. Alternative hypotheses to check with evidence: worker
starvation under the quantum, or tokio CONTEXT TLS aliasing between
threads in our `(descriptor, handle)` keying.

**Still limited (documented, SD-25):** the validated host unwinder
passes guest-defined personalities through transparent (incl. the
guest Rust personality on this stack); native typed catches match
exact typeinfo identity/name only (no derived-to-base
`can_catch`); forced unwind and PAC-signed RA abort loudly. The
legit-vs-defect determination for the tokio panic above is still
open — next major task is Darwin threading/synchronization/TLS
correctness, then that determination (section 6).
**Pending mechanisms:** TLS destructors registered via
`__tlv_atexit` are not yet invoked at thread exit. `DMB/DSB/ISB` lower
to nop — sound under cooperative scheduling (guest threads never run
simultaneously on the host thread), documented limitation if true
parallel execution is ever introduced. First genuine guest frame:
**not yet achieved** — the host window still shows only the
profile-aspect splash.

## 6. Next steps (Cycle 15 plan — resume here)

**Resume order (post-Cycle-22 review):** Darwin threading,
synchronization and TLS correctness first (TLS destructors via
`__tlv_atexit` at thread exit, modelled async-completion/sleep/
condvar semantics audit), THEN run the legit-vs-defect
determination below with evidence before any fix. Do not suppress
the panic, bypass runtime checks, or fabricate successful
initialization at any point.

1. **Locate the nested `block_on` call site** in the guest binary:
   zword xrefs on the panic string (VA `0x100ca125e`) / decompile the
   enclosing tokio `block_on` path and its caller in `stremio-core` init.
   Identify which thread executes it and under what guard.
2. **Audit modelled async completions on the init path**: list every
   modelled primitive between the spawn (trace event ≈56782) and the
   panic that can return synchronously (dispatch-semaphore waits with
   timeout, `pthread_cond_timedwait`, clock/poll-style calls, mutex
   trylock results) and compare against what real Darwin async would
   return (`Pending`/block). Fix the *divergent* one at its semantically
   correct point in `loader.rs` (both backends inherit it) — never by
   forcing the guest branch.
3. **Check the worker-starvation / TLS-aliasing hypotheses** against the
   same evidence: confirm whether the worker receives quanta after
   56782, and whether tokio's CONTEXT TLS block for main and worker are
   distinct in our keying.
4. Add regression tests at loader/engine/interpreter level for the fixed
   primitive; re-run native + interpreter parity at the new endpoint.
5. Continue evidence-driven modelled imports toward the first genuine
   guest frame; keep `fallback_count 0` throughout.
6. Per-cycle: update `docs/TECHNICAL_REFERENCES.md`,
   `docs/IMPLEMENTATION_REPORT.md` (Cycle 15), `app/spec/SPEC.md`
   (Phase-47), run all gates, commit and push to `main`.

## 7. Key references

See `docs/TECHNICAL_REFERENCES.md` for the full per-cycle citation list
(ARM DDI0487/AAPCS64, Apple objc4/dyld/libpthread sources, Rust std
sources, Swift 6.0.3 ABI, Libc `_time.h`). Latest additions (Cycle 14):
AdvSIMD modified-immediate pseudocode (`AdvSIMDExpandImm`), libpthread
mutex/condvar/join + dyld TLS keying semantics, tokio 1.52.1
multi_thread scheduler `block_on` context rules.
