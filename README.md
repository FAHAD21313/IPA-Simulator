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
- `docs/architecture/` — overview, dependency graph, translation and
  platform contracts. `docs/decisions/` — ADRs. `docs/performance/` —
  measured baselines. `app/spec/SPEC.md` — behavioural spec / phase log.

## Status

Milestone 2 vertical slice complete: genuine ARM64→x86-64 translation
executing natively on Linux (verified), Windows compile-checked.
The interpreter remains the IPA driver until Milestone 3/4 integration.
See `docs/IMPLEMENTATION_REPORT.md` §7–§8 for limitations.
