#!/usr/bin/env python3
"""Inject the audit probe modules into a THROWAWAY worktree.

Appends one `#[cfg(test)] #[path = "<abs>"] mod audit_probe_*;` line to four
source files of the worktree. Nothing is committed; production builds are
unaffected (cfg(test)). Refuses to touch a path that is the main checkout's
working tree unless --force is given.

usage: inject.py <worktree-root> <bundle-root>
"""
import subprocess
import sys
from pathlib import Path

TARGETS = {
    "app/src/arm64/mod.rs": ("probe_decode.rs", "audit_probe_decode_mod"),
    "app/src/cpu.rs": ("probe_cpu.rs", "audit_probe_cpu_mod"),
    "app/src/loader.rs": ("probe_loader.rs", "audit_probe_loader_mod"),
    "app/src/isa.rs": ("probe_isa.rs", "audit_probe_isa_mod"),
}
MARK = "// AUDIT-BUNDLE-INJECTED"


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    wt, bundle = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    git_dir = subprocess.run(["git", "-C", str(wt), "rev-parse", "--git-dir"],
                             capture_output=True, text=True).stdout.strip()
    if "worktrees" not in git_dir and "--force" not in sys.argv:
        sys.exit(f"refusing: {wt} is not a linked git worktree (git-dir {git_dir}); use a throwaway worktree")
    for rel, (probe, modname) in TARGETS.items():
        f = wt / rel
        src = f.read_text()
        if MARK in src:
            continue
        probe_path = (bundle / "harness" / "rust" / probe).as_posix()
        src += f"\n{MARK}\n#[cfg(test)]\n#[path = \"{probe_path}\"]\nmod {modname};\n"
        f.write_text(src)
        print(f"injected {modname} into {rel}")


if __name__ == "__main__":
    main()
