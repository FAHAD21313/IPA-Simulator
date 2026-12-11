# IPA-Simulator

Rust research platform for running iOS ARM64/ARM64e IPA applications on
Windows/Linux x86-64: a custom Mach-O loader, a reference A64 interpreter,
a baseline ARM64→x86-64 native translator (in development), and clean-room
Darwin/ObjC/Swift compatibility shims.

## Build & test

Pinned toolchain: see `rust-toolchain.toml` (1.98.1). From `app/`:

```
cargo test
cargo build --release
./target/release/ipa-simulator bench-native   # translator benchmark
./target/release/ipa-simulator inspect <file.ipa>
./target/release/ipa-simulator run [--trace] [--max-calls N] <file.ipa>
```

Note: sample IPAs and fonts are Git LFS objects — run `git lfs pull`
after cloning, otherwise fixtures are pointer files (the font unit test
detects this and skips with an explicit message).

## Documentation

- `docs/MASTER_ARCHITECTURE_DIRECTIVE.md` — the governing directive.
- `ENGINEERING_AUDIT.md` — full pre-transition engineering audit
  (snapshot: `docs/ENGINEERING_AUDIT.md`).
- `docs/IMPLEMENTATION_REPORT.md` — latest implementation cycle report.
- `docs/PROJECT_STATUS.md` — complete status snapshot: all work by
  cycle, the exact current stopping point, and next steps.
- `docs/architecture/` — overview, dependency graph, translation and
  platform contracts. `docs/decisions/` — ADRs. `docs/performance/` —
  measured baselines. `app/spec/SPEC.md` — behavioural spec / phase log.

## Status

As of Cycle 14 (HEAD `8322971`, branch `main`): both the reference
interpreter and the ARM64→x86-64 DynEngine run the sample Stremio IPA
natively on Windows with `fallback_count 0`, including a cooperative
guest threading runtime (per-thread stacks/TLS/errno, mutex/condvar/
join/semaphore handoff, deterministic 100k-instruction quantum) shared
via the loader. Execution currently stops at a genuine guest tokio
panic during `stremio-core` init — *"Cannot start a runtime from within
a runtime"* — reached on the main thread in both backends (native:
56,827 callouts ending loud at unsupported `__Unwind_RaiseException`,
pc `0x100b9399c`; interpreter parity: 56,831 calls). The first genuine
guest frame has not been rendered yet; the next investigation is the
async Ready/Pending divergence behind that panic. 113 tests passing,
fmt/clippy clean. See `docs/PROJECT_STATUS.md` for the exact stopping
point and next steps, and `docs/IMPLEMENTATION_REPORT.md` for the
per-cycle history.
