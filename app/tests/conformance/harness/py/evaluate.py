#!/usr/bin/env python3
"""Evaluate raw probe outputs of one commit against the frozen expectations.

usage: evaluate.py <results/<commit>>

Writes verdicts.json (machine-readable, one entry per check) and
metrics.json (aggregate counts). The oracle is external to the simulator:
golden values from ref_model.py, decode validity from LLVM + Arm MRS
mnemonic tables, libc semantics from conformance/shim_cases.json.
"""
import json
import sys
from pathlib import Path

B = Path(__file__).resolve().parents[2]
C = B / "conformance"


def load_tsv(p, key=0):
    rows = {}
    for line in open(p):
        parts = line.rstrip("\n").split("\t")
        rows[parts[key]] = parts
    return rows


def main():
    R = Path(sys.argv[1])
    verdicts, metrics = [], {}

    # golden
    exp = {c["id"]: c for c in json.load(open(C / "golden_cases.json"))}
    for o in json.load(open(R / "golden_observed.json")):
        c = exp[o["id"]]
        for path in ("translator", "interpreter", "engine"):
            verdicts.append({"check": f"golden/{o['id']}/{path}", "finding": c["finding"],
                             "asm": c["asm"], "expected": c["expected"], "observed": o[path],
                             "pass": o[path] == c["expected"]})

    # shims + half
    obs = {}
    for f in ("shims_observed.json", "half_observed.json"):
        if (R / f).exists():
            for o in json.load(open(R / f)):
                obs[o["id"]] = o
    for c in json.load(open(C / "shim_cases.json")):
        o = obs.get(c["id"])
        if o is None:
            verdicts.append({"check": f"shim/{c['id']}", "finding": c["finding"], "pass": None, "observed": "MISSING"})
            continue
        v = o["observed"] if c["id"] != "strerror_unknown_ret" else o["observed"]
        ok = (v >= c["expect_min"]) if "expect_min" in c else (v == c["expect"])
        verdicts.append({"check": f"shim/{c['id']}", "finding": c["finding"],
                         "expected": c.get("expect", f">={c.get('expect_min')}"), "observed": v, "pass": ok})

    # crashes
    for line in open(R / "crashes.tsv"):
        cid, prof, rc, msg = (line.rstrip("\n").split("\t") + [""])[:4]
        finding = "JIT-01" if cid.startswith("legacy_block") else ("LIBC-04" if "erase" in cid else "MEM-05")
        if cid.startswith("legacy_block") or "erase" in cid:
            ok = rc == "0"
        else:
            ok = rc == "0" and "= 0x0 " in msg
        verdicts.append({"check": f"crash/{cid}/{prof}", "finding": finding, "exit": rc, "observed": msg, "pass": ok})

    # replay of divergence corpus
    if (R / "replay.jsonl").exists() and (R / "replay.jsonl").stat().st_size:
        kinds = {}
        for line in open(R / "replay.jsonl"):
            r = json.loads(line)
            kinds[r["kind"]] = kinds.get(r["kind"], 0) + 1
        metrics["divergence_corpus_replay"] = kinds
        verdicts.append({"check": "corpus/divergences_still_divergent", "finding": "QA-02",
                         "observed": kinds, "pass": kinds.get("DIFF", 0) == 0 and kinds.get("INTERP-PANIC", 0) == 0})
        verdicts.append({"check": "corpus/interp_panics", "finding": "INT-03",
                         "observed": kinds.get("INTERP-PANIC", 0), "pass": kinds.get("INTERP-PANIC", 0) == 0})

    # decoder / interpreter on unallocated encodings
    dec = load_tsv(R / "decode_random.tsv")
    unalloc = [l.strip() for l in open(C / "unallocated_all.txt") if l.strip()]
    acc = [w for w in unalloc if dec[w][1] == "OK"]
    metrics["decoder_accepts_unallocated"] = {"accepted": len(acc), "of": len(unalloc)}
    verdicts.append({"check": "decode/unallocated_rejected", "finding": "ISA-08",
                     "observed": f"{len(acc)}/{len(unalloc)} accepted", "pass": not acc})
    it = load_tsv(R / "interp_unallocated.tsv")
    iacc = [w for w in unalloc if it[w][1] != "unsupported-instruction"]
    metrics["interpreter_executes_unallocated"] = {"executed": len(iacc), "of": len(unalloc)}
    verdicts.append({"check": "interp/unallocated_rejected", "finding": "INT-02",
                     "observed": f"{len(iacc)}/{len(unalloc)} executed", "pass": not iacc})

    # SimdModImm misclassification on canonical encodings (set 2 = shifts/by-element)
    c2 = [l.rstrip("\n").split("\t") for l in open(R / "decode_canonical2.tsv")]
    wrong = [r for r in c2 if r[3] == "SimdModImm" and not r[2].startswith(("MOVI", "MVNI", "ORR_asimdimm", "BIC_asimdimm", "FMOV"))]
    verdicts.append({"check": "decode/simd_shift_and_by_element_classes", "finding": "ISA-01",
                     "observed": [f"{r[0]} {r[2]} -> {r[3]}" for r in wrong], "pass": not wrong})

    # differential (fresh run on the frozen word list)
    if (R / "differential_summary.json").exists():
        metrics["differential"] = json.load(open(R / "differential_summary.json"))

    # linux test
    log = (R / "logs" / "linux_callee_saved_test.log").read_text()
    verdicts.append({"check": "unit/translated_block_preserves_callee_saved_rsi_rdi", "finding": "QA-04",
                     "observed": "FAILED" if "FAILED" in log else ("ok" if "test result: ok" in log else "?"),
                     "pass": "test result: ok. 1 passed" in log})
    full = (R / "logs" / "full_suite.log").read_text()
    metrics["unit_suite"] = [l for l in full.splitlines() if l.startswith("test result")]

    (R / "verdicts.json").write_text(json.dumps(verdicts, indent=1) + "\n")
    (R / "metrics.json").write_text(json.dumps(metrics, indent=1) + "\n")
    fails = sum(1 for v in verdicts if v["pass"] is False)
    print(f"{R.name}: {len(verdicts)} checks, {fails} failing")


if __name__ == "__main__":
    main()
