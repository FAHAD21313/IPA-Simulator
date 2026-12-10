# Platform architecture

Windows x86-64 and Linux x86-64 are both first-class targets (directive
§15). This cycle establishes the cfg seams; it does not yet deliver the
Linux GUI (Wayland/X11 is a later milestone, directive §20).

| Concern | Windows | Linux | Shared |
|---|---|---|---|
| Host window | `window.rs` real Win32/GDI | `window_stub.rs` no-window stub (GUI trace stops `host-window-failed`, exit 5) | API in `crate::window` (cfg alias in `main.rs`, ADR-0002) |
| Executable memory | `VirtualAlloc/VirtualProtect/FlushInstructionCache/VirtualFree` (`exec_mem.rs` windows module) | `mmap/mprotect/munmap` (linux module) | `ExecMem::publish` W^X flow |
| Native arg registers | rcx/rdx/r8 | rdi/rsi/rdx | prologue moves to rbx/r12/r13 |
| Toolchain | pinned by `rust-toolchain.toml` at repo root (1.98.1) | same | `cargo build/test`, `bench-native` |

## Verification status (this cycle)

- **Linux x86-64: native build, test, bench, and spec replay all executed**
  on the audit host (see `docs/IMPLEMENTATION_REPORT.md` for commands).
- **Windows x86-64: compile-checked only**
  (`cargo check --target x86_64-pc-windows-gnu` passes, including the real
  `window.rs` and the Windows `exec_mem` module). Linking and running on
  Windows — including native-code execution through the Windows
  `ExecMem` path — remains **unverified** until a Windows host run.
  Cross-compilation check is explicitly not counted as native validation
  (directive §15).

## Known platform debts

- Linux GUI: no display backend yet. `show_window` returns false; GUI-mode
  traces fail loudly instead of silently. Wayland-first strategy with an
  X11 compatibility plan is Milestone 4+ GUI work (§20).
- `window.rs` Win32 declarations remain hand-written (no `windows` crate,
  per dependency policy); the new `exec_mem.rs` declarations follow the
  same owned-bindings rule.
- Process separation (launcher/runner, directive §20) is not yet
  implemented; the single-binary CLI remains the only entry point.
