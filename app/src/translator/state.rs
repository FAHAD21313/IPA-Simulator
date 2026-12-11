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
}

pub(super) const SP_DISP: i32 = std::mem::offset_of!(GuestState, sp) as i32;
pub(super) const NZCV_DISP: i32 = std::mem::offset_of!(GuestState, nzcv) as i32;
pub(super) const PC_DISP: i32 = std::mem::offset_of!(GuestState, pc) as i32;
pub(super) const BUDGET_DISP: i32 = std::mem::offset_of!(GuestState, budget_remaining) as i32;
pub(super) const EXCL_DISP: i32 = std::mem::offset_of!(GuestState, excl_reservation) as i32;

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

/// Bytes of stack reserved in a block prologue for xmm6..xmm15 saves.
pub(super) const XMM_SAVE_BYTES: i64 = 160;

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
}

/// Restore XMM6..XMM15 saved by `emit_xmm_saves` and release the area.
pub(super) fn emit_xmm_restores(buf: &mut CodeBuffer) {
    for i in 0..10u32 {
        let slot = Operand::Mem(Mem::new(Reg::Rsp, (i * 16) as i32));
        buf.movups_load(xmm_reg(6 + i), slot);
    }
    buf.alu_imm(AluOp::Add, Reg::Rsp, XMM_SAVE_BYTES, OpSize::Q);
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
