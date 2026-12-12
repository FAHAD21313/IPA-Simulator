#!/usr/bin/env python3
"""Independent reference model for the golden conformance cases.

Generates conformance/golden_cases.json: for each case the instruction word,
its LLVM disassembly, a complete initial architectural state, the register to
check and the ARCHITECTURALLY EXPECTED value (Arm ARM semantics), computed
here in plain Python, independently of the simulator's Rust code. Each case
links to the audit finding it guards.

Inputs are chosen so floating-point results are exact (fused == unfused),
which keeps this model free of rounding subtleties.
"""
import json
import struct
import sys
from pathlib import Path

M128 = (1 << 128) - 1
SP0 = 0x2_0000_0800


def base_vregs():
    pat = 0x0123456789ABCDEFFEDCBA9876543210
    out = []
    for i in range(32):
        r = (i * 8) % 128
        out.append(((pat << r) | (pat >> (128 - r))) & M128 if r else pat)
    return out


def lanes(v, bits):
    n = 128 // bits
    m = (1 << bits) - 1
    return [(v >> (i * bits)) & m for i in range(n)]


def pack(ls, bits):
    v = 0
    for i, x in enumerate(ls):
        v |= (x & ((1 << bits) - 1)) << (i * bits)
    return v


def sx(x, bits):
    return x - (1 << bits) if x >> (bits - 1) else x


def f32(x):
    return struct.unpack("<I", struct.pack("<f", x))[0]


def f64(x):
    return struct.unpack("<Q", struct.pack("<d", x))[0]


def q0(v):
    """Q=0 result: upper 64 bits are zero (Arm ARM: V[d] write of 64 bits)."""
    return v & ((1 << 64) - 1)


class V(list):
    pass


def build():
    cases = []
    B = base_vregs

    def mk(cid, finding, word, asm, check, over, fn):
        v = V(B())
        for k, val in over.items():
            v[k] = val
        cases.append({
            "id": cid, "finding": finding, "word": f"{word:08x}", "asm": asm,
            "check_reg": check,
            "initial": {"x": ["0x0"] * 30 + ["0xdead0000"], "sp": hex(SP0), "nzcv": 0,
                        "v": [f"{x:#034x}" for x in v]},
            "expected": f"{fn(v):#034x}",
        })

    mk("G01", "ISA-01", 0x6F3D0420, "ushr v0.4s, v1.4s, #3", "v0", {},
       lambda v: pack([x >> 3 for x in lanes(v[1], 32)], 32))
    mk("G02", "ISA-01", 0x4F0A5420, "shl v0.16b, v1.16b, #2", "v0", {},
       lambda v: pack([(x << 2) & 0xFF for x in lanes(v[1], 8)], 8))
    mk("G03", "ISA-01", 0x4F090420, "sshr v0.16b, v1.16b, #7", "v0", {},
       lambda v: pack([0xFF if x & 0x80 else 0 for x in lanes(v[1], 8)], 8))
    mk("G04", "ISA-01/ISA-05", 0x2F0D0420, "ushr v0.8b, v1.8b, #3", "v0", {},
       lambda v: q0(pack([x >> 3 for x in lanes(v[1], 8)], 8)))
    mk("G05", "ISA-01", 0x2F08A420, "uxtl v0.8h, v1.8b (ushll #0)", "v0", {},
       lambda v: pack(lanes(v[1], 8)[:8], 16))
    # by-element: exact small integers / floats
    s_in = pack([2, 3, 4, 5], 32)
    s_by = pack([7, 6, 5, 3], 32)
    mk("G06", "ISA-01", 0x4FA28020, "mul v0.4s, v1.4s, v2.s[1]", "v0", {1: s_in, 2: s_by},
       lambda v: pack([x * 6 for x in lanes(v[1], 32)], 32))
    fa = pack([f32(1.0), f32(2.0), f32(3.0), f32(4.0)], 32)
    fb = pack([f32(10.0), f32(0.5), f32(0.0), f32(0.0)], 32)
    facc = pack([f32(100.0)] * 4, 32)
    mk("G07", "ISA-01", 0x4FA21020, "fmla v0.4s, v1.4s, v2.s[1]", "v0", {0: facc, 1: fa, 2: fb},
       lambda v: pack([f32(100.0 + k * 0.5) for k in (1.0, 2.0, 3.0, 4.0)], 32))
    mk("G08", "ISA-01", 0x4F829020, "fmul v0.4s, v1.4s, v2.s[0]", "v0", {1: fa, 2: fb},
       lambda v: pack([f32(k * 10.0) for k in (1.0, 2.0, 3.0, 4.0)], 32))
    da = pack([f64(3.0), f64(2.0)], 64)
    db = pack([f64(100.0), f64(10.0)], 64)
    dacc = pack([f64(1.0), f64(1.0)], 64)
    mk("G09", "ISA-01", 0x4FC21820, "fmla v0.2d, v1.2d, v2.d[1]", "v0", {0: dacc, 1: da, 2: db},
       lambda v: pack([f64(1.0 + 30.0), f64(1.0 + 20.0)], 64))
    mk("G10", "ISA-04", 0x6F03675A, "mvni v26.4s, #122, lsl #24", "v26", {},
       lambda v: pack([0x85FFFFFF] * 4, 32))
    mk("G11", "ISA-02/ISA-05", 0x2F0056A4, "bic v4.2s, #21, lsl #16", "v4", {},
       lambda v: q0(pack([x & ~0x00150000 & 0xFFFFFFFF for x in lanes(v[4], 32)], 32)))
    mk("G12", "ISA-02/ISA-03", 0x4F00B640, "orr v0.8h, #0x12, lsl #8", "v0", {},
       lambda v: pack([x | 0x1200 for x in lanes(v[0], 16)], 16))
    mk("G13", "ISA-03", 0x4F00C640, "movi v0.4s, #0x12, msl #8", "v0", {},
       lambda v: pack([0x000012FF] * 4, 32))
    ins_dst = 0x00000002000000030000000400000005
    ins_src = 0x00112233445566778899AABBCCDDEEFF
    mk("G14", "ISA-06", 0x6E0B34EB, "mov v11.b[5], v7.b[6]", "v11", {11: ins_dst, 7: ins_src},
       lambda v: (v[11] & ~(0xFF << 40)) | (((v[7] >> 48) & 0xFF) << 40))
    mk("G15", "ISA-05", 0x0E718735, "add v21.4h, v25.4h, v17.4h", "v21", {},
       lambda v: q0(pack([a + b for a, b in zip(lanes(v[25], 16), lanes(v[17], 16))], 16)))
    mk("G16", "ISA-05", 0x0EAA8D63, "cmtst v3.2s, v11.2s, v10.2s", "v3",
       {3: 0xAAAAAAAAAAAAAAAABBBBBBBBBBBBBBBB, 11: 0x00000002000000030000000400000005,
        10: 0x00000001000000000000000100000000},
       lambda v: q0(pack([0xFFFFFFFF if a & b else 0 for a, b in zip(lanes(v[11], 32), lanes(v[10], 32))], 32)))
    shl_amt = pack([0x00000100, 0xFFFFFFF8, 0x00000004, 0x000000FF], 32)  # low bytes: 0, -8, +4, -1

    def sshl(v):
        out = []
        for x, a in zip(lanes(v[1], 32), lanes(v[2], 32)):
            sh = sx(a & 0xFF, 8)
            sxv = sx(x, 32)
            out.append((sxv << sh) if sh >= 0 else (sxv >> -sh))
        return pack(out, 32)
    mk("G17", "INT-03", 0x4EA24420, "sshl v0.4s, v1.4s, v2.4s", "v0", {2: shl_amt}, sshl)
    mk("G18", "ISA-07", 0x1EE24020, "fcvt s0, h1  (h1 = 0x0001, smallest subnormal)", "v0",
       {1: 0x0001}, lambda v: f32(2.0 ** -24))
    return cases


def main():
    out = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("conformance/golden_cases.json")
    out.write_text(json.dumps(build(), indent=2) + "\n")
    print(f"wrote {out}")


if __name__ == "__main__":
    main()
