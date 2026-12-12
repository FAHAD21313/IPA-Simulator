#!/usr/bin/env python3
"""LLVM oracle helpers (llvm-mc is the external decode oracle).

  llvm_classify.py words  <words.txt> <outdir>   # disassemble -> classification
  llvm_classify.py asm    <file.s> <out.words>   # assemble -> one hex word/line
  llvm_classify.py parse  <words.txt> <outdir>   # re-parse frozen raw outputs

Raw llvm-mc stdout/stderr are stored next to the parsed TSV so the
classification can be re-derived without LLVM installed ("parse" mode).
Attributes match the original audit run exactly.
"""
import re
import subprocess
import sys
from pathlib import Path

TRIPLE = "arm64-apple-ios"
MATTR = ("+v8.5a,+fullfp16,+lse,+rcpc,+crc,+sha2,+aes,+dotprod,+fp16fml,+jsconv,"
         "+complxnum,+pauth,+bf16,+i8mm")


def words_to_mcin(words):
    return "\n".join(" ".join(f"0x{b:02x}" for b in int(w, 16).to_bytes(4, "little")) for w in words) + "\n"


def parse(words, stdout, stderr):
    invalid = set()
    for line in stderr.splitlines():
        m = re.match(r"mcin\.txt:(\d+):\d+: warning: invalid instruction encoding", line)
        if m:
            invalid.add(int(m.group(1)) - 1)
    asm = [l.strip().replace("\t", " ") for l in stdout.splitlines()
           if l.startswith("\t") and not l.startswith("\t.section")]
    valid_idx = [i for i in range(len(words)) if i not in invalid]
    if len(valid_idx) != len(asm):
        raise SystemExit(f"mismatch: {len(valid_idx)} valid vs {len(asm)} asm lines")
    text = dict(zip(valid_idx, asm))
    return [(w, i not in invalid, text.get(i, "")) for i, w in enumerate(words)]


def write(rows, outdir):
    outdir.mkdir(parents=True, exist_ok=True)
    with open(outdir / "llvm_classification.tsv", "w") as f:
        f.write("word\tllvm_valid\tllvm_asm\n")
        for w, ok, a in rows:
            f.write(f"{w}\t{int(ok)}\t{a}\n")
    (outdir / "llvm_invalid_words.txt").write_text("\n".join(w for w, ok, _ in rows if not ok) + "\n")
    print(f"{sum(ok for _, ok, _ in rows)} valid / {len(rows)}")


def main():
    mode = sys.argv[1]
    if mode in ("words", "parse"):
        words = [l.strip() for l in open(sys.argv[2]) if l.strip()]
        outdir = Path(sys.argv[3])
        if mode == "words":
            (outdir / "mcin.txt").write_text(words_to_mcin(words))
            r = subprocess.run(["llvm-mc", "--disassemble", f"-triple={TRIPLE}", f"-mattr={MATTR}", "mcin.txt"],
                               cwd=outdir, capture_output=True, text=True)
            (outdir / "mcout.txt").write_text(r.stdout)
            (outdir / "mcerr.txt").write_text(r.stderr)
        write(parse(words, (outdir / "mcout.txt").read_text(), (outdir / "mcerr.txt").read_text()), outdir)
    elif mode == "asm":
        r = subprocess.run(["llvm-mc", f"-triple={TRIPLE}", f"-mattr={MATTR}", "-show-encoding", sys.argv[2]],
                           capture_output=True, text=True, check=True)
        out = []
        for line in r.stdout.splitlines():
            m = re.search(r"encoding: \[([^\]]*)\]", line)
            if m:
                bs = [int(x, 16) for x in re.findall(r"0x([0-9a-f]{2})", m.group(1))]
                if len(bs) != 4:
                    raise SystemExit(f"unresolved fixup (use numeric offsets): {line}")
                out.append(f"{int.from_bytes(bytes(bs), 'little'):08x}")
        Path(sys.argv[3]).write_text("\n".join(out) + "\n")
        print(f"{len(out)} words")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
