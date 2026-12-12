# Audit bundle provenance (Cycle 23 Phase A)

This directory integrates the independent audit bundle
`ipa-sim-audit-bundle.tar.gz` (audited commit `7569229`, reconciled
against `c26e9cf`) as permanent development-only conformance
fixtures. Nothing here is linked into or required by the
production build; the JSON/TSV/TXT data is loaded only by
`#[cfg(test)]` conformance runners.

## Integrity

- `MANIFEST.sha256` is the bundle's own manifest (135 entries).
- Verified locally at integration time (Cycle 23 Phase A) with a
  SHA-256 recomputation over every listed file: **135 ok, 0
  mismatch, 0 missing**.
- The manifest covers the bundle as received, including
  `results/` and `logs/` run artifacts that are **not** copied
  into this repository (they are regenerable outputs; the
  baseline verdicts they produced are frozen in
  `expected_failures.json` and `RECONCILIATION.md`). Raw LLVM
  driver I/O (`data/llvm/mcin.txt`, `mcout.txt`, `mcerr.txt`) is
  likewise excluded as regenerable; the derived oracle
  `data/llvm/llvm_classification.tsv` and `llvm_invalid_words.txt`
  are preserved.

## Oracle provenance (from the bundle README)

- Word sample: Python `random.seed(7)`, 60,000 × `getrandbits(32)`
  (`data/words_seed7.txt`).
- LLVM oracle: `llvm-mc --disassemble -triple=arm64-apple-ios
  -mattr=+v8.5a,+fullfp16,+lse,+rcpc,+crc,+sha2,+aes,+dotprod,+fp16fml,+jsconv,+complxnum,+pauth,+bf16,+i8mm`
  (LLVM 18.1.3). "Unallocated" = rejected by LLVM **and** no match
  in the repo's Arm-MRS-generated `isa_tables` (34,033 words).
- Golden expectations: computed by `harness/py/ref_model.py`, an
  independent Python reference model (no simulator code).
- Differential RNG: xorshift64 seeded `0x123456789ABCDEF1`, 3
  trials/word (random / boundary / small-FP); reproduced the
  original session exactly.
- Audit runs used Rust 1.97.0; this repo pins 1.98.1. Results at
  `c26e9cf` were re-verified by the architecture reviewer before
  handover, and Cycle-23 Phase A re-reproduces the baseline
  locally (see `expected_failures.json`).

## Layout in this repository

- `golden_cases.json`, `shim_cases.json`, `crash_cases.json` —
  specification-derived golden cases (Arm ARM semantics via the
  Python reference model; Darwin libc/POSIX behaviour; host-crash
  classes). Expected values here are independent oracles and must
  never be edited to match implementation output.
- `unallocated_all.txt`, `unallocated_accepted_by_decoder.tsv`,
  `unallocated_executed_by_interpreter.tsv`,
  `translator_unlowered.tsv` — decoder-validity corpora (ISA-08,
  INT-02, ISA-09).
- `divergences_corpus.jsonl` — translator/interpreter
  differential disagreements WITH complete initial states and NO
  oracle (disagreement only; parity is not correctness).
- `findings.csv` / `findings.json` / `RECONCILIATION.md` — the
  machine-readable finding register (122 entries) reconciled to
  `c26e9cf`; `expected_failures.json` is this repo's living
  per-finding expected-failure registry linked to the runners.
- `data/` — original datasets (seeds, canonical sets, LLVM
  classification, differential corpus words, legacy crash words).
- `harness/` — the audit's probe sources and drivers, preserved
  for provenance. The permanent runners are the `#[cfg(test)]`
  modules adapted from these probes (`cpu::conformance`,
  `loader::conformance`, decoder test in `arm64`), plus
  `run_crashes.py` for subprocess-isolated crash probes.
- `ENVIRONMENT.md` — recorded audit-run environment.

## Rules (Cycle 23)

- Interpreter parity is never used as a semantic oracle.
- Expected failures are tracked individually by finding ID in
  `expected_failures.json`; the runners fail on BOTH unexpected
  failures and unexpected passes (stale registry entries), so no
  known failure is ever silently skipped.
- Crash probes run only in isolated subprocesses
  (`run_crashes.py`, one test-binary invocation per case).
- Independent expected values (`golden_cases.json` etc.) are
  never modified to match implementation results.
