//! Structured AArch64 decode/semantics primitives shared by the
//! interpreter core. Each function implements one architectural
//! definition from the ARM Architecture Reference Manual (AArch64
//! encoding classes: data-processing immediate, data-processing
//! register, branches/conditionals, SIMD/FP transfers) in pure form,
//! so the whole family can be verified by exhaustive unit tests in
//! this module instead of case-by-case at guest crash sites.

/// Identify an A64 instruction word using the generated decode
/// table (`src/isa_tables.rs`, produced from the official AARCHMRS
/// `Instructions.json` by `spec/isa_ref/gen_isa_tables.py`). Returns
/// the instruction node's name, or `None` when no leaf encoding's
/// fixed bits match.
pub fn decode_instruction(word: u32) -> Option<&'static str> {
    crate::isa_tables::decode(word)
}

/// Sign-extend the low `bits` of `value` to a signed 64-bit integer.
pub fn sign_extend(value: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((value << shift) as i64) >> shift
}

/// Mask of the active register width (32-bit when `sf` is false).
pub fn width_mask(sf: bool) -> u64 {
    if sf { u64::MAX } else { 0xFFFF_FFFF }
}

/// Writable FPCR bits (DDI0487 C5.2.8): AHP(26), DN(25), FZ(24),
/// RMode(23:22), FZ16(19), IDE(15), EBF(13), IXE/UFE/OFE/DZE/IOE
/// (12:8), NEP(2), AH(1), FIZ(0). All other bits are RES0 (read as
/// zero, writes ignored) or RAZ/WI in AArch64 state (Stride(21:20),
/// Len(18:16)); modelling RAZ/WI keeps read-back values zero.
pub const FPCR_WRITABLE_MASK: u32 = 0x07C8_BF07;

/// Writable FPSR bits (DDI0487 C5.2.10): QC(27), IDC(7), IXC(4),
/// UFC(3), OFC(2), DZC(1), IOC(0). Bits 31:28 are RES0 in AArch64
/// (they carry NZCV only in the AArch32 view); the rest are RES0.
pub const FPSR_WRITABLE_MASK: u32 = 0x0800_009F;

/// FPSR cumulative flag bits: IOC/DZC/OFC/UFC/IXC/IDC/QC.
pub const FPSR_IOC: u32 = 1 << 0;
pub const FPSR_DZC: u32 = 1 << 1;
pub const FPSR_OFC: u32 = 1 << 2;
pub const FPSR_UFC: u32 = 1 << 3;
pub const FPSR_IXC: u32 = 1 << 4;
pub const FPSR_IDC: u32 = 1 << 7;

/// Architectural `DecodeBitMasks(N, imms, immr, datasize)`:
/// the logical-immediate bitmask for a 32- or 64-bit datasize, or
/// `None` for reserved encodings.
pub fn decode_bit_masks(n: bool, immr: u32, imms: u32, datasize: u32) -> Option<u64> {
    debug_assert!(datasize == 32 || datasize == 64);
    let combined = ((n as u32) << 6) | (!imms & 0x3F);
    if combined == 0 {
        return None;
    }
    let len = 31 - combined.leading_zeros();
    if len < 1 {
        return None;
    }
    let esize = 1u32 << len;
    if esize > datasize {
        return None;
    }
    let levels = esize - 1;
    let s = imms & levels;
    // DecodeBitMasks (DDI0487): S == levels would make the element
    // all-ones, which is reserved for logical immediates.
    if s == levels {
        return None;
    }
    let r = immr & levels;
    let elem: u64 = if s + 1 >= 64 {
        u64::MAX
    } else {
        (1u64 << (s + 1)) - 1
    };
    let rotated = if esize == 64 {
        elem.rotate_right(r)
    } else {
        let m = (1u64 << esize) - 1;
        if r == 0 {
            elem & m
        } else {
            ((elem >> r) | (elem << (esize - r))) & m
        }
    };
    let mut result: u64 = 0;
    let mut shift = 0;
    while shift < datasize {
        result |= rotated << shift;
        shift += esize;
    }
    Some(
        result
            & if datasize == 64 {
                u64::MAX
            } else {
                0xFFFF_FFFF
            },
    )
}

/// `AdvSIMDExpandImm(op, cmode, imm8)`: returns the RAW expansion
/// (element_bits, lane_value) per the ARM specification table
/// (Cycle 23 ISA-03 correction):
/// - cmode[3:1]=000: (8, imm8)
/// - 001: (16, imm8<<8); 010: (32, imm8<<16); 011: (32, imm8<<24)
/// - 100: (16, imm8); 101: (16, imm8<<8)
/// - 110: (32, cmode<0>=0 ? (imm8<<8)|0xFF : (imm8<<16)|0xFFFF)
///   (MSL move-and-set-lower forms)
/// - 111, cmode<0>=0: op=0 -> (8, imm8) byte replicate;
///   op=1 -> (64, per-bit byte expansion: bit b -> 0xFF at byte b)
///
/// cmode=1111 is FMOV and must be handled by callers before this.
/// MVNI inversion is NOT applied here (callers invert for the
/// cmode-even/op=1 forms; ORR/BIC use the raw expansion).
pub fn expand_simd_imm(op: u32, cmode: u32, imm8: u32) -> (u32, u64) {
    let imm8 = u64::from(imm8 & 0xFF);
    if cmode == 0b1110 && op == 1 {
        let mut v: u64 = 0;
        for b in 0..8u32 {
            if (imm8 >> b) & 1 == 1 {
                v |= 0xFFu64 << (b * 8);
            }
        }
        return (64, v);
    }
    match cmode >> 1 {
        0b000 => (8, imm8),
        0b001 => (16, imm8 << 8),
        0b010 => (32, imm8 << 16),
        0b011 => (32, imm8 << 24),
        0b100 => (16, imm8),
        0b101 => (16, imm8 << 8),
        0b110 => {
            if cmode & 1 == 0 {
                (32, (imm8 << 8) | 0xFF)
            } else {
                (32, (imm8 << 16) | 0xFFFF)
            }
        }
        _ => (8, imm8), // 111 with cmode<0>=0, op=0
    }
}

/// Shifted register operand: `shift_type` 0=LSL, 1=LSR, 2=ASR, 3=ROR,
/// with the shift amount masked to the register width.
pub fn shifted_operand(value: u64, shift_type: u32, amount: u32, sf: bool) -> u64 {
    if sf {
        match shift_type {
            0 => value << (amount & 63),
            1 => value >> (amount & 63),
            2 => ((value as i64) >> (amount & 63)) as u64,
            _ => value.rotate_right(amount & 63),
        }
    } else {
        let v = value as u32;
        let a = amount & 31;
        let r = match shift_type {
            0 => v << a,
            1 => v >> a,
            2 => ((v as i32) >> a) as u32,
            _ => v.rotate_right(a),
        };
        u64::from(r)
    }
}

/// Condition-code evaluation (all 16 conditions; 14 and 15 are AL).
pub fn condition_holds(cond: u32, n: bool, z: bool, c: bool, v: bool) -> bool {
    match cond {
        0 => z,
        1 => !z,
        2 => c,
        3 => !c,
        4 => n,
        5 => !n,
        6 => v,
        7 => !v,
        8 => c && !z,
        9 => !c || z,
        10 => n == v,
        11 => n != v,
        12 => !z && n == v,
        13 => z || n != v,
        _ => true,
    }
}

/// Extended-register operand extension: 0=UXTB, 1=UXTH, 2=UXTW,
/// 3=UXTX, 4=SXTB, 5=SXTH, 6=SXTW, 7=SXTX, producing a 64-bit value
/// (callers truncate/shift to the active width).
pub fn extend_operand(value: u64, option: u32) -> u64 {
    match option {
        0 => value & 0xFF,
        1 => value & 0xFFFF,
        2 => value & 0xFFFF_FFFF,
        3 => value,
        4 => sign_extend(value & 0xFF, 8) as u64,
        5 => sign_extend(value & 0xFFFF, 16) as u64,
        6 => sign_extend(value & 0xFFFF_FFFF, 32) as u64,
        _ => value,
    }
}

/// Unsigned divide at the active width; division by zero yields 0
/// (architectural UDIV behaviour).
pub fn udiv(a: u64, b: u64, sf: bool) -> u64 {
    if sf {
        a.checked_div(b).unwrap_or(0)
    } else {
        u64::from((a as u32).checked_div(b as u32).unwrap_or(0))
    }
}

/// Signed divide at the active width, truncating toward zero;
/// division by zero yields 0 and the overflowing case
/// `INT_MIN / -1` wraps to `INT_MIN`.
pub fn sdiv(a: u64, b: u64, sf: bool) -> u64 {
    if sf {
        let (x, y) = (a as i64, b as i64);
        if y == 0 {
            0
        } else if x == i64::MIN && y == -1 {
            a
        } else {
            (x / y) as u64
        }
    } else {
        let (x, y) = (a as u32 as i32, b as u32 as i32);
        if y == 0 {
            0
        } else if x == i32::MIN && y == -1 {
            x as u32 as u64
        } else {
            (x / y) as u32 as u64
        }
    }
}

/// Data-processing 1-source (RBIT/REV/CLZ/CLS) at the active width.
/// Returns None for reserved opcode/width combinations.
pub fn dp1_source(opcode: u32, sf: bool, value: u64) -> Option<u64> {
    if sf {
        Some(match opcode {
            0 => value.reverse_bits(),
            1 => ((value & 0x00FF_00FF_00FF_00FF) << 8) | ((value >> 8) & 0x00FF_00FF_00FF_00FF),
            // REV32 (64-bit form): byte-reverse within each 32-bit half.
            // Swap at u32 width BEFORE widening/shifting (a u64
            // swap_bytes on the widened value would move the target
            // half to the top bits, which the <<32 then discards).
            2 => {
                u64::from((value as u32).swap_bytes())
                    | (u64::from(((value >> 32) as u32).swap_bytes()) << 32)
            }
            3 => value.swap_bytes(),
            4 => u64::from(value.leading_zeros()),
            5 => {
                let y = value ^ ((value as i64 >> 63) as u64);
                u64::from(y.leading_zeros() - 1)
            }
            _ => return None,
        })
    } else {
        let v = value as u32;
        Some(match opcode {
            0 => u64::from(v.reverse_bits()),
            1 => u64::from(((v & 0x00FF_00FF) << 8) | ((v >> 8) & 0x00FF_00FF)),
            2 => u64::from(v.swap_bytes()),
            4 => u64::from(v.leading_zeros()),
            5 => {
                let y = v ^ (((v as i32) >> 31) as u32);
                u64::from(y.leading_zeros() - 1)
            }
            _ => return None,
        })
    }
}

/// High 64 bits of the signed 128-bit product (SMULH).
pub fn smulh(a: u64, b: u64) -> u64 {
    let prod = (a as i64 as i128) * (b as i64 as i128);
    (prod >> 64) as u64
}

/// High 64 bits of the unsigned 128-bit product (UMULH).
pub fn umulh(a: u64, b: u64) -> u64 {
    let prod = u128::from(a) * u128::from(b);
    (prod >> 64) as u64
}

/// Expand an FP immediate byte (VFPExpandImm): sign from bit 7,
/// biased exponent reconstructed from bits 6:4, fraction from the
/// low nibble. `exp_bits`/`frac_bits` are 8/23, 11/52, or 5/10.
pub fn expand_fp_imm(imm8: u32, exp_bits: u32, frac_bits: u32) -> u64 {
    let total = 1 + exp_bits + frac_bits;
    let sign = (imm8 >> 7) & 1;
    let b6 = (imm8 >> 6) & 1;
    let b5 = (imm8 >> 5) & 1;
    let b4 = (imm8 >> 4) & 1;
    let mut exp: u64 = u64::from(1 - b6) << (exp_bits - 1);
    for i in 0..exp_bits - 3 {
        exp |= u64::from(b6) << (exp_bits - 2 - i);
    }
    exp |= u64::from((b5 << 1) | b4);
    let frac: u64 = u64::from(imm8 & 0xF) << (frac_bits - 4);
    (u64::from(sign) << (total - 1)) | (exp << frac_bits) | frac
}

/// Round a float per ARM rounding mode (0=nearest-even, 1=+inf,
/// 2=-inf, 3=zero/truncate, 4=half away from zero).
pub fn fp_round(x: f64, rmode: u32) -> f64 {
    match rmode {
        0 => x.round_ties_even(),
        1 => x.ceil(),
        2 => x.floor(),
        4 => x.signum() * (x.abs() + 0.5).floor(),
        _ => x.trunc(),
    }
}

/// Float-to-signed-int conversion with saturation (NaN -> 0).
pub fn fp_to_i64(x: f64, rmode: u32) -> i64 {
    if x.is_nan() {
        return 0;
    }
    fp_round(x, rmode).clamp(i64::MIN as f64, i64::MAX as f64) as i64
}

/// Float-to-unsigned-int conversion with saturation (NaN -> 0).
pub fn fp_to_u64(x: f64, rmode: u32) -> u64 {
    if x.is_nan() {
        return 0;
    }
    fp_round(x, rmode).clamp(0.0, u64::MAX as f64) as u64
}

/// Decode an IEEE binary16 value to f64.
pub fn half_to_f64(h: u16) -> f64 {
    let sign = u64::from(h >> 15);
    let exp = (h >> 10) & 0x1F;
    let frac = u64::from(h & 0x3FF);
    let bits: u64 = if exp == 0 {
        if frac == 0 {
            sign << 63
        } else {
            // Subnormal: normalize.
            let mut e = 0i32;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            // Subnormal exponent is -14 (value = frac * 2^-24);
            // normalization shifts above already moved the leading
            // bit into place, so the biased exponent is 1023+e-14.
            let exp64 = (1023 + e - 14) as u64;
            (sign << 63) | (exp64 << 52) | ((f & 0x3FF) << 42)
        }
    } else if exp == 0x1F {
        (sign << 63) | (0x7FF << 52) | (frac << 42)
    } else {
        (sign << 63) | (u64::from(exp + 1023 - 15) << 52) | (frac << 42)
    };
    f64::from_bits(bits)
}

/// Encode an f64 as IEEE binary16 (round-to-nearest-even).
pub fn f64_to_half(v: f64) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 63) as u16) << 15;
    let exp = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & 0xF_FFFF_FFFF_FFFF;
    if exp == 0x7FF {
        return sign | 0x7C00 | ((frac >> 42) as u16).max(if frac == 0 { 0 } else { 1 });
    }
    let e = exp - 1023 + 15;
    if e >= 0x1F {
        return sign | 0x7C00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = frac | 0x10_0000_0000_0000;
        // Compute in i32 first: `43 - e as u32` wraps for e < 0
        // (debug subtract-overflow panic; release accidentally
        // correct via wraparound - QA-07-class divergence).
        let shift = (43 - e) as u32;
        let half_m = m >> shift;
        let rem = m & ((1u64 << shift) - 1);
        let halfway = 1u64 << (shift - 1);
        let rounded = half_m + u64::from(rem > halfway || (rem == halfway && half_m & 1 == 1));
        return sign | rounded as u16;
    }
    let half_frac_pre = frac >> 42;
    let rem = frac & ((1u64 << 42) - 1);
    let halfway = 1u64 << 41;
    let mut e = e as u16;
    let mut half_frac = half_frac_pre;
    if rem > halfway || (rem == halfway && half_frac & 1 == 1) {
        half_frac += 1;
        if half_frac == 0x400 {
            half_frac = 0;
            e += 1;
            if e >= 0x1F {
                return sign | 0x7C00;
            }
        }
    }
    sign | (e << 10) | half_frac as u16
}

/// NZCV outcome of an add/subtract at the active width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
}

/// `AddWithFlags` with no carry-in (ADD/ADDS, and CMP via SUB).
pub fn add_with_flags(a: u64, b: u64, sf: bool) -> (u64, Flags) {
    let mask = width_mask(sf);
    let (a, b) = (a & mask, b & mask);
    let result = a.wrapping_add(b) & mask;
    let sign = if sf { 1u64 << 63 } else { 1u64 << 31 };
    let carry = if sf {
        (a as u128 + b as u128) > u64::MAX as u128
    } else {
        u64::from(a as u32) + u64::from(b as u32) > u64::from(u32::MAX)
    };
    (
        result,
        Flags {
            n: result & sign != 0,
            z: result == 0,
            c: carry,
            v: (a ^ result) & (b ^ result) & sign != 0,
        },
    )
}

/// `SubWithFlags` (SUB/SUBS, CMP).
pub fn sub_with_flags(a: u64, b: u64, sf: bool) -> (u64, Flags) {
    let mask = width_mask(sf);
    let (a, b) = (a & mask, b & mask);
    let result = a.wrapping_sub(b) & mask;
    let sign = if sf { 1u64 << 63 } else { 1u64 << 31 };
    (
        result,
        Flags {
            n: result & sign != 0,
            z: result == 0,
            c: a >= b,
            v: (a ^ b) & (a ^ result) & sign != 0,
        },
    )
}

/// Deterministic Miller-Rabin primality test for u64 values
/// (first 12 prime bases are exact below 3.3e24, covering all u64).
pub fn is_prime_u64(n: u64) -> bool {
    if n < 2 {
        return false;
    }
    for p in [2u64, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
        if n == p {
            return true;
        }
        if n.is_multiple_of(p) {
            return false;
        }
    }
    let mut d = n - 1;
    let mut r = 0u32;
    while d.is_multiple_of(2) {
        d /= 2;
        r += 1;
    }
    let mulmod = |a: u64, b: u64, m: u64| -> u64 { ((a as u128 * b as u128) % m as u128) as u64 };
    let powmod = |mut base: u64, mut exp: u64, m: u64| -> u64 {
        let mut acc: u64 = 1;
        while exp > 0 {
            if exp & 1 == 1 {
                acc = mulmod(acc, base, m);
            }
            base = mulmod(base, base, m);
            exp >>= 1;
        }
        acc
    };
    'bases: for a in [2u64, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
        let mut x = powmod(a, d, n);
        if x == 1 || x == n - 1 {
            continue;
        }
        for _ in 1..r {
            x = mulmod(x, x, n);
            if x == n - 1 {
                continue 'bases;
            }
        }
        return false;
    }
    true
}

/// Smallest prime greater than or equal to `n` (libc++ `__next_prime`
/// semantics). Saturates at `u64::MAX` when no prime remains.
pub fn next_prime_u64(n: u64) -> u64 {
    if n <= 2 {
        return 2;
    }
    let mut candidate = if n.is_multiple_of(2) {
        match n.checked_add(1) {
            Some(v) => v,
            None => return u64::MAX,
        }
    } else {
        n
    };
    loop {
        if is_prime_u64(candidate) {
            return candidate;
        }
        match candidate.checked_add(2) {
            Some(v) => candidate = v,
            None => return u64::MAX,
        }
    }
}

/// Coarse instruction-family classification for diagnostic histograms
/// (env-gated interpreter counting; not used for execution decode).
/// Mirrors the reference interpreter's block order in `cpu::step`.
pub fn instruction_family(word: u32) -> &'static str {
    if word & 0xFFE0_001F == 0xD400_0001 {
        return "svc";
    }
    if word & 0xFFFF_F01F == 0xD503_201F {
        return "hint";
    }
    if word >> 27 & 0x7 == 0b101 && word >> 26 & 1 == 1 && word >> 25 & 1 == 0 {
        return "ldst-pair-fp";
    }
    if word & 0x3E00_0000 == 0x2800_0000 {
        return "ldst-pair";
    }
    if word >> 24 & 0x3F == 0x08 {
        return "ldst-exclusive-cas";
    }
    if word & 0x1F80_0000 == 0x1300_0000 {
        return "bitfield";
    }
    if word & 0x1FE0_0000 == 0x13C0_0000 {
        return "extr";
    }
    if word & 0x1F80_0000 == 0x1200_0000 {
        return "logical-imm";
    }
    if word >> 24 & 0x3F == 0x3D {
        return "ldst-fp-unsigned";
    }
    if word >> 31 == 0 && word >> 24 & 0x1F == 0x0F {
        return "simd-modimm";
    }
    if word >> 31 == 0
        && word >> 24 & 0x1F == 0x0E
        && word >> 25 & 0x7 == 0x7
        && word >> 23 & 0x3 == 0
        && word >> 15 & 1 == 0
    {
        return "simd-copy";
    }
    if word >> 31 == 0 && word >> 24 & 0x1F == 0x0E && word >> 10 & 0x3F == 7 {
        return "simd-logical";
    }
    // FMOV scalar immediate sits inside the FP template family.
    if word >> 29 & 0x7 == 0
        && word >> 28 & 1 == 1
        && word >> 25 & 0x7 == 0x7
        && word >> 24 & 1 == 0
        && word >> 21 & 1 == 1
        && word >> 10 & 0x7 == 0b100
    {
        return "fp-fmov-imm";
    }
    if word >> 31 == 0 && word >> 29 & 0x3 == 0 && word >> 28 & 1 == 1 && word >> 25 & 0x7 == 0x7 {
        return "fp-dp";
    }
    if word >> 28 & 1 == 1
        && word >> 29 & 0x3 == 0
        && word >> 25 & 0x7 == 0x7
        && word >> 24 & 1 == 0
        && word >> 21 & 1 == 1
        && word >> 10 & 0x3F == 0
    {
        return "fp-1source-conv";
    }
    if word >> 31 == 0 && word >> 25 & 0x7 == 0x7 && word >> 24 & 1 == 0 {
        if word >> 21 & 1 == 1 && word >> 10 & 1 == 1 {
            return "simd-three-same";
        }
        if word >> 10 & 0x3 == 0b10 {
            return "simd-misc";
        }
        return "simd-other";
    }
    if matches!((word >> 21) & 0xFF, 0xD8..=0xDE) && word >> 29 & 0x3 == 0 {
        return "multiply";
    }
    if word & 0x7FE0_0000 == 0x1AC0_0000 {
        return "dp-2source";
    }
    if (word >> 23) & 0x3F == 0b100101 {
        return "mov-wide";
    }
    if (word >> 24) & 0x1F == 0b10000 {
        return "adrp";
    }
    if word & 0x3B00_0000 == 0x3900_0000 {
        return "ldst-unsigned";
    }
    if word & 0x3F00_0000 == 0x3800_0000 || word & 0x3F00_0000 == 0x3C00_0000 {
        return "ldst-unscaled-reg";
    }
    if (word >> 23) & 0x3F == 0b100010 {
        return "addsub-imm";
    }
    if (word >> 24) & 0x1F == 0b01011 {
        return if word >> 21 & 1 == 1 {
            "addsub-extended"
        } else {
            "addsub-shifted"
        };
    }
    if (word >> 24) & 0x1F == 0b01010 {
        return "logical-shifted";
    }
    if (word >> 21) & 0xFF == 0xD4 && word >> 29 & 1 == 0 {
        return "csel";
    }
    if (word >> 21) & 0xFF == 0xD2 && word >> 29 & 1 == 1 {
        return "ccmp";
    }
    if (word >> 26) & 0x1F == 0b00101
        || word & 0xFF00_0010 == 0x5400_0000
        || (word >> 25) & 0x3F == 0b011010
        || (word >> 25) & 0x3F == 0b011011
        || matches!(word & 0xFFFF_FC1F, 0xD61F_0000 | 0xD63F_0000 | 0xD65F_0000)
    {
        return "branch";
    }
    if word >> 24 & 0x1F == 0x15 {
        return "system";
    }
    "other"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_bitmask(n: bool, immr: u32, imms: u32, datasize: u32) -> Option<u64> {
        // Independent construction: find element size from the highest
        // set bit, build the `s+1` ones element, rotate it right by
        // bit-at-a-time steps inside the element, then replicate.
        let combined = ((n as u32) << 6) | (!imms & 0x3F);
        if combined == 0 {
            return None;
        }
        let mut len = 0u32;
        while (1u32 << len) <= combined {
            len += 1;
        }
        len -= 1;
        if len < 1 {
            return None;
        }
        let esize = 1u32 << len;
        if esize > datasize {
            return None;
        }
        let levels = esize - 1;
        let s = imms & levels;
        if s == levels {
            return None;
        }
        let r = immr & levels;
        let mut elem: u64 = 0;
        for _ in 0..=s {
            elem = (elem << 1) | 1;
        }
        let emask: u64 = if esize == 64 {
            u64::MAX
        } else {
            (1u64 << esize) - 1
        };
        elem &= emask;
        for _ in 0..r {
            let lsb = elem & 1;
            elem = (elem >> 1) | (lsb << (esize - 1));
        }
        let mut out: u64 = 0;
        let mut shift = 0;
        while shift < datasize {
            out |= (elem & emask) << shift;
            shift += esize;
        }
        Some(out)
    }

    #[test]
    fn batch_decode_bit_masks_matches_reference() {
        let mut checked = 0u64;
        for datasize in [32u32, 64] {
            for n in [false, true] {
                for imms in 0..64u32 {
                    for immr in 0..64u32 {
                        let got = decode_bit_masks(n, immr, imms, datasize);
                        let want = reference_bitmask(n, immr, imms, datasize);
                        assert_eq!(
                            got, want,
                            "datasize={datasize} n={n} imms={imms} immr={immr}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 16000, "batch too small: {checked}");
    }

    #[test]
    fn batch_condition_holds_all_flags() {
        let mut checked = 0u64;
        for cond in 0..16u32 {
            for bits in 0..16u32 {
                let (n, z, c, v) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
                let want = match cond {
                    0 => z,
                    1 => !z,
                    2 => c,
                    3 => !c,
                    4 => n,
                    5 => !n,
                    6 => v,
                    7 => !v,
                    8 => c && !z,
                    9 => !c || z,
                    10 => n == v,
                    11 => n != v,
                    12 => !z && n == v,
                    13 => z || n != v,
                    _ => true,
                };
                assert_eq!(
                    condition_holds(cond, n, z, c, v),
                    want,
                    "cond={cond} bits={bits}"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 256);
    }

    #[test]
    fn batch_extend_operand_all_options() {
        let values = [
            0u64,
            0x7F,
            0x80,
            0xFF,
            0x7FFF,
            0x8000,
            0xFFFF,
            0x7FFF_FFFF,
            0x8000_0000,
            0xFFFF_FFFF,
            0x1234_5678_9ABC_DEF0,
            u64::MAX,
        ];
        let widths = [8u32, 16, 32, 64, 8, 16, 32, 64];
        let mut checked = 0u64;
        for value in values {
            for option in 0..8u32 {
                let w = widths[option as usize];
                let mask: u64 = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
                let truncated = value & mask;
                let want = if option < 4 {
                    truncated
                } else {
                    sign_extend(truncated, w) as u64
                };
                assert_eq!(
                    extend_operand(value, option),
                    want,
                    "value={value:#x} option={option}"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 96);
    }

    #[test]
    fn batch_shifted_operand_bit_reference() {
        fn step_once(value: u64, shift_type: u32, sf: bool) -> u64 {
            if sf {
                match shift_type {
                    0 => value << 1,
                    1 => value >> 1,
                    2 => ((value as i64) >> 1) as u64,
                    _ => value.rotate_right(1),
                }
            } else {
                let v = value as u32;
                let r = match shift_type {
                    0 => v << 1,
                    1 => v >> 1,
                    2 => ((v as i32) >> 1) as u32,
                    _ => v.rotate_right(1),
                };
                u64::from(r)
            }
        }
        let values = [
            0u64,
            1,
            0x8000_0000,
            0x8000_0000_0000_0000,
            0x1234_5678_9ABC_DEF0,
            u64::MAX,
        ];
        let mut checked = 0u64;
        for sf in [false, true] {
            let width = if sf { 64 } else { 32 };
            for value in values {
                for shift_type in 0..4u32 {
                    for amount in 0..width {
                        let mut want = value & width_mask(sf);
                        for _ in 0..amount {
                            want = step_once(want, shift_type, sf);
                        }
                        assert_eq!(
                            shifted_operand(value, shift_type, amount, sf),
                            want,
                            "value={value:#x} type={shift_type} amount={amount} sf={sf}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 1000, "batch too small: {checked}");
    }

    #[test]
    fn batch_add_sub_flags_math_reference() {
        fn reference(a: u64, b: u64, sf: bool, subtract: bool) -> (u64, Flags) {
            let bits = if sf { 64 } else { 32 };
            let mask: u128 = if sf { u128::MAX >> 64 } else { 0xFFFF_FFFF };
            let (a, b) = (u128::from(a) & mask, u128::from(b) & mask);
            let signed = |x: u128| -> i128 {
                let sign_bit = 1u128 << (bits - 1);
                if x & sign_bit != 0 {
                    (x as i128) - ((1u128 << bits) as i128)
                } else {
                    x as i128
                }
            };
            let true_result: i128 = if subtract {
                signed(a) - signed(b)
            } else {
                signed(a) + signed(b)
            };
            let min = -(1i128 << (bits - 1));
            let max = (1i128 << (bits - 1)) - 1;
            let wrapped = if subtract {
                a.wrapping_sub(b)
            } else {
                a.wrapping_add(b)
            } & mask;
            let carry = if subtract { a >= b } else { (a + b) > mask };
            (
                wrapped as u64,
                Flags {
                    n: wrapped & (1u128 << (bits - 1)) != 0,
                    z: wrapped == 0,
                    c: carry,
                    v: true_result < min || true_result > max,
                },
            )
        }
        let edges = [
            0u64,
            1,
            2,
            0x7FFF_FFFF,
            0x8000_0000,
            0xFFFF_FFFF,
            0x7FFF_FFFF_FFFF_FFFF,
            0x8000_0000_0000_0000,
            u64::MAX,
            0xFFFF_FFFF_0000_0000,
        ];
        let mut checked = 0u64;
        for sf in [false, true] {
            for a in edges {
                for b in edges {
                    assert_eq!(
                        add_with_flags(a, b, sf),
                        reference(a, b, sf, false),
                        "add a={a:#x} b={b:#x} sf={sf}"
                    );
                    assert_eq!(
                        sub_with_flags(a, b, sf),
                        reference(a, b, sf, true),
                        "sub a={a:#x} b={b:#x} sf={sf}"
                    );
                    checked += 2;
                }
            }
        }
        assert!(checked >= 400, "batch too small: {checked}");
    }

    #[test]
    fn batch_divide_semantics() {
        let vals64 = [
            0u64,
            1,
            2,
            7,
            100,
            0x7FFF_FFFF_FFFF_FFFF,
            0x8000_0000_0000_0000,
            u64::MAX,
            0xFFFF_FFFF_0000_0000,
        ];
        let mut checked = 0u64;
        for a in vals64 {
            for b in vals64 {
                let want_u = a.checked_div(b).unwrap_or(0);
                assert_eq!(udiv(a, b, true), want_u, "udiv64 a={a:#x} b={b:#x}");
                let (x, y) = (a as i64, b as i64);
                let want_s = if y == 0 {
                    0
                } else if x == i64::MIN && y == -1 {
                    a
                } else {
                    (x / y) as u64
                };
                assert_eq!(sdiv(a, b, true), want_s, "sdiv64 a={a:#x} b={b:#x}");
                checked += 2;
            }
        }
        for a in vals64 {
            for b in vals64 {
                let (a32, b32) = (a as u32, b as u32);
                let want_u = u64::from(a32.checked_div(b32).unwrap_or(0));
                assert_eq!(udiv(a, b, false), want_u, "udiv32 a={a:#x} b={b:#x}");
                let (x, y) = (a32 as i32, b32 as i32);
                let want_s = if y == 0 {
                    0
                } else if x == i32::MIN && y == -1 {
                    x as u32 as u64
                } else {
                    (x / y) as u32 as u64
                };
                assert_eq!(sdiv(a, b, false), want_s, "sdiv32 a={a:#x} b={b:#x}");
                checked += 2;
            }
        }
        assert!(checked >= 300, "batch too small: {checked}");
    }

    #[test]
    fn batch_mulh_against_i128_reference() {
        let vals = [
            0u64,
            1,
            2,
            0x7FFF_FFFF_FFFF_FFFF,
            0x8000_0000_0000_0000,
            u64::MAX,
            0xFFFF_FFFF_0000_0000,
            0x1234_5678_9ABC_DEF0,
        ];
        let mut checked = 0u64;
        for a in vals {
            for b in vals {
                let want_s = (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64;
                assert_eq!(smulh(a, b), want_s, "smulh a={a:#x} b={b:#x}");
                let want_u = ((u128::from(a) * u128::from(b)) >> 64) as u64;
                assert_eq!(umulh(a, b), want_u, "umulh a={a:#x} b={b:#x}");
                checked += 2;
            }
        }
        assert!(checked >= 100, "batch too small: {checked}");
    }

    #[test]
    fn batch_generated_table_covers_all_a64_instructions() {
        use crate::isa_tables::ISA_TABLE;
        assert_eq!(ISA_TABLE.len(), 4429, "generated A64 table size");
        // Cross-checks derived independently in README_ISA.md.
        let find = |name: &str| ISA_TABLE.iter().find(|e| e.name == name);
        let add = find("ADD_64_addsub_imm").expect("ADD entry");
        assert_eq!((add.mask, add.value), (0xFF80_0000, 0x9100_0000));
        let ldr = find("LDR_64_ldst_immpost").expect("LDR entry");
        assert_eq!((ldr.mask, ldr.value), (0xFFE0_0C00, 0xF840_0400));
        // No duplicate (mask, value) pairs.
        let mut seen = std::collections::HashSet::new();
        for e in ISA_TABLE {
            assert!(
                seen.insert((e.mask, e.value)),
                "duplicate {:?} {:08X}",
                e.name,
                e.mask
            );
            assert_eq!(
                e.value & !e.mask,
                0,
                "value bits outside mask for {}",
                e.name
            );
        }
        // For every entry and several don't-care fills, decoding must
        // return the first table entry (specificity order) whose fixed
        // bits match the constructed word.
        let mut state: u32 = 0x2545_F491;
        let mut checked = 0u64;
        for e in ISA_TABLE {
            let fills = [0u32, u32::MAX, 0xA5A5_A5A5, 0x5A5A_5A5A];
            for fill in fills {
                let word = e.value | (fill & !e.mask);
                let want = ISA_TABLE
                    .iter()
                    .find(|c| word & c.mask == c.value)
                    .map(|c| c.name);
                assert_eq!(
                    decode_instruction(word),
                    want,
                    "word {word:08X} from {}",
                    e.name
                );
                checked += 1;
            }
            // One deterministic pseudo-random fill per entry.
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let word = e.value | (state & !e.mask);
            let want = ISA_TABLE
                .iter()
                .find(|c| word & c.mask == c.value)
                .map(|c| c.name);
            assert_eq!(
                decode_instruction(word),
                want,
                "word {word:08X} from {}",
                e.name
            );
            checked += 1;
        }
        assert!(checked >= 22000, "batch too small: {checked}");
    }

    #[test]
    fn fp_imm_expansion_known_values() {
        // imm8 0x70 = 1.0, 0x80 = -2.0, 0x00 = 2.0 (Capstone-verified
        // for all 256 values x f32/f64 during development).
        assert_eq!(expand_fp_imm(0x70, 8, 23), 0x3F80_0000);
        assert_eq!(expand_fp_imm(0x70, 11, 52), 0x3FF0_0000_0000_0000);
        assert_eq!(expand_fp_imm(0x80, 8, 23), 0xC000_0000);
        assert_eq!(expand_fp_imm(0x00, 8, 23), 0x4000_0000);
        assert_eq!(expand_fp_imm(0x00, 11, 52), 0x4000_0000_0000_0000);
        assert_eq!(expand_fp_imm(0x78, 8, 23), 0x3FC0_0000);
    }

    #[test]
    fn batch_next_prime_known_values() {
        let cases: &[(u64, u64)] = &[
            (0, 2),
            (1, 2),
            (2, 2),
            (3, 3),
            (4, 5),
            (5, 5),
            (6, 7),
            (24, 29),
            (100, 101),
            (1_000_000, 1_000_003),
            ((1u64 << 61) - 1, (1u64 << 61) - 1),
            ((1u64 << 61) + 10, 2_305_843_009_213_693_967),
        ];
        for &(n, want) in cases {
            assert_eq!(next_prime_u64(n), want, "next_prime({n})");
        }
        // Carmichael numbers and strong pseudoprimes must not pass.
        for composite in [561u64, 1105, 1729, 3_215_031_751, 3825123056546413051] {
            assert!(!is_prime_u64(composite), "{composite} is composite");
        }
        assert!(is_prime_u64(2_305_843_009_213_693_967));
    }

    #[test]
    fn batch_sign_extend_all_widths() {
        let mut checked = 0u64;
        for bits in 1..=64u32 {
            for pattern in [0u64, 1, u64::MAX, 1u64 << (bits - 1)] {
                let masked = pattern
                    & if bits == 64 {
                        u64::MAX
                    } else {
                        (1u64 << bits) - 1
                    };
                let got = sign_extend(masked, bits);
                let want = if masked & (1u64 << (bits - 1)) != 0 {
                    (masked as i128) - (1i128 << bits)
                } else {
                    masked as i128
                };
                assert_eq!(i128::from(got), want, "bits={bits} masked={masked:#x}");
                checked += 1;
            }
        }
        assert_eq!(checked, 256);
    }
}
