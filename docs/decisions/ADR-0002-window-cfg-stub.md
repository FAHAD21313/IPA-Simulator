# ADR-0002 — cfg-gate the Win32 window behind a same-API stub

- **Status:** accepted (implemented and verified on Linux; Windows path
  unchanged and compile-checked)
- **Date:** 2026-12-10 · **Milestone:** 0 (reproducible cross-platform builds)

## Problem

`window.rs` unconditionally linked `user32`/`gdi32`, so `cargo test` could
not even link on Linux (`ENGINEERING_AUDIT.md` §9.1, verified). Linux CI,
contributors, and the benchmark harness were all blocked; directive §15
requires both platforms to build/test/benchmark natively.

## Constraints

- Zero behaviour change on Windows.
- No new dependencies; hand-written bindings only.
- Smallest reviewable change.

## Alternatives considered

1. **cfg module alias with a stub twin** (selected): `main.rs` selects
   `mod window` on Windows and `window_stub as window` elsewhere. The stub
   mirrors the exact public API; `show_window` returns false, which the
   existing trace path already turns into `host-window-failed` exit 5.
2. cfg-gate inside `window.rs` (whole file conditional): one file, but a
   ~750-line indent-only diff obscuring review.
3. Feature flag: adds a configuration axis with no second consumer.

## Selected design

Alternative 1. `window_stub.rs` documents that GUI execution on Linux is a
later platform milestone (Wayland/X11 per directive §20), not a silent
absence: GUI mode fails loudly with the pre-existing error path.

## Correctness implications

Windows: none (same module, same code). Non-Windows: GUI traces stop at
window creation with exit 5 — identical to a real Win32 creation failure.
Spec-case replay on Linux still shows the 3 GUI cases failing for exactly
this reason (labelled environmental in reports, not hidden).

## Performance implications

None (window code is never on the CPU hot path).

## Risks

Stub/real API drift. Mitigated by keeping the stub minimal (9 items) and
by the Windows compile-check in CI-to-be.

## Validation method

Linux: `cargo test` links and runs natively (42/42). Windows target:
`cargo check --target x86_64-pc-windows-gnu` passes.
Spec replay unchanged (70/74, same failures).

## Revisit when

The Linux GUI backend lands: `window_stub` becomes `window_linux` with a
real display implementation behind the same API.
