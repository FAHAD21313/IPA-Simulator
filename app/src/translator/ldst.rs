//! Load/store lowering helpers for the ARM64-to-x86-64 translator.
//!
//! Extracted from translator.rs in the Cycle-15 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns width masking, bounds checks, FP scalar load/store
//! lane helpers, and the ldst/pair lowering entry points used
//! by translate_instr in the parent module. Re-exported into
//! the parent namespace with a glob import so call sites are
//! unchanged.

use super::{
    AluOp, Cc, CodeBuffer, DIRTY_HI_DISP, DIRTY_LO_DISP, EXIT_MEMORY_FAULT, LdStKind, LowerCtx,
    LowerMode, MEM_BASE, MEM_VA, Mem, OpSize, Operand, PERM_BASE_DISP, Reg, STATE, ShiftOp,
    TranslateError, load_guest_c, store_guest, v_disp,
};
use crate::loader::guest_memory::{PROT_R, PROT_W, PROT_X};

pub(super) fn mask_for(width: u32, sf: bool) -> u64 {
    let datasize: u32 = if sf { 64 } else { 32 };
    if width >= datasize {
        if sf { u64::MAX } else { 0xFFFF_FFFF }
    } else {
        (1u64 << width) - 1
    }
}

/// `and reg, mask(width)` using r8 as the immediate temp.
pub(super) fn emit_and_mask(buf: &mut CodeBuffer, reg: Reg, width: u32, sf: bool) {
    let datasize: u32 = if sf { 64 } else { 32 };
    if width >= datasize {
        return;
    }
    let m = mask_for(width, sf);
    if sf {
        buf.mov_imm(Reg::R8, m as i64, OpSize::Q);
        buf.alu_reg(AluOp::And, Operand::Reg(reg), Reg::R8, OpSize::Q);
    } else {
        buf.alu_imm(AluOp::And, reg, m as i64, OpSize::D);
    }
}

/// SWAR block swap on rax (rcx/rdx scratch): exchanges adjacent
/// `sh`-bit blocks selected by `mask` (DP1-source RBIT/REV stages).
pub(super) fn swar_swap(buf: &mut CodeBuffer, mask: u64, sh: u32, sz: OpSize) {
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), sz);
    buf.shift_imm(ShiftOp::Shr, Reg::Rcx, sh as u8, sz);
    buf.mov_imm(Reg::Rdx, mask as i64, OpSize::Q);
    buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rax), Reg::Rdx, sz);
    buf.shift_imm(ShiftOp::Shl, Reg::Rax, sh as u8, sz);
    buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rcx), Reg::Rdx, sz);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rcx, sz);
}

/// Bounds-check the guest address in rax against `[mem_va, mem_va+len)`:
/// fault-exits (EXIT_MEMORY_FAULT, pc := this instruction) when the
/// access footprint would leave the span. Unsigned compare after
/// subtracting mem_va also rejects below-base wrap-around.
pub(super) fn emit_bounds_check(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    idx: usize,
    footprint: u64,
) {
    let Some(mem_len) = ctx.mem_len else { return };
    debug_assert_eq!(ctx.mode, LowerMode::Engine);
    let max_off = mem_len.saturating_sub(footprint);
    ctx.cache.invalidate_host(Reg::Rcx);
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
    buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rcx), MEM_VA, OpSize::Q);
    if max_off <= i32::MAX as u64 {
        buf.alu_imm(AluOp::Cmp, Reg::Rcx, max_off as i64, OpSize::Q);
    } else {
        buf.mov_imm(Reg::Rdx, max_off as i64, OpSize::Q);
        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::Q);
    }
    let ok_label = 40_000 + (idx as u32) * 2;
    buf.jcc_label(Cc::Be, ok_label);
    ctx.emit_exit_imm(buf, EXIT_MEMORY_FAULT, pc);
    buf.mark_label(ok_label);
}

/// Cycle 21 inline permission check: the guest address in rax
/// (already bounds-checked into the span by `emit_bounds_check`)
/// must have all `need` bits (PROT_R=1/PROT_W=2) on every touched
/// 4 KiB guest page of the footprint, else fault-exit to the
/// dispatcher with pc := this instruction. Inline bitmap loads
/// only - no host callouts on the fast path. Engine mode only
/// (skipped when `mem_len` is None, i.e. legacy blocks).
pub(super) fn emit_perm_check(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    footprint: u64,
    need: u8,
    is_store: bool,
) {
    if ctx.mem_len.is_none() {
        return;
    }
    debug_assert_eq!(ctx.mode, LowerMode::Engine);
    let check_page = |buf: &mut CodeBuffer, ctx: &mut LowerCtx, last: bool| {
        let ok_label = ctx.fresh_label();
        if last {
            buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
            buf.alu_imm(AluOp::Add, Reg::Rcx, (footprint - 1) as i64, OpSize::Q);
        } else {
            buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
        }
        buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rcx), MEM_VA, OpSize::Q);
        buf.shift_imm(ShiftOp::Shr, Reg::Rcx, 12, OpSize::Q);
        buf.mov_from(
            Reg::Rdx,
            Operand::Mem(Mem::new(STATE, PERM_BASE_DISP)),
            OpSize::Q,
        );
        buf.movzx(
            Reg::Rdx,
            Operand::Mem(Mem::indexed(Reg::Rdx, Reg::Rcx, 1, 0)),
            OpSize::B,
        );
        buf.alu_imm(AluOp::And, Reg::Rdx, i64::from(need), OpSize::D);
        buf.alu_imm(AluOp::Cmp, Reg::Rdx, i64::from(need), OpSize::D);
        buf.jcc_label(Cc::E, ok_label);
        ctx.emit_exit_imm(buf, EXIT_MEMORY_FAULT, pc);
        buf.mark_label(ok_label);
        if is_store {
            // Cycle 21 code-write tracking (Cycle 21.1: checked on
            // BOTH the first and last touched pages, so a store
            // crossing into an executable page also dirties): a
            // store into an executable page marks the dirty range
            // so the dispatcher flushes stale compiled blocks
            // before executing them again. Reload the raw perm byte
            // (rdx currently holds bits&need; rcx still holds the
            // page index) and test PROT_X.
            let skip_dirty = ctx.fresh_label();
            let skip_lo = ctx.fresh_label();
            let skip_hi = ctx.fresh_label();
            buf.mov_from(
                Reg::Rdx,
                Operand::Mem(Mem::new(STATE, PERM_BASE_DISP)),
                OpSize::Q,
            );
            buf.movzx(
                Reg::Rdx,
                Operand::Mem(Mem::indexed(Reg::Rdx, Reg::Rcx, 1, 0)),
                OpSize::B,
            );
            buf.test_imm(Reg::Rdx, i64::from(PROT_X), OpSize::D);
            buf.jcc_label(Cc::E, skip_dirty);
            buf.mov_from(
                Reg::Rcx,
                Operand::Mem(Mem::new(STATE, DIRTY_LO_DISP)),
                OpSize::Q,
            );
            buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rcx), Reg::Rax, OpSize::Q);
            buf.jcc_label(Cc::Be, skip_lo);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, DIRTY_LO_DISP)),
                Reg::Rax,
                OpSize::Q,
            );
            buf.mark_label(skip_lo);
            buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
            buf.alu_imm(AluOp::Add, Reg::Rcx, footprint as i64, OpSize::Q);
            buf.mov_from(
                Reg::Rdx,
                Operand::Mem(Mem::new(STATE, DIRTY_HI_DISP)),
                OpSize::Q,
            );
            buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rdx), Reg::Rcx, OpSize::Q);
            buf.jcc_label(Cc::Ae, skip_hi);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, DIRTY_HI_DISP)),
                Reg::Rcx,
                OpSize::Q,
            );
            buf.mark_label(skip_hi);
            buf.mark_label(skip_dirty);
        }
    };
    check_page(buf, ctx, false);
    if footprint > 1 {
        check_page(buf, ctx, true);
    }
    ctx.cache.invalidate_host(Reg::Rcx);
    ctx.cache.invalidate_host(Reg::Rdx);
}

/// Store an FP scalar result held in xmm `src` (Reg idx used as xmm number)
/// into vector register `vreg`, zeroing the lanes above the access size.
pub(super) fn store_fp_scalar_from_xmm(buf: &mut CodeBuffer, vreg: u8, src: Reg, access: u32) {
    let base = Operand::Mem(Mem::new(STATE, v_disp(vreg)));
    match access {
        4 => {
            buf.movss_store(base, src);
            buf.pxor(Reg::Rdx, Reg::Rdx);
            buf.movsd_store(Operand::Mem(Mem::new(STATE, v_disp(vreg) + 4)), Reg::Rdx);
            buf.movsd_store(Operand::Mem(Mem::new(STATE, v_disp(vreg) + 8)), Reg::Rdx);
        }
        8 => {
            buf.movsd_store(base, src);
            buf.pxor(Reg::Rdx, Reg::Rdx);
            buf.movsd_store(Operand::Mem(Mem::new(STATE, v_disp(vreg) + 8)), Reg::Rdx);
        }
        _ => {
            buf.movups_store(base, src);
        }
    }
}

/// Load an FP scalar operand from guest memory into xmm0 (and xmm1 for the
/// second operand via `second`), returning registers by index convention:
/// xmm0 = Reg::Rax(idx0), xmm1 = Reg::Rcx(idx1).
pub(super) fn fp_load_xmm0(buf: &mut CodeBuffer, addr: Operand, access: u32) {
    match access {
        4 => buf.movss_load(Reg::Rax, addr),
        8 => buf.movsd_load(Reg::Rax, addr),
        _ => buf.movups_load(Reg::Rax, addr),
    }
}

/// Access the guest memory at the host address in rax. Bounds-check,
/// translate, then perform the transfer. `fp` selects FP scalar transfers
/// (result in xmm0 for loads; value loaded from v[rt] for stores).
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_ldst_access(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    idx: usize,
    kind: LdStKind,
    access: u32,
    rt: u8,
    fp: bool,
) -> Result<(), TranslateError> {
    emit_bounds_check(buf, ctx, pc, idx, access as u64);
    let need = if matches!(kind, LdStKind::Store) {
        PROT_W
    } else {
        PROT_R
    };
    emit_perm_check(
        buf,
        ctx,
        pc,
        access as u64,
        need,
        matches!(kind, LdStKind::Store),
    );
    buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), MEM_VA, OpSize::Q);
    buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), MEM_BASE, OpSize::Q);
    ctx.cache.invalidate_host(Reg::Rax);
    let addr = Operand::Mem(Mem::new(Reg::Rax, 0));
    let access_size = match access {
        1 => OpSize::B,
        2 => OpSize::W,
        4 => OpSize::D,
        _ => OpSize::Q,
    };
    if fp {
        match kind {
            LdStKind::Store => {
                let vaddr = Operand::Mem(Mem::new(STATE, v_disp(rt)));
                match access {
                    4 => buf.movss_load(Reg::Rax, vaddr),
                    8 => buf.movsd_load(Reg::Rax, vaddr),
                    _ => buf.movups_load(Reg::Rax, vaddr),
                }
                match access {
                    4 => buf.movss_store(addr, Reg::Rax),
                    8 => buf.movsd_store(addr, Reg::Rax),
                    _ => buf.movups_store(addr, Reg::Rax),
                }
            }
            _ => {
                fp_load_xmm0(buf, addr, access);
                store_fp_scalar_from_xmm(buf, rt, Reg::Rax, access);
            }
        }
        return Ok(());
    }
    match kind {
        LdStKind::Store => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rt, false);
            buf.mov_to(addr, Reg::Rcx, access_size);
        }
        LdStKind::LoadZeroExtend => {
            match access {
                1 => buf.movzx(Reg::Rcx, addr, OpSize::B),
                2 => buf.movzx(Reg::Rcx, addr, OpSize::W),
                _ => buf.mov_from(Reg::Rcx, addr, access_size),
            }
            store_guest(buf, Reg::Rcx, rt, false);
            if rt != 31 {
                ctx.cache.note_store(rt, false, Reg::Rcx);
            } else {
                ctx.cache.invalidate_host(Reg::Rcx);
            }
        }
        LdStKind::LoadSignExtend64 => {
            match access {
                1 => buf.movsx(Reg::Rcx, addr, OpSize::B),
                2 => buf.movsx(Reg::Rcx, addr, OpSize::W),
                _ => buf.movsxd(Reg::Rcx, addr),
            }
            store_guest(buf, Reg::Rcx, rt, false);
            if rt != 31 {
                ctx.cache.note_store(rt, false, Reg::Rcx);
            } else {
                ctx.cache.invalidate_host(Reg::Rcx);
            }
        }
    }
    Ok(())
}

/// Lower a GPR/FP load/store with a constant offset from `rn`.
/// mode: 0 = offset (no writeback), 1 = post-index, 3 = pre-index.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_ldst(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    idx: usize,
    kind: LdStKind,
    access: u32,
    rn: u8,
    rt: u8,
    offset: i64,
    mode: u32,
    fp: bool,
) -> Result<(), TranslateError> {
    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
    if mode == 1 {
        buf.mov_reg(Reg::R10, Operand::Reg(Reg::Rax), OpSize::Q);
    } else if offset != 0 {
        buf.alu_imm(AluOp::Add, Reg::Rax, offset, OpSize::Q);
        ctx.cache.invalidate_host(Reg::Rax);
        if mode == 3 {
            buf.mov_reg(Reg::R10, Operand::Reg(Reg::Rax), OpSize::Q);
        }
    }
    lower_ldst_access(buf, ctx, pc, idx, kind, access, rt, fp)?;
    if mode == 3 {
        store_guest(buf, Reg::R10, rn, true);
        ctx.cache.invalidate();
    } else if mode == 1 {
        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::R10), OpSize::Q);
        if offset != 0 {
            buf.alu_imm(AluOp::Add, Reg::Rax, offset, OpSize::Q);
        }
        store_guest(buf, Reg::Rax, rn, true);
        ctx.cache.invalidate();
    }
    Ok(())
}

/// Lower a pair load/store (GPR, LDPSW, or FP).
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_pair(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    idx: usize,
    fp: bool,
    load: bool,
    access: u32,
    ldpsw: bool,
    mode: u32,
    offset: i64,
    rn: u8,
    rt: u8,
    rt2: u8,
) -> Result<(), TranslateError> {
    let access_size = match access {
        4 => OpSize::D,
        8 => OpSize::Q,
        _ => OpSize::Q, // 16-byte FP via movups below
    };
    let footprint = 2 * access as u64;
    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
    if mode == 1 {
        buf.mov_reg(Reg::R10, Operand::Reg(Reg::Rax), OpSize::Q);
    } else if offset != 0 {
        buf.alu_imm(AluOp::Add, Reg::Rax, offset, OpSize::Q);
        ctx.cache.invalidate_host(Reg::Rax);
        if mode == 3 {
            buf.mov_reg(Reg::R10, Operand::Reg(Reg::Rax), OpSize::Q);
        }
    }
    emit_bounds_check(buf, ctx, pc, idx, footprint);
    emit_perm_check(
        buf,
        ctx,
        pc,
        footprint,
        if load { PROT_R } else { PROT_W },
        !load,
    );
    buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), MEM_VA, OpSize::Q);
    buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), MEM_BASE, OpSize::Q);
    ctx.cache.invalidate_host(Reg::Rax);
    let addr0 = Operand::Mem(Mem::new(Reg::Rax, 0));
    let addr1 = Operand::Mem(Mem::new(Reg::Rax, access as i32));
    if load {
        if fp {
            match access {
                4 => {
                    buf.movss_load(Reg::Rax, addr0);
                    buf.movss_load(Reg::Rcx, addr1);
                }
                8 => {
                    buf.movsd_load(Reg::Rax, addr0);
                    buf.movsd_load(Reg::Rcx, addr1);
                }
                _ => {
                    buf.movups_load(Reg::Rax, addr0);
                    buf.movups_load(Reg::Rcx, addr1);
                }
            }
            store_fp_scalar_from_xmm(buf, rt, Reg::Rax, access);
            store_fp_scalar_from_xmm(buf, rt2, Reg::Rcx, access);
        } else if ldpsw {
            buf.movsxd(Reg::Rcx, addr0);
            buf.movsxd(Reg::Rdx, addr1);
            store_guest(buf, Reg::Rcx, rt, false);
            store_guest(buf, Reg::Rdx, rt2, false);
            if rt != 31 && rt != rt2 {
                ctx.cache.note_store(rt, false, Reg::Rcx);
            } else {
                ctx.cache.invalidate_host(Reg::Rcx);
            }
            if rt2 != 31 {
                ctx.cache.note_store(rt2, false, Reg::Rdx);
            } else {
                ctx.cache.invalidate_host(Reg::Rdx);
            }
        } else {
            buf.mov_from(Reg::Rcx, addr0, access_size);
            buf.mov_from(Reg::Rdx, addr1, access_size);
            store_guest(buf, Reg::Rcx, rt, false);
            store_guest(buf, Reg::Rdx, rt2, false);
            if rt != 31 && rt != rt2 {
                ctx.cache.note_store(rt, false, Reg::Rcx);
            } else {
                ctx.cache.invalidate_host(Reg::Rcx);
            }
            if rt2 != 31 {
                ctx.cache.note_store(rt2, false, Reg::Rdx);
            } else {
                ctx.cache.invalidate_host(Reg::Rdx);
            }
        }
    } else if fp {
        match access {
            4 => {
                buf.movss_load(Reg::Rax, Operand::Mem(Mem::new(STATE, v_disp(rt))));
                buf.movss_load(Reg::Rcx, Operand::Mem(Mem::new(STATE, v_disp(rt2))));
                buf.movss_store(addr0, Reg::Rax);
                buf.movss_store(addr1, Reg::Rcx);
            }
            8 => {
                buf.movsd_load(Reg::Rax, Operand::Mem(Mem::new(STATE, v_disp(rt))));
                buf.movsd_load(Reg::Rcx, Operand::Mem(Mem::new(STATE, v_disp(rt2))));
                buf.movsd_store(addr0, Reg::Rax);
                buf.movsd_store(addr1, Reg::Rcx);
            }
            _ => {
                buf.movups_load(Reg::Rax, Operand::Mem(Mem::new(STATE, v_disp(rt))));
                buf.movups_load(Reg::Rcx, Operand::Mem(Mem::new(STATE, v_disp(rt2))));
                buf.movups_store(addr0, Reg::Rax);
                buf.movups_store(addr1, Reg::Rcx);
            }
        }
    } else {
        load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rt, false);
        load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rt2, false);
        buf.mov_to(addr0, Reg::Rcx, access_size);
        buf.mov_to(addr1, Reg::Rdx, access_size);
    }
    if mode == 3 {
        store_guest(buf, Reg::R10, rn, true);
        ctx.cache.invalidate();
    } else if mode == 1 {
        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::R10), OpSize::Q);
        if offset != 0 {
            buf.alu_imm(AluOp::Add, Reg::Rax, offset, OpSize::Q);
        }
        store_guest(buf, Reg::Rax, rn, true);
        ctx.cache.invalidate();
    }
    Ok(())
}
