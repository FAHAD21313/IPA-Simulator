# Engineering Audit & Technical Handoff — ipa-simulator

| Field | Value |
|---|---|
| Repository | `FAHAD21313/IPA-Simulator` (private), commit `d6b59ac`, single commit, branch `main` |
| Auditor role | Principal systems engineer (dynamic binary translation, ARM64/x86-64, Rust) |
| Audit type | Read-only source audit + executed build/test/runtime verification. No source was modified. |
| Audit host | Linux x86-64 (`Linux 7.0.0-44-generic`), `rustc 1.100.1`, `cargo 1.100.1` |
| Audited tree | `/home/s/Desktop/big-project/IPA-Simulator` (clone of the GitHub repo) |
| Report location | Repository root: `ENGINEERING_AUDIT.md` (this file) |
| Objective under audit | Fast ARM64/ARM64e → Windows x86-64 binary translation + Wine/Rosetta-style compatibility layer, primarily Rust, near-native performance, no full-system emulation, no iOS kernel |

**How to read measurements in this report.** Anything labelled *verified* was
executed during the audit and is reproducible from the commands in §9. Anything
labelled *derived* is arithmetic on verified numbers (the derivation is shown).
Anything labelled *estimate* is an engineering judgement, **not** a measurement.
No performance number was invented. Where a comparison (QEMU, Rosetta 2, native)
would require a system that was not run, this report says so instead of quoting one.

---

## Executive summary

This repository is **not a binary translator**. It contains no JIT, no AOT
translation, no intermediate representation, no x86-64 code generation, and no
executable-memory management of any kind (verified by source search: no `asm!`,
no `VirtualAlloc`, no `mmap`/`mprotect`, no host-thread creation anywhere in
`app/src/*.rs`). It is a **pure-Rust AArch64 interpreter** (`Interpreter::step`,
`app/src/cpu.rs:824-2981`) behind an unused-for-now `CpuBackend` trait
(`app/src/cpu.rs:275-278`), coupled to a Mach-O loader, a flat in-memory guest
address space, a bind-slot trampoline island, hand-written host reimplementations
of **141 named import symbols** (plus a pattern-matched libc++ string family),
and a Win32/GDI host window that renders a *captured* CALayer/CoreGraphics scene
with a CPU rasterizer.

That interpreter is real and, within its limits, genuinely impressive for a
single-commit codebase: it loads the main executable plus four embedded
frameworks of the 88 MB Stremio 2.1.4 IPA, applies dyld chained fixups
(formats 6 and 1) and legacy bind/rebase streams, runs framework initializers,
and — in trace mode, where unimplemented imports return fake values — executed
**5,642,437 guest instructions across 200,000 imported calls in 2.03 s wall**
on the audit host before the audit stopped it deliberately at `--max-calls`.
It then dies, reproducibly, in a documented self-return dispatch loop
(~244k calls) that allocates stub events without bound until the process aborts
on allocation failure (reproduced under a 4 GiB virtual-memory cap: 3.3 GiB RSS
in 7.68 s, `memory allocation of 26 bytes failed`, SIGABRT).

The distance between that asset and the stated objective — near-native
Rosetta-2-class translation — is not a matter of tuning. **Every stage that
defines a binary translator is absent**: there is no lifting, no IR, no CFG
analysis, no optimization, no register allocation, no instruction selection, no
encoding, no code cache, no block chaining, no profiling. The generated
x86-64 output for a representative guest instruction (§3.9) is: *nothing is
generated; the instruction is executed by Rust code on every encounter, forever.*
As an interpreter the ceiling is architectural: measured marginal throughput is
**≈4.8–5.1 M guest instructions/s in trace mode on this host** (*derived*, §5),
which is roughly **1.5–2.5 orders of magnitude below** even a conservative
native-execution regime (*estimate*, clearly labelled in §5.4). No amount of
hot-path tuning of `step()` closes that gap; only adding the missing translator
behind the existing trait does. The trait seam, the loader, the bind/trampoline
model, and the host-implementation dispatch table are all reusable for that.

The compatibility layer is best understood as three tiers:

1. **A working diagnostic runner** (verified): `inspect` is accurate;
   `run` executes to the first external call (Stremio: `_malloc` inside the
   MobileVLCKit initializer at exactly 1,052 instructions, matching
   `app/spec/SPEC.md`'s phase-36 status note to the instruction);
   `run --trace` executes through imports with per-symbol return policies.
2. **A shallow clean-room runtime** (partial): 141/2,851 main-image bind
   symbols have real host implementations (4.9%); of the remainder, 8 return
   their first argument (`identity`), `_exit` never returns, and **the other
   ~2,700 return 0 with no side effects** — in trace mode, which is the *only*
   mode that executes past the first import. `SPEC.md` itself (phases 2–3)
   labels these placeholders "diagnostic instrumentation", and `RULES.md:6`
   forbids them becoming product behaviour; but there is currently no other
   product behaviour behind them.
3. **Missing subsystems** (verified absent): Metal/GPU (zero symbols), guest
   threads (`pthread_create` not implemented; mutex/cond are no-ops returning
   success), guest filesystem/networking/audio APIs, Darwin syscalls via `SVC`
   (an `SVC` terminates the run), signals/exceptions delivery to guest code,
   and any form of code-cache or self-modifying-code handling (unnecessary for
   an interpreter that re-reads memory per fetch).

Two further verified defects dominate the risk register besides the missing
translator: the **unbounded self-return loop** (§11 R2, reproduced), and the
fact that **the repository does not build or test on any non-Windows host**
(`window.rs:74-76` unconditionally links `user32`/`gdi32`; verified Linux link
failure), nor pass its own fresh-clone test suite without Git LFS
(`font::tests::embedded_arabic_font_parses_and_rasterizes` **fails** on a
pointer-file font; all 135 `.ipa`/font fixtures are LFS pointers until
`git lfs pull`). With LFS objects fetched and Win32 stubbed *outside* the repo,
the suite is **20/20 unit tests passing** and **70/74 spec cases byte-identical**
(3 GUI cases fail only because of the audit's Win32 stub; the 1 remaining
failure is the already-documented stale `run-stremio-exit-text` expectation).

**Bottom line for the receiving architect:** treat this as a well-structured
*interpreter + loader + runtime-shim research harness* with a clean seam where
a JIT must be inserted — not as a translation layer in progress. The five
breakthroughs required (§12.11) are: (1) a block-based JIT with register
allocation and block chaining; (2) a threaded guest execution/memory-ordering
model; (3) real ObjC/Swift/Foundation object semantics at scale (or a
licensing-reviewed decision to translate Apple's own dylibs); (4) a GPU path
(Metal → D3D12/Vulkan); (5) an `mmap`-based guest VM with demand loading and
real malloc/free. Items (1) and (2) are prerequisites for near-native
performance; items (3)–(5) are prerequisites for running any real application
correctly, regardless of speed.

---

## 0. Audit methodology and evidence rules

1. **Source-first.** Every subsystem claim below cites `file:line` and function
   names from the audited tree at commit `d6b59ac`. Documentation
   (`app/spec/SPEC.md`, 1,114 lines) was treated as a *claim to be verified*,
   not as evidence; §10 lists where it is stale or self-contradictory.
2. **No repository modification.** The audited tree was never edited. Builds
   produced only the git-ignored `app/target/` directory (removed after the
   audit). All runs that needed assets absent from a fresh clone (Git LFS
   objects) or a Windows-only link surface (Win32) were performed in a
   throwaway copy at `/tmp/opencode/audit-run`, with (a) LFS objects downloaded
   via the GitHub LFS API and SHA-256-verified against their pointer files, and
   (b) empty stub `libuser32.so`/`libgdi32.so` shared libraries in
   `/tmp/opencode/win32stub` satisfying the linker without changing any source
   line. Results obtained that way are labelled *verified (audit copy)* and the
   method is stated wherever it matters.
3. **Executed checks** (§9): `cargo check`, `cargo check --tests`,
   `cargo test`, `cargo clippy --all-targets`, `cargo fmt --check`, a replay
   harness for all 74 `app/spec/cases/*.toml` spec cases, and timed runs of
   `inspect` / `run` / `run --trace` against the real Stremio sample.
4. **No invented benchmarks.** The repository contains **no benchmarks at all**
   (verified: no `Criterion`, no `#[bench]`, no bench files). §5 therefore
   reports only the audit's own measurements and clearly-labelled derivations.

---

## 1. Project overview

### 1.1 Name, purpose, and stated ambition

- **Name:** `ipa-simulator` (`app/Cargo.toml:2`), binary crate, version `0.1.0`,
  edition 2024. Repository: `FAHAD21313/IPA-Simulator`.
- **Purpose (as documented, `app/spec/SPEC.md:3-6`):** *"A Windows compatibility
  layer, written entirely in Rust, whose long-term goal is to run iOS IPA
  applications natively on Windows (no full-device emulation): a Mach-O loader,
  a Darwin-to-Win32 translation layer, and clean-room reimplementations of
  Apple's Objective-C runtime and frameworks (Foundation, then UIKit)."*
- **Audit objective restated:** exceptionally fast ARM64/ARM64e → x86-64 binary
  translation (Rosetta 2 class) + Wine-like compatibility, near-native speed,
  no VM, no iOS kernel. The gap between the documented purpose and this
  objective is assessed in §12.

### 1.2 Development stage

- **One commit** (`git log --oneline` → only `d6b59ac`), no branches, no tags,
  no CI configuration (no `.github/` directory — verified), no changelog.
- Development is recorded as **36 numbered "phases"** in `SPEC.md`
  (phase list at lines 963–1063, decisions at 1065–1114). The phases are a
  historical build log, mostly in order but with known numbering defects
  (§10). The codebase state matches **"phase 36 stopping point"**
  (`SPEC.md:835-903`): frameworks load, initializers run, deep trace stops in
  the self-return loop before any Stremio-drawn frame ("Full Stremio GUI
  operation has not been observed yet", `SPEC.md:901-903` — verified consistent
  with the audit's runs, §9.4).
- Maturity classification: **research prototype / diagnostic harness with
  production-quality pockets** (loader, error model, spec-case discipline),
  not a shippable runtime. There is no release engineering: no versioned
  releases, no `[profile.release]` tuning (§8.6), no documentation beyond
  `SPEC.md` phase log + `IMPORTS.md` classification snapshot.

### 1.3 Repository structure

```
IPA-Simulator/                       (repo root — this report lives here)
├── .gitattributes                   LFS rules: *.ipa, *.ttf, *.otf, isa_ref/*.json
├── .gitignore                       app/target/, *.exe/*.dll/*.pdb, ...
├── app/
│   ├── Cargo.toml                   single binary crate (10 lines, §1.4)
│   ├── Cargo.lock
│   ├── src/                         10 Rust modules, 33,432 lines (§1.5)
│   │   ├── main.rs        (232)     CLI: inspect/run/--trace/--gui
│   │   ├── error.rs        (80)     AppError + exit-code model
│   │   ├── package.rs     (137)     IPA/ZIP unpack + Info.plist
│   │   ├── macho.rs       (403)     Mach-O/fat parser
│   │   ├── loader.rs    (3,646)     guest memory, fixups, binds, runtimes, capture models
│   │   ├── cpu.rs       (4,080)     interpreter + trace policy + import dispatch
│   │   ├── isa.rs         (896)     A64 semantic helpers (flags, FP, div, primes)
│   │   ├── isa_tables.rs (22,170)   GENERATED decode-name table (4,429 entries)
│   │   ├── font.rs        (674)     pure-Rust TrueType (glyf) rasterizer
│   │   ├── window.rs      (755)     Win32/GDI host window (only unsafe code)
│   │   └── report.rs      (359)     text/JSON output formatting
│   └── spec/
│       ├── SPEC.md (1,114 lines)    phase log / behavioural spec (stale in places, §10)
│       ├── RULES.md (9)             working rules (autonomy, no silent stubs, batching)
│       ├── IMPORTS.md (94)          bind classification snapshot (stale counts, §10)
│       ├── cases/                   74 spec cases (*.toml + .stdout/.stderr + .in/*.ipa)
│       │                            (all .ipa fixtures are Git-LFS pointers, §9.2)
│       ├── fixtures/make_cases.py   synthetic .ipa fixture generator
│       ├── classify_imports.py      IMPORTS.md generator (uses LIEF externally)
│       ├── isa_ref/                 AARCHMRS JSON + LLVM .td sources + generator scripts
│       │                            (isa_tables.rs is generated from this; verify_isa.py)
│       └── apple_ref/               copied SDK .tbd/header text, fonts (mostly LFS),
│                                    swift_abi/ references, stremio_bundle/ symbols map
└── samples/
    ├── Stremio-2.1.4-29-plain.ipa   88,270,094 B payload — LFS pointer in fresh clone
    ├── Stremio-2.1.4-29-encrypted-altstore-pal.ipa   encrypted variant (unsupported)
    ├── stremio-manifest.json / stremio-source.json   sample provenance
```

Working-tree size of a fresh clone is 41 MB, of which the overwhelming majority
is **reference material**, not executable code: `app/spec/apple_ref/` ≈ 22 MB
(SDK `.tbd` text bundles, headers, `stremio_symbols_map.json` 1.2 MB, LFS font
pointers), `app/spec/isa_ref/` ≈ 7.6 MB (including a 5.5 MB AARCHMRS tarball
under `_src/`), while all Rust source totals ≈ 0.9 MB. The two sample IPAs and
every font/case `.ipa` (135 files, 108 unique objects) are Git LFS pointers
(128–133 bytes each) until `git lfs pull` — a first-order reproducibility fact
(§9.2, §11 R12).

### 1.4 Crates and dependencies

There is **no Cargo workspace**. One binary crate, four direct dependencies
(`app/Cargo.toml:6-10`):

| Dependency | Target | Purpose in this codebase |
|---|---|---|
| `plist = "1"` | host | Parse `Info.plist` from the IPA (`package.rs:14` `Value::from_reader`) |
| `serde = { version="1", features=["derive"] }` | host | JSON output modelling (`report.rs`) |
| `serde_json = "1"` | host | Pretty-printed `--json` reports |
| `zip = { version="2", default-features=false, features=["deflate"] }` | host | IPA unpacking in memory (`package.rs`). Deflate-only feature set: stored+deflate entries |

Transitive dependencies (`app/Cargo.lock`) are the usual `plist`/`zip` closure
(`quick-xml`, `indexmap`, `flate2`, `miniz_oxide`, `crc32fast`, `zopfli`, … —
~25 crates). **Native dependencies:** only the Windows system libraries
`user32` and `gdi32`, linked unconditionally via
`#[link(name="user32")] #[link(name="gdi32")]` (`window.rs:74-75`) for the
hand-rolled Win32 window. There are no JIT libraries (no `iced-x86`,
`yaxpeax`, `goblin`, Cranelift, LLVM), no Mach-O library (`object`/`goblin`
absent — the parser in `macho.rs` is hand-written), no concurrency runtime,
no async runtime. Everything else is `std`.

### 1.5 Source size (measured)

| Module | Lines | Role |
|---|---:|---|
| `isa_tables.rs` | 22,170 | Generated `(mask, value, name)` decode table; identification/trace naming only |
| `cpu.rs` | 4,080 | Interpreter (`step()` alone: lines 824–2981 ≈ 2,158 lines) + import dispatch (~950 lines in `run_trace`) |
| `loader.rs` | 3,646 | Guest memory, loading, fixups, fabricated runtimes, CG/CA capture models, `objc_msg_send` |
| `isa.rs` | 896 | A64 semantic primitives + 11 of the 20 unit tests |
| `window.rs` | 755 | Win32/GDI window + DIB framebuffer blit (all `unsafe` in the crate) |
| `font.rs` | 674 | TrueType parsing/rasterization (cmap 4/12, glyf simple+composite) |
| `macho.rs` | 403 | Mach-O/fat parsing |
| `report.rs` | 359 | Output formatting |
| `main.rs` | 232 | CLI + mode wiring |
| `package.rs` | 137 | IPA loading |
| `error.rs` | 80 | Error/exit-code model |
| **Hand-written Rust total** | **11,262** | (33,432 − 22,170 generated) |

### 1.6 Supported host and guest architectures

- **Guest:** ARM64 only. `MachO::parse` (`macho.rs:113-392`) accepts fat
  binaries (selecting the first slice with `cputype == 0x0100_000C`, lines
  122–155) and thin little-endian 64-bit Mach-O (`MH_MAGIC_64`, lines 165–185).
  CPU subtype is never read, so an `arm64e` slice (same cputype, different
  subtype) is accepted as plain ARM64 and its pointer-authentication bits are
  stripped at load (§3.3). `arm64_32`, 32-bit, byte-swapped, and non-ARM64
  slices are rejected with exit code 4 (`error.rs:18-26`, `macho.rs:65-69`).
  `cryptid != 0` (FairPlay/AltStore-encrypted) binaries are rejected
  (`macho.rs:302-306`) — the encrypted sample in `samples/` is therefore
  unusable by design.
- **Host:** intended Windows x86-64 (per `SPEC.md:3-6` and the Win32 window).
  In practice the *core* (everything except `window.rs`'s link attributes) is
  portable Rust and type-checks on Linux x86-64 (verified `cargo check`,
  §9.1), but the binary **fails to link on any non-Windows host** because the
  `user32`/`gdi32` link is not `cfg(target_os="windows")`-gated (verified,
  §9.1). Host CPU feature detection does not exist (`is_x86_feature_detected!`
  count: 0; no `target-cpu` configuration anywhere).

### 1.7 Current execution model (one paragraph)

`main::real_main` (`main.rs:35-105`) loads the IPA into memory, parses the main
Mach-O and every embedded framework Mach-O, then `loader::load_images`
(`loader.rs:828-1060`) copies all segments into **one flat `Vec<u8>` guest
memory** spanning from the main image base to the end of the last relocated
framework, applies chained fixups and legacy binds/rebases, assigns 16-byte
trampoline slots in a 1 MiB island above a 16 MiB bump heap, freezes software
read-only range checks, and hands the image to `Interpreter`.
`Interpreter::run_to_first_external` (`cpu.rs:2983-3081`) or `run_trace`
(`cpu.rs:3083-4035`) then loop: check host-frame sentinels (pc == 0), launch
queued dyld initializers, check the 10,000,000-instruction cap, check whether
`pc` is inside a `__stubs` range or the trampoline island (→ imported-call
event), fetch one `u32` instruction word, special-case `SVC` (→ run stops),
else call `step()` to interpret exactly one AArch64 instruction against a
Rust register file (`x[31]`, `vec_regs[32]` as `u128`, four NZCV booleans).
There is no caching of decoded or translated anything between iterations.

### 1.8 Documented architectural decisions (and their status)

From `SPEC.md` "Decisions" (lines 1065–1114) and `RULES.md`:

| Decision | Source | Audit status |
|---|---|---|
| Pure-Rust interpreter first, behind `CpuBackend` trait; "a JIT replaces it later" | `SPEC.md:1068`, code `cpu.rs:273-278` | **Still exact.** The trait has precisely one implementation. This is the single most consequential decision in the repo (§11 R1). |
| Start at `LC_MAIN`; dyld initializers not run (phase 1) | `SPEC.md:1074` | **Superseded** by phase 36: initializers now run before `LC_MAIN` (`cpu.rs:3001-3017`, `3169-3185`). `SPEC.md` "Out of scope" (lines 929–943) was never updated and now contradicts the code (§10). |
| Host window via raw Win32/GDI in Rust; no crate | `SPEC.md:1085`, `window.rs:1-2` | Implemented as decided; also the cause of the non-Windows link failure (§11 R11). |
| Clean-room reimplementations; no Apple dylibs loaded | `SPEC.md:5-6`, `RULES.md:6` | Followed: system libraries are *never mapped*; their imports are satisfied by host shims/trampolines. Licensing-wise clean; capability-wise this is the long pole (§6). |
| Fail loudly on unimplemented guest behaviour; trace placeholders are diagnostic-only | `RULES.md:6`, `SPEC.md:1092` | **Partially violated in effect**: `step()` does fail loudly (55 `unsupported` sites), but import dispatch silently returns 0 for ~2,700 symbols (§6.1) and `objc_msgSend` returns 0 for unknown selectors (`loader.rs` `objc_msg_send`, default arm). Since trace mode is the only deep execution path, placeholders *are* the de-facto product semantics today. |
| Batch ISA coverage from structured encodings; integrated runtime units, not per-crash patches | `RULES.md:7-8` | Followed visibly: `step()` families and runtime units arrive in batches (phases 20–36). |
| Generated 4,429-entry decode table from AARCHMRS JSON; identification layer only | `SPEC.md:552-570` (phase 27) | Accurate self-description. `decode_instruction` (`isa.rs:14`) is used only by the env-gated guest trace (`cpu.rs:439`) and tests — execution decode is the hand-written mask chain in `step()`. |

---

## 2. Complete execution pipeline (as implemented)

### 2.1 Architectural diagram

Stages present in code are marked `[present]`, absent stages `[ABSENT]`.
There is no stage between "decode" and "execute" — the interpreter *is* the
whole engine.

```
 HOST PROCESS (ipa-simulator binary, Rust std only)
 ═══════════════════════════════════════════════════════════════════════════

  main::real_main  (main.rs:35)
  │
  ├─[present] package::load_package (package.rs:39)
  │     fs::read(whole .ipa) → zip::ZipArchive over Cursor<Vec<u8>>
  │     Info.plist (plist crate) → bundle id/version/executable
  │     extracts main executable BYTES + EVERY framework binary BYTES  ──► Vec<Vec<u8>>
  │
  ├─[present] macho::MachO::parse ×(1+frameworks) (macho.rs:113)
  │     fat→arm64 slice · LC_SEGMENT_64 · LC_LOAD_*_DYLIB names · LC_MAIN
  │     LC_DYLD_INFO(_ONLY) · LC_DYLD_CHAINED_FIXUPS · cryptid==0 enforced
  │     clones: pkg.executable_bytes.clone() (main.rs:40), bytes.clone() per fw (main.rs:54)
  │
  ├─[present] loader::load_images (loader.rs:828)
  │     1. flat GuestMemory: Vec<u8> from min(vmaddr) .. stack_top+16MiB heap
  │        segments memcpy'ed in; gaps zero; NO mmap, NO page tables   (loader.rs:858-868)
  │     2. apply_chained_fixups fmt 6 + fmt 1(ARM64E, auth stripped)   (loader.rs:1062)
  │        parse_legacy_binds (bind/weak/lazy, unified)                (loader.rs:1270)
  │        parse_legacy_rebases (incl. DO_REBASE_ADD_ADDR_ULEB)        (loader.rs:1364)
  │     3. embedded frameworks slid into arenas above 1MiB island     (loader.rs:948-1012)
  │     4. trampoline island: 16B/slot for every non-data bind        (loader.rs:1016-1054)
  │     5. protect_range + freeze_protection (software W^X check)     (loader.rs:927-933,1058)
  │     initializers: __init_offsets else __mod_init_func             (macho.rs:334)
  │
  ├─[present] Interpreter::new (cpu.rs:402)   x[31]=0, v[32]=0, NZCV=0, sp=stack_top
  │
  └─ LOOP  run_to_first_external (cpu.rs:2983)  XOR  run_trace (cpu.rs:3083)
        │
        ├─ sentinel pc==0? → pop HostCallFrame, restore saved regs      [present]
        ├─ init_queue → jump to dyld initializer w/ lr=0 sentinel       [present]
        ├─ coop UI slice (trace+gui only)                               [present*]
        ├─ executed >= 10_000_000? → InstructionLimit error             [present]
        ├─ pc in __stubs range? → resolve_stub (adrp+ldr decode)        [present]
        ├─ pc in trampoline island? → trampoline_info (BTreeMap)        [present]
        │     └─► IMPORT EVENT: snapshot x0..x7/sp/lr, record, dispatch:
        │           Implemented(141+) → host fn in loader/cpu           [present]
        │           Identity(8) → x0 unchanged · Zero(~2700) → x0=0      [placeholder]
        │           _exit → stop · disjoint host-frame jumps for
        │           UIApplicationMain delegate / dispatch_once / blocks [present]
        ├─ fetch u32 word (bounds-checked Vec read)                     [present]
        ├─ SVC? → stop_reason=svc (NEVER executed as a syscall)         [stub]
        └─ step(word, pc)  (cpu.rs:824) ──► interpret ONE instruction
              │
              ├─[ABSENT] lifting to IR            ├─[ABSENT] CFG analysis
              ├─[ABSENT] optimization passes      ├─[ABSENT] register allocation
              ├─[ABSENT] x86-64 instruction sel.  ├─[ABSENT] encoding / emission
              ├─[ABSENT] executable memory alloc  ├─[ABSENT] translation/code cache
              ├─[ABSENT] block chaining/linking   ├─[ABSENT] profiling/adaptation
              └─[ABSENT] direct-to-host execution — host CPU executes only
                         the Rust interpreter loop itself, every iteration.
```

`*` Cooperative UI slicing exists only in trace+GUI mode (§6.5, §7).

### 2.2 Stage-by-stage trace

**IPA unpack (`package.rs:39-137`).** The entire `.ipa` file is read into a
host `Vec<u8>` (`std::fs::read`, line 40), opened as a ZIP archive, and scanned
for the single `Payload/*.app/Info.plist`. The main executable and *every*
embedded framework executable (`Payload/*.app/Frameworks/*.framework/<name>`)
are decompressed fully into memory (`framework_binaries`) — including for the
`inspect` subcommand, which never uses them. This is verified in the resource
numbers: `inspect` on the 85 MB sample peaked at **229 MB RSS** (§9.4). There
is no decompressed-size cap beyond the `zip` crate's own behaviour; a hostile
archive is bounded only by host RAM. (A security note, not a demonstrated
exploit: see §8.4.)

**Mach-O parse (`macho.rs:113-392`).** Hand-written, bounds-checked (`data.get`
everywhere, `malformed` on truncation). Fat handling selects the first
`arm64`-cputype slice (both `FAT_MAGIC` and `FAT_MAGIC_64`). Load commands
walked: `LC_SEGMENT_64` (with sections incl. `reserved2`, needed for `__stubs`
stub size), the five `LC_LOAD*DYLIB` variants (names only — libraries are never
opened), `LC_ENCRYPTION_INFO_64` (`cryptid`), `LC_MAIN` (`entryoff`),
`LC_DYLD_INFO(_ONLY)` (rebase/bind/weak/lazy ranges), `LC_DYLD_CHAINED_FIXUPS`
(range). Everything else (code signature, `LC_DYLD_EXPORTS_TRIE`, `LC_FUNCTION_STARTS`,
encryption info 32, minos, build version, UUID, source version, thread command…)
is skipped. `image_base` = `__TEXT.vmaddr` (fallback: first non-`__PAGEZERO`
segment, `macho.rs:308-316`). No signature verification of any kind exists;
`cryptid != 0` is the only gate.

**Memory mapping (emulated, `loader.rs:828-868`, `GuestMemory` 20–150).** There
is no OS mapping of guest memory. `load_images` allocates
`vec![0u8; stack_top − base + 16MiB]` and `copy_from_slice`s each segment's file
bytes to `vmaddr − base`. Consequences that matter downstream:

- The guest address space is **one contiguous host allocation** from the lowest
  segment VA. Inter-segment gaps (including unmapped holes dyld would fault on)
  read as zero and are writable unless covered by a protected range.
- `__PAGEZERO` (below `base`) faults via `checked_sub` in `offset()`
  (`loader.rs:46-52`) — the one faithful protection.
- `stack_top = align_up(seg_end, 0x1000) + 0x100000` (`loader.rs:851-853`): a
  1 MiB stack *below* `sp` initial value. The 16 MiB heap sits **above**
  `stack_top` (`HEAP_CAPACITY`, `loader.rs:152`), then the
  `ISLAND_CAPACITY` 1 MiB trampoline island, then framework arenas at 1 MiB
  alignment (`loader.rs:949, 1011`). The flat vector is grown with
  `ensure_end`→`resize(need, 0)` (`loader.rs:37-44`) — O(span) zero-fill per
  framework arena.
- Read-only enforcement is a software range list checked on every write
  (`check_writable`, `loader.rs:104-124`), enabled only after loading
  (`freeze_protection`, line 100–102, called line 1058). Ranges are segments
  whose `initprot` lacks the write bit (2) plus `__DATA_CONST` explicitly
  (lines 927–933). **Hole:** writes inside `[stack_top−16MiB, stack_top)` are
  unconditionally allowed (lines 111–114) because the stack overlaps the last
  segment's tail in this flat layout; that 16 MiB exemption window also covers
  protected bytes near the top of the last segment(s) (§11 R10).

**Dynamic linking / symbol resolution (`loader.rs:934-946, 1062-1476`).**
Two mechanisms, both resolved **eagerly at load** into
`binds: BTreeMap<u64, BindInfo>` (slot VA → symbol+library):

- *Chained fixups* (`apply_chained_fixups`, `loader.rs:1062`): imports table
  formats 1/2/3 decoded; per-segment page chains walked for pointer format 6
  (`PTR_64_OFFSET` rebase = `image_base+slide+((high8<<36)|target)`) and
  format 1 (`ARM64E`: unauthenticated rebase `target:43|high8 + slide`;
  authenticated rebase canonicalised to `image_base+slide+(raw & 0xFFFF_FFFF)`
  — **diversity/key/auth bits stripped, guest pointers are unauthenticated
  canonical VAs for the rest of the run**, format gate at line 1133). Bind
  entries record ordinal→`BindInfo` only; the slot's memory is *not* written.
- *Legacy dyld_info* (`parse_legacy_binds` `loader.rs:1270`): bind, weak-bind
  and lazy-bind opcode streams are parsed by the *same* function into the same
  map (no lazy/weak distinction survives). `parse_legacy_rebases`
  (`loader.rs:1364`) applies rebase opcodes for non-chained images (the
  NodeMobile path, incl. the `DO_REBASE_ADD_ADDR_ULEB` reading documented at
  `SPEC.md:782-788`).

System dylibs (libSystem, libobjc, Foundation, UIKit, Metal, …) are **never
loaded, mapped, or executed** — there is no copy of them in the repo and no
code path that would read one. Embedded *framework* binaries are the only
guest libraries actually loaded and relocated (slide applied to segments,
fixups, binds, stub ranges, initializers; `loader.rs:959-1012`), in
linked-library order, initializers first, main image's initializers last
(lines 1008–1014).

**Bind-slot value semantics.** Because bind slots are not patched with real
addresses, guest *loads* from them are intercepted: `load_int` (`cpu.rs:561`)
calls `bind_load_value` (`loader.rs:3206-3254`) for every 8-byte load.
Function slots return their trampoline-island address; `_OBJC_CLASS_$_X` slots
return a fabricated external class (created on demand, cached by name,
`loader.rs:1488`); metaclass slots return the metaclass; ivar-offset slots read
0; other data slots return cached 64-byte backing storage (`data_bindings`);
`__tlv_bootstrap` slots return bootstrapped TLS storage once created (§6.4).
Control flow reaching a trampoline address or a `__stubs` address is an
**import event**: the run loops detect it *before* fetching the instruction
there (`cpu.rs:3026-3058` and `3206-3216`), snapshot `x0..x7/sp/lr`, and
dispatch by symbol name (§6.1). The stub's own `adrp+ldr` pair is decoded
ad hoc for the report (`resolve_stub`, `loader.rs:3532-3560`) and never
executed.

**Instruction fetch/decode/execute.** Each iteration fetches one `u32` via
`read_u32` (bounds-checked slice copy, `loader.rs:54-61`), tests the `SVC`
encoding (`word & 0xFFE0_001F == 0xD400_0001`), advances `pc += 4`, and calls
`step(word, cur)` — a ≈2,158-line sequential mask-test chain (§3.2). A
generated 4,429-entry decode table exists (`isa_tables.rs`) but is consulted
*only* to name instructions in the env-gated guest trace
(`cpu.rs:435-472`, `IPA_SIM_GUEST_TRACE`) and in its batch test; it plays no
role in execution.

**Guest↔host transitions.** There are exactly three:

1. *Import dispatch* (per imported call): the interpreter loop itself handles
   the event in Rust (no guest-code trampoline, no ABI switch to host code —
   the host code runs *instead of* returning to the loop, then the loop sets
   `x0`/registers and continues at `lr`). A handful of symbols instead push a
   `HostCallFrame` (`cpu.rs:282-292`) with sentinel return address **0** and
   resume interpreting guest code at a callback/IMP (`_dispatch_once_f` work
   function, GCD blocks, `UIApplicationMain` delegate IMP, run-loop timers,
   display links, dyld initializers). Completion is detected by `pc == 0`
   (loop top, `cpu.rs:3097-3167`) — i.e. a guest `RET` to `lr=0`. A genuine
   guest jump to address 0 outside a host frame fetches from `GuestMemory`
   below base and faults; inside a frame it completes the frame. This sentinel
   design is simple and works for the modelled callbacks, but it means one
   shared sentinel value carries five different completion semantics via the
   `FrameCompletion` enum (`cpu.rs:295-301`).
2. *Run-loop/window pumping* (trace+GUI only): when the guest calls
   `CFRunLoopRunInMode` / enters cooperative UI mode, the interpreter calls
   Win32 message pumping (`window::pump_slice`) and may jump to due timer /
   display-link guest callbacks through host frames (`cpu.rs:627-729`).
3. *Host window show* at guest `UIApplicationMain`
   (`window::show_window`, `cpu.rs:3219-3221` policy override → `HostWindow`).

**Exception handling.** None towards the guest. Guest memory faults and
unsupported instructions are host `AppError`s that terminate the run
(exit 5, `error.rs:18-26`); in trace mode the events collected so far are
printed first (`main.rs:70-94`). There is no signal delivery, no
`@try/@catch` or C++ exception unwinding model, no `longjmp/setjmp` guest
semantics beyond what host frames accidentally provide, and no SEH/VEH
translation — because there is no native guest code to raise them. Host-side
allocation failure aborts the process (Rust default), which is exactly how the
§11 R2 loop terminates.

### 2.3 Missing or disconnected stages (summary)

| Pipeline stage (per objective) | Status |
|---|---|
| Mach-O parsing/loading | **Present** (subset: §2.2; no LC_CODE_SIGNATURE, no exports trie, no dyld compat-version logic) |
| Memory mapping | **Emulated flat buffer** — no OS VM, no demand paging, no per-page protections |
| Dynamic linking | **Replaced** by eager bind map + trampoline island + host shims; no system dylib ever loaded |
| ARM64 decoding | **Present, hand-written** mask chain (not table-driven); generated table exists for naming only |
| Lifting / IR | **ABSENT** |
| CFG analysis | **ABSENT** |
| Optimization passes | **ABSENT** |
| Register allocation | **ABSENT** (guest regs live in a Rust array; §3.4) |
| x86-64 code generation | **ABSENT** (no encoder, no emitter, no code buffer) |
| Executable memory mgmt | **ABSENT** (nothing is ever executed on the host CPU except the interpreter) |
| Guest↔host transitions | Present as in-loop host dispatch + sentinel host frames (not ABI calls) |
| Runtime dispatch | **Present** (symbol-name match in `run_trace`, ~950 lines; §6.1) |
| API bridging | Partial host reimplementations (§6); unimplemented imports return 0 |
| Exception handling | **ABSENT** towards guest |

---

## 3. Binary translation engine — deep analysis

### 3.1 Architecture verdict

**The "translation engine" is a tree-walking interpreter over raw instruction
words.** Classification against the requested taxonomy:

- Not AOT, not JIT, not a hybrid: there is no translated code artifact of any
  kind, in memory or on disk. A source-wide search finds no assembler, no
  encoder crate, no `asm!`, no emitted bytes.
- Translation granularity: **one instruction per Rust function call**, re-decoded
  from memory on every encounter. There is no basic-block, trace, function, or
  region concept anywhere in execution code (the words "basic block" occur
  only in comments about *future* batch work, `RULES.md:9`).
- The `CpuBackend` trait (`cpu.rs:275-278`) is the intended seam ("a JIT can
  implement the same trait later without touching the loader", `cpu.rs:273-274`).
  It currently abstracts only the two run-loop entry points
  (`run_to_first_external`, `run_trace`); a JIT backend would need a richer
  contract (block enter/exit, import dispatch from native code, memory
  fault recovery) than this trait expresses — the trait is a placeholder seam,
  not a designed-for-JIT interface.

### 3.2 Decode structure inside `step()` (`cpu.rs:824-2981`)

`step` is a single function of ≈2,158 lines: a sequence of
`if word & MASK == VALUE { …; return Ok(()) }` families **ordered by the phase
in which they were implemented, not by dynamic frequency**. Family order
(with line numbers): FP/SIMD pair transfers (825), GPR pair transfers (879),
load/store-exclusive + CAS (920), bitfield moves (982), EXTR (1063), logical
immediate (1088), FP/SIMD scalar unsigned-immediate transfers (1112), ASIMD
modified immediate (1128), ASIMD copy/EXT (1197), vector logical (1309), FP
data-processing 1/2/3-source + compares (1336), FMOV scalar immediate (1518),
FP 1-source + float↔int conversions (1540), ASIMD three-same integer/compare
(1651), hints (2013), ASIMD misc/unary (2019), multiply family (2529),
data-processing 2-source (2583), MOV wide immediate (2606), ADR/ADRP (2629),
B/BL (2645), B.cond (2655), CBZ/CBNZ (2664), TBZ/TBNZ (2676), BR/BLR/RET (2689),
unsigned-immediate load/store (2707), unscaled/pre/post/register-offset
load/store (2718), ADD/SUB immediate (2764), conditional select (2795),
conditional compare (2842), ADD/SUB extended register (2878), ADD/SUB shifted
register (2917), logical shifted register (2947), final fallthrough
`Err(unsupported)` (2978).

Consequences, all verifiable from the listing:

- The most frequent instruction classes in compiled code (unsigned-immediate
  loads/stores, ADD/SUB immediate, branches, logical shifted-register `MOV`)
  sit **2/3 to the end of the chain**: a common `LDR`/`STR` evaluates ~25
  preceding mask tests; a shifted-register logical op evaluates ~32. Each test
  is a handful of ALU ops on the host, so this is not catastrophic, but it is
  pure overhead that a decode table/tree would remove — and it grows with
  every added family.
- There are **55 explicit `Self::unsupported(word, cur)` exits** (counted).
  Unsupported encodings terminate the run with exit 5 — loud failure, as
  `RULES.md:6` requires, but it means ISA "coverage" is a long tail of
  per-family completeness with hard stops between families (§3.3).
- The generated `ISA_TABLE` (4,429 entries, `isa_tables.rs`) would make a
  perfect dispatch structure (it is sorted by descending mask specificity) but
  is used only to print mnemonics in the optional guest trace
  (`cpu.rs:439: decode_instruction(word).unwrap_or("<unknown>")`). Execution
  decode and identification decode are two independent implementations that
  can drift: an encoding can be *named* correctly and still execute as
  `unsupported`, or vice versa. The batch test
  (`batch_generated_table_covers_all_a64_instructions`, `isa.rs`) verifies the
  table against the JSON, but nothing verifies table↔`step()` agreement.

### 3.3 ARM64 / ARM64e instruction coverage

**Implemented families** (semantic, executed — each with architectural
intent, several batch-tested at the helper level in `isa.rs`):

- Branches: B/BL, B.cond, CBZ/CBNZ, TBZ/TBNZ, BR/BLR/RET (`cpu.rs:2645-2706`).
  Note: no `BRAA/BRAB/BLRAA/RETAA` (authenticated branches) — they fall to
  `unsupported`. Direct `pc` arithmetic uses `wrapping_add`, so authenticated
  pointers arriving via registers would be used raw (they cannot arise from
  load-time fixups, which canonicalise, but guest-computed PAC values would
  simply jump to a bogus VA and fault).
- Data-processing immediate: ADD/SUB (imm, extended-reg, shifted-reg),
  logical immediate (full `DecodeBitMasks`, `isa.rs:32`), bitfield moves
  (SBFM/BFM/UBFM incl. aliases), EXTR/ROR, MOV wide (MOVZ/MOVN/MOVK), ADR/ADRP,
  conditional select/compare. Flag semantics via `isa.rs` helpers
  (`add_with_flags`/`sub_with_flags`, `isa.rs:318-357`).
- Load/store: unsigned immediate, unscaled, pre/post-index, register-offset
  (GPR + FP/SIMD scalar byte→quadword), pair (GPR 32/64, FP 32/64/128),
  load/store-exclusive + acquire/release + CAS (single-reg), literal forms via
  the same scalar paths. **Pair CAS (CASP) explicitly unsupported**
  (`cpu.rs:948` comment + error).
- Multiply/divide: MADD/MSUB, SMADDL/SMSUBL, UMADDL/UMSUBL, SMULH/UMULH,
  UDIV/SDIV (÷0→0, INT_MIN/−1 wraps, `isa.rs:bridge` helpers at `isa.rs:142-195`),
  variable shifts LSLV/LSRV/ASRV/RORV (`cpu.rs:2583`).
- FP scalar: FMOV (imm/reg/general both directions), FADD/FSUB/FMUL/FDIV,
  FMAX/FMIN (numeric + non-numeric NaN rules, `cpu.rs:353-400`), FNMUL, FMA
  family (DP3), FCMP/FCCMP (NaN → `(F,F,T,T)`), FCVT between precisions,
  SCVTF/UCVTF, FCVTN/P/M/Z/A signed+unsigned (saturating), FRINT family.
- SIMD: modified immediate (MOVI/MVNI incl. shifted/cmov forms; FP-immediate
  `cmode=1111` form remains unsupported — loud), copy (DUP/INS/UMOV/SMOV/EXT),
  vector logical, three-same integer (ADD/SUB/CMEQ/CMGT/…, incl. FP
  three-same subset), misc/unary (REV/CNT/CLS/CLZ/ABS/NEG/RBIT, pairwise,
  narrowing/widening, FCVTN/FCVTL, ADDV/SMAXV/UMAXV/…, reductions, estimates
  FRECPE/URSQRTE/FRSQRTE/FSQRT), scalar counterparts for most.

**Known gaps (all loud `unsupported` exits, i.e. run-stopping):**

- System instructions entirely: **MRS/MSR/SYS/SYSL, barriers as executed
  instructions other than hints** — there is no DAIF/FPCR/FPSR/TPIDR/CTRVCT
  state in `Interpreter` (struct at `cpu.rs:315-334` holds only `x`, `vec_regs`,
  `sp`, `pc`, NZCV bools, counters, image, host frames, queues). Any `MRS`
  (e.g. reading `TPIDR_EL0` for TLS, `FPCR`, `CNTVCT_EL0`, `MIDR_EL1`) stops
  the run. This is a hard compatibility wall for real code that reads system
  registers — noted as R-risk in §11.
- Hints are blanket no-ops (`cpu.rs:2013-2018`): NOP/YIELD/WFE/WFI/SEV/SEVL/
  DSB/DMB/ISB-class hint encodings return `Ok(())` with no semantics (WFE/WFI
  as nop is benign single-threaded; as a future multi-threaded model it would
  spin).
- SVE/SVE2/SME, MTE, BTI-guarded branches (`XPACLRI` is a hint-nop; `BTI`
  landing pads are not checked), pointer-auth instructions, crypto extensions
  beyond whatever the three-same lane ops incidentally cover (no dedicated
  SHA/AES element paths were found in `step()`), LSE atomics beyond CAS
  (LDADD/SWP/SMIN… — the exclusive/CAS block covers `STLR/LDLAR/LDAR`,
  `STXR/LDXR`(+pair), `CAS`; LSE RMW family is not in the implemented list),
  load/store with pointer authentication (LDRA/STRA), RCpc forms, LDAPR
  variants beyond the modelled set, `FCVT` fixed-point/scale forms
  (`cpu.rs:1542` comment), `BFCVTN` (`cpu.rs:2224`), half-precision FMA exact
  rounding (via f64 approximation, `cpu.rs:1372-1373` — a *silent* precision
  deviation, unlike the loud gaps), `FMOV` FP-immediate vector `cmode=1111`.

Coverage is therefore best described as: **a broad integer/FP/SIMD base set
sufficient to execute Apple's shipping code paths encountered so far
(framework initializers included), with a long, loudly-failing tail.** The
counts that matter for a translator business case — % of dynamic instruction
mix covered — cannot be derived from the repo (no coverage instrumentation);
the guest trace (`IPA_SIM_GUEST_TRACE`, ring buffer of last N instructions,
`cpu.rs:435-472`) is the only dynamic-mix tool, and it prints only on trace
errors or under the env flag.

### 3.4 Guest register representation; register allocation; NZCV

- Guest GPRs: `x: [u64; 31]` (`cpu.rs:316`) — x0–x30 physically stored; x31 is
  context-dependent (ZR or SP) resolved per-instruction by `reg_sp`/`reg_zr`/
  `set_reg_sp`/`set_reg_zr` (`cpu.rs:528-549`). No W-register view storage;
  32-bit ops mask on write via `width_mask` (`isa.rs:25`).
- Guest vector regs: `vec_regs: [u128; 32]` (`cpu.rs:317`) — V0–V31 as host
  `u128`s. SIMD operations are implemented as **host scalar loops over lanes**
  (extract lane → Rust op → insert lane), e.g. CNT popcount per lane
  (`cpu.rs:2093`), three-same integer ops (`cpu.rs:1651+`). The host CPU's
  SSE/AVX units are never targeted; there is no NEON→SSE mapping to assess.
  FP scalar ops use host `f32`/`f64` directly (correctly rounded for the
  operations Rust/IEEE-754 host arithmetic defines identically), with
  conversions in `isa.rs:212-309` (`fp_round`, `fp_to_i64/u64` saturation,
  half↔double).
- **Register allocation: none, because there is no host code.** Every guest
  register operand is a load/store to the `x`/`vec_regs` arrays in host memory
  on every instruction. Spilling as a concept does not exist; the equivalent
  cost (array traffic + address computation per operand) is paid per
  instruction, always.
- **NZCV:** four host bools `n,z,c,v` (`cpu.rs:320-323`), updated eagerly by
  flag-setting instructions through `isa.rs` helpers. There is no lazy flag
  materialisation, no `DAIF` (interrupts masked conceptually), no `FPCR`
  rounding-mode state (FRINT/FCVT rounding comes from the *opcode*, and
  `FPCR`-directed rounding rounds — `FRINTI` etc. equivalents — fall to
  whatever the per-opcode paths implement; a guest `MSR FPCR` itself is
  `unsupported`). FP compare NaN handling follows the architecture
  (`cpu.rs:353-364`). Flags are **not** saved/restored around FP ops that
  would clobber host flags — irrelevant here since host flags are per-Rust-op.

### 3.5 Atomics, exclusives, and memory ordering

`step()`'s exclusive/CAS block (`cpu.rs:920-980`) implements load/store
exclusive, acquire/release loads/stores, and CAS with their architectural
single-thread semantics: exclusive stores **always succeed** (status 0 — no
other guest thread can interleave, by construction), CAS compares against the
compare register, stores on equality, returns the old value. Ordering bits are
no-ops (`cpu.rs:921-922` comment states this explicitly). This is *correct for
the model that exists* and *incorrect for any future threaded model* — the
SPEC phase-12 entry says the same (`SPEC.md:358-366`). There is no monitor
reservation state, no `CLREX` effect beyond the hint-nop, no LSE RMW family,
no CASP. For a JIT design the relevant observation is: the *sequential*
semantics are a subset of what x86 lock-prefixed ops + MFENCE/SFENCE would
need; nothing in the current code precludes that mapping, but nothing
anticipates it either (no memory-model tests exist, §9.3).

### 3.6 Branches, calls, block linking, translation cache, SMC, hot paths

- Direct branches: `pc` arithmetic in `step()` (B/BL/B.cond/CBZ/TBZ at
  `cpu.rs:2645-2688`). Indirect: BR/BLR/RET read the target register raw
  (`cpu.rs:2689-2706`); `x30` is the link register; RET with Rn=31 reads x30.
  **No block linking/chaining concept exists** — every branch costs a full
  interpreter loop iteration (sentinel checks, stub checks, fetch, `step()`
  call) on the host.
- Translation cache: **does not exist.** No cache of decoded forms either —
  the same `u32` at the same `pc` is re-decoded through the whole mask chain
  on every execution. Cache invalidation and self-modifying code are
  therefore non-problems *today* (the interpreter always fetch­es current
  memory), with one caveat: guest writes to read-only ranges fault
  (`check_writable`), so SMC into `__TEXT` via a data store is a run-ending
  fault rather than a handled event — faithful to dyld protections, hostile
  to the (rare) self-patching iOS binaries.
- Hot-path detection / adaptive optimization / profiling: **absent.** The only
  counters are `executed` (total) and the optional guest-trace ring buffer.
  Translation latency is identically zero because nothing is translated;
  startup latency is dominated by package loading (§5.2).

### 3.7 ABI translation

Guest→host ABI translation does not cross a machine-code boundary, so there is
no AAPCS64↔Win64 register shuffling. Host implementations read arguments from
the guest register file by convention (x0–x7, `d0–d3` from `vec_regs`,
sret pointer in x8 for the modelled cases — see the `frame`/`bounds` sret
handling in `objc_msg_send`, `loader.rs` `objc_msg_send` frame/bounds arms) and
write results back to x0 (and a few documented second words: Swift String
bridge returns `(buffer,count)` in x0/x1; `NSString`→Swift bridge likewise;
`String._fromUTF8Repairing` returns a triple in x0/x1/x2). Struct returns
beyond the modelled sret cases **read as 0** (`SPEC.md:306` phase-9 note:
"Struct/floating-point returns are not modelled; they read as 0" — FPGA return
conventions for `objc_msgSend` are the largest single ABI hole, §6.2). FP
arguments to `objc_msgSend` are passed as `[f64;4]` copied from `vec_regs[0..4]`
low halves (`cpu.rs:3355-3360`) — adequate for the hardcoded selector table,
not a general AAPCS64 FP argument model (no s0–s7/v0–v7 distinction, no stack
argument area modelling for >8 integer args — guest code that passes many
args to an *unimplemented* import still gets correct x0–x7 snapshots in the
trace record, which is why the diagnostic mode is useful).

### 3.8 Does generated machine code execute on the host CPU?

**No machine code is generated.** The host CPU executes only the Rust
interpreter binary. Every guest instruction, guest memory access, and imported
call is performed by interpreted Rust code paths: `step()` for execution,
`load_int`/`store_int`/`scalar_io` for memory (with a `Vec<u8>` allocation per
load — §5.3), and the `run_trace` match for imports. There are no embedded
host machine-code snippets, no `extern "C"` guest entry points, and no
guest-to-host calls in the machine sense. The `CpuBackend` comment ("a JIT
replaces it later", `SPEC.md:942`, `cpu.rs:273-274`) is an accurate statement
of intent and of current fact.

### 3.9 Representative ARM64 input and resulting x86-64 output

Verified live during the audit via the interpreter's own guest trace
(`IPA_SIM_GUEST_TRACE=1`, audit copy, `run --trace` on the synthetic
`hello-trace-bad.ipa` fixture):

```
0x100000400: d2800020 MOVZ_64_movewide   (x0 := 1)
0x100000404: 94000007 BL_only_branch_imm (→ _hello_external stub @ 0x100000420)
then: unsupported instruction 0xffffffff at pc 0x100000408
```

- **ARM64 input:** `MOVZ X0, #1` followed by `BL stub`.
- **Resulting x86-64 output:** *none exists.* The host executes
  `Interpreter::step`'s MOV-wide-immediate path (`cpu.rs:2606-2628`) which
  computes `set_reg_zr(0, 1)` in Rust, once per encounter, forever if looped.
  For reference only (not generated by this project), a translated sequence
  would typically be `mov rax,1` with `rax` holding the guest x0 (or no
  instruction at all under register allocation). Any audit that showed real
  emitted bytes for this project would be fabricating them.

---

## 4. Compiler and optimization quality

**There is no compiler.** This section therefore records, item by item, that
each requested component is absent, and identifies the interpreter-level costs
that stand in their place. Nothing here is a criticism of code that exists;
it is the precise inventory of what a future JIT backend must build.

| Capability | Status | Evidence |
|---|---|---|
| IR (SSA or otherwise) | **ABSENT** | No IR type exists in any module; `step()` operates directly on the guest register file. The only "IR-like" artifact is the generated *decode-name* table (`isa_tables.rs`), which carries no operands or semantics. |
| Constant folding/propagation | ABSENT (host compiler does some) | Rust/LLVM optimises the interpreter's own code; guest-level constants (e.g. `MOVZ #1; ADD x0,x0,#2`) are re-executed per encounter with full flag/register traffic. |
| Dead-code elimination | ABSENT | Every executed guest instruction pays full dispatch+execution, including dead results. |
| Liveness analysis | ABSENT | N/A without allocation; guest registers are always materialised in memory-resident arrays. |
| Instruction combining | ABSENT | — |
| Redundant load/store elimination | ABSENT | `load_int` re-reads (and allocates for) every access; no forwarding, no CSE. Bind-slot loads additionally re-resolve through `BTreeMap` + `BindInfo` clone (`loader.rs:3206-3207`) per 8-byte load. |
| Register pressure / allocation | ABSENT | Guest operands are array accesses (`x[]`, `vec_regs[]`) with per-instruction address computation; host registers are managed by LLVM for the interpreter's own benefit only. |
| Memory alias analysis | ABSENT | Stores go through `write_bytes` with a linear protected-range scan (§5.3). |
| Loop optimization | ABSENT | Interpreted loops re-decode every iteration; no loop-end detection exists. |
| Cross-block / function optimization | ABSENT | No block or function representation exists at runtime. |
| Native instruction selection | ABSENT | Guest ops map to Rust scalar code (lane loops for SIMD), never to targeted SSE/AVX/AVX-512 forms. Host feature detection: none (no `is_x86_feature_detected!`). |
| Host CPU feature detection | ABSENT | No `std::arch` feature queries in the crate; release profile sets no `target-cpu` (§8.6). |

**Interpreter-level inefficiencies that substitute for missing optimizations**
(each is a concrete, located cost — see §5.3 for the aggregated model):

1. *Redundant guest-state synchronisation is total*: because there is no
   translated code, guest state is synchronised on every instruction by
   construction (all state already lives in the interpreter's arrays).
2. *Excessive branching in decode*: sequential mask chain ordered by
   implementation history (§3.2); common ops sit near the end.
3. *Per-access heap allocation*: `read_bytes` returns `Vec<u8>` (`loader.rs:74-81`,
   `to_vec()`), called by `load_int` for every scalar load (`cpu.rs:561-577`);
   pair FP loads allocate per element too. A JIT or even a leaner interpreter
   would read inline.
4. *String cloning on hot paths*: `bind_load_value` clones the full
   `BindInfo { symbol: String, library: String }` on every bind-slot hit
   (`loader.rs:3207`); `trampoline_info` clones both strings per import event
   (not per instruction — the island range check rejects first,
   `loader.rs:3255-3263`).
5. *Checked-everything memory path*: `offset()` + slice `get` + per-store
   linear scan of protected ranges (`loader.rs:46-61, 104-124`) — correct and
   safe, entirely unoptimised (no base+offset unchecked reads, no range index).

The reachable conclusion is not "the optimizer is weak" but "there is no
optimizer, and the interpreter's own constant-factor costs (items 2–5) would
need removal even if a JIT were wrapped around block entry/exit today."

---

## 5. Performance audit

### 5.1 What exists to measure

The repository ships **zero benchmarks** (verified: no Criterion, no
`#[bench]`, no bench harness, no perf scripts). `SPEC.md` contains exactly two
kinds of numbers: instruction counts for specific traces (e.g. "8 instructions
to `_objc_opt_self`" — superseded by initializers, §9.4) and the phase-36
status paragraph (1,052 instructions to the first external call; 100k calls /
2.44M instructions "cleanly"; ~244k calls / ~7.05M instructions at the
self-return loop). The audit re-measured wall time and RSS for those same
points (§9.4); instruction counts matched SPEC exactly where SPEC was current.

### 5.2 Verified measurements (audit host, release build, audit copy)

Release binary: 2.9 MB (`target/release/ipa-simulator`), built with the
crate's default release profile (no LTO/PGO/`target-cpu` — §8.6), linked
against audit Win32 stubs (§0). Timings are single runs with `/usr/bin/time -v`
(wall + maximum RSS of the process). This host's CPU model was not recorded by
the audit tooling beyond `x86_64`/`Linux 7.0.0-44-generic`; treat absolute
rates as host-relative.

| Command (Stremio 2.1.4 plain IPA, 88,270,094 B) | Wall | Max RSS | Instructions | Events |
|---|---:|---:|---:|---:|
| `inspect` | 0.78 s | 229 MB | — (no execution) | — |
| `run` (to first external) | 0.85 s | 466 MB | 1,052 | 1 (stops: `_malloc`) |
| `run --trace` (default cap) | 0.86 s | 466 MB | 7,750 | 100 |
| `run --trace --max-calls 100000` | 1.40 s | 542 MB | 2,442,443 | 100,000 |
| `run --trace --max-calls 200000` | 2.03 s | 605 MB | 5,642,437 | 200,000 |
| `run --trace --max-calls 1000000000` (ulimit −v 4 GiB) | 7.68 s → **abort** | 3,359 MB at abort | (stuck pre-10M cap; zero-progress loop) | unbounded (see §11 R2) |

Derived quantities (*derived*, shown arithmetic):

- **Startup + load cost ≈ 0.78–0.85 s** for this IPA (inspect→run delta is
  only ≈0.07 s of loader+1k instructions). I.e. ~90% of the 0.85 s `run` wall
  is *not* execution: whole-file read, ZIP inflation of main + 4 framework
  binaries, Mach-O parse clones, flat-memory zero-fill and fixup walks.
- **Marginal trace throughput:** between the 100k and 200k runs:
  Δ3,199,994 instructions and Δ100,000 events (each event = snapshot +
  `String` clones + ~14 lines of formatted output into a growing `String`,
  §8.5) in Δ0.63 s ⇒ **≈5.1 M guest instr/s**. Between 100 and 200k:
  Δ5,634,687 in Δ1.17 s ⇒ **≈4.8 M instr/s**. Report as **≈5 M instr/s
  marginal, trace mode, this workload/host** (*derived*). This is an
  *upper-bound-flavoured* number for raw interpretation because the workload
  is import-call-dense (mean ~25–28 instructions/call): it excludes neither
  event-formatting cost nor the `read_bytes`-allocation cost, both of which
  are inside the measured slope.
- **Output volume:** the 100k trace produced 1,400,004 lines (14 lines/event)
  — formatting is `String::push_str` into one unbounded buffer
  (`report.rs:256+`), part of the measured slope and of the §11 R2 blow-up.
- **Translation throughput:** undefined (nothing is translated).
  **Translation-cache hit rate:** undefined (no cache).
  **Generated code size:** 0 bytes. **Code-cache misses:** N/A.

### 5.3 Bottleneck inventory (code-located, in expected impact order)

1. **Interpretation itself.** Every guest instruction = loop-top checks +
   fetch + `svc` test + `step()` call + a mask-chain walk (§3.2) + Rust
   execution against memory-resident guest registers. This dominates; the
   ≈5 M instr/s ceiling is its symptom. No incremental fix changes the class.
2. **Per-instruction stub/trampoline probes.** Before *every* instruction the
   loops test `in_stub_range(pc)` (linear scan over per-image ranges,
   `loader.rs:3562-3566`) and `trampoline_info(pc)` (island range reject or
   `BTreeMap` get, `cpu.rs:3026-3058` / `3206-3216`), plus host-frame sentinel
   and initializer/coop checks. Cheap individually; multiplied by every
   instruction forever.
3. **Heap allocation per load.** `read_bytes` → `to_vec()` per scalar load
   (`loader.rs:74-81` via `load_int cpu.rs:574`), per FP/pair element. At
   ~2.4k loads per 100k-call segment this is a measurable fraction of the
   slope and a hard latency/allocator-pressure floor for any tuning attempt
   that keeps the interpreter.
4. **Tree-map resolution per bind-slot load.** `bind_load_value`:
   `BTreeMap<u64, BindInfo>` search (log₂(~10⁴ binds across images) ≈ 13–14
   comparisons) + full `String` clone on hit (`loader.rs:3207`), invoked for
   *every* 8-byte integer load (`cpu.rs:563-567`) — i.e. effectively every
   pointer load in guest code.
5. **Per-store protection scan.** `check_writable` linear-scans all protected
   ranges on every guest store (`loader.rs:116-123`).
6. **Bounds-checked fetch path.** `offset()` + slice `get` + 4-byte copy per
   instruction fetch (`loader.rs:46-61`).
7. **SIMD scalarisation.** NEON lane ops are Rust scalar loops over `u128`
   lane extracts (`cpu.rs:1651+, 2019+`), not host vector instructions; FP
   `f16` paths convert through `f64` (`isa.rs:239-309`).
8. **Startup/memory scaling.** Whole-IPA read + full extraction of all
   framework binaries even for `inspect` (`package.rs:40`, framework loop),
   per-image `MachO.data` clones (`main.rs:40,54`), flat guest `Vec` spanning
   main base → last framework end with zero-filled gaps and `resize`-growth
   (`loader.rs:858, 975, 1045-1048`). Measured consequence: 229 MB RSS to
   *inspect*, 466 MB to reach the first import (§5.2). This is O(total image
   span), not O(mapped pages), and grows linearly with every added framework.
9. **Trace-mode output accumulation.** Events are stored as owned `String`s
   in a `Vec` with no cap tied to progress (§11 R2), then formatted into one
   `String`. Relevant only to trace mode, but trace mode is the only deep
   execution mode.

Explicitly *not* bottlenecks today (because the relevant machinery does not
exist): dispatcher overhead in the JIT sense, translation-cache misses,
guest-state synchronisation at block boundaries, host↔guest ABI transition
cost (dispatch is in-process Rust calls), instruction-cache pressure from
generated code (the interpreter's own icache footprint is the image of a
2.9 MB binary).

### 5.4 Comparisons that cannot be made (and numbers that must not be quoted)

- **Native x86-64 baseline:** no native build of any workload exists in the
  repo to compare against; the audit did not fabricate one.
- **QEMU user-mode / Rosetta 2:** neither was run (Rosetta 2 is not available
  on this Linux host; QEMU was not installed/used). For orientation only —
  labelled *estimate, not measured*: native cores sustain on the order of
  10⁸–10⁹ simple instructions/s; a ≈5×10⁶ instr/s interpreter is therefore
  plausibly **20–200× slower** than native execution of the same stream
  before any compatibility-layer overhead. Any tighter claim would require
  running the same guest workload under a real translator, which the audit
  did not do. The honest statement is the architectural one (§12.6): the
  gap is not closable by tuning the interpreter.
- **Cold vs warm:** there is no warm state (no cache); every run re-pays full
  load cost. The 1,052-instruction `run` and the 200k-call trace differ in
  wall by only ~1.2 s, i.e. startup dominates until multi-million-instruction
  depths.

### 5.5 Benchmark quality verdict

There are no benchmarks to audit for representativeness — itself a finding
(§11 R13): the project's headline objective is *speed*, and the repo contains
no perf harness, no baseline, and no regression gate for the one quantity the
objective is about. The spec-case suite (74 cases, §9.3) validates *output
bytes*, not time. The audit's §5.2 table is offered as the seed of such a
harness, not as a substitute for one.

---

## 6. iOS compatibility layer

Status taxonomy per subsystem: **Verified** = observed working in audit runs;
**Implemented-unverified** = real code exists, not exercised to a trustworthy
conclusion here (often because the path needs the Win32 window, exercised only
via the project's own approved spec cases on Windows); **Partial** = some real
semantics, major pieces missing or fake; **Stub** = placeholder behaviour;
**Missing** = no code path.

### 6.1 Import dispatch — the centre of the design

All imported-call handling lives in one match inside `run_trace`
(`cpu.rs:3254-4035`-ish; policy decision at `cpu.rs:217-227`):

```rust
pub fn return_policy_for(symbol: &str) -> ReturnPolicy {
    if IMPLEMENTED_SYMBOLS.contains(&symbol) || crate::loader::cpp_string_symbol_known(symbol) {
        ReturnPolicy::Implemented
    } else if symbol == "_exit" {
        ReturnPolicy::NeverReturn
    } else if IDENTITY_RETURN_SYMBOLS.contains(&symbol) {
        ReturnPolicy::Identity
    } else {
        ReturnPolicy::Zero
    }
}
```

- `IMPLEMENTED_SYMBOLS`: **141 entries** (`cpu.rs:73`, declared `[&str; 141]`),
  spanning libobjc (`_objc_opt_self`, `_objc_msgSend*`), Swift runtime glue cited
  by name, `CommandLine` getters, libSystem allocation/string/math subset,
  CFRunLoop/CFData/CFString/CG*/CT*/CA capture APIs, libdispatch queue/block
  subset, Swift Concurrency executor singletons, libc++ `operator new/delete`,
  `__next_prime`, `sysctlbyname`, pthread mutex/cond *names* (no-op bodies).
- `cpp_string_symbol_known` (`loader.rs:231-276`) pattern-matches
  `std::__1::to_string` integral overloads and ~20 `basic_string<char>`
  member functions (construction, assign/append/push_back, c_str/data/size/
  length/empty/compare/resize) onto a documented SSO/long-string layout model
  (`loader.rs:1786-2040`). *Implemented-unverified* beyond identifier-level
  exercise; the model itself is carefully documented in `SPEC.md:797-809`.
- `Identity` (8 symbols, `cpu.rs:33-42`): retain/release-family returns x0
  unchanged — a *referentially transparent* fiction that is safe for retain
  counting in narrow paths and wrong in general (no refcount storage exists
  behind it; `_swift_retain` on a fabricated HeapObject whose refcount word the
  guest then decrements will drift).
- `Zero` (everything else): `x[0] = 0`, no other register/memory/stack effect
  (`cpu.rs:3255`). Against the Stremio main image's **2,851 unique bind
  symbols** (`spec/IMPORTS.md:4`, classification of the sample binary;
  implemented share there is tabulated as 24 — *stale*: the count grew to 141
  in `cpu.rs` without regenerating `IMPORTS.md`, §10), the honest coverage
  figure is **141 (+string-pattern family) of 2,851 ≈ 5%** with real bodies,
  8 identity, 1 never-return, and **≈2,700 returning literal 0**. Framework
  binds add thousands more on the same terms.
- Crucially, `run_to_first_external` (non-trace `run`) never dispatches at
  all: the first import — implemented or not — stops the run
  (`cpu.rs:3026-3058`). "Implemented" semantics exist **only** in trace mode.
  There is no product-mode execution past the first import.

### 6.2 Subsystem matrix

| Subsystem | Status | Evidence / notes |
|---|---|---|
| FAT Mach-O (arm64 slice) | **Verified** | `macho.rs:122-155`; Stremio inspect/run exercised |
| Thin LE 64-bit Mach-O | **Verified** | `macho.rs:165-392`; all synthetic fixtures |
| Encrypted Mach-O (`cryptid≠0`) | Rejected by design | `macho.rs:302-306`; encrypted sample present, unusable |
| Segments, `__PAGEZERO` non-mapping | **Verified** | `loader.rs:833-868`; below-base faults via `checked_sub` |
| Chained fixups fmt 6 (`PTR_64_OFFSET`) | Implemented, exercised on Stremio | `loader.rs:1062+` |
| Chained fixups fmt 1 (ARM64E) | Implemented (auth stripped) | `loader.rs:1133+`, `SPEC.md:367-372`. Stripping is a *semantic choice*: guest never sees PAC'd pointers; `BRAA` etc. unsupported, so auth is losslessly removable only because nothing checks it |
| Legacy bind/lazy/weak opcodes | Implemented (unified) | `loader.rs:1270+`; lazy semantics (deferred resolution) not modelled — all slots pre-mapped to trampolines |
| Legacy rebases | Implemented | `loader.rs:1364+`; NodeMobile path documented `SPEC.md:782-788` |
| dyld (system libraries) | **Stub-by-absence** | System dylibs never loaded; `__availability_version_check` shimmed to iOS 17.0.0 (`loader.rs:3269+`); no `LC_RPATH` resolution, no weak-link semantics, no flat/weak binding modes |
| Embedded framework loading + initializers | **Verified (partial depth)** | `loader.rs:948-1014`; MobileVLCKit/NodeMobile initializers execute ≥5.64M instructions in audit traces before the §11 R2 loop |
| Darwin syscalls (`SVC`) | **Stub (terminating)** | `svc` records an event and stops (`cpu.rs:4006-4016` trace path); no syscall is ever serviced. Syscall-shaped work happens only when it arrives as a *named import* (e.g. `_write`) |
| Darwin ABI / AAPCS64 | Partial | x0–x7 + d0–d3 + x8-sret for modelled calls (`cpu.rs:3355+`); no stack-arg area, no general FP/SIMD arg model, struct returns read 0 (§3.7) |
| libSystem / libc subset | Partial | `malloc/calloc/realloc` bump-allocator over 16 MiB heap (`loader.rs:1699-1722, 2184+`), `free` = no-op returning 0 (`cpu.rs:3398`); `memcpy/memmove/memset/bzero/__memcpy_chk`, `strlen/strcmp/strncmp` (chunked copies, guest-length caps), `cos/sin/cosf/sinf` (host libm), `sscanf` subset (`loader.rs:2041+`), `mach_timebase_info` 1:1, `CCRandomGenerateBytes` = deterministic SplitMix64 stream seeded with a constant (`loader.rs:896, 2207+` — *not* cryptographic; comment admits it), `write(1,2)` → host stdout/stderr (`loader.rs:2241+`). **Verified exercised:** `malloc/memcpy/free` dominate the Stremio initializer trace (§9.4) |
| libc++ new/string | Partial | `__Znwm/__Znam/__ZdlPv/__ZdaPv` → bump heap / no-op; `std::__1::__next_prime` real (Miller–Rabin, `isa.rs:358-406`, batch-tested); string model per §6.1 |
| pthreads | **Stub** | `pthread_mutex_*`/`pthread_cond_*` return 0 with no state (`cpu.rs:3928-3945`); **`pthread_create` is not implemented at all** — a guest thread-create import returns 0 via the Zero policy and the caller's thread pointer stays zero. No guest threads exist (§3.5) |
| Grand Central Dispatch | Partial (single-threaded emulation) | Queues as token objects; main-queue async blocks FIFO-drained on run-loop turns; sync/other-queue/async_f execute blocks *immediately on the calling host thread* via host frames (`cpu.rs:3298-3343`, `loader.rs:2529-2603`). Deadlock, QoS, semaphores/groups: absent |
| Objective-C runtime | **Partial/fabricated** | Classes are fabricated structs in guest heap (isa/superclass/cache/data layout validated weakly, `loader.rs:1488-1551, 1573+`); `_objc_opt_self` patches superclass/cache slots; `objc_msgSend` dispatches a **hardcoded table of ~37 selectors** (`alloc/init/retain/autorelease/release/class`, NSUserDefaults singleton+empty getters, UIFont font factories, CALayer capture setters/getters, display-link start/stop) and returns 0 for everything else including nil-safe paths (`loader.rs:2960-3144`). No method-list walking for general dispatch (only `find_imp loader.rs:3158+` for the delegate-launch and display-link paths), no categories/protocols/associated objects/`class_addMethod`, no `[NSObject isKindOfClass:]` semantics beyond name checks. `objc_msgSendSuper2` unwraps struct first field only |
| Swift runtime | Partial/fabricated | `_swift_allocObject` (canonical HeapObject: metadata@+0, refcounts@+8 — phase 36), `_swift_initStaticObject`, witness tables = cached zeroed 32 B records (`loader.rs:3407+`), type metadata = cached records with template-prefix instantiation trampoline that itself resolves to the Zero policy (`loader.rs:3386+`, `SPEC.md:514-524`), `getTypeByMangledName*` scans for `So<N><name>C` or symbolic refs and fabricates classes/records zero-filled beyond count stamps. ARC at the edges is the Identity policy fiction (§6.1). **No real metadata instantiation, no protocol conformance runtime, no existential boxes.** |
| CoreFoundation | Partial | RunLoop singleton object + source/timer bookkeeping counters + bounded `RunInMode` turns (timeout capped 50 ms/turn; `CFRunLoopRun` bounded to 3 timeouts — `cpu.rs:622-745`, `loader.rs:2267-2316`); `CFData/CFString` host-side stores (`loader.rs:2636+`); `CFDictionaryCreateMutable/SetValue` a real map (one of the few); `CFRelease` no-op; `CFRelease`-correct lifetime: none. The other ~50 CF C-API symbols in the sample binary: Zero |
| Foundation | **Stub-partial** | Bridges String↔NSString shallow copies between two fabricated layouts (`loader.rs:1579-1665`); `Locale.preferredLanguages` = constant `["en-US"]` array; `NSUserDefaults` singleton with permanently-empty store; `String._fromUTF8Repairing` real UTF-8 repair (`loader.rs:278+`). Dates, URLs, Data, JSON (`NSJSONSerialization`), bundles, notifications, operations: Zero/absent |
| UIKit | **Stub-partial (capture model)** | `UIApplicationMain` (exact Swift symbol) → host window and/or delegate IMP jump (`cpu.rs:474-521` `begin_ui_main`, `loader.rs:3158+` `find_imp`); UIView/CALayer *state* captured via the msgSend table into host `CaNode`s (§7). No UIViewController lifecycle, responder chain, gesture/touch synthesis, trait collections, safe areas, storyboards/xibs, or UIKit C-API bodies (81 symbols in sample: Zero) |
| CoreGraphics | Partial (capture model) | CGColor objects with stored components, CGDataProvider/CFData plumbing, CGImage (provider pixels or recorded ops), CGBitmapContext recording ops + CTM stack, `CGContext*` recorders, CGAffineTransform makers (`loader.rs:2330-2928`). Rasterisation is the project's own (§7), not CG semantics (no PDF, no CGPath rendering beyond recorded rects/images/text, no colour-space management beyond storing components) |
| CoreAnimation | Partial (capture model) | `CATransaction` depth/dirty flag, layer tree mirror (frame/bounds/position/background/opacity/contents/hidden/sublayers), display-link tokens (`loader.rs:2343-2528`). No animations, media timing beyond `CACurrentMediaTime`, compositing semantics beyond flatten+alpha (§7) |
| Metal | **Missing** | `Metal.framework` is in Stremio's linked libraries (audit inspect output, §9.4) and every `MTL*` import takes the Zero policy. No device, no command buffers, no shaders. Any Metal-using app fails silently into zeros |
| Audio (AVFAudio/CoreAudio/AudioToolbox) | **Missing** | Zero policy for all symbols (MobileVLCKit audio paths included) |
| Networking (CFNetwork/URLSession) | **Missing** | No socket/syscall layer exists to build it on (§6.4) |
| Filesystem (guest) | **Missing** | No `open/read/stat/dlopen` guest APIs implemented; the only filesystem access is host-side IPA reading (`package.rs`). Guest `fopen` → Zero |
| Virtual memory (guest APIs) | **Missing** | `mach_vm_*` not implemented; guest VM is the flat buffer (§2.2) |
| TLS | Partial | `__tlv_bootstrap` allocates one zeroed block per descriptor, stores pointer in descriptor slot, returns it (`loader.rs:1686+`). Single-threaded assumption load-bearing (no per-thread storage, no `TPIDR` reads possible — MRS unsupported) |
| Signals & exceptions | **Missing** | §2.2: faults terminate the host run; no guest signal/exception delivery, no ObjC `@try` unwinding, no C++ EH personas (host frames cover only modelled callbacks) |
| App lifecycle | Partial (one transition) | Only `application:didFinishLaunchingWithOptions:` is jumped to (via class-registry + method-list walk, `cpu.rs:474+`). No scene lifecycle, backgrounding, memory-pressure, orientation, or termination callbacks |
| Touch/input translation | **Stub** | Host mouse/key events increment a pending-event counter consumed as run-loop "handled source (4)" (`window.rs` event path, `cpu.rs:634`). Coordinates, gestures, hit-testing, key codes: not translated to guest objects |
| Windows API integration | Partial (display only) | Hand-declared Win32/GDI window (`window.rs:74-155` extern block); message pumping integrated with CFRunLoop turns. No Win32 equivalents for Darwin APIs beyond window+`write`+timing |

### 6.3 What this means for real-world applications and games

- **Deterministic ceiling rather than graceful degradation:** because unknown
  imports return 0 *silently* (not the loud failure `RULES.md:6` mandates for
  instructions), a real app does not stop at its first unsupported subsystem —
  it proceeds on fabricated zeros (null URLs, empty dictionaries, failed
  allocations that read as null pointers) and fails later, elsewhere, with
  symptoms unrelated to the cause. For a diagnostic harness this is a feature
  (deep traces); for an end-user runtime it is the worst failure mode. The
  code is honest about this (`SPEC.md:115-116`: "Returning 0 is a placeholder,
  not an implementation"), but any downstream consumer must not mistake
  trace-mode survival for compatibility.
- **The 10,000,000-instruction run cap** (`INSTRUCTION_LIMIT`, `cpu.rs:6`)
  applies to *every* execution mode including deep traces. The audit's
  200,000-call trace already consumed 5,642,437 instructions still inside
  framework initializers; a full Stremio launch (main init + delegate +
  first frame) cannot be expected to fit in 10M (§9.4). This cap alone —
  independent of the §11 R2 loop — makes "run a real app" impossible today.
- **Games are unreachable**: Metal missing + no threads + no audio + 10M cap
  is a sufficient refutation on its own. Even UIKit-only apps hit NSRunLoop/
  Foundation zeros within the first screens.

### 6.4 Apple-library, encryption, signing, and licensing assumptions

- **No Apple binary code is shipped or executed**, except: (a) the user-supplied
  IPA under test (Stremio sample in `samples/`, fetched from `dl.strem.io` per
  `SPEC.md:1069` — redistribution rights in the private repo are the owner's
  affair), (b) Apple SDK *reference text* in `app/spec/apple_ref/` (`.tbd`
  stubs, headers, official SF fonts — the latter under Apple's font licence;
  SF-Arabic is `include_bytes!`-embedded into the binary, `font.rs:12-13`),
  (c) AARCHMRS ISA JSON under its upstream licence notice
  (`app/spec/isa_ref/LICENSE_NOTICE.html`).
- **Encryption:** FairPlay-encrypted binaries (`cryptid=1`, e.g. App Store
  IPAs and the included AltStore-PAL sample) are *rejected*, correctly, since
  decryption requires platform keys. The entire test corpus is therefore
  necessarily built from decrypted/plain IPAs — a real-world distribution
  constraint the project objective must acknowledge: **most real IPAs cannot
  legally or technically be fed to this loader.**
- **Code signing:** never verified (`LC_CODE_SIGNATURE` ignored). For a
  research runner this is acceptable; for anything claiming iOS
  compatibility semantics (entitlements, hardened runtime, library
  validation) it is a gap: guest code runs unsigned with the host user's
  privileges, bounded only by the interpreter's own memory checks (§8).
- **Clean-room stance** (`RULES.md:6`) is consistently applied to *code*, with
  one nuance: fabricated class/metadata layouts are derived from observed
  guest behaviour and public ABI references in `apple_ref/` — legitimate
  reverse engineering, but it means every fabricated layout is a hypothesis
  that real Apple runtime code (if ever loaded) would violate. The architecture
  cannot later "just load libobjc.dylib" without invalidating the trampoline/
  fabrication model (§12.10 Q6).

---

## 7. Graphics architecture

**There is no GPU path.** No Metal API surface, no D3D11/D3D12, no Vulkan, no
`wgpu`, no shader compiler, no SPIR-V/HLSL/MSL translator exists in the tree
(source search for `Metal|MTL|Vulkan|D3D|wgpu|shader` returns only ISA-table
name strings). What exists is a *capture-and-rasterise* model:

1. **Capture (host-side models in `loader.rs`).** Guest CoreGraphics/QuartzCore/
   CoreAnimation/UIKit calls that are implemented record state into host
   `BTreeMap`s keyed by fabricated guest pointers: colours (`cgcolors`),
   views/layers (`CaNode` tree with frame/background/opacity/hidden/contents/
   children, `loader.rs:682-712`), bitmap contexts (`CgContext` with CTM,
   fill colour, gstate stack, recorded `DrawOp`s), images (`CgImage`: either
   provider pixel bytes or recorded ops), fonts/text (`ct_fonts`,
   `ct_attrstrings`, `ct_lines` recording text+size+colour+origin).
   `objc_msgSend` selectors (`setFrame:`, `setBackgroundColor:`, `addSubview:`,
   …) feed the same model (§6.2). Recording is the *entire* semantics: there is
   no CGContext rasterisation at capture time, no layer compositing, no
   tiling, no backing-store retention beyond the maps.
2. **Flatten (`loader.rs:323-510` `flatten_nodes`/`expand_ops`, `2409-2420`
   `flatten_visible`).** On demand (window show / dirty commit), the tree is
   walked with accumulated parent transforms, multiplied opacity, hidden-subtree
   culling; context/image ops are recursively expanded (depth-capped) into
   absolute `FlatOp::{Fill,Text}` in window coordinates.
3. **Rasterise (`window.rs`).** A CPU framebuffer (`Vec` of 32-bit pixels,
   `window.rs:500-525`) is alpha-blended per rect, glyphs rasterised by the
   pure-Rust TrueType engine (`font.rs`: cmap 4/12, glyf outlines, winding
   rasterizer) with a glyph cache (`Mutex<HashMap>`), then blitted whole-frame
   via `SetDIBitsToDevice` (GDI DIB). Legacy fallback path draws solid + GDI
   text (`CreateFontW`/`DrawTextW`). Presentation is a fixed **440×800** window
   (`WINDOW_W/H`, `window.rs`) — portrait phone-shaped, not the guest's
   display geometry; no vsync, no frame pacing beyond the 16 ms cooperative
   pump slice (`cpu.rs:691`) and 5 ms `Sleep` in the pump (`window.rs:657`).

**Can this approach native performance? No — by construction, twice over.**
First, the CPU side: capture is O(1) map inserts, but flatten+rasterise is
O(scene) CPU work per presented frame with full-frame GDI blits; any
animation-driven app re-pays it per commit, and the interpreter feeding it is
itself capped at ≈5 M instr/s (§5.2). Second, the API side: Metal — the only
path modern iOS games and most camera/AR features use — has *zero* implemented
symbols, so there is nothing to accelerate. A realistic graphics roadmap
(Metal capture → D3D12/Vulkan backend with MSL→HLSL/SPIR-V shader translation
and pipeline caching) is a new subsystem comparable in size to the entire
current `loader.rs`, not an optimisation of this one (§12.11 #4). CPU-GPU
synchronisation, texture upload copies, and render-pass translation — the
usual GPU-path questions — do not arise because there is no GPU work; the
analogous costs here are map-lookup capture, tree flattening, and the
full-frame DIB copy, all CPU-bound and all downstream of the interpreter cap.

Fonts sub-note (verified): SF-Arabic is embedded (`include_bytes!`,
`font.rs:12-13`); SF-Pro loads at runtime from three *relative* candidate
paths (`spec/apple_ref/...`, `../spec/...`, `app/spec/...`, `font.rs:538-562`)
and is leaked to `'static` (`Box::leak`) for process lifetime; `FontKind::SfMono`
falls back to the **Pro** font (`font_for`, `font.rs:565-570`) — monospaced
text therefore renders in a proportional face (a real, if cosmetic, fidelity
bug). On a fresh clone without LFS, both fonts are pointer files and text
renders with no glyphs at all (§9.2).

---

## 8. Rust code quality and safety

### 8.1 `unsafe` inventory

`unsafe` is confined to **one module**: `window.rs` (34 `unsafe` sites by
token count: one `unsafe extern "system"` block declaring 29 Win32 functions
at `window.rs:77-155`, plus per-call `unsafe {}` blocks, each with a `SAFETY`
comment per house style, e.g. `window.rs:508-525`). Every other module is
100% safe Rust (the two textual hits for "unsafe" outside `window.rs` are the
`COMMANDLINE_UNSAFE_ARGV` identifier, `cpu.rs:65`, and a comment). The
`WndProc` alias documents its contract inline (`window.rs:22`). This is an
exemplary containment profile *for the code that exists* — with two caveats:
(a) the Win32 declarations are hand-written against the author's knowledge of
the ABI (no `windows` crate to check against); struct layouts `Rect/Point/Msg/
PaintStruct/WndClassW` (`window.rs:25-72`) are plausible for x86-64 Windows but
unverified by any test in-repo; (b) `resource_ptr(32512)`-style casts for
`MAKEINTRESOURCE` constants (`window.rs:689-691`) are the standard idiom but
rest on the same trust.

### 8.2 Memory-safety-relevant design

- **No executable memory exists**, so the classic JIT hazards (W^X violations,
  RWX pages, I-cache/D-cache synchronisation, stray-write code corruption via
  host pointers) are absent by vacuity. Guest code corruption is instead
  guarded in software (§2.2) with the documented 16 MiB stack-window exemption.
  When a JIT is added, *all* of §8.2's comfort must be re-earned: the current
  code has no `VirtualAlloc/VirtualProtect` usage, no page-protection policy,
  and the flat-`Vec` guest memory model (host base pointer + checked offsets)
  is incompatible with JIT native addressing without a redesign (§12.10).
- **Guest memory access from safe Rust** is uniformly bounds-checked
  (`data.get(...)` → `MemoryFault`), which is why the interpreter can safely
  execute hostile guest bytes. The cost is §5.3 items 3–6.
- **Pointer provenance/aliasing on the guest side** is emulated, not real:
  guest pointers are `u64` VAs into the flat buffer; `offset()` uses
  `checked_sub` then `as usize` (`loader.rs:47`) — on a 64-bit host this is
  exact (span ≪ 2⁴⁸); a 32-bit host build would truncate, but the crate only
  targets x86-64 in intent (and does not link elsewhere anyway, §1.6).
- **Host-side leaks by design:** bump heap never frees (§6.2: `free` no-op),
  SF-Pro font bytes `Box::leak`ed (`font.rs:553`), trampoline/data-binding/
  metadata caches grow monotonically (`LoadedImage` maps, `loader.rs:539-588`).
  All bounded by process lifetime; the 16 MiB heap cap converts unbounded
  guest `malloc` into silent null returns (`host_malloc` returns 0 on
  exhaustion, `loader.rs:1699-1706`) rather than a fault — guest code that
  null-checks survives; code that doesn't, faults at a misleading pc.

### 8.3 Ownership, lifetimes, error handling, panics

- **Ownership architecture is pragmatic and mostly sound:** `LoadedImage`
  owns guest memory + ~25 `BTreeMap` registries; `Interpreter` owns the image
  and borrows nothing across host frames (saved state is copied `u64` arrays,
  `cpu.rs:282-292`). The one lifetime smell is the font `Box::leak` (§7) and
  `OnceLock` statics in `window.rs`/`font.rs` (process-lifetime singletons
  with `Mutex` poison recovery in `stored_hwnd`, `window.rs:198+`).
- **Error model is clean:** one `AppError` enum with spec-fixed Display strings
  and exit codes 2/3/4/5 (`error.rs:7-72`), threaded with `AppResult`; guest
  execution errors carry a parallel `ExecError{stop, app}` (`cpu.rs:266-269`)
  so trace mode can print partial output before failing (`main.rs:70-94`).
  *But* the host-implementation layer systematically **swallows faults into
  0**: `.ok()` on guest writes in e.g. `CGColorGetComponents` dispatch
  (`cpu.rs:3553-3561`), sret `frame/bounds` writes (`loader.rs` `objc_msg_send`
  frame arm), `alloc_object` isa stamp. A guest fault inside an "implemented"
  import thus masquerades as a successful null return — the opposite of the
  loud-failure rule, relocated one layer up.
- **Panic paths:** `.unwrap()` count in hand-written code: **0** (verified by
  count). `.expect(`: 5 sites, all on checked invariants (init-queue pops
  `cpu.rs:3002, 3170`; test code; font parse in test). Arithmetic is mostly
  `wrapping_add` on guest values (correct for a VM), with plain `+` in some
  host-side computations that would panic in debug / wrap in release on
  overflow — no overflow-checks profile is set, so debug/release semantics
  differ silently there. The one *reachable* process-abort found by the audit
  is allocation failure in the §11 R2 loop (Rust aborts; verified,
  `memory allocation of 26 bytes failed`, SIGABRT).

### 8.4 Concurrency

Guest execution is single-threaded by construction (§6.2), so there are no
guest data races — and no guest concurrency semantics at all. Host-side,
`window.rs` statics (`TEXTS`, `RENDER_LAYERS`, `WINDOW_HWND`, `GLYPH_CACHE`)
use `OnceLock<Mutex<…>>` correctly-as-far-as-reviewed; the glyph cache is the
only contended lock and it is cold. The bump allocator, `random_state`
(SplitMix64 state, `loader.rs:559`), run-loop counters, and every
`LoadedImage` map are `&mut self` single-owner — safe today, and a hard
boundary tomorrow: §12.11 #2 (threaded guests) must redesign all of them,
plus the atomics (§3.5) and TLS (§6.2) stories, together.

### 8.5 FFI / ABI correctness (host side)

The only FFI is Win32 (§8.1). Guest-side ABI (AAPCS64) is modelled in Rust
values (§3.7), so there is no `extern "C"` guest ABI to get wrong; the risk
instead is *semantic* (wrong register conventions for unmodelled calls),
already covered in §6. Allocation behaviour in trace formatting:
`report::trace_text` builds one `String` for the whole trace
(`report.rs:256-260`) — combined with unbounded events this is the second
half of the §11 R2 memory blow-up (the events `Vec` blows first; the output
`String` is where the author's 32 GiB failure occurred, `SPEC.md:875-876`).

### 8.6 Release profile and genuine zero-cost abstractions

`app/Cargo.toml` is 10 lines and contains **no `[profile.release]`**:
defaults apply (opt-level 3, debug assertions off, overflow checks off,
LTO off, codegen-units = 16 (partitioned), panic = unwind, no `target-cpu`).
Measured release binary: 2.9 MB. For an interpreter whose hot loop is one
function, LTO+`codegen-units=1`+`target-cpu=native` would be worth a
low-double-digit percentage (estimate) — irrelevant against the §5 ceiling,
but free.

Genuinely zero-cost (as far as source inspection can tell): the `CpuBackend`
trait (concrete `Interpreter` used in `main.rs:69`; no `dyn` dispatch on hot
paths), `StepResult`/`ExecError` propagation (no exceptions on success paths),
`isa.rs` flag helpers (small `#[inline]`-able fns; LLVM inlines across the
single crate). **Not** zero-cost, despite looking like innocent abstractions:
`read_bytes`→`Vec` per load, `BindInfo` clone per bind hit, `BTreeMap` per
resolution, `String` snapshots per import event, `Vec<u8>` guest memory with
checked slicing per access. The crate's performance problem is not abstraction
leakage in the usual Rust sense; it is that the *interpreter architecture
itself* routes every guest operation through allocating, tree-searching,
bounds-checked host code — by design, until a JIT exists.

---

## 9. Correctness and testing

### 9.1 Build verification (this audit, exact commands and outcomes)

Host: Linux x86-64, rustc/cargo 1.100.1. Working directory `app/` unless noted.

| Command | Result |
|---|---|
| `cargo test` (audited tree, as-cloned) | **FAIL to link**: `rust-lld: error: unable to find library -luser32`, `-lgdi32` — unconditional `#[link]` in `window.rs:74-75`. Compilation of all code incl. tests succeeded; only the final link failed. |
| `cargo check` | **PASS** (4.44 s incl. deps) |
| `cargo check --tests` | **PASS** |
| `cargo test` (audited tree + `/tmp` Win32 stub libs via `RUSTFLAGS=-L …`, §0) | **19 passed, 1 failed** — `font::tests::embedded_arabic_font_parses_and_rasterizes` panics `SF-Arabic parses` at `font.rs:644` because the embedded font is an unfetched LFS pointer (131 bytes of text). Environmental, but it is what a fresh clone *does*. |
| `cargo test` (audit copy with real LFS fonts/IPAs fetched, §0) | **20 passed, 0 failed** (0.41 s) |
| `cargo build --release` (audit copy) | **PASS**, 15.9 s, binary 2.9 MB |
| `cargo clippy --all-targets` (audit copy) | **0 errors, 7 warnings** (bin) / 9 (test): 4× `manual_checked_ops` style (`isa.rs:144,147,711,728` — in *test* reference code), 2× `chunks_exact` const-size (`loader.rs:1850`, `macho.rs:342,360` counted in test build), `while-let` suggestion (`font.rs:341`), `question_mark` (`loader.rs:1901`). Cosmetic only. |
| `cargo fmt --check` | **Clean** (no diff) |

No Windows host was available to the audit; a native Windows
`cargo test` run is **unverified** by this audit. The project's own
`SPEC.md:891-892` claims `spec check` 73/74 on the author's machine; §9.3
reproduces the equivalent replay and gets the same shape (70/74 with audit
artifacts explained — effectively 71/74, §9.3).

### 9.2 The LFS reproducibility trap (verified)

A fresh `gh repo clone` (as performed at audit start, without `git-lfs`
installed) yields: all sample/class-case `.ipa` files and all fonts as
~130-byte LFS pointer text files. Consequences, each verified:

- `cargo test` fails the font test (above) — the *only* failing unit test is
  environmental, but a fresh clone cannot distinguish that without reading
  this report.
- None of the 74 spec cases can run (their inputs are pointer text).
- `inspect samples/Stremio-…-plain.ipa` on the as-cloned tree fails as
  "not a readable IPA package" (exit 3) — indistinguishable from corruption.

`git lfs` is not installed on the audit host and was not installed into the
audited tree (that would be modifying the environment under audit; instead
objects were fetched via the GitHub LFS API into the audit copy, SHA-256
verified, §0). **135 pointer files / 108 unique objects** were counted;
the audit fetched 48 unique objects (75 files: all case IPAs + both samples'
plain IPA is one object + 2 fonts ≈ 110 MB).

### 9.3 Test inventory and spec-case replay

**Unit tests: 20 total** (`grep -c '#[test]'`): `isa.rs` 11 (batch reference
tests: flags, conditions, divide, extend, mulh vs i128, next-prime,
sign-extend, shifts, bitmasks, FP immediates, generated-table coverage),
`loader.rs` 4 (nominal-name parsing, UTF-8 repair, CC-flatten, timer/
display-link due logic), `cpu.rs` 3 (sign-extend, return policies, width
masks), `macho.rs` 1, `font.rs` 1. **Zero** tests execute guest instructions
through `step()` and check architectural results; zero test the loader
end-to-end against a synthetic Mach-O in-process; zero test ABI/memory-model/
FP-edge semantics through the interpreter; zero fuzz targets; zero
differential tests vs a reference (e.g. Unicorn/QEMU) — the `isa.rs` batch
tests verify *helper math* against Rust reference expressions, which is
valuable but stops at the helper boundary. In particular, **no test runs
actual generated machine code** (there is none to run) and none runs a guest
instruction stream through `step()` to completion except indirectly via the
spec cases below.

**Spec cases: 74** (`app/spec/cases/*.toml`, schema: bin name, args, expected
exit code, sandbox) with sibling `.stdout`/`.stderr` goldens and `.in/` input
IPAs; approved hashes in `app/spec/approved.json`. The runner is the external
`rust-anything` tool (`app/spec/cases/rust-anything.json` has `"run": []` —
the cases are not wired into `cargo test`). The audit replayed all 74 with a
minimal harness (materialise `.in/` into a temp cwd, run the release binary,
byte-compare stdout/stderr/exit code) in the audit copy:

```
PASS 70/74
FAIL run-hello-gui-smoke-text   | code exp=0 got=5; stderr 'failed to create host window'   [audit Win32 stub artifact]
FAIL run-hello-ui-main-json     | code exp=0 got=5; stderr 'failed to create host window'   [audit Win32 stub artifact]
FAIL run-hello-ui-main-text     | code exp=0 got=5; stderr 'failed to create host window'   [audit Win32 stub artifact]
FAIL run-stremio-exit-text      | stdout-diff                                              [REAL — see below]
```

- The 3 GUI failures are **environmental**: the stub `CreateWindowExW`
  returns null, `show_window` fails, trace stops `host-window-failed` exit 5 —
  exactly the designed failure path (`cpu.rs:3134-3142`). On a real Windows
  host these cases are expected to pass per the project's approvals; the
  audit could not verify that.
- `run-stremio-exit-text` is the **known stale golden** documented at
  `SPEC.md:893-900`: expected output predates initializer-first execution
  (expects `_objc_opt_self` + `stop_reason: exit` at 13 calls/56 instructions;
  actual HEAD behaviour: `_malloc` first, `stop_reason: max-calls` at
  100 calls/7,750 instructions). The audit reproduced the diff byte-for-byte.
  It is the *only* substantive spec failure and it is a test-data problem,
  not a code regression — but it means the suite's HEAD state is red by its
  own golden, with no CI to notice (§11 R12/R13).

**Benchmarks as tests:** none (§5.1). **Real-world application tests:** one —
Stremio 2.1.4 (29), driven only to the depths in §9.4. No other IPA, no game,
no App Store binary (encrypted ones are unusable, §6.4) has ever been run
through this code as far as the repo records.

### 9.4 Live runtime verification on the real sample (audit copy)

Sample: `samples/Stremio-2.1.4-29-plain.ipa` (88,270,094 B; main binary
16,992,648 B ARM64, iOS 15.0+, `cryptid=0`, entry `0x1001d87f0` per
`SPEC.md:27-30`; audit `inspect` output matched bundle/version/arch/entry/
cryptid and the 4 embedded frameworks KSPlayer/MobileVLCKit/NodeMobile/
StremioServer).

- `run` (plain): stops at first external call `_malloc`
  (`/usr/lib/libSystem.B.dylib`, stub `0x103a97360`, inside MobileVLCKit
  initializer) after **1,052 instructions** — *exactly* the phase-36 status
  note (`SPEC.md:838-839`). The older phase-1 prediction (`_objc_opt_self`
  at 8 instructions, `SPEC.md:104-107`) is obsolete; SPEC's own status
  section supersedes it.
- `run --trace` (default 100): clean, 7,750 instructions, first calls
  `_malloc → _memcpy → _free …` all `implemented` policy.
- `--max-calls 100000`: 2,442,443 instructions, exit 0 — matches SPEC's
  "100K calls / 2.44M instructions cleanly" (`SPEC.md:839-840`) to the
  instruction.
- `--max-calls 200000`: 5,642,437 instructions, exit 0 (audit extension
  beyond SPEC's numbers).
- `--max-calls 1000000000` under `ulimit -v 4194304`: **abort at 7.68 s /
  3,359 MB RSS**, `memory allocation of 26 bytes failed` — the documented
  self-return loop (§11 R2) reproduced on HEAD. Stack/register forensics of
  *which* guest `memcpy`/dispatch writes the trampoline into the saved-x30
  slots were **not** performed (read-only audit; SPEC's watchpoint plan at
  `SPEC.md:887-889` remains the right next step and this audit does not
  pre-empt it).

### 9.5 Testing verdict

The spec-case discipline (byte-exact goldens, sandboxed inputs, approved
hashes) is genuinely good for a prototype and caught real behaviour in this
audit (the stale Stremio golden). Its limits are structural: (a) it tests
*output text*, driven overwhelmingly by synthetic hello-world fixtures whose
guest code was assembled to exercise one feature per case — it cannot detect
semantic drift in helpers that the fixtures don't reach; (b) it is not part
of `cargo test` and there is no CI, so on the author's machine it is run by
an external tool by hand (`spec check`, `SPEC.md:891`); (c) it cannot run at
all from a fresh clone without LFS (§9.2) or off Windows (§9.1) — i.e. the
test environment is exactly as non-portable as the product.

---

## 10. Hidden problems and technical debt

**Token sweep (verified):** across all hand-written Rust, `TODO` = 0,
`FIXME` = 0, `HACK` = 0, `unimplemented!` = 0, `todo!` = 0, `panic!` = 0.
The debt instead lives in *silent fallbacks, stale documents, and structural
absences* — which is worse for a reader who greps for TODOs, because the
usual markers are absent while the debt is real:

**Silent fallbacks (local, fixable one by one):**

1. Zero-policy imports (~2,700 symbols return x0=0, no side effects,
   `cpu.rs:3255`) — the largest silent-fallback surface in the repo (§6.1).
2. `objc_msgSend` unknown/nil/bad-selector → 0 (`loader.rs` `objc_msg_send`).
3. `_objc_opt_self` and class-shape validators return 0 on invalid shapes
   (documented, but guest faults become nulls without a trace-visible error).
4. Implemented-import fault swallowing via `.ok()` (§8.3).
5. `malloc` exhaustion → 0 (`loader.rs:1699`); `free` → success-noop
   (`cpu.rs:3398`); `realloc` copies via full `read_bytes` allocation
   (`loader.rs:2184+`).
6. `pthread_mutex/cond` → success-noop; `dispatch_release` → 0;
   `CFRelease` → no-op; `__cxa_atexit/__cxa_finalize` → 0
   (`cpu.rs:3521, 3536-3538`). Each is *individually* defensible in a
   single-threaded model; collectively they teach guest code that
   synchronisation and lifetime APIs succeed while doing nothing.
7. Deterministic `CCRandomGenerateBytes` (constant seed) — guest-visible
   predictability, including for any guest code (mis)using it for tokens.
8. `sysctlbyname` answers fixed strings (`hw.machine="arm64"` etc.,
   `loader.rs:3463+`); availability check fixed at iOS 17.0.0.
9. FP `f16` FMA via f64 approximation (`cpu.rs:1372-1373`) — silent precision
   deviation, the only *non-loud* ISA inaccuracy found.
10. Hints (incl. `WFI/WFE`, barriers-as-hints) as unconditional nops
    (`cpu.rs:2013-2018`).

**Misleading or stale documentation (maintainability debt):**

- `SPEC.md` "Out of scope" (lines 929–943) still describes phase-1 behaviour
  ("phase 1 only detects and reports the first [import]… JIT later… no window
  or UIKit rendering") — all superseded by phases 5–36 in the same file.
- Phase numbering defects: phase 19 appears *after* phase 25 in the text;
  the Plan list duplicates number 37 (lines 945–1063: two items "37", and an
  unnumbered-reappended "15. Real objc_msgSend…" at line 1050 out of order);
  plan item 23 describes `_swift_allocObject` stamping metadata at `base+16`,
  superseded by phase 36's canonical `metadata@+0` (the phase-25 header at
  lines 451–466 narrates the supersession, but the plan/decision entries at
  lines 999–1001, 1100 still state the old layout — a reader implementing
  from the plan would build the wrong ABI).
- `IMPORTS.md` tabulates 24 implemented symbols; actual `cpu.rs` carries 141
  (+ pattern family). Regeneration requires the external LIEF-based
  `classify_imports.py`, not run since.
- `sample/stremio-manifest.json` is 64 KB of single-line JSON (0 lines by
  `wc -l`) — provenance data nobody can diff meaningfully. Cosmetic.

**Unreachable / duplicated / dead-ish:**

- `isa_tables.rs` (22,170 lines) is reachable only via guest-trace naming and
  one test (§3.2) — not dead, but 66% of the crate's lines serve diagnostics.
- `CpuBackend` trait: single impl; the trait object is never used (§8.6).
- `report.rs` inspect/run JSON paths duplicate text paths field-by-field
  (maintenance tax per new field; also the trace `String` builder of §8.5).
- Duplicated layout knowledge: Swift HeapObject canonical words, NSString
  layout, ArrayBuffer layout are each re-stated in `loader.rs` comments,
  `SPEC.md` phases, and `apple_ref/swift_abi/` references; SPEC itself records
  one layout migration mistake (phase 19 `base+16` → phase 36 `+0`) caused by
  exactly this duplication.
- `font.rs` Mono→Pro fallback (§7) is a silent fidelity substitution.

**Architectural vs local:** items 1–2 (zero-policy surface, fabricated
runtime) and the §11 R1/R2/R3 are architectural. Items 3–10, the stale docs,
and the font fallback are local defects with local fixes. The token-sweep
cleanliness (zero TODO/FIXME) combined with this list means the project's
*issue-tracking surface is the SPEC phase log itself* — effective for one
author+agent workflow (`RULES.md:5` mandates autonomous continuation), opaque
for any external contributor.

---

## 11. Architectural risk assessment (ranked)

Severity: **C**ritical / **H**igh / **M**edium / **L**ow. Complexity:
S/M/L/XL relative engineering effort to reach the *expected* behaviour.
Confidence: audit's confidence in the finding (all High findings were
source-verified; † = also execution-verified).

### R1 — No translator exists; interpreter ceiling forbids the objective — C (Perf, Scalability)

- **Location:** whole crate; seam at `cpu.rs:275-278` (`CpuBackend`), execution at `cpu.rs:824-2981, 2983-4035`.
- **Root cause:** phase-1 decision "interpreter first, JIT later" (`SPEC.md:1068, 942`) was never revisited as phases 2–36 deepened the interpreter instead; no codegen workstream was started.
- **Current behaviour:** every guest instruction is re-decoded and executed by Rust, forever, at ≈5 M instr/s marginal in trace mode † (§5.2). Guest register file in host memory; per-load allocation; per-instruction probes (§5.3).
- **Expected behaviour:** translated x86-64 blocks execute directly on host CPU at a substantial fraction of native speed for hot code.
- **Impact:** correctness unaffected; performance objective unreachable — a *fundamental* blocker, not closable by optimisation (§12.6). Even a 10× interpreter tuning (heroic: decode table, inline loads, no allocs) reaches ~50 M instr/s, still interpreter-class.
- **Proposed solution:** implement the JIT behind (an extended) `CpuBackend`: block decode → lift → opt → regalloc → encode → exec-mem, with import dispatch via callouts; keep the interpreter as the correctness oracle/fallback (its `step()` semantics become the reference the JIT is differentially tested against — §13 P2). Do **not** replace the engine with QEMU: the loader/bind/trampoline/host-shim assets are the project's value; the JIT is additive behind the seam.
- **Complexity:** XL (the largest single work item in the project; but well-understood engineering, Rosetta/ibex-class design space).
- **Confidence:** High † (absence verified by search; rate measured).

### R2 — Self-return dispatch loop allocates unboundedly (process abort) — C (Correctness, Security/DoS)

- **Location:** `cpu.rs:3206-3248` (stub-hit handling in `run_trace`), event store `Vec<FirstExternal>` (`cpu.rs:255-262`), output builder `report.rs:256+`; instruction cap at `cpu.rs:3194` counts only *executed* instructions.
- **Root cause:** diagnosed-but-unfixed per `SPEC.md:863-889`: a NodeMobile epilogue `RET` lands on a trampoline address whose `lr` is the same trampoline; dispatch "returns" to `lr`, re-arrives, repeats with **zero instructions executed between events**. The instruction limit therefore never fires; the only bound is the user-set `--max-calls`, which for deep traces is huge; events (owned Strings) accumulate without a progress watchdog, then the output `String` compounds it. Rust allocation failure = abort.
- **Current behaviour:** deep trace (≥~244k calls on Stremio per SPEC; audit reproduced unbounded growth at `--max-calls 1000000000`: 3.36 GiB RSS, abort in 7.68 s †, §9.4). Any guest/host dispatch bug of the same shape (bad `lr`, mis-modelled pointer — root writer still unpinned per SPEC) re-triggers it; also reachable by a *guest* that engineers tight stub-return cycles.
- **Expected behaviour:** bounded memory + loud stop with the offending pc/symbol; a no-progress watchdog (events since last executed instruction > K ⇒ stop_reason + error).
- **Impact:** correctness (run cannot complete deep traces — currently *the* blocker to observing Stremio's first frame, `SPEC.md:901-903`); robustness (host process abort, potential OOM of the user's machine at 22–32 GiB per SPEC's observation).
- **Proposed solution:** (i) immediate containment: progress watchdog + streaming trace output (write events incrementally instead of one `String`) + hard events cap independent of `--max-calls`; (ii) root-cause the mis-modelled write with the planned stack-slot watchpoint (`SPEC.md:887-889`) — fix the writer, not the symptom (the project's own rule, `RULES.md:6`, agrees). Audit does not implement either.
- **Complexity:** S for containment, M for root-cause.
- **Confidence:** High † (reproduced); root-cause writer: Low (unpinned, SPEC hypothesis only — e.g. guest memcpy overrun vs host dispatch write — audit did not investigate per read-only scope).

### R3 — ~95% of imports silently return 0; no product-mode execution past first import — C (Compatibility, Correctness)

- **Location:** `return_policy_for` `cpu.rs:217-227`; dispatch `cpu.rs:3254+`; coverage data `spec/IMPORTS.md` (stale) vs `IMPLEMENTED_SYMBOLS cpu.rs:73`.
- **Root cause:** clean-room strategy requires reimplementing every imported behaviour; 36 phases implemented order-of-hundreds of symbols while the sample alone binds 2,851.
- **Current behaviour:** trace mode (the only deep mode) fabricates x0=0 for ≈2,700 symbols with no side effects (§6.1); non-trace `run` stops at the first import regardless of implementation status. Plus the 10M-instruction hard cap (§6.3) bounds even trace runs.
- **Expected behaviour:** real semantics per import, or a loud stop naming the missing symbol (product mode).
- **Impact:** compatibility — no real application can run correctly; correctness — silent zeros manufacture misleading downstream failures (§6.3). Fundamental until the runtime surface (§12.11 #3) is built or the strategy changes (Q6, §13.3).
- **Proposed solution:** prioritise by *dynamic* frequency (instrument trace runs: histogram symbols by calls) rather than static bind counts; move the Zero policy behind a diagnostic flag so product mode fails loudly per `RULES.md:6`; lift/raise the 10M cap into a configurable budget with progress reporting.
- **Complexity:** XL for full coverage; M for histogram + loud-product-mode + cap work.
- **Confidence:** High † (counts + live traces).

### R4 — Single-threaded guest model (no threads, fake synchronisation) — C (Compatibility, Correctness)

- **Location:** atomics `cpu.rs:920-980`; pthread no-ops `cpu.rs:3928-3945`; TLS `loader.rs:1686+`; GCD immediate execution `cpu.rs:3298-3343`; no `pthread_create` in `IMPLEMENTED_SYMBOLS`.
- **Root cause:** interpreter simplicity; every synchronisation primitive was expediently stubbed for the single-threaded phase-1 model and the model was never upgraded.
- **Current behaviour:** guest thread creation returns 0 (null thread); mutex lock/unlock succeed without exclusion; exclusive stores always succeed; GCD sync blocks execute inline (deadlock-by-design for queue cycles); one TLS block per descriptor globally.
- **Expected behaviour:** multiple guest threads with correct exclusion, ordering (ARMv8.3 weak model → x86 TSO mapping), TLS, GCD queue semantics.
- **Impact:** every non-trivial iOS app (all UIKit apps spin workers; NodeMobile/VLC frameworks in the sample are threaded) is incorrect or stuck. Also blocks R1's JIT from being *correct* even if built (atomics/ordering must be designed in, §3.5).
- **Proposed solution:** threaded guest execution on host threads with a redesigned `LoadedImage` synchronisation story (§8.4), real pthread/GCD, LSE atomics via locked x86 ops, per-thread TLS. Major surgery touching allocator, trace recording, run-loop.
- **Complexity:** L–XL.
- **Confidence:** High (source-verified).

### R5 — Fabricated ObjC/Swift runtime object model — H (Correctness, Compatibility)

- **Location:** `objc_msg_send` `loader.rs:2960-3144`; class fabrication `loader.rs:1488-1551`; metadata/witness fabrication `loader.rs:3335-3510`.
- **Root cause:** clean-room minimalism — fabricate just enough layout for the next guest code path (phase-log development, `SPEC.md:223-310`…).
- **Current behaviour:** ~37 hardcoded selectors; everything else 0; witness tables/metadata zero-filled beyond stamps; superclass chains fabricated by name from bind symbols. Guest code that interrogates real `objc` metadata (method lists, protocols, ivar offsets beyond the zeroed `_OBJC_IVAR_` slots) receives fiction.
- **Impact:** correctness of any app using dynamic ObjC/Swift features (reflection, KVO, target-action with arbitrary selectors, Swift generics instantiation — the template-trampoline returns Zero, §6.2); maintainability (each new selector is a bespoke patch until the general mechanism exists).
- **Proposed solution:** general IMP dispatch over parsed guest method lists (the `find_imp` walker at `loader.rs:3158+` is a seed: consequence — it already walks real lists for the delegate case) + real cache/class-realisation; Swift: instantiate metadata from guest descriptors rather than zero records. Or the Q6 strategic alternative (§13.3).
- **Complexity:** L.
- **Confidence:** High.

### R6 — Per-instruction interpreter overheads (allocation, tree search, linear scans) — H (Performance)

- **Location:** `read_bytes` `loader.rs:74-81`; `load_int` `cpu.rs:561-577`; `bind_load_value` `loader.rs:3206-3254`; loop-top probes `cpu.rs:3026-3058, 3206-3216`; `check_writable` `loader.rs:104-124`; decode chain `cpu.rs:824+`.
- **Root cause:** correctness-first interpreter choices (checked, allocating, map-based) never revisited for speed (§4).
- **Current behaviour:** quantified in §5.3; contributes the constant factor under the ≈5 M instr/s ceiling.
- **Impact:** performance — meaningful only if the interpreter remains the product (diagnostics); irrelevant once R1 lands (the JIT must not inherit these paths for guest memory — it needs base-relative unchecked access with fault recovery, §12.10).
- **Proposed solution:** if investing in the interpreter at all: inline small reads (`read_u64` exists and is unused by `load_int`!), decode via the existing table as a dispatch tree, `HashMap` for binds, range-index for protections, avoid `BindInfo` clones (borrow). Cheap wins, bounded value.
- **Complexity:** S–M.
- **Confidence:** High.

### R7 — Startup and memory scaling (whole-archive + flat span) — H (Performance, Scalability)

- **Location:** `package.rs:39-137`; clones `main.rs:40,54`; flat alloc `loader.rs:857-868`; growth `ensure_end loader.rs:37-44, 975`.
- **Root cause:** simplicity of in-memory-everything loading.
- **Current behaviour:** 229 MB RSS to `inspect`, 466 MB to first import, on an 85 MB IPA † (§5.2); memory ∝ total VA span incl. zero gaps; every framework byte is copied ≥3 times (zip buffer → extracted Vec → `MachO.data` clone → guest Vec).
- **Expected behaviour:** stream/extract on demand, map segments without span zero-fill (demand-zero pages), parse views without cloning.
- **Impact:** performance (0.8 s startup floor), scalability (large apps/frameworks; audit host RAM), latent DoS surface (§8.2/§2.2 zip handling has no decompressed-size budget).
- **Proposed solution:** borrowed parsing (`MachO` over slices), per-segment guest allocation (also prerequisite for R1's addressing model), skip framework extraction for `inspect`.
- **Complexity:** M.
- **Confidence:** High †.

### R8 — FP/SIMD fidelity gaps (silent and loud) — H (Correctness)

- **Location:** FMA-half `cpu.rs:1372-1373`; conversions `isa.rs:212-309, cpu.rs:1540+`; no FPCR/FPSR state `cpu.rs:315-334`; 55 unsupported sites (§3.3).
- **Root cause:** incremental family-by-family completeness; host-`f64` shortcuts for rare shapes.
- **Current behaviour:** half-precision fused ops route through `f64` (double-rounding risk); fixed-point FCVT unsupported (loud); MRS/MSR of FP/system state unsupported (loud); `FRINT` rounding from opcode only.
- **Impact:** correctness for FP-heavy code (media, ML/Accelerate in sample: 13 binds Zero at API level anyway, but guest *inline* FP from frameworks executes and must be bit-faithful for physics/hash/equality checks).
- **Proposed solution:** exact `f16` arithmetic paths (soft-float helpers), model FPCR/FPSR, differential-test FP families against a reference (add to §13 P2 test plan).
- **Complexity:** M.
- **Confidence:** High (code-read); *frequency* of divergence in practice: unverified.

### R9 — No GPU, audio, networking, or guest filesystem — H (Compatibility) [by-design absence]

- **Location:** §6.2 matrix; Metal/framework binds → Zero policy.
- **Root cause:** scope sequencing (CPU/runtime first, `SPEC.md:6` "Foundation, then UIKit" — media stacks never reached).
- **Impact:** games and media apps (i.e. most of the IPA catalogue, including the sample's VLC/KSPlayer halves) cannot function regardless of CPU speed.
- **Proposed solution:** §12.11 #4 (GPU) and a syscall/host-services layer (files/network/audio) built on the import-dispatch seam. XL each.
- **Confidence:** High (absence verified by search).

### R10 — Software W^X with 16 MiB exemption; flat-memory gap readability — M (Security, Correctness)

- **Location:** `loader.rs:92-124` (`protect_range`, `freeze_protection`, `check_writable` stack window lines 111–114); flat span §2.2.
- **Root cause:** flat-layout necessity (stack overlaps last segment).
- **Current behaviour:** after freeze, guest writes to `__TEXT/__DATA_CONST/__LINKEDIT`-style ranges fault loudly (verified design; SPEC phase-36) — except anywhere in the top 16 MiB below `stack_top`, and inter-segment gaps are readable/writable zero memory where dyld would fault (or vice versa for gap-as-bss).
- **Impact:** security is *host*-side irrelevant (guest memory is a Vec; worst case is guest self-corruption, which faults are meant to catch); correctness: stray-write bugs in guest code can silently corrupt the top-of-image region instead of faulting (the exact failure class phase 36 set out to eliminate, partially retained).
- **Proposed solution:** separate stack allocation disjoint from image span (also needed for R7/R1 memory redesign); page-granular protection bitmap instead of range scan.
- **Complexity:** M (with R7).
- **Confidence:** High (code-read).

### R11 — Non-portable build (unconditional Win32 link) — M (Maintainability, Correctness-of-process)

- **Location:** `window.rs:74-76`.
- **Current behaviour:** `cargo test`/build **fail to link on Linux/macOS** † (§9.1); only `cargo check` works. No CI exists to catch regressions.
- **Impact:** every non-Windows contributor/CI is locked out; the project's own test suite cannot run in standard CI. Also blocks the audit's own transparency (needed out-of-tree stubs).
- **Proposed solution:** `#[cfg(target_os="windows")]` window module + stub module elsewhere (the `WindowConfig`/pump seam in `cpu.rs` already isolates it); add CI (Windows + Linux-check).
- **Complexity:** S.
- **Confidence:** High †.

### R12 — Fresh-clone test failures via Git LFS fixtures — M (Maintainability)

- **Location:** `.gitattributes`; 135 pointer files (§9.2); test at `font.rs:12-13, 642-644`.
- **Current behaviour:** as-cloned `cargo test` = 19/20 with an environmental font failure; spec cases unrunnable; sample `inspect` fails as corrupt-zip.
- **Impact:** first-run experience + CI reproducibility; masks real failures among environmental ones.
- **Proposed solution:** CI `lfs: true` checkout (once R11 lands), or commit tiny fixtures uncompressed (synthetic hello IPAs are ~1 KB — LFS is pointless for them; only the 88 MB sample + fonts need it), and/or a startup check that detects pointer files and says "run git lfs pull" instead of "corrupt ZIP".
- **Complexity:** S.
- **Confidence:** High †.

### R13 — No performance regression infrastructure for a performance project — M (Maintainability, Performance)

- **Location:** repo-wide (absence verified: no bench files/harness/CI; §5.5).
- **Current behaviour:** `SPEC.md` instruction counts are the only perf-adjacent record; the audit's §5.2 measurements are not in the repo.
- **Impact:** any future JIT work (R1) will land without a baseline; interpreter regressions are invisible.
- **Proposed solution:** adopt §5.2-style harness (fixed `--max-calls` workloads, wall+RSS+instr) in CI; budget: hours.
- **Complexity:** S.
- **Confidence:** High.

### R14 — Heap exhaustion & lifetime fiction (bump allocator, free=noop) — M (Correctness, Scalability)

- **Location:** `HEAP_CAPACITY loader.rs:152`; `host_malloc/calloc/realloc loader.rs:1699+`; `_free` dispatch `cpu.rs:3398`.
- **Current behaviour:** 16 MiB total guest heap for the process lifetime; `free` never reclaims; exhaustion → null returns (no fault).
- **Impact:** any allocation-heavy guest (image buffers, JS engine heaps in NodeMobile, …) exhausts quickly in deep runs; long sessions impossible. (The audit traces allocated modestly via framework inits; a full launch would not.)
- **Proposed solution:** real free-list allocator over the guest heap (or host `malloc` arena mirrored into guest VA — design with R7/R4); loud fault on exhaustion instead of null.
- **Complexity:** M.
- **Confidence:** High (code-read); exhaustion point in real runs: unverified.

### R15 — Deterministic randomness & fixed environment answers — L (Correctness, Security)

- **Location:** `loader.rs:896` (seed), `2207+` (SplitMix64); sysctl `loader.rs:3463+`; availability `loader.rs:3269+`.
- **Current behaviour:** `CCRandomGenerateBytes` stream is a pure function of a compile-time constant seed; `hw.*` answers are constants; emulated OS is pinned iOS 17.0.0.
- **Impact:** guest code using `CCRandomGenerateBytes` for anything security-shaped gets predictable bytes (host-process-internal only — no real secret is at risk *today* since there's no networking; becomes security-relevant the moment R9 networking lands). Fixed environment answers will eventually mismatch guest expectations.
- **Proposed solution:** OS entropy source when networking lands; keep determinism behind an env flag for trace reproducibility (a feature for R2 forensics).
- **Complexity:** S.
- **Confidence:** High.

---

## 12. Honest capability assessment

**1. What does the project actually do today?**
It loads iOS ARM64 IPAs (main + embedded frameworks) into a flat guest address
space with dyld-style fixup/bind processing, then *interprets* the guest code
in Rust until the first imported call (`run`), or through imported calls with
per-symbol fake-or-real returns (`run --trace`), with a Win32 host window that
displays a captured/rasterised view scene in GUI mode. Verified deeply:
Stremio 2.1.4 framework initializers execute through 200,000 imported calls /
5.64M instructions in trace mode before the audit stopped the run (§9.4).

**2. Can it execute translated ARM64 machine code directly?**
No. There is no translation and no directly-executed guest code (§3.8, §3.9).
The host CPU executes only the interpreter.

**3. Can it execute a real iOS application?**
No — in the plain sense of launching and operating one. `run` stops at the
first import (1,052 instructions into Stremio). `run --trace` goes deeper but
with ~95% of imports returning fabricated zeros, a 10M-instruction cap, no
threads, no Metal, no guest filesystem/networking — and currently dies in the
§11 R2 loop before Stremio's first frame (per SPEC and audit agreement,
§9.4). "Executes framework initializers in diagnostic trace mode" is the
strongest true claim.

**4. What is the most advanced executable successfully tested?**
The Stremio 2.1.4 (29) plain IPA: main binary + KSPlayer + MobileVLCKit +
NodeMobile + StremioServer images loaded, initializers executing, 200,000
trace-mode calls deep (audit). Next tier: 70 synthetic single-feature fixtures
(§9.3). Nothing else — no other app, no game, no encrypted binary — appears in
the repo's test corpus.

**5. True binary-translation layer, conventional emulator, or hybrid?**
A **conventional (interpreter) emulator core with a Wine-style host-shim
compatibility layer**, and a diagnostic trace mode. It is not a binary
translator in any accepted sense (§3.1), and it is not a full-system emulator
(no kernel, no devices — that part of the objective is genuinely honoured).
The honest taxonomy: *interpreter + loader + API-shim harness with a JIT seam
(`CpuBackend`) that has no second implementation.*

**6. What is preventing near-native performance?**
The absence of the translator itself (R1). Secondary: per-instruction
allocation/map/scan overheads (R6) and startup/memory scaling (R7) would each
cap an interpreter-only design far below native even if perfectly tuned.
There is no profiling/adaptation problem to solve — there is no code cache to
profile into.

**7. Which components are genuinely production-quality?**
- Mach-O parser bounds discipline (`macho.rs`: every read checked, malformed
  taxonomy consistent) — the cleanest module.
- Loader fixup/bind machinery (chained fmt 1+6, legacy opcodes, multi-image
  sliding, trampoline island) — exercised on a real multi-framework binary.
- Error/exit-code model + spec-golden discipline (`error.rs`, `app/spec/cases/`).
- `isa.rs` semantic helpers with batch reference tests.
- UTF-8 repair, `__next_prime`, `sscanf` subset, cpp-string layout model —
  small, documented, tested-at-helper-level units.
- Pure-Rust font engine (`font.rs`) — self-contained, parses/rasterises real
  SF fonts (verified via test once LFS present).
None of this is *shipped-product* quality (no CI, no fuzzing), but each is
production-shaped code a team could keep.

**8. Which components are incomplete or misleadingly documented?**
- The Objective-C/Swift/Foundation/UIKit surface (§6.2): real-looking class
  fabrication + selector table covering the next crash site, not the runtime.
- `SPEC.md` "Out of scope"/plan sections (§10): describe a phase-1 tool.
- `IMPORTS.md` counts (24 vs 141).
- Graphics: "rendering" is capture+CPU-raster (§7); nothing GPU exists despite
  Correct-looking CG/CA API names.
- Any implication (from phase titles like "real `UIApplicationMain` delegate
  launch") that the app runs: the delegate IMP executes, then fabricated
  zeros take over.

**9. Can the existing architecture be improved incrementally?**
Yes for everything except the performance thesis: the loader, dispatch seam,
host-shim table, capture models, and spec harness all admit incremental
deepening (and phases 2–36 prove the workflow). The `CpuBackend` seam admits
adding a JIT without touching the loader, as intended — with the caveat that
the trait's current shape (whole-run methods) must grow block-level hooks
for a real JIT (§12.10).

**10. Which components require fundamental redesign for the objective?**
(a) Execution engine (interpreter → JIT) — R1. (b) Guest memory model
(flat `Vec` → `mmap` VM with protections + JIT addressing) — R7/R10.
(c) Threading/ synchronisation model — R4. (d) Runtime object model
(fabrication → real dispatch/metadata, or strategic reversal per Q6 below) —
R5. (e) Graphics (capture → GPU translation) — R9. (f) Trace/dispatch
containment (well — R2 containment is *not* fundamental, just urgent).

**11. Top five engineering breakthroughs required**

1. **A block-based JIT** behind `CpuBackend`: A64 decode → lift (or direct
   pattern translation) → SSA IR with flag materialisation strategy → linear-
   scan (or graph-coloring) allocation → x86-64 emission into `VirtualAlloc`
   memory; block chaining, import callouts that preserve the current
   symbol-dispatch semantics, SMC invalidation hooks. *This* is the
   Rosetta-class core; interpreter `step()` remains as oracle/fallback.
2. **Threaded guest execution**: host-thread-per-guest-thread, ARM→x86 memory
   ordering (acquire/release via mov+sfence/locked ops), real pthread+GCD,
   per-thread TLS, lock-free-ish bump→real allocator. Without it the JIT
   would be correct only for the toy subset that already works.
3. **A real runtime bridge at scale**: general ObjC IMP dispatch over guest
   method lists + Swift metadata instantiation, or the strategic decision
   (Q6) to translate extracted Apple dylibs instead of reimplementing them.
   Either path is a programme, not a patch; the choice determines licensing
   posture and ceiling.
4. **GPU path**: Metal API capture → D3D12 (primary, Windows) with
   MSL→HLSL shader translation, pipeline/state caching, texture virtualisation.
   Largest single subsystem; gates all games/media.
5. **Guest VM + services layer**: `mmap`-based sparse guest memory (demand
   zero, real protections, >16 MiB heap, real free), Darwin-syscall-by-import
   routing to host filesystem/networking/audio services. Gates everything
   beyond CPU-only workloads and removes R7/R10/R14 structurally.

---

## 13. Final technical handoff

### 13.1 Executive summary

See the Executive Summary at the top of this report (it is the §13 summary;
no separate text is duplicated here). One-line form: **a competent, honest
interpreter+loader+shim harness whose stated translator objective has not yet
been started, with one reproducible runaway-allocation defect (R2) gating all
further progress on the sample application.**

### 13.2 Verified current capabilities (only what was executed)

- Fresh-clone `cargo check` passes; `cargo test` link-fails off Windows (§9.1).
- With LFS assets + Win32 stubs (audit copy): 20/20 unit tests; 70/74 spec
  cases byte-exact (3 stub-artifact GUI failures, 1 known-stale golden) (§9.3).
- `inspect` of Stremio sample accurate incl. 84 linked libraries + 4 frameworks;
  0.78 s / 229 MB RSS (§9.4).
- `run`: first external `_malloc` @1,052 instr (MobileVLCKit init) — matches SPEC.
- `run --trace`: 100k calls/2,442,443 instr (1.40 s), 200k calls/5,642,437
  instr (2.03 s), exit 0; then (uncapped) the §11 R2 abort reproduced.
- Synthetic fixtures exercise: stub identification, policies, atomics, SIMD,
  CFRunLoop, CG capture, UTF-8 repair, witness tables, heap objects (per
  goldens byte-matched in replay).

### 13.3 Implementation status matrix (condensed)

| Area | Status | § |
|---|---|---|
| Mach-O/fat parse, cryptid gate | Verified | 2.2 |
| Chained fixups fmt 6/1, legacy binds/rebases | Implemented, exercised on sample | 2.2 |
| Flat guest memory + software W^X | Implemented (with exemption hole) | 2.2, R10 |
| A64 interpreter (integer/FP/SIMD base set) | Implemented, loud tail gaps | 3.3 |
| IR / CFG / optimisation / regalloc / codegen / code cache | **Absent** | 3, 4 |
| Import dispatch (141 real + identity + zero) | Partial | 6.1 |
| ObjC/Swift runtimes | Fabricated-partial | 6.2, R5 |
| Foundation/UIKit/CoreGraphics/QuartzCore | Capture-model partial | 6.2, 7 |
| Metal/GPU, audio, networking, guest FS | **Missing** | R9 |
| Threads/GCD/pthread | Single-threaded stubs | R4 |
| SVC/syscalls | Terminating stub | 6.2 |
| Signals/exceptions to guest | Missing | 6.2 |
| Host window (Win32/GDI + CPU raster) | Implemented (Windows-only) | 7, R11 |
| Fonts (pure-Rust glyf) | Implemented (LFS-dependent) | 7 |

### 13.4 Performance & correctness findings (condensed)

Performance: no JIT (§3), ≈5 M instr/s marginal trace throughput (*derived*
from measured runs, §5.2), 0.8 s startup floor dominated by loading, memory
∝ VA span (466 MB RSS to first import †). Correctness: interpreter semantics
broad but with silent FP-half deviation + loud unsupported tail (§3.3);
runtime semantics fabricated beyond a narrow selector/symbol set (§6);
spec goldens currently 73/74 by the project's own count (70/74 in audit
replay with 3 environmental GUI failures explained — §9.3).

### 13.5 Known bugs (consolidated)

1. **R2 self-return loop** — unbounded event allocation → abort † (§11). Root writer unpinned.
2. **`run-stremio-exit-text` golden is stale** vs HEAD (initializers-first execution) — spec/SPEC.md:893-900 concurs. Test-data bug.
3. **SfMono renders with SfPro font** (`font.rs:565-570` fallback) — fidelity bug.
4. **Fresh-clone font test fails** on LFS pointer (`font.rs:644` panic) † — environmental but presented as test failure.
5. **Non-Windows link failure** (`window.rs:74-75`) † — portability bug.
6. **IMPORTS.md implemented-count stale** (24 vs 141) — documentation bug.
7. **Stack-window W^X exemption** covers protected bytes (`loader.rs:111-114`) — protection hole by construction.
8. **`_swift_allocObject` layout narration conflicts** between SPEC plan (base+16) and phase-36 code (metadata@+0) — documentation bug with ABI consequences if followed literally.

### 13.6 Critical architectural weaknesses (one paragraph each)

**No translation layer exists (R1).** The objective's core noun — translation —
has no referent in the code. Everything else (loader quality, shim breadth) is
in service of an interpreter that cannot, even ideally tuned, approach native
speed. Any plan that does not start a JIT workstream is not a plan toward the
stated objective.

**Silent-zero compatibility model (R3+R5).** Returning 0 for ~95% of imports
and unknown selectors converts missing functionality into plausible-looking
partial results. For a tracing instrument this is the right choice; the risk
is organisational: survival depth ("200k calls!") reads as progress toward
compatibility when the guest is mostly executing fabricated zeros. Depth
metrics must be paired with *implemented-call share* before they mean anything
(cf. §13.7 P1 instrumentation).

**Single-threaded fiction (R4+R14).** No-op locks + always-succeed exclusives
+ inline GCD + 16 MiB never-freed heap are mutually consistent only in a
world with one thread and short runs. Real iOS software lives outside that
world; the fiction will be discovered as hangs/corruption the moment deeper
app code runs, and the fixes (threading, allocator) touch every subsystem.

### 13.7 Prioritised engineering recommendations (do not implement yet — per instructions)

**P0 — safety/stability of the existing harness (days):**
1. R2 containment: no-progress watchdog on import events; streaming trace output; hard events bound. Then root-cause the stack-slot writer (SPEC watchpoint plan) and fix the mis-modelled dispatch/memcpy.
2. R11: `cfg`-gate `window.rs` (+ non-Windows stub) so `cargo test` runs on Linux; add CI running unit tests + spec replay (with LFS) on Windows and Linux-check.
3. R12: stop LFS-ing kilobyte fixtures; detect pointer-file inputs with a "git lfs pull" diagnostic.
4. Refresh `run-stremio-exit-text` golden; regenerate `IMPORTS.md` (R13's count); fix SPEC plan contradictions (§10).

**P1 — make progress measurable (days–weeks):**
5. Symbol-frequency histogramming from traces (implemented-share per run) to drive R3 prioritisation by reality, not bind counts.
6. Perf harness from §5.2 (fixed workloads, wall/RSS/instructions) in CI (R13).
7. Raise/replace the 10M cap with configurable budgets + progress reports; product-mode loud failure for Zero-policy imports behind a flag (honour `RULES.md:6` in the shipped path, keep placeholders in diagnostic mode only).

**P2 — correctness hardening of the interpreter assets (weeks):**
8. Differential-test `step()` against a reference engine (e.g. Unicorn) over random instruction streams per family; FP edge-case suite incl. exact f16 paths (R8); table↔step() agreement test (§3.2).
9. Interpreter constant-factor pass (R6) *only* as far as needed for oracle speed in differential testing.
10. Real guest allocator + loud exhaustion (R14); split stack from image span (R7/R10 first step).

**P3 — the translator programme (the objective itself):**
11. JIT behind an extended `CpuBackend` (§12.11 #1) with the interpreter as oracle; block cache + chaining; callouts preserving §6.1 dispatch; then threaded execution (#2) *before* declaring any app "runs".
12. Runtime-bridge strategy decision (Q6 below) — this choice gates §12.11 #3 and should be made explicitly, with licensing review, before more fabrication accretes.
13. GPU + services (#4, #5) as separate programmes with their own audits.

Explicitly **not** recommended: wholesale rewrite, or substituting QEMU/TCG as
the engine. The loader/trampoline/shim/spec assets are the project's value and
remain valid under a homegrown JIT; `SPEC.md`'s own framing (interpreter first
for correctness, JIT behind the trait) is the right shape — it is simply
unfinished at exactly the seam.

### 13.8 Unresolved technical questions

- **Q1 (R2 root cause):** which writer plants trampoline addresses into the saved-x30 stack slots — guest `memcpy` overrun in NodeMobile init, or a host dispatch path storing through a mis-modelled pointer? (SPEC watchpoint plan `SPEC.md:887-889` is the agreed next step; audit did not execute it.)
- **Q2:** what fraction of *dynamic* imported calls in a full Stremio launch are already implemented? (Needs P1 histogramming; static 141/2851 is not the operative number.)
- **Q3:** can the `CpuBackend` trait evolve to block-level JIT hooks without destabilising `run_trace`'s host-frame machinery, or does the sentinel-frame design need replacement by native callouts first?
- **Q4:** what is the intended guest-memory addressing model for JIT code (host base register + 32-bit offsets vs 64-bit VA materialisation vs segmented arenas), given today's span can exceed 4 GiB for framework-rich IPAs?
- **Q5:** thread model: host-thread-per-guest-thread, or cooperative fibres on a pool? (Determines R4 design, GCD fidelity, and whether the interpreter's `&mut LoadedImage` ownership can survive.)
- **Q6 (strategic):** clean-room completion vs translating Apple's own dylibs (extracted from iOS/ISPWs) under the JIT — capability ceiling, licensing, and update cadence differ radically. The current architecture (fabricated classes, trampoline stubs) *precludes* loading real libobjc/libswift without redesign; the decision should be taken before R5 deepens.
- **Q7:** Metal strategy: capture-to-D3D12 with an MSL→HLSL translator (industry has precedents to study), vs OpenGL ES 3 path (also linked by the sample!), vs software rasteriser upgrade. The sample links *both* Metal and OpenGL ES — which does Stremio actually call first?
- **Q8:** encrypted-IPA support is impossible without platform keys (§6.4) — is the product definition "runs decrypted/research IPAs" (fine) and should docs/CI say so at the door?
- **Q9:** what does "done" mean for the compatibility surface — a named set of target apps with behavioural goldens (extend the 74-case discipline), or API-surface percentages? The former is measurable; the latter produced `IMPORTS.md`'s misleading 24/2851 framing.
- **Q10:** font/text: is shipping Apple fonts (embedded SF-Arabic) acceptable for the project's distribution model, and should SF-Pro really be a runtime relative-path dependency?

### 13.9 Source excerpts index (for the receiving architect)

- Trait seam + "JIT later" intent: `cpu.rs:273-278`.
- Whole-run loops (sentinels, initializers, stub probes, cap): `cpu.rs:2983-3081` (first-external), `3083-4035` (trace+dispatch).
- One full instruction family (memory + atomics honesty): `cpu.rs:879-980`.
- Policy table: `cpu.rs:33-63, 73-227`.
- Flat memory + protections: `loader.rs:20-150`; loading: `828-1060`; fixups: `1062-1232`; legacy: `1270-1476`.
- Bind-load interception: `loader.rs:3206-3254`; stub resolution: `3532-3566`.
- ObjC selector table: `loader.rs:2960-3144` (`objc_msg_send`).
- Decode-only table: `isa.rs:14-18`, `isa_tables.rs:1-16` (header).
- Win32 surface: `window.rs:74-155`; framebuffer blit: `500-525`.
- Error model: `error.rs:7-72`. CLI: `main.rs:35-105, 107-207`.
- Phase-36 status + open defect narrative: `SPEC.md:835-903` (accurate; verified §9.4).

### 13.10 Audit notes & limitations

- Windows execution of GUI paths could not be verified (no Windows host); GUI
  conclusions rest on code reading + the project's approved goldens. The 3
  stub-induced replay failures are labelled as such wherever cited.
- The R2 root-cause writer was not pinned (read-only scope; SPEC's watchpoint
  plan endorsed, not executed).
- Performance numbers are single-run wall/RSS on one unnamed-x86_64 Linux host,
  one workload family (Stremio initializers in trace mode). They are sufficient
  for the architectural conclusions drawn (interpreter ceiling, startup cost,
  memory scaling) and for nothing finer.
- No source file in the audited tree was modified. Build artifacts under
  `app/target/` (git-ignored) were removed after the audit; the only lasting
  tree change is this report. Verification: `git status` clean except
  `?? ENGINEERING_AUDIT.md`.




