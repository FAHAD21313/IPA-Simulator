#!/usr/bin/env bash
# One-shot reproduction of the whole audit for any set of commits.
#
#   harness/reproduce_everything.sh <repo-path> <commit> [<commit> ...]
#
# Steps: (1) re-derive LLVM classification from frozen raw llvm-mc output
# (or re-run llvm-mc when REGEN_LLVM=1), (2) regenerate golden expectations
# from the independent Python reference model, (3) run every probe per
# commit in a throwaway worktree, (4) evaluate against the frozen oracle.
set -euo pipefail
B=$(cd "$(dirname "$0")/.." && pwd); REPO=$1; shift
cd "$B"
if [ "${REGEN_LLVM:-0}" = 1 ]; then
  python3 harness/py/llvm_classify.py words data/words_seed7.txt data/llvm
  python3 harness/py/llvm_classify.py asm data/canonical_set1.s data/canonical_set1.words
  python3 harness/py/llvm_classify.py asm data/canonical_set2.s data/canonical_set2.words
else
  (cd data/llvm && python3 ../../harness/py/llvm_classify.py parse ../words_seed7.txt .)
fi
python3 harness/py/ref_model.py conformance/golden_cases.json
for c in "$@"; do
  ./harness/run_all.sh "$REPO" "$c"
  python3 harness/py/evaluate.py "results/$(git -C "$REPO" rev-parse --short=7 "$c")"
done
python3 reconciliation/build.py
