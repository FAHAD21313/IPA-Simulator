# Conformance corpus

Everything here is **oracle data that is independent of the simulator's own
code**. The goal is to turn the one-time audit into a permanent regression
and conformance suite.

| File | Rows | Oracle | Guards |
|---|---:|---|---|
| `golden_cases.json` | 18 | Arm ARM semantics, computed by `harness/py/ref_model.py` (plain Python, no simulator code) | ISA-01…07, INT-03 |
| `shim_cases.json` | 25 | Darwin libc / libc++ / POSIX behaviour | LIBC-01/03/06/08, MEM-03/04/08, ISA-07 |
| `crash_cases.json` | 5 classes | "must not crash the host" | LIBC-04, MEM-05, JIT-01, INT-03 |
| `unallocated_all.txt` | 34,033 | Unallocated per **both** LLVM 18 `llvm-mc` and the Arm MRS-generated `isa_tables` | ISA-08, INT-02 |
| `unallocated_accepted_by_decoder.tsv` | 2,257 | subset accepted by `arm64::decode` at 7569229 (+ variant, interpreter stop) | ISA-08 |
| `unallocated_executed_by_interpreter.tsv` | 1,256 | subset executed by the interpreter at 7569229 | INT-02 |
| `divergences_corpus.jsonl` | 197 | 193 `DIFF` + 4 `INTERP-PANIC` records, each with the **complete** initial state (x0–x30, sp, NZCV, v0–v31) and both backends' complete final states | QA-02, INT-03 |
| `translator_unlowered.tsv` | 149 | encodings the decoder accepts but the legacy translator rejects | ISA-09 |

## Record formats

**golden_cases.json** — `{id, finding, word, asm, check_reg, initial{x[31], sp, nzcv, v[32]}, expected}`; `expected` is the full 128-bit value of `check_reg` (or 64-bit for `xN`).

**divergences_corpus.jsonl** — one JSON object per line:
`{word, trial, kind, initial, translator, interpreter, differs[], llvm_asm, audit_commit}` (`translator`/`interpreter` absent for `INTERP-PANIC`, which carries `panic`). Registers are hex strings; `v` values are 34-character `0x…` u128.

A divergence record has **no oracle yet**: it proves that at least one backend is wrong, not which one. Promote it to a golden case once an external oracle (QEMU user-mode, Apple-silicon trace, or an ASL-derived model) supplies the expected value.

## Promoting this into the repository's own test suite (recommended)

1. Copy `conformance/` (it contains no restricted material) to `app/tests/conformance/`.
2. Add a `#[cfg(test)]` module in `cpu.rs` and in `translator/engine` that loads `golden_cases.json`, runs each case through the interpreter, the legacy translator and the engine, and asserts `== expected`. The bundle's `harness/rust/probe_cpu.rs::audit_probe_golden` is a working starting point.
3. Add a decoder conformance test that asserts `decode(w).is_err()` for every word in `unallocated_all.txt` (34k words run in ≈1 s).
4. Add a parity test over `divergences_corpus.jsonl` that asserts both backends agree; mark known-open cases with `#[ignore = "ISA-xx"]` lists so CI turns green only when fixed.
5. Run crash cases in a subprocess per case in CI (see `harness/run_all.sh`).
6. Expand the oracle: replace the hand-picked golden set with generated vectors (e.g. QEMU `qemu-aarch64` executing the same single instruction on the same initial state).
