import hashlib, json, pathlib, re
root = pathlib.Path(r"C:\Users\Fahad\Desktop\Tools\IPA-Simulator\app\spec\isa_ref")
src_dir = root / "_src" / "llvm"
files = [
    ("AArch64InstrInfo.td", "https://raw.githubusercontent.com/llvm/llvm-project/main/llvm/lib/Target/AArch64/AArch64InstrInfo.td"),
    ("AArch64InstrFormats.td", "https://raw.githubusercontent.com/llvm/llvm-project/main/llvm/lib/Target/AArch64/AArch64InstrFormats.td"),
]
defs = []
meta_files = []
for fname, url in files:
    p = src_dir / fname
    data = p.read_bytes()
    text = data.decode("utf-8", errors="ignore")
    meta_files.append({
        "file": fname, "url": url, "bytes": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    })
    for kind in ("def", "defm", "multiclass", "class"):
        for m in re.finditer(rf"^\s*{kind}\s+([A-Za-z_][A-Za-z0-9_]*)", text, re.M):
            line = text.count("\n", 0, m.start()) + 1
            defs.append({"kind": kind, "name": m.group(1), "source_file": fname, "line": line})
defs.sort(key=lambda d: (d["source_file"], d["line"], d["kind"], d["name"]))
out = {
    "_meta": {
        "description": "Supplementary index of LLVM AArch64 TableGen definitions (def/defm/multiclass/class names extracted by regex from raw .td text).",
        "warning": "NOT a llvm-tblgen export: llvm-tblgen/clang were not found locally on 2026-12-10 (checked where.exe and Program Files\\LLVM). Encoding bits are NOT included here; use AARCHMRS Instructions.json in this directory as the encoding source. Raw .td files are archived under _src/llvm/ for provenance.",
        "llvm_branch": "main",
        "retrieved": "2026-12-10",
        "source_files": meta_files,
        "counts": {
            "total_entries": len(defs),
            "by_kind": {k: sum(1 for d in defs if d["kind"] == k) for k in sorted({d["kind"] for d in defs})},
            "by_file": {f: sum(1 for d in defs if d["source_file"] == f) for f, _ in files},
        },
        "extraction": "python re.finditer(r'^\\s*(def|defm|multiclass|class)\\s+([A-Za-z_][A-Za-z0-9_]*)', text, re.M)",
    },
    "definitions": defs,
}
(root / "aarch64_llvm.json").write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
print("wrote", root / "aarch64_llvm.json", "entries", len(defs))
