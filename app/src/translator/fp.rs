//! Scalar floating-point lowering helpers for the translator.
//!
//! Extracted from translator.rs in the Cycle-16 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md, debt D3).
//!
//! Owns FP scalar emission: sign manipulation, constant loads,
//! max/min, compare-to-NZCV, frint, and int<->FP conversions
//! (signed and unsigned, including the corrective sequences).
//! Vector FP lives in translator/simd.rs, which calls into
//! these helpers for its scalar cores. Re-exported into the
//! parent namespace so translate_instr call sites are unchanged.

use super::{
    AluOp, Cc, CodeBuffer, LowerCtx, Mem, NZCV_DISP, OpSize, Operand, Reg, STATE, ShiftOp, size,
};

/// Flip the sign bit of an FP scalar in XMM `dst` using XMM temp `tmp_xmm`
/// (loaded from GPR `tmp_gpr`).
pub(super) fn emit_sign_xor(
    buf: &mut CodeBuffer,
    dst: Reg,
    tmp_xmm: Reg,
    tmp_gpr: Reg,
    ftype: u32,
) {
    if ftype == 1 {
        buf.mov_imm(tmp_gpr, i64::MIN, OpSize::Q);
        buf.movq_xmm_gpr(tmp_xmm, tmp_gpr, true);
    } else {
        buf.mov_imm(tmp_gpr, 0x8000_0000u32 as i32 as i64, OpSize::D);
        buf.movq_xmm_gpr(tmp_xmm, tmp_gpr, false);
    }
    buf.xorps(dst, Operand::Reg(tmp_xmm));
}

/// Load a constant FP bit pattern into an XMM register via a GPR temp.
pub(super) fn emit_load_fp_const(
    buf: &mut CodeBuffer,
    dst_xmm: Reg,
    tmp_gpr: Reg,
    bits: u64,
    is_d: bool,
) {
    if is_d {
        buf.mov_imm(tmp_gpr, bits as i64, OpSize::Q);
        buf.movq_xmm_gpr(dst_xmm, tmp_gpr, true);
    } else {
        buf.mov_imm(tmp_gpr, bits as u32 as i32 as i64, OpSize::D);
        buf.movq_xmm_gpr(dst_xmm, tmp_gpr, false);
    }
}

/// FMAX/FMIN (numeric=false: NaN propagates; numeric=true: MAXNM/MINNM
/// returns the non-NaN operand). Operands in xmm0 (a) and xmm1 (b);
/// result in xmm0.
pub(super) fn emit_fp_maxmin(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    ftype: u32,
    is_min: bool,
    numeric: bool,
) {
    let is_d = ftype == 1;
    let p = if is_d { 0xF2 } else { 0xF3 };
    let nan_label = ctx.fresh_label();
    let done_label = ctx.fresh_label();
    buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
    buf.jcc_label(Cc::P, nan_label);
    buf.fp_arith(
        p,
        if is_min { 0x5D } else { 0x5F },
        Reg::Rax,
        Operand::Reg(Reg::Rcx),
    );
    buf.jmp_label(done_label);
    buf.mark_label(nan_label);
    if numeric {
        // If b is NaN (or both), keep a; else a is NaN, result is b.
        buf.ucomiss(Reg::Rcx, Operand::Reg(Reg::Rcx), is_d);
        buf.jcc_label(Cc::P, done_label);
        if is_d {
            buf.movsd_load(Reg::Rax, Operand::Reg(Reg::Rcx));
        } else {
            buf.movss_load(Reg::Rax, Operand::Reg(Reg::Rcx));
        }
    } else {
        // Non-numeric: result must be NaN. Keep a if it is NaN, else copy b.
        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rax), is_d);
        buf.jcc_label(Cc::P, done_label);
        if is_d {
            buf.movsd_load(Reg::Rax, Operand::Reg(Reg::Rcx));
        } else {
            buf.movss_load(Reg::Rax, Operand::Reg(Reg::Rcx));
        }
    }
    buf.mark_label(done_label);
}

/// Compare xmm0 vs xmm1 (already loaded) and materialise guest NZCV:
/// unordered (NaN) -> N0 Z0 C1 V1; eq -> 0110; lt -> 1000; gt -> 0010.
pub(super) fn emit_fp_compare_to_nzcv(buf: &mut CodeBuffer, ctx: &mut LowerCtx, is_d: bool) {
    let unord_label = ctx.fresh_label();
    let less_label = ctx.fresh_label();
    let eq_label = ctx.fresh_label();
    let store_label = ctx.fresh_label();
    buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
    buf.jcc_label(Cc::P, unord_label);
    buf.jcc_label(Cc::B, less_label);
    buf.jcc_label(Cc::E, eq_label);
    buf.mov_imm(Reg::Rax, 0b0010, OpSize::D); // gt: C only
    buf.jmp_label(store_label);
    buf.mark_label(less_label);
    buf.mov_imm(Reg::Rax, 0b1000, OpSize::D); // lt: N only
    buf.jmp_label(store_label);
    buf.mark_label(eq_label);
    buf.mov_imm(Reg::Rax, 0b0110, OpSize::D); // eq: Z|C
    buf.jmp_label(store_label);
    buf.mark_label(unord_label);
    buf.mov_imm(Reg::Rax, 0b0011, OpSize::D); // NaN: C|V
    buf.mark_label(store_label);
    buf.mov_to(
        Operand::Mem(Mem::new(STATE, NZCV_DISP)),
        Reg::Rax,
        OpSize::D,
    );
}

/// FRINTA (round ties away): src in xmm0; result back into xmm0.
pub(super) fn emit_frint_away(buf: &mut CodeBuffer, ctx: &mut LowerCtx, ftype: u32) {
    let is_d = ftype == 1;
    let p = if is_d { 0xF2 } else { 0xF3 };
    let done_label = ctx.fresh_label();
    let neg_label = ctx.fresh_label();
    // xmm1 = trunc(src); xmm2 = src - xmm1 (signed fraction)
    if is_d {
        buf.movsd_load(Reg::Rcx, Operand::Reg(Reg::Rax));
        buf.roundsd(Reg::Rcx, Operand::Reg(Reg::Rcx), 3);
        buf.movsd_load(Reg::Rdx, Operand::Reg(Reg::Rax));
        buf.fp_arith(0xF2, 0x5C, Reg::Rdx, Operand::Reg(Reg::Rcx));
    } else {
        buf.movss_load(Reg::Rcx, Operand::Reg(Reg::Rax));
        buf.roundss(Reg::Rcx, Operand::Reg(Reg::Rcx), 3);
        buf.movss_load(Reg::Rdx, Operand::Reg(Reg::Rax));
        buf.fp_arith(0xF3, 0x5C, Reg::Rdx, Operand::Reg(Reg::Rcx));
    }
    // |frac| in xmm2
    if is_d {
        buf.mov_imm(Reg::Rsi, 0x7FFF_FFFF_FFFF_FFFFu64 as i64, OpSize::Q);
        buf.movq_xmm_gpr(Reg::Rdi, Reg::Rsi, true);
        buf.andpd(Reg::Rdx, Operand::Reg(Reg::Rdi));
        emit_load_fp_const(buf, Reg::Rdi, Reg::Rsi, 0x3FE0_0000_0000_0000, true);
    } else {
        buf.mov_imm(Reg::Rsi, 0x7FFF_FFFFu32 as i32 as i64, OpSize::D);
        buf.movq_xmm_gpr(Reg::Rdi, Reg::Rsi, false);
        buf.andps(Reg::Rdx, Operand::Reg(Reg::Rdi));
        emit_load_fp_const(buf, Reg::Rdi, Reg::Rsi, 0x3F00_0000, false);
    }
    buf.ucomiss(Reg::Rdx, Operand::Reg(Reg::Rdi), is_d);
    buf.jcc_label(Cc::B, done_label); // |frac| < 0.5: keep trunc
    // Adjust by +-1 according to src sign (test via bt on GPR copy).
    if is_d {
        buf.movq_gpr_xmm(Reg::Rsi, Reg::Rax, true);
        buf.test_reg(Operand::Reg(Reg::Rsi), Reg::Rsi, OpSize::Q);
    } else {
        buf.movq_gpr_xmm(Reg::Rsi, Reg::Rax, false);
        buf.test_reg(Operand::Reg(Reg::Rsi), Reg::Rsi, OpSize::D);
    }
    buf.jcc_label(Cc::L, neg_label);
    emit_load_fp_const(
        buf,
        Reg::Rdi,
        Reg::Rsi,
        if is_d {
            0x3FF0_0000_0000_0000
        } else {
            0x3F80_0000
        },
        is_d,
    );
    buf.fp_arith(p, 0x58, Reg::Rcx, Operand::Reg(Reg::Rdi));
    buf.jmp_label(done_label);
    buf.mark_label(neg_label);
    emit_load_fp_const(
        buf,
        Reg::Rdi,
        Reg::Rsi,
        if is_d {
            0x3FF0_0000_0000_0000
        } else {
            0x3F80_0000
        },
        is_d,
    );
    buf.fp_arith(p, 0x5C, Reg::Rcx, Operand::Reg(Reg::Rdi));
    buf.mark_label(done_label);
    if is_d {
        buf.movsd_load(Reg::Rax, Operand::Reg(Reg::Rcx));
    } else {
        buf.movss_load(Reg::Rax, Operand::Reg(Reg::Rcx));
    }
}

pub(super) fn emit_cvt_int(buf: &mut CodeBuffer, ftype: u32, sf: bool, trunc: bool) {
    let is_d = ftype == 1;
    match (trunc, is_d) {
        (true, true) => buf.cvttsd2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
        (true, false) => buf.cvttss2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
        (false, true) => buf.cvtsd2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
        (false, false) => buf.cvtss2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
    }
}

pub(super) fn emit_cvtsi_to_xmm1(buf: &mut CodeBuffer, ftype: u32, sf: bool) {
    if ftype == 1 {
        buf.cvtsi2sd(Reg::Rcx, Operand::Reg(Reg::Rax), sf);
    } else {
        buf.cvtsi2ss(Reg::Rcx, Operand::Reg(Reg::Rax), sf);
    }
}

/// Signed float->int conversion. Source in xmm0; result in rax.
/// rmode: 0=N (nearest even), 1=P (ceil), 2=M (floor), 3=Z (trunc), 4=A (away).
/// NaN -> 0; overflow saturates (host cvt sentinel corrected by range check).
pub(super) fn emit_fcvt_signed(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    ftype: u32,
    sf: bool,
    rmode: u32,
) {
    let is_d = ftype == 1;
    let nan_label = ctx.fresh_label();
    let sat_label = ctx.fresh_label();
    let done_label = ctx.fresh_label();
    buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rax), is_d);
    buf.jcc_label(Cc::P, nan_label);
    match rmode {
        0 => emit_cvt_int(buf, ftype, sf, false),
        3 => emit_cvt_int(buf, ftype, sf, true),
        1 => {
            emit_cvt_int(buf, ftype, sf, true);
            emit_cvtsi_to_xmm1(buf, ftype, sf);
            buf.ucomiss(Reg::Rcx, Operand::Reg(Reg::Rax), is_d);
            buf.jcc_label(Cc::Ae, sat_label);
            buf.alu_imm(AluOp::Add, Reg::Rax, 1, size(sf));
        }
        2 => {
            emit_cvt_int(buf, ftype, sf, true);
            emit_cvtsi_to_xmm1(buf, ftype, sf);
            buf.ucomiss(Reg::Rcx, Operand::Reg(Reg::Rax), is_d);
            buf.jcc_label(Cc::Be, sat_label);
            buf.alu_imm(AluOp::Sub, Reg::Rax, 1, size(sf));
        }
        _ => {
            // Away: trunc, then adjust when |frac| >= 0.5 (reuse away logic
            // on the float in xmm0, then convert trunc path result +-1).
            emit_cvt_int(buf, ftype, sf, true);
            // xmm1 = back-converted trunc value.
            emit_cvtsi_to_xmm1(buf, ftype, sf);
            // xmm2 = |src - trunc|
            if is_d {
                buf.movsd_load(Reg::Rdx, Operand::Reg(Reg::Rax));
                buf.fp_arith(0xF2, 0x5C, Reg::Rdx, Operand::Reg(Reg::Rcx));
                buf.mov_imm(Reg::Rsi, 0x7FFF_FFFF_FFFF_FFFFu64 as i64, OpSize::Q);
                buf.movq_xmm_gpr(Reg::Rdi, Reg::Rsi, true);
                buf.andpd(Reg::Rdx, Operand::Reg(Reg::Rdi));
                emit_load_fp_const(buf, Reg::Rdi, Reg::Rsi, 0x3FE0_0000_0000_0000, true);
            } else {
                buf.movss_load(Reg::Rdx, Operand::Reg(Reg::Rax));
                buf.fp_arith(0xF3, 0x5C, Reg::Rdx, Operand::Reg(Reg::Rcx));
                buf.mov_imm(Reg::Rsi, 0x7FFF_FFFFu32 as i32 as i64, OpSize::D);
                buf.movq_xmm_gpr(Reg::Rdi, Reg::Rsi, false);
                buf.andps(Reg::Rdx, Operand::Reg(Reg::Rdi));
                emit_load_fp_const(buf, Reg::Rdi, Reg::Rsi, 0x3F00_0000, false);
            }
            buf.ucomiss(Reg::Rdx, Operand::Reg(Reg::Rdi), is_d);
            buf.jcc_label(Cc::B, sat_label);
            if is_d {
                buf.movq_gpr_xmm(Reg::Rsi, Reg::Rax, true);
                buf.test_reg(Operand::Reg(Reg::Rsi), Reg::Rsi, OpSize::Q);
            } else {
                buf.movq_gpr_xmm(Reg::Rsi, Reg::Rax, false);
                buf.test_reg(Operand::Reg(Reg::Rsi), Reg::Rsi, OpSize::D);
            }
            let neg_label = ctx.fresh_label();
            buf.jcc_label(Cc::L, neg_label);
            buf.alu_imm(AluOp::Add, Reg::Rax, 1, size(sf));
            buf.jmp_label(sat_label);
            buf.mark_label(neg_label);
            buf.alu_imm(AluOp::Sub, Reg::Rax, 1, size(sf));
        }
    }
    buf.mark_label(sat_label);
    // Saturation fixup: host cvt yields the INT_MIN sentinel for overflow
    // above max as well as for a genuine INT_MIN result; decide by range.
    if sf {
        buf.mov_imm(Reg::Rcx, i64::MIN, OpSize::Q);
        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
        buf.jcc_label(Cc::Ne, done_label);
        emit_load_fp_const(
            buf,
            Reg::Rcx,
            Reg::Rdx,
            if is_d {
                0x43E0_0000_0000_0000
            } else {
                0x4F00_0000
            },
            is_d,
        );
        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
        buf.jcc_label(Cc::B, done_label);
        buf.mov_imm(Reg::Rax, i64::MAX, OpSize::Q);
    } else {
        buf.mov_imm(Reg::Rcx, 0x8000_0000u32 as i32 as i64, OpSize::D);
        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
        buf.jcc_label(Cc::Ne, done_label);
        emit_load_fp_const(
            buf,
            Reg::Rcx,
            Reg::Rdx,
            if is_d {
                0x41E0_0000_0000_0000
            } else {
                0x4F00_0000
            },
            is_d,
        );
        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
        buf.jcc_label(Cc::B, done_label);
        buf.mov_imm(Reg::Rax, 0x7FFF_FFFF, OpSize::D);
    }
    buf.jmp_label(done_label);
    buf.mark_label(nan_label);
    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
    buf.mark_label(done_label);
}

/// Unsigned 64-bit GPR -> FP conversion (UCVTF sf=1): input u64 in rax,
/// result in xmm0. Sign-split: hi = cvt(x >> 1) * 2 (+1.0 if lsb set,
/// exactly rounded at that magnitude since ULP >> 1 there).
pub(super) fn emit_ucvtf64(buf: &mut CodeBuffer, ctx: &mut LowerCtx, ftype: u32) {
    let is_d = ftype == 1;
    let small_label = ctx.fresh_label();
    let done_label = ctx.fresh_label();
    let adj_label = ctx.fresh_label();
    buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
    buf.jcc_label(Cc::Ns, small_label);
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
    buf.shift_imm(ShiftOp::Shr, Reg::Rcx, 1, OpSize::Q);
    if is_d {
        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rcx), true);
    } else {
        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rcx), true);
    }
    emit_load_fp_const(
        buf,
        Reg::Rcx,
        Reg::Rsi,
        if is_d {
            0x4000_0000_0000_0000
        } else {
            0x4000_0000
        },
        is_d,
    );
    if is_d {
        buf.fp_arith(0xF2, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
    } else {
        buf.fp_arith(0xF3, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
    }
    buf.test_imm(Reg::Rax, 1, OpSize::Q);
    buf.jcc_label(Cc::Ne, adj_label);
    buf.jmp_label(done_label);
    buf.mark_label(adj_label);
    emit_load_fp_const(
        buf,
        Reg::Rcx,
        Reg::Rsi,
        if is_d {
            0x3FF0_0000_0000_0000
        } else {
            0x3F80_0000
        },
        is_d,
    );
    if is_d {
        buf.fp_arith(0xF2, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx));
    } else {
        buf.fp_arith(0xF3, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx));
    }
    buf.jmp_label(done_label);
    buf.mark_label(small_label);
    if is_d {
        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), true);
    } else {
        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), true);
    }
    buf.mark_label(done_label);
}

/// Unsigned float->int (N/Z only). Source in xmm0; result in rax.
pub(super) fn emit_fcvt_unsigned(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    ftype: u32,
    sf: bool,
    rmode: u32,
) {
    let is_d = ftype == 1;
    let trunc = rmode == 3;
    let nan_label = ctx.fresh_label();
    let neg_label = ctx.fresh_label();
    let small_label = ctx.fresh_label();
    let sat_label = ctx.fresh_label();
    let done_label = ctx.fresh_label();
    buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rax), is_d);
    buf.jcc_label(Cc::P, nan_label);
    buf.pxor(Reg::Rcx, Reg::Rcx);
    buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
    buf.jcc_label(Cc::B, neg_label); // src < 0 -> saturate 0
    if sf {
        // >= 2^64 -> saturate max; >= 2^63 -> split conversion.
        emit_load_fp_const(
            buf,
            Reg::Rcx,
            Reg::Rdx,
            if is_d {
                0x43F0_0000_0000_0000
            } else {
                0x4F80_0000
            },
            is_d,
        );
        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
        buf.jcc_label(Cc::Ae, sat_label);
        emit_load_fp_const(
            buf,
            Reg::Rcx,
            Reg::Rdx,
            if is_d {
                0x43E0_0000_0000_0000
            } else {
                0x4F00_0000
            },
            is_d,
        );
        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
        buf.jcc_label(Cc::B, small_label);
        buf.fp_arith(
            if is_d { 0xF2 } else { 0xF3 },
            0x5C,
            Reg::Rax,
            Operand::Reg(Reg::Rcx),
        );
        emit_cvt_int(buf, ftype, true, trunc);
        buf.mov_imm(Reg::Rcx, i64::MIN, OpSize::Q);
        buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
        buf.jmp_label(done_label);
        buf.mark_label(small_label);
        emit_cvt_int(buf, ftype, true, trunc);
    } else {
        emit_load_fp_const(
            buf,
            Reg::Rcx,
            Reg::Rdx,
            if is_d {
                0x41F0_0000_0000_0000
            } else {
                0x4F80_0000
            },
            is_d,
        );
        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
        buf.jcc_label(Cc::Ae, sat_label);
        emit_load_fp_const(
            buf,
            Reg::Rcx,
            Reg::Rdx,
            if is_d {
                0x41E0_0000_0000_0000
            } else {
                0x4F00_0000
            },
            is_d,
        );
        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
        buf.jcc_label(Cc::B, small_label);
        buf.fp_arith(
            if is_d { 0xF2 } else { 0xF3 },
            0x5C,
            Reg::Rax,
            Operand::Reg(Reg::Rcx),
        );
        emit_cvt_int(buf, ftype, false, trunc);
        buf.mov_imm(Reg::Rcx, 0x8000_0000u32 as i32 as i64, OpSize::D);
        buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::D);
        buf.jmp_label(done_label);
        buf.mark_label(small_label);
        emit_cvt_int(buf, ftype, false, trunc);
    }
    buf.jmp_label(done_label);
    buf.mark_label(sat_label);
    if sf {
        buf.mov_imm(Reg::Rax, -1, OpSize::Q);
    } else {
        buf.mov_imm(Reg::Rax, -1, OpSize::D);
    }
    buf.jmp_label(done_label);
    buf.mark_label(neg_label);
    buf.mark_label(nan_label);
    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
    buf.mark_label(done_label);
}
