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

/// Emit into `out` (0/1) whether the FP bit pattern in `bits_reg`
/// is a NaN (`signaling=false`: any NaN; `signaling=true`: signaling
/// NaN only). Uses r11/rsi scratch; preserves r8/r9 sources when
/// `bits_reg` is one of them by reading into `out` first.
#[allow(clippy::too_many_arguments)]
fn emit_fp_nan_flag(buf: &mut CodeBuffer, bits_reg: Reg, out: Reg, is_d: bool, signaling: bool) {
    let size = if is_d { OpSize::Q } else { OpSize::D };
    let (expmask, mantmask, quietbit): (i64, i64, i64) = if is_d {
        (
            0x7FF0_0000_0000_0000u64 as i64,
            0x000F_FFFF_FFFF_FFFF,
            0x0008_0000_0000_0000,
        )
    } else {
        (0x7F80_0000, 0x007F_FFFF, 0x0040_0000)
    };
    // out = (exp == all-ones) && (mantissa != 0)
    buf.mov_imm(Reg::R11, expmask, size);
    buf.mov_reg(out, Operand::Reg(bits_reg), size);
    buf.alu_reg(AluOp::And, Operand::Reg(out), Reg::R11, size);
    buf.alu_reg(AluOp::Cmp, Operand::Reg(out), Reg::R11, size);
    buf.setcc(Cc::E, out);
    buf.movzx(out, Operand::Reg(out), OpSize::B);
    buf.mov_imm(Reg::R11, mantmask, size);
    buf.mov_reg(Reg::Rsi, Operand::Reg(bits_reg), size);
    buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rsi), Reg::R11, size);
    buf.alu_imm(AluOp::Cmp, Reg::Rsi, 0, size);
    buf.setcc(Cc::Ne, Reg::Rsi);
    buf.movzx(Reg::Rsi, Operand::Reg(Reg::Rsi), OpSize::B);
    buf.alu_reg(AluOp::And, Operand::Reg(out), Reg::Rsi, size);
    if signaling {
        // ... && quiet bit clear
        buf.mov_imm(Reg::R11, quietbit, size);
        buf.mov_reg(Reg::Rsi, Operand::Reg(bits_reg), size);
        buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rsi), Reg::R11, size);
        buf.alu_imm(AluOp::Cmp, Reg::Rsi, 0, size);
        buf.setcc(Cc::E, Reg::Rsi);
        buf.movzx(Reg::Rsi, Operand::Reg(Reg::Rsi), OpSize::B);
        buf.alu_reg(AluOp::And, Operand::Reg(out), Reg::Rsi, size);
    }
}

/// FMAX/FMIN (numeric=false: NaN propagates quieted; numeric=true:
/// MAXNM/MINNM returns the numerical operand for a single quiet
/// NaN, also propagates quieted for signaling/both NaN - DDI0487
/// C3.8.9). Signed zeros: opposite-signed zeros give +0 for max and
/// -0 for min regardless of order (raw SSE MAXSD/MINSD would keep
/// the destination sign, so both-zero operands are special-cased).
/// Operands in xmm0 (a) and xmm1 (b); result in xmm0. Clobbers
/// r8/r9/r10/r11/rsi GPR scratch.
pub(super) fn emit_fp_maxmin(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    ftype: u32,
    is_min: bool,
    numeric: bool,
) {
    let is_d = ftype == 1;
    let p = if is_d { 0xF2 } else { 0xF3 };
    let size = if is_d { OpSize::Q } else { OpSize::D };
    let (absmask, signbit, quietbit): (i64, i64, i64) = if is_d {
        (
            0x7FFF_FFFF_FFFF_FFFFu64 as i64,
            0x8000_0000_0000_0000u64 as i64,
            0x0008_0000_0000_0000,
        )
    } else {
        (0x7FFF_FFFF, 0x8000_0000u32 as i32 as i64, 0x0040_0000)
    };
    let sse_label = ctx.fresh_label();
    let nan_label = ctx.fresh_label();
    let done_label = ctx.fresh_label();
    let res_a_quiet = ctx.fresh_label();
    let res_b_quiet = ctx.fresh_label();
    let res_a = ctx.fresh_label();
    let res_b = ctx.fresh_label();
    let a_not_nan = ctx.fresh_label();
    let a_only_nan = ctx.fresh_label();
    // Snapshot operand bits: r8 = a, r9 = b (zero-extended for S).
    buf.movq_gpr_xmm(Reg::R8, Reg::Rax, is_d);
    buf.movq_gpr_xmm(Reg::R9, Reg::Rcx, is_d);
    buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
    buf.jcc_label(Cc::P, nan_label);
    // Both-zero with different signs -> ARM result sign (max +0,
    // min -0); same-sign zeros fall through to SSE (dest sign is
    // already the ARM sign), as does any nonzero operand.
    buf.mov_imm(Reg::R11, absmask, size);
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::R8), size);
    buf.alu_reg(AluOp::And, Operand::Reg(Reg::R10), Reg::R11, size);
    buf.test_reg(Operand::Reg(Reg::R10), Reg::R10, size);
    buf.jcc_label(Cc::Ne, sse_label);
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::R9), size);
    buf.alu_reg(AluOp::And, Operand::Reg(Reg::R10), Reg::R11, size);
    buf.test_reg(Operand::Reg(Reg::R10), Reg::R10, size);
    buf.jcc_label(Cc::Ne, sse_label);
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::R8), size);
    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::R10), Reg::R9, size);
    buf.mov_imm(Reg::R11, signbit, size);
    buf.test_reg(Operand::Reg(Reg::R10), Reg::R11, size);
    buf.jcc_label(Cc::E, sse_label);
    let zero_bits: u64 = if is_min {
        if is_d {
            0x8000_0000_0000_0000
        } else {
            0x8000_0000
        }
    } else {
        0
    };
    emit_load_fp_const(buf, Reg::Rax, Reg::Rsi, zero_bits, is_d);
    buf.jmp_label(done_label);
    buf.mark_label(sse_label);
    buf.fp_arith(
        p,
        if is_min { 0x5D } else { 0x5F },
        Reg::Rax,
        Operand::Reg(Reg::Rcx),
    );
    buf.jmp_label(done_label);
    // NaN selection (DDI0487 C3.8.9): first-NaN propagation quieted
    // for non-numeric; numeric forms return the numerical operand
    // for a single quiet NaN but propagate quieted NaN when the
    // NaN is signaling or both operands are NaN.
    buf.mark_label(nan_label);
    emit_fp_nan_flag(buf, Reg::R8, Reg::R10, is_d, false);
    buf.test_reg(Operand::Reg(Reg::R10), Reg::R10, size);
    buf.jcc_label(Cc::E, a_not_nan);
    if numeric {
        emit_fp_nan_flag(buf, Reg::R9, Reg::R10, is_d, false);
        buf.test_reg(Operand::Reg(Reg::R10), Reg::R10, size);
        buf.jcc_label(Cc::E, a_only_nan);
        buf.jmp_label(res_a_quiet); // both NaN
        buf.mark_label(a_only_nan);
        emit_fp_nan_flag(buf, Reg::R8, Reg::R10, is_d, true);
        buf.test_reg(Operand::Reg(Reg::R10), Reg::R10, size);
        buf.jcc_label(Cc::Ne, res_a_quiet); // a signaling -> propagate
        buf.jmp_label(res_b); // a quiet -> numerical b
    } else {
        buf.jmp_label(res_a_quiet);
    }
    buf.mark_label(a_not_nan);
    if numeric {
        emit_fp_nan_flag(buf, Reg::R9, Reg::R10, is_d, true);
        buf.test_reg(Operand::Reg(Reg::R10), Reg::R10, size);
        buf.jcc_label(Cc::Ne, res_b_quiet); // b signaling -> propagate
        buf.jmp_label(res_a); // b quiet -> numerical a
    } else {
        buf.jmp_label(res_b_quiet);
    }
    buf.mark_label(res_a_quiet);
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::R8), size);
    buf.mov_imm(Reg::R11, quietbit, size);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::R10), Reg::R11, size);
    buf.movq_xmm_gpr(Reg::Rax, Reg::R10, is_d);
    buf.jmp_label(done_label);
    buf.mark_label(res_b_quiet);
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::R9), size);
    buf.mov_imm(Reg::R11, quietbit, size);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::R10), Reg::R11, size);
    buf.movq_xmm_gpr(Reg::Rax, Reg::R10, is_d);
    buf.jmp_label(done_label);
    buf.mark_label(res_a);
    buf.movq_xmm_gpr(Reg::Rax, Reg::R8, is_d);
    buf.jmp_label(done_label);
    buf.mark_label(res_b);
    buf.movq_xmm_gpr(Reg::Rax, Reg::R9, is_d);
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

/// Host FMA3 availability (std caches detection).
pub(super) fn host_has_fma() -> bool {
    #[cfg(test)]
    {
        match FMA_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
            1 => return true,
            2 => return false,
            _ => {}
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[cfg(test)]
pub(super) static FMA_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[cfg(test)]
pub(super) fn set_fma_override(v: Option<bool>) {
    FMA_OVERRIDE.store(
        match v {
            Some(true) => 1,
            Some(false) => 2,
            None => 0,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Genuinely fused scalar multiply-add on xmm registers:
/// Rax = op1, Rcx = op2, Rdx = addend (sign flips already applied
/// by the caller per DDI0487 DP3 formulation); result in Rax with
/// a single final rounding. Uses hardware VFMADD213 when the host
/// reports FMA; otherwise a software sequence:
/// - f32: exact f64 pipeline (53-bit intermediate is innocuous
///   for round-to-nearest: intermediate precision exceeds f32 by
///   29 bits and its exponent range is wider).
/// - f64: Dekker double-double product error + Knuth two-sum,
///   falling back to unfused mul+add outside proven-safe bounds
///   (Cycle 20.1 audit: multiplicands must satisfy
///   |op| in [1e-150, 1e150] or be zero, addend |c| <= 1e300, all
///   finite - inside those bounds the splitter S*x (<=1e158), the
///   product (<=1e300) and the two-sum (<=2e300) cannot overflow,
///   and no multiplicand is denormal; outside, the unfused
///   fallback may double-round, SD-23). The f32 pipeline and the
///   Dekker path assume round-to-nearest (see SD-23).
pub(super) fn emit_fused_scalar(buf: &mut CodeBuffer, ctx: &mut LowerCtx, is_d: bool) {
    if host_has_fma() {
        buf.vfma213_scalar(Reg::Rax, Reg::Rcx, Reg::Rdx, is_d);
        return;
    }
    if is_d {
        emit_fused_d64_software(buf, ctx);
    } else {
        buf.cvtss2sd(Reg::Rax, Reg::Rax);
        buf.cvtss2sd(Reg::Rcx, Reg::Rcx);
        buf.cvtss2sd(Reg::Rdx, Reg::Rdx);
        buf.fp_arith(0xF2, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
        buf.fp_arith(0xF2, 0x58, Reg::Rax, Operand::Reg(Reg::Rdx));
        buf.cvtsd2ss(Reg::Rax, Reg::Rax);
    }
    for r in [Reg::R8, Reg::R9, Reg::R10, Reg::R11, Reg::Rdi, Reg::Rsi] {
        ctx.cache.invalidate_host(r);
    }
}

fn emit_fused_d64_software(buf: &mut CodeBuffer, ctx: &mut LowerCtx) {
    // Dekker two-product + two-sum, all in double precision.
    // Inputs Rax=a, Rcx=b, Rdx=c; result in Rax.
    let p: u8 = 0xF2;
    let fallback = ctx.fresh_label();
    let done = ctx.fresh_label();
    let split_bits = 134217729.0f64.to_bits();
    // Range guards (Cycle 20.1 audit): multiplicands must be
    // finite with |op| in [1e-150, 1e150] or exactly zero; the
    // addend must be finite with |c| <= 1e300. Anything else takes
    // the unfused fallback. Inside the bounds: splitter t=S*x
    // <= 1e158 (no overflow; the old 1e300 bound allowed splitter
    // overflow above 2^996 and product overflow to inf/NaN),
    // product <= 1e300, two-sum <= 2e300, no denormal
    // multiplicands (splitter exactness), error terms normal.
    emit_load_fp_const(buf, Reg::R8, Reg::Rsi, 0x7FFF_FFFF_FFFF_FFFF, true);
    emit_load_fp_const(buf, Reg::R10, Reg::Rsi, (1.0e150f64).to_bits(), true);
    emit_load_fp_const(buf, Reg::R11, Reg::Rsi, (1.0e-150f64).to_bits(), true);
    emit_load_fp_const(buf, Reg::Rsi, Reg::Rdi, 0, true);
    for op in [Reg::Rax, Reg::Rcx] {
        let ok_label = ctx.fresh_label();
        buf.movsd_load(Reg::R9, Operand::Reg(op));
        buf.andpd(Reg::R9, Operand::Reg(Reg::R8));
        buf.ucomiss(Reg::R9, Operand::Reg(Reg::R10), true);
        buf.jcc_label(Cc::P, fallback);
        buf.jcc_label(Cc::A, fallback);
        buf.ucomiss(Reg::R9, Operand::Reg(Reg::R11), true);
        buf.jcc_label(Cc::Ae, ok_label);
        buf.ucomiss(Reg::R9, Operand::Reg(Reg::Rsi), true);
        buf.jcc_label(Cc::E, ok_label);
        buf.jmp_label(fallback);
        buf.mark_label(ok_label);
    }
    emit_load_fp_const(buf, Reg::R10, Reg::Rsi, (1.0e300f64).to_bits(), true);
    buf.movsd_load(Reg::R9, Operand::Reg(Reg::Rdx));
    buf.andpd(Reg::R9, Operand::Reg(Reg::R8));
    buf.ucomiss(Reg::R9, Operand::Reg(Reg::R10), true);
    buf.jcc_label(Cc::P, fallback);
    buf.jcc_label(Cc::A, fallback);
    // p = a*b -> Rdi
    buf.movsd_load(Reg::Rdi, Operand::Reg(Reg::Rax));
    buf.fp_arith(p, 0x59, Reg::Rdi, Operand::Reg(Reg::Rcx));
    // Split a: R8 = a_hi, R9 = a_lo (const in R10, t in R11).
    emit_load_fp_const(buf, Reg::R10, Reg::Rsi, split_bits, true);
    buf.movsd_load(Reg::R11, Operand::Reg(Reg::Rax));
    buf.fp_arith(p, 0x59, Reg::R11, Operand::Reg(Reg::R10));
    buf.movsd_load(Reg::R8, Operand::Reg(Reg::R11));
    buf.movsd_load(Reg::R10, Operand::Reg(Reg::R11));
    buf.fp_arith(p, 0x5C, Reg::R10, Operand::Reg(Reg::Rax));
    buf.fp_arith(p, 0x5C, Reg::R8, Operand::Reg(Reg::R10));
    buf.movsd_load(Reg::R9, Operand::Reg(Reg::Rax));
    buf.fp_arith(p, 0x5C, Reg::R9, Operand::Reg(Reg::R8));
    // Split b: R10 = b_hi, R11 = b_lo (const in Rax, t in Rax).
    emit_load_fp_const(buf, Reg::Rax, Reg::Rsi, split_bits, true);
    buf.movsd_load(Reg::R11, Operand::Reg(Reg::Rcx));
    buf.fp_arith(p, 0x59, Reg::R11, Operand::Reg(Reg::Rax));
    buf.movsd_load(Reg::R10, Operand::Reg(Reg::R11));
    buf.movsd_load(Reg::Rax, Operand::Reg(Reg::R11));
    buf.fp_arith(p, 0x5C, Reg::Rax, Operand::Reg(Reg::Rcx));
    buf.fp_arith(p, 0x5C, Reg::R10, Operand::Reg(Reg::Rax));
    buf.movsd_load(Reg::R11, Operand::Reg(Reg::Rcx));
    buf.fp_arith(p, 0x5C, Reg::R11, Operand::Reg(Reg::R10));
    // e = ((a_hi*b_hi - p) + a_hi*b_lo + a_lo*b_hi) + a_lo*b_lo -> Rsi
    buf.movsd_load(Reg::Rsi, Operand::Reg(Reg::R8));
    buf.fp_arith(p, 0x59, Reg::Rsi, Operand::Reg(Reg::R10));
    buf.fp_arith(p, 0x5C, Reg::Rsi, Operand::Reg(Reg::Rdi));
    buf.movsd_load(Reg::Rax, Operand::Reg(Reg::R8));
    buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::R11));
    buf.fp_arith(p, 0x58, Reg::Rsi, Operand::Reg(Reg::Rax));
    buf.movsd_load(Reg::Rax, Operand::Reg(Reg::R9));
    buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::R10));
    buf.fp_arith(p, 0x58, Reg::Rsi, Operand::Reg(Reg::Rax));
    buf.movsd_load(Reg::Rax, Operand::Reg(Reg::R9));
    buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::R11));
    buf.fp_arith(p, 0x58, Reg::Rsi, Operand::Reg(Reg::Rax));
    // Two-sum(p, c): s in Rax, err in R8, bb in R10.
    buf.movsd_load(Reg::Rax, Operand::Reg(Reg::Rdi));
    buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rdx));
    buf.movsd_load(Reg::R10, Operand::Reg(Reg::Rax));
    buf.fp_arith(p, 0x5C, Reg::R10, Operand::Reg(Reg::Rdi));
    buf.movsd_load(Reg::R8, Operand::Reg(Reg::Rdi));
    buf.movsd_load(Reg::R9, Operand::Reg(Reg::Rax));
    buf.fp_arith(p, 0x5C, Reg::R9, Operand::Reg(Reg::R10));
    buf.fp_arith(p, 0x5C, Reg::R8, Operand::Reg(Reg::R9));
    buf.movsd_load(Reg::R9, Operand::Reg(Reg::Rdx));
    buf.fp_arith(p, 0x5C, Reg::R9, Operand::Reg(Reg::R10));
    buf.fp_arith(p, 0x58, Reg::R8, Operand::Reg(Reg::R9));
    buf.fp_arith(p, 0x58, Reg::R8, Operand::Reg(Reg::Rsi));
    buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::R8));
    buf.jmp_label(done);
    buf.mark_label(fallback);
    buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
    buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rdx));
    buf.mark_label(done);
}
