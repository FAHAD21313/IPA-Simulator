//! Advanced SIMD lowering for the translator.
//!
//! Extracted from translator.rs in the Cycle-16 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md, debt D3).
//!
//! Owns vector lane load/store helpers and the SIMD lowering
//! entry points: permute (ZIP/UZP/TRN/EXT family), three-same
//! integer and FP forms, shift-by-lane, half-precision
//! widening, and the misc group. Scalar FP cores come from
//! translator/fp.rs. Re-exported into the parent namespace so
//! translate_instr call sites are unchanged.

use super::fp::{
    emit_fcvt_signed, emit_fcvt_unsigned, emit_fp_maxmin, emit_frint_away, emit_fused_scalar,
    emit_load_fp_const, emit_sign_xor, emit_ucvtf64,
};
use super::{
    AluOp, Cc, CodeBuffer, LowerCtx, Mem, OpSize, Operand, Reg, STATE, ShiftOp, TranslateError,
    load_v128, v_disp, xmm_reg,
};

pub(super) fn op_size(esize: u32) -> OpSize {
    match esize {
        8 => OpSize::B,
        16 => OpSize::W,
        32 => OpSize::D,
        _ => OpSize::Q,
    }
}

pub(super) fn load_lane(buf: &mut CodeBuffer, dst: Reg, vreg: u8, byte_off: u32, esize: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    match esize {
        8 => buf.movzx(dst, m, OpSize::B),
        16 => buf.movzx(dst, m, OpSize::W),
        32 => buf.mov_from(dst, m, OpSize::D),
        _ => buf.mov_from(dst, m, OpSize::Q),
    }
}

pub(super) fn load_lane_sx(buf: &mut CodeBuffer, dst: Reg, vreg: u8, byte_off: u32, esize: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    match esize {
        8 => buf.movsx(dst, m, OpSize::B),
        16 => buf.movsx(dst, m, OpSize::W),
        32 => buf.movsxd(dst, m),
        _ => buf.mov_from(dst, m, OpSize::Q),
    }
}

pub(super) fn store_lane(buf: &mut CodeBuffer, vreg: u8, byte_off: u32, esize: u32, src: Reg) {
    buf.mov_to(
        Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32)),
        src,
        op_size(esize),
    );
}

/// Extract the lane at `byte_off` from a staged GPR pair (lo,hi)
/// into `dst`, zero-extended. Staging a source register into a GPR
/// pair before any destination store is what makes cross-lane
/// forms (ZIP/UZP/TRN permutes, REV, upper-half narrowing) correct
/// when Rd aliases Rn/Rm (Cycle-20 aliasing audit: lane-by-lane
/// guest-memory load/store corrupts not-yet-read source lanes).
pub(super) fn load_staged_lane(
    buf: &mut CodeBuffer,
    dst: Reg,
    pair: (Reg, Reg),
    byte_off: u32,
    esize: u32,
) {
    let (src, shift) = if byte_off < 8 {
        (pair.0, byte_off * 8)
    } else {
        (pair.1, (byte_off - 8) * 8)
    };
    if src != dst {
        buf.mov_reg(dst, Operand::Reg(src), OpSize::Q);
    }
    if shift > 0 {
        buf.shift_imm(ShiftOp::Shr, dst, shift as u8, OpSize::Q);
    }
    if esize < 64 {
        let mask = (1u64 << esize) - 1;
        if mask <= i32::MAX as u64 {
            buf.alu_imm(AluOp::And, dst, mask as i64, OpSize::Q);
        } else {
            // Cycle 23: imm32-sign-extended AND with 0xFFFFFFFF
            // would be a no-op mask; materialize via a scratch reg
            // that is neither the staged pair nor dst.
            let scratch = [Reg::R10, Reg::R11, Reg::R8, Reg::R9]
                .into_iter()
                .find(|&r| r != pair.0 && r != pair.1 && r != dst)
                .unwrap_or(Reg::R10);
            buf.mov_imm(scratch, mask as i64, OpSize::Q);
            buf.alu_reg(AluOp::And, Operand::Reg(dst), scratch, OpSize::Q);
        }
    }
}

/// Sign-extending variant of `load_staged_lane` (mirrors
/// `load_lane_sx` for staged sources).
pub(super) fn load_staged_lane_sx(
    buf: &mut CodeBuffer,
    dst: Reg,
    pair: (Reg, Reg),
    byte_off: u32,
    esize: u32,
) {
    load_staged_lane(buf, dst, pair, byte_off, esize);
    if esize < 64 {
        buf.shift_imm(ShiftOp::Shl, dst, (64 - esize) as u8, OpSize::Q);
        buf.shift_imm(ShiftOp::Sar, dst, (64 - esize) as u8, OpSize::Q);
    }
}

pub(super) fn zero_v_range(buf: &mut CodeBuffer, vreg: u8, from_byte: u32) {
    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
    let mut off = from_byte;
    while off < 16 {
        let chunk = (16 - off).min(8);
        let size = match chunk {
            1 => OpSize::B,
            2 => OpSize::W,
            4 => OpSize::D,
            _ => OpSize::Q,
        };
        buf.mov_to(
            Operand::Mem(Mem::new(STATE, v_disp(vreg) + off as i32)),
            Reg::Rax,
            size,
        );
        off += chunk;
    }
}

pub(super) fn load_fp_lane(buf: &mut CodeBuffer, dst: Reg, vreg: u8, byte_off: u32, ftype: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    if ftype == 1 {
        buf.movsd_load(dst, m);
    } else {
        buf.movss_load(dst, m);
    }
}

pub(super) fn store_fp_lane(buf: &mut CodeBuffer, vreg: u8, byte_off: u32, src: Reg, access: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    match access {
        4 => buf.movss_store(m, src),
        8 => buf.movsd_store(m, src),
        _ => buf.movups_store(m, src),
    }
}

#[allow(clippy::too_many_arguments)] // register-shaped SIMD operands
pub(super) fn lower_simd_permute(
    buf: &mut CodeBuffer,
    q: bool,
    scalar: bool,
    size: u32,
    kind: u32,
    second: bool,
    rm: u8,
    rn: u8,
    rd: u8,
) -> Result<(), TranslateError> {
    // Scalar permute forms operate on .2S (size=3 encoding):
    // esize/width override. Vector forms use size/Q normally.
    let (esize, width_bits): (u32, u32) = if scalar {
        (32, 64)
    } else {
        (8 << size, if q { 128 } else { 64 })
    };
    let lanes = width_bits / esize;
    let half = lanes / 2;
    // Stage both sources into GPR pairs before any store: dest
    // lanes are written in output order, which overwrites source
    // lanes still to be read when Rd aliases Rn/Rm (Cycle-20
    // aliasing audit; the previous lane-by-lane guest-memory
    // lowering corrupted ZIP/UZP/TRN with Rd==Rn or Rd==Rm).
    load_v128(buf, Reg::R8, Reg::R9, rn);
    load_v128(buf, Reg::R10, Reg::R11, rm);
    for i in 0..lanes {
        let second_off = if second { half } else { 0 };
        let (sreg, sidx): (u8, u32) = match kind {
            // ZIP: interleave low (1) / high (2) halves pairwise.
            7 => {
                if i % 2 == 0 {
                    (rn, second_off + i / 2)
                } else {
                    (rm, second_off + i / 2)
                }
            }
            // UZP: concatenate even (1) / odd (2) elements.
            3 => {
                let base = second as u32;
                if i < half {
                    (rn, 2 * i + base)
                } else {
                    (rm, 2 * (i - half) + base)
                }
            }
            // TRN: pairwise transpose of even (1) / odd (2) pairs.
            _ => {
                let base = 2 * (i / 2) + second as u32;
                if i % 2 == 0 { (rn, base) } else { (rm, base) }
            }
        };
        let pair = if sreg == rn {
            (Reg::R8, Reg::R9)
        } else {
            (Reg::R10, Reg::R11)
        };
        load_staged_lane(buf, Reg::Rax, pair, sidx * (esize / 8), esize);
        store_lane(buf, rd, i * (esize / 8), esize, Reg::Rax);
    }
    if width_bits < 128 {
        zero_v_range(buf, rd, width_bits / 8);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower_simd_three_same(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    idx: usize,
    q: bool,
    u: bool,
    scalar: bool,
    size: u32,
    opcode: u32,
    rm: u8,
    rn: u8,
    rd: u8,
) -> Result<(), TranslateError> {
    let esize: u32 = 8 << size;
    let width_bits: u32 = if scalar {
        esize
    } else if q {
        128
    } else {
        64
    };
    let _ = (pc, idx);
    if opcode >= 0b11000 {
        return lower_simd_fp_three_same(buf, ctx, pc, q, u, scalar, size, opcode, rm, rn, rd);
    }
    let lanes = width_bits / esize;
    let wop = op_size(esize);
    let pairwise = matches!((opcode, u), (0b10111, _) | (0b10100, _) | (0b10101, _)) && !scalar;
    if pairwise {
        // ADDP/SMAXP/SMINP (vector): EVERY destination lane is
        // produced - lanes 0..half from Rn pairs, lanes
        // half..lanes from Rm pairs (Cycle 20.1: the previous
        // half-loop with a quarter-point source switch dropped
        // half the results). Sources are staged in GPR pairs
        // first so Rd==Rn/Rm aliasing cannot corrupt unread
        // source lanes (dest lane half overwrites Rm lane half
        // when Rd==Rm).
        let half = lanes / 2;
        load_v128(buf, Reg::R8, Reg::R9, rn);
        load_v128(buf, Reg::R10, Reg::R11, rm);
        for i in 0..lanes {
            let (pair, idx) = if i < half {
                ((Reg::R8, Reg::R9), i)
            } else {
                ((Reg::R10, Reg::R11), i - half)
            };
            load_staged_lane(buf, Reg::Rax, pair, 2 * idx * (esize / 8), esize);
            load_staged_lane(buf, Reg::Rcx, pair, (2 * idx + 1) * (esize / 8), esize);
            match opcode {
                0b10111 => {
                    buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                }
                0b10100 => {
                    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                    buf.cmovcc(if u { Cc::B } else { Cc::L }, Reg::Rax, Reg::Rcx);
                }
                _ => {
                    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                    buf.cmovcc(if u { Cc::A } else { Cc::G }, Reg::Rax, Reg::Rcx);
                }
            }
            store_lane(buf, rd, i * (esize / 8), esize, Reg::Rax);
        }
        if width_bits < 128 {
            zero_v_range(buf, rd, width_bits / 8);
        }
        return Ok(());
    }
    for lane in 0..lanes {
        let off = lane * (esize / 8);
        match (opcode, u) {
            (0b10000, false) => {
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b10000, true) => {
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b10011, false) => {
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.imul_reg(Reg::Rax, Reg::Rcx, wop);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b10010, false) => {
                load_lane(buf, Reg::Rdx, rd, off, esize);
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.imul_reg(Reg::Rax, Reg::Rcx, wop);
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rdx, wop);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b10010, true) => {
                load_lane(buf, Reg::Rdx, rd, off, esize);
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.imul_reg(Reg::Rax, Reg::Rcx, wop);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rdx), Reg::Rax, wop);
                store_lane(buf, rd, off, esize, Reg::Rdx);
            }
            (0b00110, _) | (0b00111, _) | (0b10001, _) => {
                // CMGT / CMGE / CMEQ(u) / CMTST(!u of 10001)
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                let cc = match (opcode, u) {
                    (0b00110, true) => Cc::A,
                    (0b00110, false) => Cc::G,
                    (0b00111, true) => Cc::Ae,
                    (0b00111, false) => Cc::Ge,
                    (0b10001, true) => Cc::E,
                    _ => Cc::Ne, // CMTST via test below
                };
                if opcode == 0b10001 && !u {
                    buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                } else {
                    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                }
                buf.setcc(cc, Reg::Rcx);
                buf.movzx(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::B);
                buf.neg_reg(Reg::Rax, OpSize::Q);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b01100, _) => {
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                buf.cmovcc(if u { Cc::B } else { Cc::L }, Reg::Rax, Reg::Rcx);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b01101, _) => {
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                buf.cmovcc(if u { Cc::A } else { Cc::G }, Reg::Rax, Reg::Rcx);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b01110, false) => {
                // SABD: |Rn-Rm| as unsigned element-width value (no
                // saturation: -128 vs 127 in 8-bit gives 0xFF).
                // Order operands signed via cmov, then subtract.
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                buf.cmovcc(Cc::L, Reg::Rax, Reg::Rcx);
                buf.cmovcc(Cc::G, Reg::R8, Reg::Rcx);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), Reg::R8, wop);
                ctx.cache.invalidate_host(Reg::R8);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b01110, true) => {
                // UABD: |Rn-Rm| unsigned (must actually subtract).
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                buf.cmovcc(Cc::B, Reg::Rax, Reg::Rcx);
                buf.cmovcc(Cc::A, Reg::R8, Reg::Rcx);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), Reg::R8, wop);
                ctx.cache.invalidate_host(Reg::R8);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b01111, false) => {
                // SABA: Rd += |Rn-Rm| with WRAPPING (non-saturating)
                // element-width accumulation (DDI0487; unlike SQADD
                // forms this does not saturate and does not set QC).
                // No GPR-cache bookkeeping: rd names a VECTOR register.
                load_lane(buf, Reg::Rdx, rd, off, esize);
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                buf.cmovcc(Cc::L, Reg::Rax, Reg::Rcx);
                buf.cmovcc(Cc::G, Reg::R8, Reg::Rcx);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), Reg::R8, wop);
                ctx.cache.invalidate_host(Reg::R8);
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rdx), Reg::Rax, wop);
                store_lane(buf, rd, off, esize, Reg::Rdx);
            }
            (0b01111, true) => {
                // UABA: wrapping unsigned accumulate of |Rn-Rm|
                // (no saturation, no QC; see SABA note above).
                load_lane(buf, Reg::Rdx, rd, off, esize);
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                buf.cmovcc(Cc::B, Reg::Rax, Reg::Rcx);
                buf.cmovcc(Cc::A, Reg::R8, Reg::Rcx);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), Reg::R8, wop);
                ctx.cache.invalidate_host(Reg::R8);
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rdx), Reg::Rax, wop);
                store_lane(buf, rd, off, esize, Reg::Rdx);
            }
            (0b01000, _) => {
                // SSHL (u=0) / USHL (u=1): shift amount is the signed
                // LOW BYTE of the rm lane (Cycle 23 INT-03), not the
                // full element sign-extended.
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane_sx(buf, Reg::Rcx, rm, off, 8);
                emit_shift_by_lane(buf, ctx, esize, wop, !u);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            _ => {
                return Err(TranslateError::Unsupported {
                    pc,
                    word: 0,
                    what: "SIMD three-same opcode not in slice",
                });
            }
        }
    }
    // Cycle 23 ISA-05: Q=0 vector results also zero the upper half.
    if width_bits < 128 {
        zero_v_range(buf, rd, width_bits / 8);
    }
    Ok(())
}

/// rax = value, rcx = signed shift amount (already sign-extended lane).
/// Result in rax. Amount clamped by range checks to lane semantics.
pub(super) fn emit_shift_by_lane(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    esize: u32,
    wop: OpSize,
    signed: bool,
) {
    let neg_label = ctx.fresh_label();
    let zero_label = ctx.fresh_label();
    let signfill_label = ctx.fresh_label();
    let done_label = ctx.fresh_label();
    buf.test_reg(Operand::Reg(Reg::Rcx), Reg::Rcx, OpSize::Q);
    buf.jcc_label(Cc::L, neg_label);
    buf.alu_imm(AluOp::Cmp, Reg::Rcx, esize as i64, OpSize::Q);
    buf.jcc_label(Cc::Ge, zero_label);
    buf.shift_cl(ShiftOp::Shl, Reg::Rax, wop);
    buf.jmp_label(done_label);
    buf.mark_label(neg_label);
    buf.neg_reg(Reg::Rcx, OpSize::Q);
    buf.alu_imm(AluOp::Cmp, Reg::Rcx, esize as i64, OpSize::Q);
    buf.jcc_label(Cc::Ge, signfill_label);
    if signed {
        buf.shift_cl(ShiftOp::Sar, Reg::Rax, wop);
    } else {
        buf.shift_cl(ShiftOp::Shr, Reg::Rax, wop);
    }
    buf.jmp_label(done_label);
    buf.mark_label(zero_label);
    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
    buf.jmp_label(done_label);
    buf.mark_label(signfill_label);
    if signed {
        buf.shift_imm(ShiftOp::Sar, Reg::Rax, 63, OpSize::Q);
    } else {
        buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
    }
    buf.mark_label(done_label);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower_simd_fp_three_same(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    q: bool,
    u: bool,
    scalar: bool,
    size: u32,
    opcode: u32,
    rm: u8,
    rn: u8,
    rd: u8,
) -> Result<(), TranslateError> {
    let is_d = size & 1 == 1;
    let variant = (size >> 1) & 1;
    let fesize: u32 = if is_d { 64 } else { 32 };
    let ftype: u32 = if is_d { 1 } else { 0 };
    let width_bits: u32 = if scalar {
        fesize
    } else if q {
        128
    } else {
        64
    };
    let flanes = width_bits / fesize;
    let p = if is_d { 0xF2 } else { 0xF3 };
    let access = fesize / 8;
    let pairwise_fp = matches!(
        (opcode, u, variant),
        (0b11010, true, 0) | (0b11110, true, _) | (0b11000, true, _)
    ) && !scalar;
    if pairwise_fp {
        // FADDP/FMAXP/FMINP/FMAXNMP/FMINNMP (vector): EVERY
        // destination lane is produced - lanes 0..half combine
        // Rn pairs (2i, 2i+1), lanes half.. copy Rm pairs
        // (Cycle 20.1: the previous half-loop with a quarter-point
        // source switch dropped half the results, e.g. FADDP.4S
        // [1,2,3,4]+[10,20,30,40] must give [3,7,30,70]). Both
        // sources are staged in xmm8.. before any store so
        // Rd==Rn/Rm aliasing cannot corrupt unread source lanes;
        // 64-bit forms zero the upper destination half.
        let half = flanes / 2;
        for lane in 0..flanes {
            load_fp_lane(buf, xmm_reg(8 + lane), rn, lane * access, ftype);
            load_fp_lane(buf, xmm_reg(12 + lane), rm, lane * access, ftype);
        }
        for i in 0..flanes {
            let (base, idx) = if i < half { (8, i) } else { (12, i - half) };
            let src0 = xmm_reg(base + 2 * idx);
            let src1 = xmm_reg(base + 2 * idx + 1);
            if is_d {
                buf.movsd_load(Reg::Rax, Operand::Reg(src0));
                buf.movsd_load(Reg::Rcx, Operand::Reg(src1));
            } else {
                buf.movss_load(Reg::Rax, Operand::Reg(src0));
                buf.movss_load(Reg::Rcx, Operand::Reg(src1));
            }
            match (opcode, variant) {
                (0b11010, _) => {
                    buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx));
                }
                (0b11110, 0) => emit_fp_maxmin(buf, ctx, ftype, false, false),
                (0b11110, _) => emit_fp_maxmin(buf, ctx, ftype, true, false),
                (0b11000, 0) => emit_fp_maxmin(buf, ctx, ftype, false, true),
                _ => emit_fp_maxmin(buf, ctx, ftype, true, true),
            }
            store_fp_lane(buf, rd, i * access, Reg::Rax, access);
        }
        if width_bits < 128 {
            zero_v_range(buf, rd, width_bits / 8);
        }
        return Ok(());
    }
    let fp_cmp: Option<u8> = match (opcode, u, variant) {
        (0b11100, false, 0) => Some(0),
        (0b11100, true, 0) => Some(1),
        (0b11100, true, _) => Some(2),
        (0b11101, true, 0) => Some(3),
        (0b11101, true, _) => Some(4),
        _ => None,
    };
    if let Some(kind) = fp_cmp {
        for lane in 0..flanes {
            let off = lane * access;
            load_fp_lane(buf, Reg::Rax, rn, off, ftype);
            load_fp_lane(buf, Reg::Rcx, rm, off, ftype);
            if kind >= 3 {
                // Absolute-value compares: mask both operands.
                let mask_bits: u64 = if is_d {
                    0x7FFF_FFFF_FFFF_FFFF
                } else {
                    0x7FFF_FFFF
                };
                emit_load_fp_const(buf, Reg::Rdx, Reg::Rsi, mask_bits, is_d);
                if is_d {
                    buf.andpd(Reg::Rax, Operand::Reg(Reg::Rdx));
                    buf.andpd(Reg::Rcx, Operand::Reg(Reg::Rdx));
                } else {
                    buf.andps(Reg::Rax, Operand::Reg(Reg::Rdx));
                    buf.andps(Reg::Rcx, Operand::Reg(Reg::Rdx));
                }
            }
            let true_label = ctx.fresh_label();
            let false_label = ctx.fresh_label();
            let store_label = ctx.fresh_label();
            buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), is_d);
            buf.jcc_label(Cc::P, false_label);
            let cc = match kind {
                0 => Cc::E,
                1 | 3 => Cc::Ae,
                _ => Cc::A,
            };
            buf.jcc_label(cc, true_label);
            buf.mark_label(false_label);
            buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
            buf.jmp_label(store_label);
            buf.mark_label(true_label);
            buf.mov_imm(Reg::Rax, -1, OpSize::Q);
            buf.mark_label(store_label);
            store_lane(buf, rd, off, fesize, Reg::Rax);
        }
        if width_bits < 128 {
            zero_v_range(buf, rd, width_bits / 8);
        }
        return Ok(());
    }
    for lane in 0..flanes {
        let off = lane * access;
        load_fp_lane(buf, Reg::Rax, rn, off, ftype);
        load_fp_lane(buf, Reg::Rcx, rm, off, ftype);
        if opcode == 0b11001 {
            load_fp_lane(buf, Reg::Rdx, rd, off, ftype);
        }
        match (opcode, u, variant) {
            (0b11010, false, 0) => buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx)),
            (0b11010, false, _) => buf.fp_arith(p, 0x5C, Reg::Rax, Operand::Reg(Reg::Rcx)),
            (0b11010, true, 0) => {
                // Scalar FADDP (vector FADDP goes through the
                // pairwise path above): plain lane-0 add. Variant 0
                // here is only reachable with scalar=true.
                buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx));
            }
            (0b11010, true, _) => {
                // FABD: |Rn - Rm| per lane.
                buf.fp_arith(p, 0x5C, Reg::Rax, Operand::Reg(Reg::Rcx));
                let mask_bits: u64 = if is_d {
                    0x7FFF_FFFF_FFFF_FFFF
                } else {
                    0x7FFF_FFFF
                };
                emit_load_fp_const(buf, Reg::Rdx, Reg::Rsi, mask_bits, is_d);
                if is_d {
                    buf.andpd(Reg::Rax, Operand::Reg(Reg::Rdx));
                } else {
                    buf.andps(Reg::Rax, Operand::Reg(Reg::Rdx));
                }
            }
            (0b11011, _, _) => buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx)),
            (0b11110, false, 0) => emit_fp_maxmin(buf, ctx, ftype, false, false),
            (0b11110, false, _) => emit_fp_maxmin(buf, ctx, ftype, true, false),
            (0b11000, false, 0) => emit_fp_maxmin(buf, ctx, ftype, false, true),
            (0b11000, false, _) => emit_fp_maxmin(buf, ctx, ftype, true, true),
            (0b11111, true, _) => buf.fp_arith(p, 0x5E, Reg::Rax, Operand::Reg(Reg::Rcx)),
            (0b11111, false, 0) => {
                // FRECPS: 2/y - x  (xmm2 = 2/y, then xmm2 - xmm0, result in xmm0)
                emit_load_fp_const(
                    buf,
                    Reg::Rdx,
                    Reg::Rsi,
                    if is_d {
                        0x4000_0000_0000_0000
                    } else {
                        0x4000_0000
                    },
                    is_d,
                );
                buf.fp_arith(p, 0x5E, Reg::Rdx, Operand::Reg(Reg::Rcx));
                buf.fp_arith(p, 0x5C, Reg::Rdx, Operand::Reg(Reg::Rax));
                if is_d {
                    buf.movsd_load(Reg::Rax, Operand::Reg(Reg::Rdx));
                } else {
                    buf.movss_load(Reg::Rax, Operand::Reg(Reg::Rdx));
                }
            }
            (0b11111, false, _) => {
                // FRSQRTS: (3 - x*y) * (0.5*y)
                if is_d {
                    buf.movsd_load(Reg::Rdi, Operand::Reg(Reg::Rcx));
                } else {
                    buf.movss_load(Reg::Rdi, Operand::Reg(Reg::Rcx));
                }
                buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
                emit_load_fp_const(
                    buf,
                    Reg::Rcx,
                    Reg::Rsi,
                    if is_d {
                        0x4008_0000_0000_0000
                    } else {
                        0x4040_0000
                    },
                    is_d,
                );
                buf.fp_arith(p, 0x5C, Reg::Rcx, Operand::Reg(Reg::Rax));
                emit_load_fp_const(
                    buf,
                    Reg::Rax,
                    Reg::Rsi,
                    if is_d {
                        0x3FE0_0000_0000_0000
                    } else {
                        0x3F00_0000
                    },
                    is_d,
                );
                buf.fp_arith(p, 0x59, Reg::Rcx, Operand::Reg(Reg::Rax));
                buf.fp_arith(p, 0x59, Reg::Rcx, Operand::Reg(Reg::Rdi));
                if is_d {
                    buf.movsd_load(Reg::Rax, Operand::Reg(Reg::Rcx));
                } else {
                    buf.movss_load(Reg::Rax, Operand::Reg(Reg::Rcx));
                }
            }
            (0b11001, false, 0) => {
                // FMLA: Rd = Rn*Rm + Rd(acc), genuinely fused.
                emit_fused_scalar(buf, ctx, is_d);
            }
            (0b11001, false, _) => {
                // FMLS: Rd = Rd - Rn*Rm == (-Rn)*Rm + Rd (fused).
                emit_sign_xor(buf, Reg::Rax, Reg::R8, Reg::R9, ftype);
                emit_fused_scalar(buf, ctx, is_d);
            }
            _ => {
                return Err(TranslateError::Unsupported {
                    pc,
                    word: 0,
                    what: "FP three-same opcode not in slice",
                });
            }
        }
        store_fp_lane(buf, rd, off, Reg::Rax, access);
    }
    if width_bits < 128 {
        zero_v_range(buf, rd, width_bits / 8);
    }
    Ok(())
}

/// Expand a half-precision bit pattern in eax (zero-extended) to f32 bits
/// in eax, using generated scalar instructions (no F16C dependency).
/// Handles subnormals, infinities, and NaNs (quieted).
pub(super) fn emit_half_to_f32(buf: &mut CodeBuffer, ctx: &mut LowerCtx) {
    let infnan_label = ctx.fresh_label();
    let normal_label = ctx.fresh_label();
    let subnorm_label = ctx.fresh_label();
    let assemble_label = ctx.fresh_label();
    let loop_label = ctx.fresh_label();
    let done_label = ctx.fresh_label();
    // r8 = sign<<31; rdx = exp; rcx = frac
    buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rax), OpSize::Q);
    buf.shift_imm(ShiftOp::Shr, Reg::R8, 15, OpSize::Q);
    buf.alu_imm(AluOp::And, Reg::R8, 1, OpSize::Q);
    buf.shift_imm(ShiftOp::Shl, Reg::R8, 31, OpSize::Q);
    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::Rax), OpSize::Q);
    buf.shift_imm(ShiftOp::Shr, Reg::Rdx, 10, OpSize::Q);
    buf.alu_imm(AluOp::And, Reg::Rdx, 0x1F, OpSize::Q);
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
    buf.alu_imm(AluOp::And, Reg::Rcx, 0x3FF, OpSize::Q);
    buf.alu_imm(AluOp::Cmp, Reg::Rdx, 31, OpSize::Q);
    buf.jcc_label(Cc::E, infnan_label);
    buf.alu_imm(AluOp::Cmp, Reg::Rdx, 0, OpSize::Q);
    buf.jcc_label(Cc::E, subnorm_label);
    buf.mark_label(normal_label);
    buf.alu_imm(AluOp::Add, Reg::Rdx, 112, OpSize::Q);
    buf.shift_imm(ShiftOp::Shl, Reg::Rcx, 13, OpSize::Q);
    buf.jmp_label(assemble_label);
    buf.mark_label(subnorm_label);
    // r9 = biased exponent (starts 113), rcx = frac (may be 0 -> loop skips
    // via the >=0x400 test going straight to assemble with frac32=0... but
    // frac==0 must yield exp field 0: handled by the loop-exit test on
    // rcx==0 producing exp 113-? Instead: if frac==0 result is signed zero.
    let zero_label = ctx.fresh_label();
    buf.alu_imm(AluOp::Cmp, Reg::Rcx, 0, OpSize::Q);
    buf.jcc_label(Cc::E, zero_label);
    buf.mov_imm(Reg::R9, 113, OpSize::Q);
    buf.mark_label(loop_label);
    buf.alu_imm(AluOp::Cmp, Reg::Rcx, 0x400, OpSize::Q);
    buf.jcc_label(Cc::Ae, assemble_label);
    buf.shift_imm(ShiftOp::Shl, Reg::Rcx, 1, OpSize::Q);
    buf.alu_imm(AluOp::Sub, Reg::R9, 1, OpSize::Q);
    buf.jmp_label(loop_label);
    buf.mark_label(zero_label);
    buf.mov_imm(Reg::R9, 0, OpSize::Q);
    buf.jmp_label(assemble_label);
    buf.mark_label(infnan_label);
    buf.mov_imm(Reg::Rdx, 255, OpSize::Q);
    buf.shift_imm(ShiftOp::Shl, Reg::Rcx, 13, OpSize::Q);
    buf.alu_imm(AluOp::Cmp, Reg::Rcx, 0, OpSize::Q);
    buf.jcc_label(Cc::E, assemble_label);
    buf.mov_imm(Reg::R9, 0x400000, OpSize::Q);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::R9, OpSize::Q);
    buf.jmp_label(assemble_label);
    buf.mark_label(assemble_label);
    // rdx: exp field (normal: exp+112 in rdx; subnormal: biased exp in r9;
    // infnan: 255 in rdx). Normalise exp field into r10.
    // (Subnormal/zero paths set r9; normal/infnan set rdx.)
    // NOTE: normal path falls through with rdx=exp+112; subnormal jumps
    // here with r9=biased exp — select via r10 = rdx if rdx!=0 else r9 is
    // wrong for exp_field==0? exp+112 is never 0 on normal path, and
    // infnan sets 255: so `r10 = rdx != 0 ? rdx : r9` works except the
    // subnormal-zero path sets r9=0 and rdx==0 -> r10=r9=0 correct.
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::Rdx), OpSize::Q);
    let sel_label = ctx.fresh_label();
    buf.alu_imm(AluOp::Cmp, Reg::R10, 0, OpSize::Q);
    buf.jcc_label(Cc::Ne, sel_label);
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::R9), OpSize::Q);
    buf.mark_label(sel_label);
    buf.shift_imm(ShiftOp::Shl, Reg::R10, 23, OpSize::Q);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::R10), Reg::Rcx, OpSize::Q);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::R10), Reg::R8, OpSize::Q);
    buf.mov_reg(Reg::Rax, Operand::Reg(Reg::R10), OpSize::Q);
    let _ = done_label;
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower_simd_misc(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    word: u32,
    q: bool,
    u: bool,
    scalar: bool,
    size: u32,
    op6: u32,
    bit20: u32,
    rn: u8,
    rd: u8,
) -> Result<(), TranslateError> {
    let unsupported = |what: &'static str| TranslateError::Unsupported { pc, word, what };
    let esize: u32 = 8 << size;
    let width_bits: u32 = if scalar {
        esize
    } else if q {
        128
    } else {
        64
    };
    let lanes = width_bits / esize;
    let wop = op_size(esize);
    match op6 {
        0b000000 => {
            // REV32 (u)/REV64: stage Rn first — byte reversal
            // reads not-yet-written positions when Rd==Rn
            // (Cycle-20 aliasing audit).
            load_v128(buf, Reg::R8, Reg::R9, rn);
            let grp: u32 = if u { 4 } else { 8 };
            for p in 0..width_bits / 8 {
                let src_p = (p / grp) * grp + (grp - 1 - (p % grp));
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), src_p, 8);
                store_lane(buf, rd, p, 8, Reg::Rax);
            }
        }
        0b000001 => {
            if u || size != 0 {
                return Err(unsupported("REV16 requires U=0,size=0"));
            }
            load_v128(buf, Reg::R8, Reg::R9, rn);
            for p in 0..width_bits / 8 {
                let src_p = (p / 2) * 2 + (1 - (p % 2));
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), src_p, 8);
                store_lane(buf, rd, p, 8, Reg::Rax);
            }
        }
        0b000101 => {
            if !u {
                for lane in 0..lanes {
                    load_lane(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                    buf.popcnt_reg(Reg::Rax, Reg::Rax);
                    store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
                }
            } else if size == 0 {
                for lane in 0..lanes {
                    load_lane(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                    buf.alu_imm(AluOp::Xor, Reg::Rax, -1, OpSize::Q);
                    store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
                }
            } else if size == 1 {
                for lane in 0..lanes {
                    load_lane(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                    let mut chunk = esize / 2;
                    loop {
                        let mut mask: u64 = 0;
                        let mut s = 0;
                        while s < 64 {
                            mask |= ((1u64 << chunk) - 1) << s;
                            s += 2 * chunk;
                        }
                        buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
                        buf.shift_imm(ShiftOp::Shr, Reg::Rax, chunk as u8, OpSize::Q);
                        buf.mov_imm(Reg::R8, mask as i64, OpSize::Q);
                        buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rcx), Reg::R8, OpSize::Q);
                        buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rax), Reg::R8, OpSize::Q);
                        buf.shift_imm(ShiftOp::Shl, Reg::Rcx, chunk as u8, OpSize::Q);
                        buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        if chunk == 1 {
                            break;
                        }
                        chunk /= 2;
                    }
                    store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
                }
            } else {
                return Err(unsupported("SIMD misc 000101 form"));
            }
        }
        0b000100 => {
            for lane in 0..lanes {
                if u {
                    load_lane(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                    buf.lzcnt_reg(Reg::Rax, Reg::Rax);
                    if esize < 64 {
                        buf.alu_imm(AluOp::Sub, Reg::Rax, (64 - esize) as i64, OpSize::Q);
                    }
                } else {
                    load_lane_sx(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
                    buf.shift_imm(ShiftOp::Sar, Reg::Rcx, 63, OpSize::Q);
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                    buf.lzcnt_reg(Reg::Rax, Reg::Rax);
                    if esize < 64 {
                        buf.alu_imm(AluOp::Sub, Reg::Rax, (64 - esize) as i64, OpSize::Q);
                    }
                    let done_label = ctx.fresh_label();
                    buf.alu_imm(AluOp::Cmp, Reg::Rax, esize as i64, OpSize::Q);
                    buf.jcc_label(Cc::B, done_label);
                    buf.mov_imm(Reg::Rax, (esize - 1) as i64, OpSize::Q);
                    buf.mark_label(done_label);
                }
                store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
            }
        }
        0b000010 | 0b000110 => {
            if scalar {
                return Err(unsupported("scalar SADDLP/UADDLP"));
            }
            let widened = esize * 2;
            let count = width_bits / widened;
            for i in 0..count {
                if op6 == 0b000110 {
                    load_lane(buf, Reg::Rdx, rd, i * (widened / 8), widened);
                }
                if u {
                    load_lane(buf, Reg::Rax, rn, 2 * i * (esize / 8), esize);
                    load_lane(buf, Reg::Rcx, rn, (2 * i + 1) * (esize / 8), esize);
                } else {
                    load_lane_sx(buf, Reg::Rax, rn, 2 * i * (esize / 8), esize);
                    load_lane_sx(buf, Reg::Rcx, rn, (2 * i + 1) * (esize / 8), esize);
                }
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                if op6 == 0b000110 {
                    buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::Q);
                }
                store_lane(buf, rd, i * (widened / 8), widened, Reg::Rax);
            }
        }
        0b000111 => {
            // SQABS (u=0) / SQNEG (u=1), saturating.
            let minv: i64 = if esize >= 64 {
                i64::MIN
            } else {
                -1i64 << (esize - 1)
            };
            let maxv: i64 = if esize >= 64 {
                i64::MAX
            } else {
                (1i64 << (esize - 1)) - 1
            };
            for lane in 0..lanes {
                load_lane_sx(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                let sat_label = ctx.fresh_label();
                let calc_label = ctx.fresh_label();
                let done_label = ctx.fresh_label();
                buf.mov_imm(Reg::Rcx, minv, OpSize::Q);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                buf.jcc_label(Cc::Ne, calc_label);
                buf.mov_imm(Reg::Rax, maxv, OpSize::Q);
                buf.jmp_label(done_label);
                buf.mark_label(calc_label);
                if u {
                    buf.neg_reg(Reg::Rax, OpSize::Q);
                } else {
                    buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                    buf.jcc_label(Cc::Ns, done_label);
                    buf.neg_reg(Reg::Rax, OpSize::Q);
                }
                let _ = sat_label;
                buf.mark_label(done_label);
                store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
            }
        }
        0b001011 => {
            // ABS (u=0) / NEG (u=1).
            for lane in 0..lanes {
                if u {
                    load_lane(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                    buf.neg_reg(Reg::Rax, wop);
                } else {
                    load_lane_sx(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                    let done_label = ctx.fresh_label();
                    buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                    buf.jcc_label(Cc::Ns, done_label);
                    buf.neg_reg(Reg::Rax, OpSize::Q);
                    buf.mark_label(done_label);
                }
                store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
            }
        }
        0b001010 if !u && bit20 == 0 => {
            // CMLT (compare with zero, signed).
            for lane in 0..lanes {
                load_lane_sx(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                buf.alu_imm(AluOp::Cmp, Reg::Rax, 0, OpSize::Q);
                buf.setcc(Cc::L, Reg::Rcx);
                buf.movzx(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::B);
                buf.neg_reg(Reg::Rax, OpSize::Q);
                store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
            }
        }
        0b011011 if !u && bit20 == 1 && !scalar => {
            // ADDV: horizontal sum modulo esize into lane 0.
            buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
            for lane in 0..lanes {
                load_lane(buf, Reg::Rcx, rn, lane * (esize / 8), esize);
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
            }
            store_lane(buf, rd, 0, esize, Reg::Rax);
            zero_v_range(buf, rd, esize / 8);
        }
        0b001010 | 0b011010 if bit20 == 1 && !scalar => {
            // SMAXV/UMAXV (001010) / SMINV/UMINV (011010).
            let is_min = op6 == 0b011010;
            if u {
                load_lane(buf, Reg::Rax, rn, 0, esize);
            } else {
                load_lane_sx(buf, Reg::Rax, rn, 0, esize);
            }
            for lane in 1..lanes {
                if u {
                    load_lane(buf, Reg::Rcx, rn, lane * (esize / 8), esize);
                } else {
                    load_lane_sx(buf, Reg::Rcx, rn, lane * (esize / 8), esize);
                }
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                let cc = match (is_min, u) {
                    (false, true) => Cc::B,
                    (false, false) => Cc::L,
                    (true, true) => Cc::A,
                    (true, false) => Cc::G,
                };
                buf.cmovcc(cc, Reg::Rax, Reg::Rcx);
            }
            store_lane(buf, rd, 0, esize, Reg::Rax);
            zero_v_range(buf, rd, esize / 8);
        }
        0b000011 if bit20 == 1 && !scalar => {
            // SADDLV/UADDLV: widening horizontal sum into lane 0.
            buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
            for lane in 0..lanes {
                if u {
                    load_lane(buf, Reg::Rcx, rn, lane * (esize / 8), esize);
                } else {
                    load_lane_sx(buf, Reg::Rcx, rn, lane * (esize / 8), esize);
                }
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
            }
            let widened = esize * 2;
            store_lane(buf, rd, 0, widened, Reg::Rax);
            zero_v_range(buf, rd, widened / 8);
        }
        0b010010..=0b010100 => {
            if scalar {
                return Err(unsupported("scalar narrowing in slice"));
            }
            let src_esize = esize * 2;
            let src_lanes = width_bits / src_esize;
            let dest_off: u32 = if q && op6 != 0b010011 { src_lanes } else { 0 };
            let max_u: u64 = if esize >= 64 {
                u64::MAX
            } else {
                (1u64 << esize) - 1
            };
            let max_pos: i64 = if esize >= 64 {
                i64::MAX
            } else {
                ((1u64 << (esize - 1)) - 1) as i64
            };
            let min_pos: i64 = if esize >= 64 {
                i64::MIN
            } else {
                -((1i64) << (esize - 1))
            };
            // Stage Rn (R10/R11; the clamp sub-arms use R8/Rcx):
            // the upper-half ("2") forms write dest lanes above
            // mid-register while later source lanes are still
            // unread when Rd==Rn (Cycle-20 aliasing audit).
            load_v128(buf, Reg::R10, Reg::R11, rn);
            for i in 0..src_lanes {
                load_staged_lane_sx(
                    buf,
                    Reg::Rax,
                    (Reg::R10, Reg::R11),
                    i * (src_esize / 8),
                    src_esize,
                );
                match op6 {
                    0b010011 => {
                        buf.shift_imm(ShiftOp::Shl, Reg::Rax, 1, OpSize::Q);
                    }
                    0b010010 if !u => {}
                    0b010010 => {
                        // UQXTN: clamp to [0, max_u].
                        let done_label = ctx.fresh_label();
                        let notneg_label = ctx.fresh_label();
                        buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                        buf.jcc_label(Cc::Ns, notneg_label);
                        buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
                        buf.jmp_label(done_label);
                        buf.mark_label(notneg_label);
                        buf.mov_imm(Reg::Rcx, max_u as i64, OpSize::Q);
                        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        buf.jcc_label(Cc::Be, done_label);
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::Q);
                        buf.mark_label(done_label);
                    }
                    0b010100 if !u => {
                        // SQXTN: clamp signed.
                        let store_label = ctx.fresh_label();
                        let checkmin_label = ctx.fresh_label();
                        buf.mov_imm(Reg::Rcx, max_pos, OpSize::Q);
                        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        buf.jcc_label(Cc::Le, checkmin_label);
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::Q);
                        buf.jmp_label(store_label);
                        buf.mark_label(checkmin_label);
                        buf.mov_imm(Reg::Rcx, min_pos, OpSize::Q);
                        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        buf.jcc_label(Cc::Ge, store_label);
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::Q);
                        buf.mark_label(store_label);
                    }
                    _ => {
                        // SQXTUN (ARM-correct): negative -> 0, overflow -> max_u.
                        // (The reference interpreter treats the source as
                        // unsigned here; ARM spec semantics are followed.)
                        let done_label = ctx.fresh_label();
                        let notneg_label = ctx.fresh_label();
                        buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                        buf.jcc_label(Cc::Ns, notneg_label);
                        buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
                        buf.jmp_label(done_label);
                        buf.mark_label(notneg_label);
                        buf.mov_imm(Reg::Rcx, max_u as i64, OpSize::Q);
                        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        buf.jcc_label(Cc::Be, done_label);
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::Q);
                        buf.mark_label(done_label);
                    }
                }
                store_lane(buf, rd, (dest_off + i) * (esize / 8), esize, Reg::Rax);
            }
        }
        0b010110 | 0b010111 => {
            // FCVTN (010110, size=1: D->S) / FCVTL (010111, size=0: S->D).
            if scalar {
                return Err(unsupported("scalar FCVTN/FCVTL"));
            }
            if op6 == 0b010111 && size == 0 {
                let src_lanes = width_bits / 32;
                let dst_lanes = width_bits / 64;
                let (src_start, src_count, dest_off) = if q {
                    (src_lanes / 2, dst_lanes, 0)
                } else {
                    (0, dst_lanes, 0)
                };
                for i in 0..src_count {
                    load_fp_lane(buf, Reg::Rax, rn, (src_start + i) * 4, 0);
                    buf.fp_arith(0xF3, 0x5A, Reg::Rax, Operand::Reg(Reg::Rax));
                    store_fp_lane(buf, rd, (dest_off + i) * 8, Reg::Rax, 8);
                }
            } else if op6 == 0b010111 && size == 1 {
                // FCVTL H->S widening (half-precision source lanes).
                let src_lanes = width_bits / 16;
                let dst_lanes = width_bits / 32;
                let (src_start, src_count, dest_off) = if q {
                    (src_lanes / 2, dst_lanes, 0)
                } else {
                    (0, dst_lanes, 0)
                };
                for i in 0..src_count {
                    load_lane(buf, Reg::Rax, rn, (src_start + i) * 2, 16);
                    emit_half_to_f32(buf, ctx);
                    buf.movq_xmm_gpr(Reg::Rax, Reg::Rax, false);
                    store_fp_lane(buf, rd, (dest_off + i) * 4, Reg::Rax, 4);
                }
            } else if op6 == 0b010110 && size == 1 {
                let src_lanes = width_bits / 64;
                let dst_lanes = width_bits / 32;
                let dest_off = if q { dst_lanes / 2 } else { 0 };
                // Stage Rn's D lanes in xmm8/xmm9: the Q form
                // writes upper-half S lanes ahead of unread D
                // source lanes when Rd==Rn (Cycle-20 aliasing
                // audit). Loads go through movsd (SSE) into xmm0
                // exactly like the scalar FCVT path.
                load_fp_lane(buf, Reg::R8, rn, 0, 1);
                if src_lanes > 1 {
                    load_fp_lane(buf, Reg::R9, rn, 8, 1);
                }
                for i in 0..src_lanes {
                    let src = if i == 0 { Reg::R8 } else { Reg::R9 };
                    buf.movsd_load(Reg::Rax, Operand::Reg(src));
                    buf.fp_arith(0xF2, 0x5A, Reg::Rax, Operand::Reg(Reg::Rax));
                    store_fp_lane(buf, rd, (dest_off + i) * 4, Reg::Rax, 4);
                }
            } else {
                return Err(unsupported("FCVTN/FCVTL form in slice"));
            }
        }
        0b011111 if u && size >= 2 => {
            // FSQRT vector (double forms only in slice).
            if size == 3 {
                return Err(unsupported("half-precision FSQRT vector in slice"));
            }
            let flanes = if scalar { 1 } else { width_bits / 64 };
            for lane in 0..flanes {
                load_fp_lane(buf, Reg::Rax, rn, lane * 8, 1);
                buf.fp_arith(0xF2, 0x51, Reg::Rax, Operand::Reg(Reg::Rax));
                store_fp_lane(buf, rd, lane * 8, Reg::Rax, 8);
            }
            if width_bits < 128 {
                zero_v_range(buf, rd, width_bits / 8);
            }
        }
        0b011100 | 0b011101 if size >= 2 => {
            // FRECPE / FRSQRTE / URSQRTE estimates (double): exact-math
            // sequences (1/x, 1/sqrt(x)) within ARM tolerance.
            if size == 3 {
                return Err(unsupported("half-precision estimates in slice"));
            }
            let flanes = if scalar { 1 } else { width_bits / 64 };
            for lane in 0..flanes {
                load_fp_lane(buf, Reg::Rax, rn, lane * 8, 1);
                emit_load_fp_const(buf, Reg::Rcx, Reg::Rsi, 0x3FF0_0000_0000_0000, true);
                if op6 == 0b011101 && !u {
                    // FRECPE: 1/x in xmm1.
                    buf.fp_arith(0xF2, 0x5E, Reg::Rcx, Operand::Reg(Reg::Rax));
                } else {
                    buf.fp_arith(0xF2, 0x51, Reg::Rax, Operand::Reg(Reg::Rax));
                    buf.fp_arith(0xF2, 0x5E, Reg::Rcx, Operand::Reg(Reg::Rax));
                }
                store_fp_lane(buf, rd, lane * 8, Reg::Rcx, 8);
            }
            if width_bits < 128 {
                zero_v_range(buf, rd, width_bits / 8);
            }
        }
        0b011000..=0b011111 => {
            // Vector FRINT / float<->int conversions (32/64-bit lanes).
            let is_double = size == 1 || (size >= 2 && !(0b011010..=0b011101).contains(&op6));
            let fesize: u32 = if size == 3 {
                16
            } else if is_double {
                64
            } else {
                32
            };
            if fesize == 16 {
                return Err(unsupported("vector half conversions in slice"));
            }
            let ftype: u32 = if fesize == 64 { 1 } else { 0 };
            let flanes = if scalar { 1 } else { width_bits / fesize };
            match op6 {
                0b011101 => {
                    // SCVTF / UCVTF vector.
                    if u && fesize == 64 {
                        for lane in 0..flanes {
                            load_lane(buf, Reg::Rax, rn, lane * 8, 64);
                            emit_ucvtf64(buf, ctx, ftype);
                            store_fp_lane(buf, rd, lane * 8, Reg::Rax, 8);
                        }
                        if width_bits < 128 {
                            zero_v_range(buf, rd, width_bits / 8);
                        }
                        return Ok(());
                    }
                    for lane in 0..flanes {
                        if u {
                            load_lane(buf, Reg::Rax, rn, lane * (fesize / 8), fesize);
                        } else {
                            load_lane_sx(buf, Reg::Rax, rn, lane * (fesize / 8), fesize);
                        }
                        if fesize == 64 {
                            buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), true);
                        } else {
                            buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), false);
                        }
                        store_fp_lane(buf, rd, lane * (fesize / 8), Reg::Rax, fesize / 8);
                    }
                }
                0b011010..=0b011100 => {
                    let rmode: u32 = match (op6, size >= 2) {
                        (0b011010, false) => 0,
                        (0b011011, false) => 2,
                        (0b011100, false) => 4,
                        (0b011010, true) => 1,
                        _ => 3,
                    };
                    if u && rmode != 0 && rmode != 3 {
                        return Err(unsupported("unsigned FCVTP/M/A vector in slice"));
                    }
                    for lane in 0..flanes {
                        load_fp_lane(buf, Reg::Rax, rn, lane * (fesize / 8), ftype);
                        if u {
                            emit_fcvt_unsigned(buf, ctx, ftype, fesize == 64, rmode);
                        } else {
                            emit_fcvt_signed(buf, ctx, ftype, fesize == 64, rmode);
                        }
                        store_lane(buf, rd, lane * (fesize / 8), fesize, Reg::Rax);
                    }
                }
                0b011110 | 0b011111 => {
                    // FRINT32Z/X (011110) / FRINT64Z/X (011111): U=1 is the
                    // X (nearest) form, U=0 is Z (trunc) per interpreter.
                    let to32 = op6 == 0b011110;
                    let imm8: u8 = if u { 0 } else { 3 };
                    for lane in 0..flanes {
                        load_fp_lane(buf, Reg::Rax, rn, lane * (fesize / 8), ftype);
                        if fesize == 64 {
                            buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), imm8);
                            buf.cvttsd2si(Reg::Rax, Operand::Reg(Reg::Rax), !to32);
                            buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), !to32);
                        } else {
                            buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), imm8);
                            buf.cvttss2si(Reg::Rax, Operand::Reg(Reg::Rax), false);
                            buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), false);
                        }
                        store_fp_lane(buf, rd, lane * (fesize / 8), Reg::Rax, fesize / 8);
                    }
                }
                _ => {
                    // FRINTN/P/M/Z/A/I/X by (op6,U,size>=2).
                    let rmode: u32 = match (op6, u, size >= 2) {
                        (0b011000, false, false) => 0,
                        (0b011001, false, false) => 2,
                        (0b011000, false, true) => 1,
                        (0b011001, false, true) => 3,
                        (0b011000, true, false) => 4,
                        (0b011001, true, false) => 0,
                        (0b011001, true, true) => 0,
                        _ => return Err(unsupported("vector FRINT form")),
                    };
                    for lane in 0..flanes {
                        load_fp_lane(buf, Reg::Rax, rn, lane * (fesize / 8), ftype);
                        match rmode {
                            0 => {
                                if ftype == 1 {
                                    buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                                } else {
                                    buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                                }
                            }
                            1 => {
                                if ftype == 1 {
                                    buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 1);
                                } else {
                                    buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 1);
                                }
                            }
                            2 => {
                                if ftype == 1 {
                                    buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 2);
                                } else {
                                    buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 2);
                                }
                            }
                            3 => {
                                if ftype == 1 {
                                    buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                                } else {
                                    buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                                }
                            }
                            _ => emit_frint_away(buf, ctx, ftype),
                        }
                        store_fp_lane(buf, rd, lane * (fesize / 8), Reg::Rax, fesize / 8);
                    }
                }
            }
            if width_bits < 128 {
                zero_v_range(buf, rd, width_bits / 8);
            }
        }
        0b001100..=0b001111 => {
            // FP unary misc (double forms): FABS/FNEG + compare-with-zero.
            if size == 3 {
                return Err(unsupported("half-precision FP misc in slice"));
            }
            let flanes = if scalar { 1 } else { width_bits / 64 };
            match op6 {
                0b001111 if !u => {
                    for lane in 0..flanes {
                        load_fp_lane(buf, Reg::Rax, rn, lane * 8, 1);
                        emit_load_fp_const(buf, Reg::Rcx, Reg::Rsi, 0x7FFF_FFFF_FFFF_FFFF, true);
                        buf.andpd(Reg::Rax, Operand::Reg(Reg::Rcx));
                        store_fp_lane(buf, rd, lane * 8, Reg::Rax, 8);
                    }
                }
                0b001111 => {
                    for lane in 0..flanes {
                        load_fp_lane(buf, Reg::Rax, rn, lane * 8, 1);
                        emit_sign_xor(buf, Reg::Rax, Reg::Rdx, Reg::Rsi, 1);
                        store_fp_lane(buf, rd, lane * 8, Reg::Rax, 8);
                    }
                }
                _ => {
                    let cc = match (op6, u) {
                        (0b001100, false) => Cc::A, // GT 0
                        (0b001101, false) => Cc::E, // EQ 0
                        (0b001110, false) => Cc::B, // LT 0
                        (0b001100, true) => Cc::Ae, // GE 0
                        (0b001101, true) => Cc::Be, // LE 0 (below-or-equal)
                        _ => return Err(unsupported("FP compare-with-zero form")),
                    };
                    for lane in 0..flanes {
                        load_fp_lane(buf, Reg::Rax, rn, lane * 8, 1);
                        buf.pxor(Reg::Rcx, Reg::Rcx);
                        let true_label = ctx.fresh_label();
                        let false_label = ctx.fresh_label();
                        let store_label = ctx.fresh_label();
                        buf.ucomiss(Reg::Rax, Operand::Reg(Reg::Rcx), true);
                        buf.jcc_label(Cc::P, false_label);
                        buf.jcc_label(cc, true_label);
                        buf.mark_label(false_label);
                        buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                        buf.jmp_label(store_label);
                        buf.mark_label(true_label);
                        buf.mov_imm(Reg::Rax, -1, OpSize::Q);
                        buf.mark_label(store_label);
                        store_lane(buf, rd, lane * 8, 64, Reg::Rax);
                    }
                }
            }
            if width_bits < 128 {
                zero_v_range(buf, rd, width_bits / 8);
            }
        }
        _ => return Err(unsupported("SIMD misc op6 not in slice yet")),
    }
    Ok(())
}

/// Clamp rax (signed) to the esize signed range. No-op for esize=64.
fn clamp_signed_lane(buf: &mut CodeBuffer, esize: u32) {
    if esize >= 64 {
        return;
    }
    let max_pos = (1i64 << (esize - 1)) - 1;
    let min_pos = -((1i64) << (esize - 1));
    buf.mov_imm(Reg::Rcx, max_pos, OpSize::Q);
    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
    buf.cmovcc(Cc::G, Reg::Rax, Reg::Rcx);
    buf.mov_imm(Reg::Rcx, min_pos, OpSize::Q);
    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
    buf.cmovcc(Cc::L, Reg::Rax, Reg::Rcx);
}

/// Clamp rax (unsigned) to [0, 2^esize-1]. No-op for esize=64.
fn clamp_unsigned_lane(buf: &mut CodeBuffer, esize: u32) {
    if esize >= 64 {
        return;
    }
    let max_u = ((1u64 << esize) - 1) as i64;
    buf.mov_imm(Reg::Rcx, max_u, OpSize::Q);
    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
    buf.cmovcc(Cc::A, Reg::Rax, Reg::Rcx);
}

/// Advanced SIMD shift by immediate (Cycle 23 ISA-01). Element size
/// and shift derive from immh:immb: esize is the smallest power of
/// two >= 8 with t < 2*esize (t = immh:immb); right shifts use
/// shift = 2*esize - t, left/long shifts use shift = t - esize.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_simd_shift_imm(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    q: bool,
    u: bool,
    scalar: bool,
    immh: u32,
    immb: u32,
    opcode: u32,
    rn: u8,
    rd: u8,
) -> Result<(), TranslateError> {
    let unsupported = |what: &'static str| TranslateError::Unsupported { pc, word: 0, what };
    let t: u32 = (immh << 3) | immb;
    let mut esize: u32 = 8;
    while t >= 2 * esize {
        esize *= 2;
    }
    let op5 = opcode;
    // Stage the source register (alias-safe for Rd==Rn accumulators).
    load_v128(buf, Reg::R8, Reg::R9, rn);

    // --- Narrowing group (SHRN/RSHRN/SQSHRN/SQRD?SHRN/UQSHRN/UQR?SHRN) ---
    if matches!(op5, 0b10000..=0b10011) {
        if scalar {
            return Err(unsupported("scalar narrowing shift-immediate"));
        }
        if immh >= 8 {
            return Err(unsupported("narrowing immh[3] set"));
        }
        // esize here is the DESTINATION element size (t in [e,2e)).
        let (signed, rounding, saturate) = match (op5, u) {
            (0b10000, false) => (true, false, false), // SHRN
            (0b10001, false) => (true, true, false),  // RSHRN
            (0b10010, false) => (true, false, true),  // SQSHRN
            (0b10011, false) => (true, true, true),   // SQRSHRN
            (0b10010, true) => (false, false, true),  // UQSHRN
            (0b10011, true) => (false, true, true),   // UQRSHRN
            _ => return Err(unsupported("narrowing opcode/U form")),
        };
        let shift = 2 * esize - t;
        let src_esize = esize * 2;
        let dest_lanes = 64 / esize;
        let part_off = if q { 8 } else { 0 };
        for i in 0..dest_lanes {
            let src_off = part_off + i * (src_esize / 8);
            if signed {
                load_staged_lane_sx(buf, Reg::Rax, (Reg::R8, Reg::R9), src_off, src_esize);
            } else {
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), src_off, src_esize);
            }
            if rounding && shift > 0 {
                buf.alu_imm(AluOp::Add, Reg::Rax, 1i64 << (shift - 1), OpSize::Q);
            }
            if shift >= 64 {
                if signed {
                    buf.shift_imm(ShiftOp::Sar, Reg::Rax, 63, OpSize::Q);
                } else {
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                }
            } else if signed {
                buf.shift_imm(ShiftOp::Sar, Reg::Rax, shift as u8, OpSize::Q);
            } else {
                buf.shift_imm(ShiftOp::Shr, Reg::Rax, shift as u8, OpSize::Q);
            }
            if saturate {
                if signed {
                    clamp_signed_lane(buf, esize);
                } else {
                    clamp_unsigned_lane(buf, esize);
                }
            }
            store_lane(buf, rd, i * (esize / 8), esize, Reg::Rax);
        }
        zero_v_range(buf, rd, 8);
        return Ok(());
    }

    // --- Long group (SSHLL/USHLL) ---
    if op5 == 0b10100 {
        if scalar {
            return Err(unsupported("scalar long shift-immediate"));
        }
        let dest_esize = esize * 2;
        // Long forms always write a 128-bit destination; Q selects
        // which 64-bit source half (like narrowing part).
        let width_bits: u32 = 128;
        let lanes = width_bits / dest_esize;
        let shift = t - esize;
        let part_off = if q { 8 } else { 0 };
        for lane in 0..lanes {
            let src_off = part_off + lane * (esize / 8);
            if u {
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), src_off, esize);
            } else {
                load_staged_lane_sx(buf, Reg::Rax, (Reg::R8, Reg::R9), src_off, esize);
            }
            if shift > 0 {
                buf.shift_imm(ShiftOp::Shl, Reg::Rax, shift as u8, OpSize::Q);
            }
            store_lane(buf, rd, lane * (dest_esize / 8), dest_esize, Reg::Rax);
        }
        if width_bits < 128 {
            zero_v_range(buf, rd, width_bits / 8);
        }
        return Ok(());
    }

    // --- Right-shift group (bits15:14 = 00) ---
    if op5 >> 2 == 0 {
        let o1 = (op5 >> 1) & 1 == 1;
        let o0 = op5 & 1 == 1;
        let signed = !u;
        let rounding = o1;
        let accum = o0;
        let shift = 2 * esize - t;
        let width_bits: u32 = if scalar {
            esize
        } else if q {
            128
        } else {
            64
        };
        let lanes = width_bits / esize;
        for lane in 0..lanes {
            let off = lane * (esize / 8);
            if signed {
                load_staged_lane_sx(buf, Reg::Rax, (Reg::R8, Reg::R9), off, esize);
            } else {
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), off, esize);
            }
            if rounding && shift > 0 && shift < 64 {
                buf.alu_imm(AluOp::Add, Reg::Rax, 1i64 << (shift - 1), OpSize::Q);
            }
            if shift >= 64 {
                // Rounding shift >= esize yields 0; plain signed
                // overshift sign-fills, unsigned yields 0.
                if signed && !rounding {
                    buf.shift_imm(ShiftOp::Sar, Reg::Rax, 63, OpSize::Q);
                } else {
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                }
            } else if signed {
                buf.shift_imm(ShiftOp::Sar, Reg::Rax, shift as u8, OpSize::Q);
            } else {
                buf.shift_imm(ShiftOp::Shr, Reg::Rax, shift as u8, OpSize::Q);
            }
            if accum {
                if signed {
                    load_lane_sx(buf, Reg::Rcx, rd, off, esize);
                } else {
                    load_lane(buf, Reg::Rcx, rd, off, esize);
                }
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rcx), Reg::Rax, op_size(esize));
                buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::Q);
                // Lanes above esize in the host register are
                // discarded by store_lane's esize-byte store.
            }
            store_lane(buf, rd, off, esize, Reg::Rax);
        }
        if width_bits < 128 {
            zero_v_range(buf, rd, width_bits / 8);
        }
        return Ok(());
    }

    // --- SRI / SLI / SHL / saturating-left ---
    let width_bits: u32 = if scalar {
        esize
    } else if q {
        128
    } else {
        64
    };
    let lanes = width_bits / esize;
    match op5 {
        0b01000 => {
            // SRI (U=1): result = (dest & ~mask) | (src >> shift),
            // mask = Ones(esize) >> shift.
            if !u {
                return Err(unsupported("SRI requires U=1"));
            }
            let shift = 2 * esize - t;
            let mask: u64 = if shift >= 64 {
                0
            } else if esize >= 64 {
                u64::MAX >> shift
            } else {
                (((1u128 << esize) - 1) >> shift) as u64
            };
            for lane in 0..lanes {
                let off = lane * (esize / 8);
                load_lane(buf, Reg::Rcx, rd, off, esize);
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), off, esize);
                if shift >= 64 {
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                } else if shift > 0 {
                    buf.shift_imm(ShiftOp::Shr, Reg::Rax, shift as u8, OpSize::Q);
                }
                buf.mov_imm(Reg::Rdx, mask as i64, OpSize::Q);
                buf.alu_imm(AluOp::Xor, Reg::Rdx, -1, OpSize::Q);
                buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::Q);
                buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::Rax, OpSize::Q);
                store_lane(buf, rd, off, esize, Reg::Rcx);
            }
        }
        0b01010 if !u => {
            // SHL: left shift by t - esize.
            let shift = t - esize;
            for lane in 0..lanes {
                let off = lane * (esize / 8);
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), off, esize);
                if shift > 0 {
                    buf.shift_imm(ShiftOp::Shl, Reg::Rax, shift as u8, OpSize::Q);
                }
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
        }
        0b01010 => {
            // SLI (U=1): result = (dest & ~mask) | (src << shift),
            // mask = Ones(esize) << shift.
            let shift = t - esize;
            let mask: u64 = if esize >= 64 {
                u64::MAX << shift
            } else {
                ((((1u128 << esize) - 1) << shift) & ((1u128 << esize) - 1)) as u64
            };
            for lane in 0..lanes {
                let off = lane * (esize / 8);
                load_lane(buf, Reg::Rcx, rd, off, esize);
                load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), off, esize);
                if shift > 0 {
                    buf.shift_imm(ShiftOp::Shl, Reg::Rax, shift as u8, OpSize::Q);
                }
                buf.mov_imm(Reg::Rdx, mask as i64, OpSize::Q);
                buf.alu_imm(AluOp::Xor, Reg::Rdx, -1, OpSize::Q);
                buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::Q);
                buf.mov_imm(Reg::Rdx, mask as i64, OpSize::Q);
                buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::Q);
                buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::Rax, OpSize::Q);
                store_lane(buf, rd, off, esize, Reg::Rcx);
            }
        }
        0b01110 | 0b01100 => {
            // Saturating left shift: SQSHL (u=0,01110), UQSHL (u=1,01110),
            // SQSHLU (u=1,01100). Input signed except UQSHL unsigned.
            let signed_in = !(u && op5 == 0b01110);
            let signed_out = !u;
            if op5 == 0b01100 && !u {
                return Err(unsupported("SQSHLU requires U=1"));
            }
            let shift = t - esize;
            for lane in 0..lanes {
                let off = lane * (esize / 8);
                if signed_in {
                    load_staged_lane_sx(buf, Reg::Rax, (Reg::R8, Reg::R9), off, esize);
                } else {
                    load_staged_lane(buf, Reg::Rax, (Reg::R8, Reg::R9), off, esize);
                }
                if esize >= 64 {
                    // Pre-shift saturation bounds (host-side constants).
                    let done = ctx.fresh_label();
                    let setmax = ctx.fresh_label();
                    let setmin = ctx.fresh_label();
                    if signed_out {
                        let hi = i64::MAX >> shift;
                        let lo = i64::MIN >> shift;
                        buf.mov_imm(Reg::Rcx, hi, OpSize::Q);
                        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        buf.jcc_label(Cc::G, setmax);
                        buf.mov_imm(Reg::Rcx, lo, OpSize::Q);
                        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        buf.jcc_label(Cc::L, setmin);
                        if shift > 0 {
                            buf.shift_imm(ShiftOp::Shl, Reg::Rax, shift as u8, OpSize::Q);
                        }
                        buf.jmp_label(done);
                        buf.mark_label(setmax);
                        buf.mov_imm(Reg::Rax, i64::MAX, OpSize::Q);
                        buf.jmp_label(done);
                        buf.mark_label(setmin);
                        buf.mov_imm(Reg::Rax, i64::MIN, OpSize::Q);
                        buf.mark_label(done);
                    } else {
                        // Unsigned out: SQSHLU (signed input) maps
                        // negatives to 0 before the bound check;
                        // UQSHL (unsigned input) skips that step.
                        if signed_in {
                            let notneg = ctx.fresh_label();
                            buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                            buf.jcc_label(Cc::Ns, notneg);
                            buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                            buf.jmp_label(done);
                            buf.mark_label(notneg);
                        }
                        let hi = u64::MAX >> shift;
                        buf.mov_imm(Reg::Rcx, hi as i64, OpSize::Q);
                        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                        buf.jcc_label(Cc::A, setmax);
                        if shift > 0 {
                            buf.shift_imm(ShiftOp::Shl, Reg::Rax, shift as u8, OpSize::Q);
                        }
                        buf.jmp_label(done);
                        buf.mark_label(setmax);
                        buf.mov_imm(Reg::Rax, -1, OpSize::Q);
                        buf.mark_label(done);
                    }
                } else {
                    if shift > 0 {
                        buf.shift_imm(ShiftOp::Shl, Reg::Rax, shift as u8, OpSize::Q);
                    }
                    if signed_out {
                        clamp_signed_lane(buf, esize);
                    } else if signed_in {
                        // SQSHLU: clamp to [0, 2^e-1] unsigned.
                        let notneg = ctx.fresh_label();
                        let done = ctx.fresh_label();
                        buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                        buf.jcc_label(Cc::Ns, notneg);
                        buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                        buf.jmp_label(done);
                        buf.mark_label(notneg);
                        clamp_unsigned_lane(buf, esize);
                        buf.mark_label(done);
                    } else {
                        clamp_unsigned_lane(buf, esize);
                    }
                }
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
        }
        _ => {
            return Err(unsupported("SIMD shift-immediate opcode not in slice"));
        }
    }
    if width_bits < 128 {
        zero_v_range(buf, rd, width_bits / 8);
    }
    Ok(())
}

/// Advanced SIMD by indexed element (Cycle 23 ISA-01). Integer
/// forms (MUL/MLA/MLS, long SMULL/UMULL/SMLAL/UMLAL/SMLSL/UMLSL,
/// SQDMULH/SQRDMULH) and FP forms (FMUL/FMULX/FMLA/FMLS at S/D
/// element sizes) are lowered; half-precision FP by-element and
/// dot-product forms stop explicitly as unsupported.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_simd_by_elem(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    q: bool,
    u: bool,
    scalar: bool,
    size: u32,
    l: u32,
    m: u32,
    rm_lo: u32,
    opcode: u32,
    h: u32,
    rn: u8,
    rd: u8,
) -> Result<(), TranslateError> {
    let unsupported = |what: &'static str| TranslateError::Unsupported { pc, word: 0, what };
    // FP S/D forms carry the bit23 marker (size >= 2) AND FP
    // opcodes (FMUL/FMULX = 1001, FMLA/FMLS = x001 with U=0);
    // integer size=10 forms (MUL=1000 etc.) share size>=2 and
    // must not be routed here.
    let is_fp_sd = size >= 2 && (opcode == 0b1001 || ((opcode & 0b1101) == 0b0001 && !u));
    if is_fp_sd {
        // FP single/double: bit23=1 marker, sz = size&1.
        // S: index=(H:L), Rmhi=M. D: index=H, L must be 0.
        let is_d = size & 1 == 1;
        let (index, rm): (u32, u8) = if is_d {
            if l != 0 {
                return Err(unsupported("FP by-element D index L!=0"));
            }
            (h, ((m << 4) | rm_lo) as u8)
        } else {
            (((h << 1) | l), ((m << 4) | rm_lo) as u8)
        };
        let fesize: u32 = if is_d { 64 } else { 32 };
        let ftype: u32 = if is_d { 1 } else { 0 };
        let p: u8 = if is_d { 0xF2 } else { 0xF3 };
        let access = fesize / 8;
        let width_bits: u32 = if scalar {
            fesize
        } else if q {
            128
        } else {
            64
        };
        let lanes = width_bits / fesize;
        // Stage the indexed element in xmm1 (Rcx) before any store,
        // so Rd==Rm aliasing cannot corrupt it.
        load_fp_lane(buf, Reg::Rcx, rm, index * access, ftype);
        for lane in 0..lanes {
            let off = lane * access;
            load_fp_lane(buf, Reg::Rax, rn, off, ftype);
            match (opcode, u) {
                (0b1001, _) => {
                    // FMUL / FMULX (mul; FTZ differences are the
                    // documented SD-19 limitation).
                    buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
                }
                (0b0001, false) | (0b0101, false) => {
                    // FMLA / FMLS: acc = Rd lane.
                    load_fp_lane(buf, Reg::Rdx, rd, off, ftype);
                    if opcode == 0b0101 {
                        emit_sign_xor(buf, Reg::Rax, Reg::R8, Reg::R9, ftype);
                    }
                    emit_fused_scalar(buf, ctx, is_d);
                }
                _ => return Err(unsupported("FP by-element opcode not in slice")),
            }
            store_fp_lane(buf, rd, off, Reg::Rax, access);
        }
        if width_bits < 128 {
            zero_v_range(buf, rd, width_bits / 8);
        }
        return Ok(());
    }
    if size == 0 {
        // Half-precision FP by-element and 8-bit integer forms
        // (size=00): explicit unsupported in this slice.
        return Err(unsupported("by-element size=0 form not in slice"));
    }
    // Integer forms. size=01 (16-bit): index=(H:L:M), Rmhi=0.
    // size=10 (32-bit): index=(H:L), Rmhi=M. Size=11 scalar
    // integer by-element is not in this slice.
    let (index, rm): (u32, u8) = match size {
        1 => (((h << 2) | (l << 1) | m), rm_lo as u8),
        2 => (((h << 1) | l), ((m << 4) | rm_lo) as u8),
        _ => return Err(unsupported("integer by-element size not in slice")),
    };
    let esize: u32 = 8 << size;
    let is_long = matches!((opcode, u), (0b1010, _) | (0b0010, _) | (0b0110, _));
    let dest_esize = if is_long { esize * 2 } else { esize };
    if is_long && scalar {
        return Err(unsupported("scalar long by-element"));
    }
    let width_bits: u32 = if scalar {
        dest_esize
    } else if q {
        128
    } else {
        64
    };
    let lanes = width_bits / dest_esize;
    let signed_long = !u;
    // Stage the indexed element (sign-extended for long/signed
    // forms and SQDMULH family, zero-extended otherwise).
    let elem_signed = is_long && signed_long || matches!(opcode, 0b1100 | 0b1101);
    if elem_signed {
        load_lane_sx(buf, Reg::Rcx, rm, index * (esize / 8), esize);
    } else {
        load_lane(buf, Reg::Rcx, rm, index * (esize / 8), esize);
    }
    load_v128(buf, Reg::R10, Reg::R11, rn);
    for lane in 0..lanes {
        let src_off = lane * (esize / 8);
        let dst_off = lane * (dest_esize / 8);
        let src_signed = (is_long && signed_long) || matches!(opcode, 0b1100 | 0b1101);
        if src_signed {
            load_staged_lane_sx(buf, Reg::Rax, (Reg::R10, Reg::R11), src_off, esize);
        } else {
            load_staged_lane(buf, Reg::Rax, (Reg::R10, Reg::R11), src_off, esize);
        }
        match (opcode, u) {
            (0b1000, false) => {
                // MUL (low half of product).
                buf.imul_reg(Reg::Rax, Reg::Rcx, op_size(esize));
            }
            (0b0000, true) => {
                // MLA: acc += Rn * elem.
                load_lane(buf, Reg::Rdx, rd, dst_off, esize);
                buf.imul_reg(Reg::Rax, Reg::Rcx, op_size(esize));
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rdx, op_size(esize));
            }
            (0b0100, true) => {
                // MLS: acc -= Rn * elem.
                load_lane(buf, Reg::Rdx, rd, dst_off, esize);
                buf.imul_reg(Reg::Rax, Reg::Rcx, op_size(esize));
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rdx), Reg::Rax, op_size(esize));
                buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rdx), OpSize::Q);
            }
            (0b1010, _) => {
                // SMULL / UMULL (long).
                buf.imul_reg(Reg::Rax, Reg::Rcx, OpSize::Q);
            }
            (0b0010, _) => {
                // SMLAL / UMLAL (long accumulate).
                load_lane(buf, Reg::Rdx, rd, dst_off, dest_esize);
                buf.imul_reg(Reg::Rax, Reg::Rcx, OpSize::Q);
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::Q);
            }
            (0b0110, _) => {
                // SMLSL / UMLSL (long subtract-accumulate).
                load_lane(buf, Reg::Rdx, rd, dst_off, dest_esize);
                buf.imul_reg(Reg::Rax, Reg::Rcx, OpSize::Q);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rdx), Reg::Rax, OpSize::Q);
                buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rdx), OpSize::Q);
            }
            (0b1100, false) | (0b1101, false) => {
                // SQDMULH / SQRDMULH: saturating doubling mul high.
                buf.imul_reg(Reg::Rax, Reg::Rcx, OpSize::Q);
                buf.shift_imm(ShiftOp::Shl, Reg::Rax, 1, OpSize::Q);
                if opcode == 0b1101 {
                    buf.alu_imm(AluOp::Add, Reg::Rax, 1i64 << (esize - 1), OpSize::Q);
                }
                buf.shift_imm(ShiftOp::Sar, Reg::Rax, esize as u8, OpSize::Q);
                clamp_signed_lane(buf, esize);
            }
            _ => return Err(unsupported("integer by-element opcode not in slice")),
        }
        store_lane(buf, rd, dst_off, dest_esize, Reg::Rax);
    }
    if width_bits < 128 {
        zero_v_range(buf, rd, width_bits / 8);
    }
    Ok(())
}
