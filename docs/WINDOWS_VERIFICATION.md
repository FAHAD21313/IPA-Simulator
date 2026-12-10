# Windows verification workflow

Purpose: let an owner with a Windows x86-64 host close the
"Windows compile-checked only" gap honestly. Nothing in this
document has been executed on Windows by the project so far;
capability labels below distinguish what is proven where.

## Capability labels (current)

| Capability | Linux x86-64 | Windows x86-64 |
|---|---|---|
| `cargo check --target x86_64-pc-windows-gnu` | **passes** (cross-check from Linux) | — |
| Build + unit tests | **executed, passing** (70 tests) | unverified |
| `bench-native` | **executed, PASS** | unverified |
| `run --native` on Stremio IPA | **executed to guest abort path** | unverified |
| GUI window (`--gui`) | **executed (X11): visible 800×600 window during native init, pumped by engine hook; verified on host display and Xvfb** | unverified (real Win32 behind `cfg`) |

## Prerequisites (Windows host)

1. Rust with the pinned toolchain: the repo `rust-toolchain.toml`
   pins channel `1.98.1`; install via rustup and let it provision.
2. Git with Git LFS (`git lfs install`), then in the repo:
   `git lfs pull` — spec fixtures and the Stremio sample are LFS
   objects; without them tests that need assets fail or skip and
   must not be counted as validated.
3. A C linker for the MSVC target if building for
   `x86_64-pc-windows-msvc` (Visual Studio Build Tools), or use the
   GNU target below to mirror the cross-check exactly.

## Steps

Run from the repo root (PowerShell):

```powershell
cargo test -p ipa-simulator
cargo fmt -p ipa-simulator -- --check
cargo clippy -p ipa-simulator --all-targets
cargo build --release -p ipa-simulator --target x86_64-pc-windows-gnu
.\target\x86_64-pc-windows-gnu\release\ipa-simulator.exe bench-native
```

Expected: tests pass; `bench-native` prints `verification: PASS`
with native/interpreter/Rust counts agreeing (rates vary by host).

Then the real-target run (native engine, no interpreter fallback):

```powershell
.\target\x86_64-pc-windows-gnu\release\ipa-simulator.exe run --native samples\Stremio-2.1.4-29-plain.ipa
```

Expected on the cycle-3 baseline: guest prints the NodeMobile
assertion + backtrace lines and the report ends with
`outcome: guest _exit(134)`, `fallback_count: 0`. Block/callout
counts may drift as coverage grows; the outcome class (guest abort
on its own assertion path, not an engine failure) is the signal.

Budget check (must trip the generated gate, not hang):

```powershell
.\target\...\ipa-simulator.exe run --native --max-instructions 100000 samples\Stremio-2.1.4-29-plain.ipa
```

Expected: `outcome: block-entry budget exceeded`.

GUI cases (these are the three spec-replay cases that fail under
the Linux stub; on Windows they are the real verification):

```
run-hello-gui-smoke-text, run-hello-ui-main-json, run-hello-ui-main-text
```

Run via `--gui` / `--window-smoke` per `app/spec/cases/*.toml`
args and compare against the `.stdout` goldens. Record host,
CPU, rustc version, and full outputs (including any divergence)
in the cycle report; do not edit goldens to match a failing
Windows run without first proving the diff is address-only.

## What would change labels

- Steps above green on a named Windows host → Windows build/test/
  bench/native-run labels upgrade from compile-checked to executed.
- Any `VirtualAlloc`/W^X or Win64-ABI prologue fault (the engine
  has a `cfg(windows)` argument-shuffle path that has only ever
  been compile-checked) is a P0 bug: capture the faulting guest
  pc from `IPA_SIM_ENGINE_DEBUG=1` output and file it with the run log.
