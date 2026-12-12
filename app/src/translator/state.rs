//! Guest architectural state and flag/condition helpers shared by all
//! lowering paths (extracted from translator.rs).

use crate::x86_64::{AluOp, Cc, CodeBuffer, Mem, OpSize, Operand, Reg, ShiftOp};

/// Guest architectural state shared with translated code. `#[repr(C)]`
/// layout is part of the contract; offsets are referenced by x86 `[rbx+disp]`.
#[repr(C)]
#[derive(Debug, Clone, Default)]
pub struct GuestState {
    pub x: [u64; 31],
    pub sp: u64,
    /// NZCV packed as N=8 Z=4 C=2 V=1 (all other bits zero).
    pub nzcv: u32,
    pub pc: u64,
    /// V0..V31 as host u128s (appended after pc; existing offsets stable).
    pub v: [u128; 32],
    /// Remaining guest-instruction budget (engine mode). Decremented
    /// by each compiled block's gate (block-granular, never exceeded);
    /// negative means exhausted. Appended last to keep offsets stable.
    /// `DynEngine::run` resets it from `EngineConfig::max_instructions`.
    pub budget_remaining: i64,
    /// Exclusive-monitor reservation (Cycle 18): 0 = none, else
    /// `(128-byte granule base) | 1` tagged. Per-guest-thread
    /// (saved/restored with the thread context); cleared by CLREX,
    /// successful STXR/STXP, and any guest-thread switch
    /// (implementation-defined monitor policy, see
    /// `docs/architecture/semantic-defects.md`).
    pub excl_reservation: u64,
    /// Floating-point control register (Cycle 20; DDI0487 C5.2.8).
    /// Stored masked to `isa::FPCR_WRITABLE_MASK` (RES0/RAZ-WI bits
    /// read as zero). Reset value modelled as 0 (the manual leaves
    /// most fields UNKNOWN on warm reset; 0 is the conventional
    /// EL0 reset). Per-guest-thread state.
    pub fpcr: u32,
    /// Floating-point status register (Cycle 20; DDI0487 C5.2.10).
    /// Cumulative flags IOC/DZC/OFC/UFC/IXC/IDC/QC, stored masked
    /// to `isa::FPSR_WRITABLE_MASK`. Per-guest-thread state.
    pub fpsr: u32,
    /// Cycle 21: host pointer to the process-wide guest permission
    /// bitmap (`GuestMemory.perm`), set by the engine at dispatch
    /// and on thread-context loads. Zero in legacy/test states
    /// (permission checks are engine-mode only, gated on this
    /// being nonzero via `mem_len` presence at translation time).
    pub perm_base: u64,
    /// Number of guest pages covered by `perm_base`.
    pub perm_pages: u64,
    /// Cycle 21 code-write tracking: [lo, hi) guest range written
    /// by translated stores into executable pages since the last
    /// dispatcher check (0,0 = clean). The dispatcher flushes the
    /// block cache when this is nonempty so self-modifying guest
    /// code is recompiled instead of executing stale blocks.
    pub code_dirty_lo: u64,
    pub code_dirty_hi: u64,
}

pub(super) const SP_DISP: i32 = std::mem::offset_of!(GuestState, sp) as i32;
pub(super) const NZCV_DISP: i32 = std::mem::offset_of!(GuestState, nzcv) as i32;
pub(super) const PC_DISP: i32 = std::mem::offset_of!(GuestState, pc) as i32;
pub(super) const BUDGET_DISP: i32 = std::mem::offset_of!(GuestState, budget_remaining) as i32;
pub(super) const EXCL_DISP: i32 = std::mem::offset_of!(GuestState, excl_reservation) as i32;
pub(super) const FPCR_DISP: i32 = std::mem::offset_of!(GuestState, fpcr) as i32;
pub(super) const FPSR_DISP: i32 = std::mem::offset_of!(GuestState, fpsr) as i32;
pub(super) const PERM_BASE_DISP: i32 = std::mem::offset_of!(GuestState, perm_base) as i32;
pub(super) const DIRTY_LO_DISP: i32 = std::mem::offset_of!(GuestState, code_dirty_lo) as i32;
pub(super) const DIRTY_HI_DISP: i32 = std::mem::offset_of!(GuestState, code_dirty_hi) as i32;

pub(super) fn x_disp(reg: u8) -> i32 {
    (u32::from(reg) * 8) as i32
}

pub(super) const V_OFF: i32 = std::mem::offset_of!(GuestState, v) as i32;

pub(super) fn v_disp(reg: u8) -> i32 {
    V_OFF + (u32::from(reg) * 16) as i32
}

/// Load an FP scalar operand (ftype 0=S, 1=D) from a vector register
/// in guest memory into an XMM register (by encoding index).
pub(super) fn load_fp_into(buf: &mut CodeBuffer, dst: Reg, vreg: u8, ftype: u32) {
    match ftype {
        0 => buf.movss_load(dst, Operand::Mem(Mem::new(STATE, v_disp(vreg)))),
        1 => buf.movsd_load(dst, Operand::Mem(Mem::new(STATE, v_disp(vreg)))),
        _ => unreachable!("half-precision FP loads are rejected by callers"),
    }
}

/// Load an FP scalar operand from a vector register in guest memory using
/// a register-register move form (src is an XMM register number alias).
#[allow(dead_code)]
pub(super) fn load_fp_into_reg(buf: &mut CodeBuffer, dst: Reg, src_xmm: Reg, ftype: u32) {
    match ftype {
        0 => buf.movss_load(dst, Operand::Reg(src_xmm)),
        1 => buf.movsd_load(dst, Operand::Reg(src_xmm)),
        _ => unreachable!(),
    }
}

/// Load a full 128-bit vector register into host GPR pair (lo=dst_lo).
pub(super) fn load_v128(buf: &mut CodeBuffer, lo: Reg, hi: Reg, vreg: u8) {
    buf.mov_from(lo, Operand::Mem(Mem::new(STATE, v_disp(vreg))), OpSize::Q);
    buf.mov_from(
        hi,
        Operand::Mem(Mem::new(STATE, v_disp(vreg) + 8)),
        OpSize::Q,
    );
}

/// Store GPR pair (lo,hi) into a full 128-bit vector register.
pub(super) fn store_v128(buf: &mut CodeBuffer, vreg: u8, lo: Reg, hi: Reg) {
    buf.mov_to(Operand::Mem(Mem::new(STATE, v_disp(vreg))), lo, OpSize::Q);
    buf.mov_to(
        Operand::Mem(Mem::new(STATE, v_disp(vreg) + 8)),
        hi,
        OpSize::Q,
    );
}

pub(super) const STATE: Reg = Reg::Rbx;
pub(super) const MEM_BASE: Reg = Reg::R12;
pub(super) const MEM_VA: Reg = Reg::R13;

/// Bytes of stack reserved in a block prologue: xmm6..xmm15 saves
/// (160 bytes) plus the host MXCSR save slot and one scratch slot
/// (Cycle 20 FP-state work), rounded up to a 16-byte multiple.
pub(super) const XMM_SAVE_BYTES: i64 = 176;

/// Offset (from RSP at a guest-instruction boundary, i.e. with the
/// save area at `[rsp..rsp+176)`) of the saved host MXCSR.
pub(super) const HOST_MXCSR_OFF: i32 = 160;
/// Offset of the MXCSR scratch slot used by the FPSR merge and by
/// the FPCR->MXCSR synchronisation sequence.
pub(super) const TMP_MXCSR_OFF: i32 = 164;

/// XMM register by encoding index (the `Reg` enum doubles as the index).
pub(super) fn xmm_reg(idx: u32) -> Reg {
    match idx {
        0 => Reg::Rax,
        1 => Reg::Rcx,
        2 => Reg::Rdx,
        3 => Reg::Rbx,
        4 => Reg::Rsp,
        5 => Reg::Rbp,
        6 => Reg::Rsi,
        7 => Reg::Rdi,
        8 => Reg::R8,
        9 => Reg::R9,
        10 => Reg::R10,
        11 => Reg::R11,
        12 => Reg::R12,
        13 => Reg::R13,
        14 => Reg::R14,
        _ => Reg::R15,
    }
}

/// Save callee-saved XMM6..XMM15 (Win64 ABI) into a freshly reserved
/// stack area. FP/SIMD lowering uses the full XMM file as scratch; the
/// host dispatcher (and any Rust code it calls) relies on the ABI
/// contract that these registers survive a call, so every translated
/// block must preserve them. On SysV they are caller-saved and the
/// save/restore is harmless.
pub(super) fn emit_xmm_saves(buf: &mut CodeBuffer) {
    buf.alu_imm(AluOp::Sub, Reg::Rsp, XMM_SAVE_BYTES, OpSize::Q);
    for i in 0..10u32 {
        let slot = Operand::Mem(Mem::new(Reg::Rsp, (i * 16) as i32));
        buf.movups_store(slot, xmm_reg(6 + i));
    }
    // Cycle 20: save the host MXCSR, then program MXCSR from the
    // guest FPCR so the block (and the label-0 capture/sync that
    // follows the prologue) starts from guest rounding/flush state
    // with cleared exception flags, never the host's leftovers.
    // STATE (rbx) is already pinned by the caller at this point.
    buf.stmxcsr(Operand::Mem(Mem::new(Reg::Rsp, HOST_MXCSR_OFF)));
    emit_mxcsr_set_from_fpcr(buf);
}

/// Restore XMM6..XMM15 and the host MXCSR saved by
/// `emit_xmm_saves`, release the area, and merge the guest MXCSR
/// cumulative flags into `state.fpsr` first (Cycle 20). Runs in
/// both epilogues (legacy return and the engine's shared stub);
/// `STATE` (rbx) still points at the guest state here. Clobbers
/// rcx/rdx/r8 only (rax carries the exit code / x0 result).
pub(super) fn emit_xmm_restores(buf: &mut CodeBuffer) {
    emit_fpsr_merge_from_mxcsr(buf);
    buf.ldmxcsr(Operand::Mem(Mem::new(Reg::Rsp, HOST_MXCSR_OFF)));
    for i in 0..10u32 {
        let slot = Operand::Mem(Mem::new(Reg::Rsp, (i * 16) as i32));
        buf.movups_load(xmm_reg(6 + i), slot);
    }
    buf.alu_imm(AluOp::Add, Reg::Rsp, XMM_SAVE_BYTES, OpSize::Q);
}

/// Merge MXCSR cumulative exception flags into `state.fpsr`
/// (OR-accumulate; guest MSR writes replace the register, hardware
/// events since then accumulate on top). MXCSR bit map:
/// IE(0)->IOC, DE(1)->IDC, ZE(2)->DZC, OE(3)->OFC, UE(4)->UFC,
/// PE(5)->IXC. Clobbers rcx/rdx/r8. Requires the save area at
/// `[rsp..rsp+176)` (guest-boundary stack depth).
pub(super) fn emit_fpsr_merge_from_mxcsr(buf: &mut CodeBuffer) {
    buf.stmxcsr(Operand::Mem(Mem::new(Reg::Rsp, TMP_MXCSR_OFF)));
    buf.mov_from(
        Reg::Rcx,
        Operand::Mem(Mem::new(Reg::Rsp, TMP_MXCSR_OFF)),
        OpSize::D,
    );
    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rdx), Reg::Rdx, OpSize::D);
    // (mxcsr_shift, fpsr_shift) per flag, in MXCSR-bit order.
    for (src_bit, dst_bit) in [(0u8, 0u8), (2, 1), (3, 2), (4, 3), (5, 4), (1, 7)] {
        buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rcx), OpSize::D);
        if src_bit > 0 {
            buf.shift_imm(ShiftOp::Shr, Reg::R8, src_bit, OpSize::D);
        }
        buf.alu_imm(AluOp::And, Reg::R8, 1, OpSize::D);
        if dst_bit > 0 {
            buf.shift_imm(ShiftOp::Shl, Reg::R8, dst_bit, OpSize::D);
        }
        buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rdx), Reg::R8, OpSize::D);
    }
    buf.alu_reg(
        AluOp::Or,
        Operand::Mem(Mem::new(STATE, FPSR_DISP)),
        Reg::Rdx,
        OpSize::D,
    );
}

/// Program the host MXCSR from `state.fpcr` (no flag merge):
/// rounding RC from RMode with the ARM->x86 bit permutation
/// (RN00->00, RP01->10 RU, RM10->01 RD, RZ11->11), FTZ when
/// FZ|AH, DAZ when FZ|FIZ|AH; AH additionally forces RN (DDI0487
/// alternate-handling model). Exception masks are all set
/// (0x1F80 base) so cumulative flags capture regardless of the
/// ARM trap enables (FP traps themselves are not modelled; see
/// semantic-defects SD-20). Clobbers rax/rcx/rdx/r9/r10/r11.
/// DN/AHP/EBF/NEP/trap-enable fields affect no MXCSR bit and are
/// carried in `state.fpcr` only.
pub(super) fn emit_mxcsr_set_from_fpcr(buf: &mut CodeBuffer) {
    buf.mov_from(
        Reg::R10,
        Operand::Mem(Mem::new(STATE, FPCR_DISP)),
        OpSize::D,
    );
    // rcx = RMode (bits23:22); rdx = swap(rcx) with AH kill below.
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::R10), OpSize::D);
    buf.shift_imm(ShiftOp::Shr, Reg::Rcx, 22, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rcx, 3, OpSize::D);
    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::Rcx), OpSize::D);
    buf.shift_imm(ShiftOp::Shr, Reg::Rdx, 1, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rcx, 1, OpSize::D);
    buf.shift_imm(ShiftOp::Shl, Reg::Rcx, 1, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rdx), Reg::Rcx, OpSize::D);
    // r9 = AH; rdx &= ~(ah*3) forces RN under AH=1.
    buf.mov_reg(Reg::R9, Operand::Reg(Reg::R10), OpSize::D);
    buf.shift_imm(ShiftOp::Shr, Reg::R9, 1, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::R9, 1, OpSize::D);
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::R9), OpSize::D);
    buf.shift_imm(ShiftOp::Shl, Reg::Rcx, 1, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::R9, OpSize::D);
    buf.alu_imm(AluOp::Xor, Reg::Rcx, -1, OpSize::D);
    buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rdx), Reg::Rcx, OpSize::D);
    // rax = 0x1F80 | rc<<13 | DAZ/FTZ masks (arithmetic 0/1 -> mask
    // via -(needed) & bit; no NOT/NEG opcode in the encoder).
    buf.mov_imm(Reg::Rax, 0x1F80, OpSize::D);
    buf.shift_imm(ShiftOp::Shl, Reg::Rdx, 13, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::D);
    // rcx = FZ, rdx = FIZ, r9 = AH (keep ah in r9).
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::R10), OpSize::D);
    buf.shift_imm(ShiftOp::Shr, Reg::Rcx, 24, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rcx, 1, OpSize::D);
    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::R10), OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rdx, 1, OpSize::D);
    // r11 = FZ|AH (FTZ needed); rcx = FZ|FIZ|AH (DAZ needed).
    buf.mov_reg(Reg::R11, Operand::Reg(Reg::Rcx), OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::R11), Reg::R9, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::R9, OpSize::D);
    // DAZ (bit6): rax |= -rcx & 0x40
    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::Rcx), OpSize::D);
    buf.alu_imm(AluOp::Xor, Reg::Rdx, -1, OpSize::D);
    buf.alu_imm(AluOp::Add, Reg::Rdx, 1, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rdx, 0x40, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::D);
    // FTZ (bit15): rax |= -r11 & 0x8000
    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::R11), OpSize::D);
    buf.alu_imm(AluOp::Xor, Reg::Rdx, -1, OpSize::D);
    buf.alu_imm(AluOp::Add, Reg::Rdx, 1, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rdx, 0x8000, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::D);
    buf.mov_to(
        Operand::Mem(Mem::new(Reg::Rsp, TMP_MXCSR_OFF)),
        Reg::Rax,
        OpSize::D,
    );
    buf.ldmxcsr(Operand::Mem(Mem::new(Reg::Rsp, TMP_MXCSR_OFF)));
}

/// Merge accumulated MXCSR flags into `state.fpsr`, then reprogram
/// MXCSR from the current FPCR (used at block entry, at internal
/// backward edges to label 0 via the entry sync, on MSR to FPCR,
/// and before MRS of FPSR). Clobbers rax/rcx/rdx/r8/r9/r10/r11.
pub(super) fn emit_mxcsr_capture_and_sync(buf: &mut CodeBuffer) {
    emit_fpsr_merge_from_mxcsr(buf);
    emit_mxcsr_set_from_fpcr(buf);
}
pub(super) fn size(sf: bool) -> OpSize {
    if sf { OpSize::Q } else { OpSize::D }
}

/// Load guest register `greg` into host `dst`. `sp_aware`: x31 reads SP
/// (otherwise ZR).
pub(super) fn load_guest(buf: &mut CodeBuffer, dst: Reg, greg: u8, sp_aware: bool) {
    if greg == 31 {
        if sp_aware {
            buf.mov_from(dst, Operand::Mem(Mem::new(STATE, SP_DISP)), OpSize::Q);
        } else {
            buf.alu_reg(AluOp::Xor, Operand::Reg(dst), dst, OpSize::Q);
        }
    } else {
        buf.mov_from(dst, Operand::Mem(Mem::new(STATE, x_disp(greg))), OpSize::Q);
    }
}

/// Single-entry guest-register residency cache for the baseline lowering.
///
/// Tracks one guest register whose current value is known to live in a host
/// register (written by the previous instruction's store). Loads of that
/// register become a register-register move (or nothing). The cache is
/// deliberately tiny and conservative: it is invalidated at branch-target
/// labels (different paths may hold different values), across condition
/// evaluation (clobbers scratch), and whenever the holding host register
/// is overwritten. `sp_aware` distinguishes x31-as-SP from x31-as-ZR;
/// ZR reads never forward.
#[derive(Debug, Default)]
pub(crate) struct RegCache {
    resident: Option<(u8, bool, Reg)>, // (greg, sp_aware, host)
}

impl RegCache {
    pub(super) fn new() -> Self {
        Self { resident: None }
    }

    pub(super) fn invalidate(&mut self) {
        self.resident = None;
    }

    pub(super) fn invalidate_host(&mut self, host: Reg) {
        if self.resident.is_some_and(|(_, _, h)| h == host) {
            self.resident = None;
        }
    }

    /// Record that `host` now holds the just-stored value of `greg`.
    pub(super) fn note_store(&mut self, greg: u8, sp_aware: bool, host: Reg) {
        self.resident = Some((greg, sp_aware, host));
    }
}

/// Cache-aware guest-register load. Falls back to a memory load on miss.
pub(super) fn load_guest_c(
    buf: &mut CodeBuffer,
    cache: &mut RegCache,
    dst: Reg,
    greg: u8,
    sp_aware: bool,
) {
    if let Some((g, sp, h)) = cache.resident {
        if g == greg && sp == sp_aware && !(greg == 31 && !sp_aware) {
            if h != dst {
                buf.mov_reg(dst, Operand::Reg(h), OpSize::Q);
            }
            return;
        }
        // Loading a different guest register into the resident host
        // register destroys the cached value.
        if h == dst {
            cache.invalidate();
        }
    }
    load_guest(buf, dst, greg, sp_aware);
}

/// Store host `src` (full 64-bit value) to guest register `greg`.
/// `sp_aware`: x31 writes SP (otherwise writes to ZR are discarded).
pub(super) fn store_guest(buf: &mut CodeBuffer, src: Reg, greg: u8, sp_aware: bool) {
    if greg == 31 {
        if sp_aware {
            buf.mov_to(Operand::Mem(Mem::new(STATE, SP_DISP)), src, OpSize::Q);
        }
    } else {
        buf.mov_to(Operand::Mem(Mem::new(STATE, x_disp(greg))), src, OpSize::Q);
    }
}

/// After a host ALU/test op: capture RFLAGS into guest NZCV (N=8 Z=4 C=2 V=1).
/// Host logic ops clear CF/OF architecturally, matching A64 logical-flag rules.
/// `invert_carry`: ARM subtract carry is the NOT of the x86 CF borrow bit
/// (ARM C=1 means no borrow; x86 CF=1 means borrow), so SUB/CMP captures
/// must flip the extracted C bit.
pub(super) fn emit_capture_flags(buf: &mut CodeBuffer, invert_carry: bool) {
    // Preserve rax: callers keep the producing instruction's result in rax
    // across the capture (the store happens afterwards). push/pop do not
    // modify RFLAGS, so capturing after `push rax` is exact.
    buf.push_reg(Reg::Rax);
    buf.pushfq();
    buf.pop_reg(Reg::R8); // r8 = RFLAGS
    // V (bit0) = OF (bit11)
    buf.mov_reg(Reg::Rax, Operand::Reg(Reg::R8), OpSize::D);
    buf.shift_imm(ShiftOp::Shr, Reg::Rax, 11, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rax, 1, OpSize::D);
    // C (bit1) = CF (bit0) << 1
    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::R8), OpSize::D);
    buf.alu_imm(AluOp::And, Reg::Rdx, 1, OpSize::D);
    buf.shift_imm(ShiftOp::Shl, Reg::Rdx, 1, OpSize::D);
    if invert_carry {
        buf.alu_imm(AluOp::Xor, Reg::Rdx, 2, OpSize::D);
    }
    // Z (bit2) = ZF (bit6) << 2
    buf.mov_reg(Reg::R9, Operand::Reg(Reg::R8), OpSize::D);
    buf.shift_imm(ShiftOp::Shr, Reg::R9, 6, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::R9, 1, OpSize::D);
    buf.shift_imm(ShiftOp::Shl, Reg::R9, 2, OpSize::D);
    // N (bit3) = SF (bit7) << 3
    buf.mov_reg(Reg::R10, Operand::Reg(Reg::R8), OpSize::D);
    buf.shift_imm(ShiftOp::Shr, Reg::R10, 7, OpSize::D);
    buf.alu_imm(AluOp::And, Reg::R10, 1, OpSize::D);
    buf.shift_imm(ShiftOp::Shl, Reg::R10, 3, OpSize::D);
    // nzcv = V | C | Z | N
    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::R9, OpSize::D);
    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rcx), Reg::R10, OpSize::D);
    buf.mov_to(
        Operand::Mem(Mem::new(STATE, NZCV_DISP)),
        Reg::Rcx,
        OpSize::D,
    );
    buf.pop_reg(Reg::Rax); // restore producer result (see prologue note)
}

/// Compute guest condition `cond` into rax (0 or 1) from state.nzcv.
/// Mirrors `isa::condition_holds` (cond >= 14 is unconditional true).
pub(super) fn emit_cond_true(buf: &mut CodeBuffer, cond: u32) {
    match cond {
        14 | 15 => {
            buf.mov_imm(Reg::Rax, 1, OpSize::D);
        }
        0 => emit_flag_bit_setcc(buf, 4, Cc::Ne), // Z set
        1 => emit_flag_bit_setcc(buf, 4, Cc::E),  // Z clear
        2 => emit_flag_bit_setcc(buf, 2, Cc::Ne), // C set
        3 => emit_flag_bit_setcc(buf, 2, Cc::E),  // C clear
        4 => emit_flag_bit_setcc(buf, 8, Cc::Ne), // N set
        5 => emit_flag_bit_setcc(buf, 8, Cc::E),  // N clear
        6 => emit_flag_bit_setcc(buf, 1, Cc::Ne), // V set
        7 => emit_flag_bit_setcc(buf, 1, Cc::E),  // V clear
        8 | 9 => {
            // C && !Z (HI), optionally inverted (LS)
            emit_nzcv_bit_to(buf, Reg::Rax, 1); // C
            emit_nzcv_bit_to(buf, Reg::Rdx, 2); // Z
            buf.alu_imm(AluOp::Xor, Reg::Rdx, 1, OpSize::D); // !Z
            buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::D);
            if cond == 9 {
                buf.alu_imm(AluOp::Xor, Reg::Rax, 1, OpSize::D);
            }
        }
        10 | 11 => {
            // N == V (GE) / N != V (LT)
            emit_nzcv_bit_to(buf, Reg::Rax, 3); // N
            emit_nzcv_bit_to(buf, Reg::Rdx, 0); // V
            buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::D);
            buf.setcc(if cond == 10 { Cc::E } else { Cc::Ne }, Reg::Rax);
            buf.alu_imm(AluOp::And, Reg::Rax, 1, OpSize::B);
        }
        12 | 13 => {
            // GT = !Z && N==V ; LE = Z || N!=V  == !(GT)
            emit_nzcv_bit_to(buf, Reg::Rax, 2); // Z
            emit_nzcv_bit_to(buf, Reg::Rdx, 3); // N
            emit_nzcv_bit_to(buf, Reg::R8, 0); // V
            buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rdx), Reg::R8, OpSize::D); // N^V
            buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rdx, OpSize::D); // Z | (N^V) = LE
            if cond == 12 {
                buf.alu_imm(AluOp::Xor, Reg::Rax, 1, OpSize::D);
            }
        }
        _ => unreachable!("cond is 4 bits"),
    }
}

pub(super) fn emit_flag_bit_setcc(buf: &mut CodeBuffer, mask: i64, cc: Cc) {
    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
    buf.mov_from(
        Reg::Rcx,
        Operand::Mem(Mem::new(STATE, NZCV_DISP)),
        OpSize::D,
    );
    buf.test_imm(Reg::Rcx, mask, OpSize::D);
    buf.setcc(cc, Reg::Rax);
}

/// dst = (nzcv >> bit) & 1, loaded fresh from state.
pub(super) fn emit_nzcv_bit_to(buf: &mut CodeBuffer, dst: Reg, bit: u8) {
    buf.mov_from(
        Reg::Rcx,
        Operand::Mem(Mem::new(STATE, NZCV_DISP)),
        OpSize::D,
    );
    buf.mov_reg(dst, Operand::Reg(Reg::Rcx), OpSize::D);
    if bit > 0 {
        buf.shift_imm(ShiftOp::Shr, dst, bit, OpSize::D);
    }
    buf.alu_imm(AluOp::And, dst, 1, OpSize::D);
}
