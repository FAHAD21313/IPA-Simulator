#!/usr/bin/env python3
"""Cycle-23 conformance crash driver (development-only).

Runs each host-crash probe in its OWN subprocess (one test-binary
invocation per case) so a host crash can never take down the test
suite. Usage:

    python run_crashes.py [--profile release|debug] [--case NAME] [--interp-unallocated]

Cases (env-gated tests in the test binary):
  loader:        string_erase_npos, malloc_size_overflow,
                 realloc_size_overflow, printf_huge_width
                 (test: loader::conformance::conformance_crash_loader_case, $AUDIT_CRASH_CASE)
  legacy_block:  one word per legacy_crash_words.txt entry
                 (test: cpu::conformance::conformance_crash_legacy_block, $AUDIT_CRASH_WORD)
  interp_word:   one word per INTERP-PANIC record in the divergence corpus
                 (test: cpu::conformance::conformance_crash_interp_word, $AUDIT_CRASH_WORD)

Verdicts: PASS (clean exit 0), PANIC (exit 101), SIGSEGV (signal),
TIMEOUT. Exit code 0 iff no case SEGFAULTs outside the legacy-block
unsafe-contract class and none times out; legacy_block SIGSEGVs are
reported as UNSAFE-CONTRACT (the JIT-01 fix makes the legacy execute
API unsafe; deliberately invoking it with unchecked guest words in
this probe remains a contract violation by the probe, documented in
expected_failures.json / SD-26), not as build failures.
"""
import argparse, glob, json, os, pathlib, subprocess, sys, time

ROOT = pathlib.Path(__file__).resolve().parents[3]  # app/tests/conformance -> repo root


def find_exe(profile):
    pat = ROOT / "target" / profile / "deps" / ("ipa_simulator-*.exe" if os.name == "nt" else "ipa_simulator-*")
    cands = [pathlib.Path(p) for p in glob.glob(str(pat)) if "ipa_simulator-" in pathlib.Path(p).name and pathlib.Path(p).is_file()]
    if not cands:
        raise SystemExit(f"no test binary for profile {profile}; run: cargo test --{profile} --no-run")
    return max(cands, key=lambda p: os.path.getmtime(p))


def run_one(exe, test_name, env_extra, timeout=60):
    env = dict(os.environ)
    env.update(env_extra)
    t0 = time.time()
    try:
        r = subprocess.run([exe, test_name, "--exact", "--nocapture"], env=env,
                           capture_output=True, text=True, timeout=timeout)
        dt = time.time() - t0
        rc = r.returncode
        if rc == 0:
            verdict = "PASS"
        elif rc == 101 or rc == 0x3E8:
            verdict = "PANIC"
        elif rc < 0:
            verdict = f"SIGNAL{-rc}"
        elif rc == 0xC0000005:
            verdict = "SIGSEGV(AV)"
        elif rc == 0xC0000409:
            verdict = "ABORT"
        else:
            verdict = f"EXIT{rc:#x}"
        tail = (r.stdout + r.stderr).strip().splitlines()
        return verdict, round(dt, 2), (tail[-1] if tail else "")
    except subprocess.TimeoutExpired:
        return "TIMEOUT", round(time.time() - t0, 2), "timeout"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--profile", default="release", choices=["release", "debug"])
    ap.add_argument("--case", default=None)
    ap.add_argument("--interp-unallocated", action="store_true",
                    help="also run the ignored INT-02 full-corpus interpreter test")
    args = ap.parse_args()
    exe = find_exe(args.profile)
    conf = ROOT / "app/tests/conformance"
    reg = json.loads((conf / "expected_failures.json").read_text())
    cases = []
    for name in ["string_erase_npos", "malloc_size_overflow", "realloc_size_overflow", "printf_huge_width"]:
        cases.append((f"loader/{name}", "loader::conformance::conformance_crash_loader_case",
                      {"AUDIT_CRASH_CASE": name}, "safe"))
    for w in reg["crash_legacy_words"]:
        cases.append((f"legacy_block/{w}", "cpu::conformance::conformance_crash_legacy_block",
                      {"AUDIT_CRASH_WORD": w}, "unsafe-contract"))
    for w in reg["divergences_interp_panic_words"]:
        cases.append((f"interp_word/{w}", "cpu::conformance::conformance_crash_interp_word",
                      {"AUDIT_CRASH_WORD": w}, "safe"))
    failures = 0
    for label, test_name, env, klass in cases:
        if args.case and args.case not in label:
            continue
        verdict, dt, tail = run_one(exe, test_name, env)
        bad = verdict == "TIMEOUT" or (
            (verdict.startswith("SIGNAL") or verdict == "SIGSEGV(AV)")
            and klass == "safe"
        )
        if bad:
            failures += 1
        print(f"{label:45s} {verdict:12s} {dt:5.2f}s  [{klass}] {tail[:110]}")
    if args.interp_unallocated:
        verdict, dt, tail = run_one(exe, "cpu::conformance::conformance_interp_unallocated_tracked",
                                    {}, timeout=1800) if False else (None, 0, "")
        # ignored test: invoke with --ignored
        env = dict(os.environ)
        try:
            r = subprocess.run([exe, "cpu::conformance::conformance_interp_unallocated_tracked",
                                "--exact", "--ignored", "--nocapture"], env=env,
                               capture_output=True, text=True, timeout=1800)
            print(f"{'interp_unallocated(34033)':45s} exit={r.returncode} (see test output for count vs registry)")
            if r.returncode != 0:
                failures += 1
        except subprocess.TimeoutExpired:
            print("interp_unallocated TIMEOUT")
            failures += 1
    print("FAILURES:", failures)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
