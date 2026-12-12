#!/usr/bin/env bash
# Reproduce every audit measurement against one commit.
#
#   harness/run_all.sh <repo-path> <commit> [results-dir]
#
# Creates a throwaway linked worktree, injects cfg(test)-only probe modules,
# runs all probes, crash reproductions and the full unit-test suite, and
# writes raw outputs + logs to results/<short-commit>/. The repository's
# branches and working tree are never modified; the worktree is removed at
# the end (keep it with KEEP_WORKTREE=1).
#
# Requirements: git, Rust toolchain (rustup), Python 3.10+, llvm-mc (only for
# harness/py/llvm_classify.py; its outputs are already frozen in data/llvm).
set -uo pipefail

REPO=$(cd "$1" && pwd); COMMIT=$2
BUNDLE=$(cd "$(dirname "$0")/.." && pwd)
SHORT=$(git -C "$REPO" rev-parse --short=7 "$COMMIT")
OUT=${3:-$BUNDLE/results/$SHORT}; mkdir -p "$OUT/logs"
WT=$(mktemp -d /tmp/ipa-audit-wt.XXXXXX)
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/tmp/ipa-audit-target-$SHORT}
export RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-stable}
export AUDIT_OUT_DIR=$OUT

log() { echo "[$(date -u +%H:%M:%S)] $*" | tee -a "$OUT/logs/run.log"; }

git -C "$REPO" worktree add --detach "$WT" "$COMMIT" >/dev/null 2>&1 || { echo "worktree failed"; exit 1; }
trap '[ "${KEEP_WORKTREE:-0}" = 1 ] || git -C "$REPO" worktree remove --force "$WT"' EXIT
python3 "$BUNDLE/harness/py/inject.py" "$WT" "$BUNDLE" | tee -a "$OUT/logs/run.log"
cd "$WT/app"

{ echo "commit $(git rev-parse HEAD)"; rustc --version; cargo --version; uname -srm;
  grep -m1 'model name' /proc/cpuinfo 2>/dev/null; } > "$OUT/env.txt"

t() { # t <logname> <test-filter> [extra cargo args...]  (env passed by caller)
  local name=$1 filt=$2; shift 2
  cargo test --quiet "$@" "$filt" -- --nocapture --test-threads=1 >"$OUT/logs/$name.log" 2>&1
  local rc=$?; echo "$name exit=$rc" >> "$OUT/logs/exit_codes.txt"; return 0
}

log "build (debug tests)"; cargo test --no-run --quiet >"$OUT/logs/build.log" 2>&1
log "full unit suite";      cargo test --quiet -- --test-threads=1 >"$OUT/logs/full_suite.log" 2>&1; echo "full_suite exit=$?" >> "$OUT/logs/exit_codes.txt"
log "linux callee-saved test"; t linux_callee_saved_test translated_block_preserves_callee_saved_rsi_rdi

log "decoder: 60k random words"
AUDIT_WORDS=$BUNDLE/data/words_seed7.txt AUDIT_DECODE_NAME=decode_random.tsv t decode_random audit_probe_decode
for s in 1 2; do
  AUDIT_WORDS=$BUNDLE/data/canonical_set${s}.words AUDIT_DECODE_NAME=decode_canonical${s}.tsv t decode_canon$s audit_probe_decode
  AUDIT_IWORDS=$BUNDLE/data/canonical_set${s}.words AUDIT_INTERP_NAME=interp_canonical${s}.tsv t interp_canon$s audit_probe_interp
done
log "interpreter: LLVM-unallocated words"
AUDIT_IWORDS=$BUNDLE/data/llvm/llvm_invalid_words.txt AUDIT_INTERP_NAME=interp_unallocated.tsv t interp_unalloc audit_probe_interp
log "differential corpus"
AUDIT_DWORDS=$BUNDLE/data/differential_corpus_words.txt t differential audit_probe_differential
log "replay of the frozen divergence corpus"
AUDIT_REPLAY=$BUNDLE/conformance/divergences_corpus.jsonl t replay audit_probe_replay
log "golden cases (translator / interpreter / engine)"
AUDIT_GOLDEN=$BUNDLE/conformance/golden_cases.json t golden audit_probe_golden
log "shim probes + half precision"
AUDIT_SHIMS=1 t shims audit_probe_shims
AUDIT_HALF=1 t half audit_probe_half

log "host-crash reproductions (one subprocess each, debug then release)"
: > "$OUT/crashes.tsv"
for prof in debug release; do
  extra=(); [ $prof = release ] && extra=(--release)
  for c in string_erase_npos malloc_size_overflow realloc_size_overflow; do
    AUDIT_CRASH_CASE=$c cargo test --quiet "${extra[@]}" audit_crash_loader_case -- --nocapture >"$OUT/logs/crash_${c}_$prof.log" 2>&1
    echo -e "$c\t$prof\t$?\t$(grep -m1 -E 'AUDIT|panicked|signal' "$OUT/logs/crash_${c}_$prof.log" | tr '\t' ' ')" >> "$OUT/crashes.tsv"
  done
done
while read -r w; do
  AUDIT_CRASH_WORD=$w cargo test --quiet audit_crash_legacy_block -- --nocapture >"$OUT/logs/crash_legacy_$w.log" 2>&1
  echo -e "legacy_block_$w\tdebug\t$?\t$(grep -m1 -E 'AUDIT|panicked|signal|SIGSEGV' "$OUT/logs/crash_legacy_$w.log" | tr '\t' ' ')" >> "$OUT/crashes.tsv"
done < "$BUNDLE/data/legacy_crash_words.txt"
log "done -> $OUT"
