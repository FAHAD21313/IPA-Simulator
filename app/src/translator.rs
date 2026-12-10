//! Baseline ARM64 → x86-64 translator (vertical slice) and its native
//! execution contract.
//!
//! Contract (see `docs/architecture/translation.md` + ADR-0001):
//! a translated block is a native function
//! `extern "system" fn(state: *mut GuestState, mem_base: *const u8, mem_va: u64) -> u64`
//! (SysV: rdi/rsi/rdx; Win64: rcx/rdx/r8 — the prologue moves the argument
//! registers into callee-saved `rbx`/`r12`/`r13`, which it preserves).
//! Guest registers live in [`GuestState`]; the baseline lowering loads
//! operands into host scratch registers (`rax`/`rcx`/`rdx`/`r8`–`r11`,
//! all caller-saved and clobberable under the internal convention) per
//! instruction — no interpreter calls are emitted, ever. Guest memory
//! accesses are translated as `mem_base + (guest_va - mem_va)` and are
//! unchecked in native code: the caller guarantees every access lies
//! inside `[mem_va, mem_va + mem_len)` (the slice's documented invariant;
//! fault-recovery mapping is the fast-engine milestone).
//!
//! Returns: guest `x0` in `rax`. Side effect on exit: `state.pc` is the
//! guest return address (RET) or the block end PC (fallthrough/branch-to-end).
//! NZCV in `state.nzcv` uses bits N=8, Z=4, C=2, V=1.

pub mod bench;
pub mod engine;

mod state;

pub use state::GuestState;
use state::*;

use std::collections::{HashMap, HashSet};

use crate::arm64::{CselKind, Decoded, LdStKind, MovKind, MulKind, ShiftKind, decode};
use crate::x86_64::exec_mem::ExecMem;
use crate::x86_64::{AluOp, Cc, CodeBuffer, Mem, OpSize, Operand, Reg, ShiftOp};

#[derive(Debug)]
pub enum TranslateError {
    Decode {
        pc: u64,
        word: u32,
        why: String,
    },
    Unsupported {
        pc: u64,
        word: u32,
        what: &'static str,
    },
    BranchOutsideBlock {
        pc: u64,
        target: u64,
    },
    Encode(String),
    Empty,
}

impl std::fmt::Display for TranslateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TranslateError::Decode { pc, word, why } => {
                write!(f, "decode failed at pc 0x{pc:x} word 0x{word:08x}: {why}")
            }
            TranslateError::Unsupported { pc, word, what } => {
                write!(f, "unsupported at pc 0x{pc:x} word 0x{word:08x}: {what}")
            }
            TranslateError::BranchOutsideBlock { pc, target } => {
                write!(f, "branch at 0x{pc:x} targets outside block: 0x{target:x}")
            }
            TranslateError::Encode(e) => write!(f, "encode failed: {e}"),
            TranslateError::Empty => write!(f, "empty block"),
        }
    }
}

pub struct GuestInstr {
    pub pc: u64,
    pub word: u32,
}

type NativeFn = unsafe extern "system" fn(*mut GuestState, *const u8, u64, u64) -> u64;

/// Engine exit codes returned in rax by engine-mode blocks.
pub(super) const EXIT_NEXT: u32 = 0;
pub(super) const EXIT_RETURN: u32 = 1;
pub(super) const EXIT_INDIRECT: u32 = 2;
pub(super) const EXIT_MEMORY_FAULT: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LowerMode {
    Legacy,
    Engine,
}

/// A `jmp [rip+disp32]` linkage site awaiting slot resolution by the engine.
#[derive(Debug, Clone, Copy)]
pub(super) struct SlotSite {
    /// Offset of the disp32 field within the block's emitted bytes.
    pub disp_pos: usize,
    pub target: u64,
}

/// Per-block lowering context: lazy NZCV, register cache, mode-specific
/// terminators. See `docs/architecture/translation.md`.
pub(super) struct LowerCtx {
    pub mode: LowerMode,
    /// Producer pending capture: `Some(invert_carry)` while host flags from
    /// the last flag-setting guest instruction are still live only in the
    /// CPU flags. Materialised into `state.nzcv` at consumers, before
    /// clobbering ops, and at every block exit.
    pub flags_pending: Option<bool>,
    pub cache: RegCache,
    /// Guest memory length for bounds-checked accesses (engine mode).
    pub mem_len: Option<u64>,
    pub pc_to_label: HashMap<u64, u32>,
    pub end_label: u32,
    pub end_pc: u64,
    pub slot_sites: Vec<SlotSite>,
    /// Arena host base address (engine mode; epilogue stub lives at +0).
    pub arena_base: u64,
    pub block_off: usize,
}

impl LowerCtx {
    pub(super) fn flush_flags(&mut self, buf: &mut CodeBuffer) {
        if let Some(invert) = self.flags_pending.take() {
            emit_capture_flags(buf, invert);
            // Capture uses rcx/rdx as temps (rax is preserved).
            self.cache.invalidate_host(Reg::Rcx);
            self.cache.invalidate_host(Reg::Rdx);
        }
    }

    fn epi_jmp(&self, buf: &mut CodeBuffer) {
        let cur = self.arena_base + self.block_off as u64 + buf.len() as u64;
        let rel = self.arena_base as i64 - (cur as i64 + 5);
        debug_assert!(rel >= i32::MIN as i64 && rel <= i32::MAX as i64);
        buf.emit_u8(0xE9);
        buf.emit(&(rel as i32).to_le_bytes());
    }

    /// Exit to dispatcher with `state.pc := pcval` (immediate form).
    pub(super) fn emit_exit_imm(&self, buf: &mut CodeBuffer, code: u32, pcval: u64) {
        buf.mov_imm(Reg::Rax, pcval as i64, OpSize::Q);
        buf.mov_to(Operand::Mem(Mem::new(STATE, PC_DISP)), Reg::Rax, OpSize::Q);
        buf.mov_imm(Reg::Rax, code as i64, OpSize::D);
        self.epi_jmp(buf);
    }

    /// Exit to dispatcher with `state.pc := rax` (value already in rax).
    pub(super) fn emit_exit_in_rax(&self, buf: &mut CodeBuffer, code: u32) {
        buf.mov_to(Operand::Mem(Mem::new(STATE, PC_DISP)), Reg::Rax, OpSize::Q);
        buf.mov_imm(Reg::Rax, code as i64, OpSize::D);
        self.epi_jmp(buf);
    }

    /// Emit `jmp [rip+disp32]` placeholder; engine patches disp32 to a
    /// linkage slot after arena placement.
    pub(super) fn emit_slot_jmp(&mut self, buf: &mut CodeBuffer, target: u64) {
        buf.emit(&[0xFF, 0x25]);
        let disp_pos = buf.len();
        buf.emit(&[0, 0, 0, 0]);
        self.slot_sites.push(SlotSite { disp_pos, target });
    }
}

/// A translated block published in RX executable memory.
pub struct TranslatedBlock {
    code: ExecMem,
    mem_va: u64,
    #[allow(dead_code)] // provenance for diagnostics/fault reconstruction
    guest_start: u64,
}

impl TranslatedBlock {
    pub fn code_len(&self) -> usize {
        self.code.code_len()
    }

    pub fn code_bytes(&self) -> &[u8] {
        self.code.bytes()
    }

    /// Execute the block natively.
    ///
    /// # Safety contract (caller guarantees)
    /// `mem_base` must point to at least the guest range the block accesses,
    /// whose guest VA base is the `mem_va` given at translation time. The
    /// block performs no bounds checks (baseline invariant, see module doc).
    pub fn execute(&self, state: &mut GuestState, mem_base: *const u8) -> u64 {
        // SAFETY: code was generated by this translator and published RX;
        // the caller upholds the mem/state invariants documented above.
        let f: NativeFn = unsafe { std::mem::transmute(self.code.as_ptr()) };
        // SAFETY: as above.
        unsafe { f(state as *mut GuestState, mem_base, self.mem_va, 0) }
    }
}

/// Translate a straight-line guest block (with internal branches) to native
/// x86-64. Branch targets must land inside the block (or exactly at its end,
/// which exits the block). `guest_mem_va` is the guest VA of `mem_base`.
/// Legacy contract: returns guest x0 in rax; accesses are unchecked.
pub fn translate_block(
    instrs: &[GuestInstr],
    guest_mem_va: u64,
) -> Result<TranslatedBlock, TranslateError> {
    if instrs.is_empty() {
        return Err(TranslateError::Empty);
    }
    let mut decoded = Vec::with_capacity(instrs.len());
    for ins in instrs {
        let d = decode(ins.word).map_err(|e| TranslateError::Decode {
            pc: ins.pc,
            word: ins.word,
            why: e.to_string(),
        })?;
        decoded.push((ins.pc, ins.word, d));
    }
    let lowered = lower_block_inner(
        &decoded,
        LowerMode::Legacy,
        None,
        0,
        0,
        BlockEnd::LegacyFallthrough,
    )?;
    let code = ExecMem::publish(&lowered.bytes).map_err(TranslateError::Encode)?;
    Ok(TranslatedBlock {
        code,
        mem_va: guest_mem_va,
        guest_start: instrs[0].pc,
    })
}

/// What follows the last lowered instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BlockEnd {
    /// Legacy: fallthrough epilogue returning x0.
    LegacyFallthrough,
    /// Engine: slot-jump to the next guest PC (chaining when linked).
    EngineFallthrough,
    /// Engine: block already terminated (branch/ret/indirect emitted its
    /// own exit); nothing follows.
    EngineTerminated,
}

pub(super) struct LoweredBlock {
    pub bytes: Vec<u8>,
    pub slot_sites: Vec<SlotSite>,
    /// Offset of the first guest instruction (after the prologue).
    /// Chained edges enter here: jumping to offset 0 would re-run the
    /// prologue (re-pushing pinned registers and re-reading ABI argument
    /// registers the predecessor block was free to clobber).
    pub entry_disp: usize,
}

/// Shared lowering core for the legacy block API and the dynamic engine.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_block_inner(
    instrs: &[(u64, u32, Decoded)],
    mode: LowerMode,
    mem_len: Option<u64>,
    arena_base: u64,
    block_off: usize,
    end: BlockEnd,
) -> Result<LoweredBlock, TranslateError> {
    if instrs.is_empty() {
        return Err(TranslateError::Empty);
    }
    let end_label = instrs.len() as u32;
    let end_pc = instrs.last().unwrap().0 + 4;
    let mut pc_to_label: HashMap<u64, u32> = HashMap::new();
    for (i, (pc, _, _)) in instrs.iter().enumerate() {
        pc_to_label.insert(*pc, i as u32);
    }
    // Branch-target indices: register cache is invalid at merge points.
    let mut target_idxs: HashSet<usize> = HashSet::new();
    for (pc, _, d) in instrs {
        if let Some(t) = branch_target_of(*pc, *d)
            && let Some(&ti) = pc_to_label.get(&t)
        {
            target_idxs.insert(ti as usize);
        }
    }
    let mut ctx = LowerCtx {
        mode,
        flags_pending: None,
        cache: RegCache::new(),
        mem_len,
        pc_to_label,
        end_label,
        end_pc,
        slot_sites: Vec::new(),
        arena_base,
        block_off,
    };
    let mut buf = CodeBuffer::new();
    // Prologue (internal calling convention).
    buf.push_reg(STATE);
    buf.push_reg(MEM_BASE);
    buf.push_reg(MEM_VA);
    #[cfg(target_os = "windows")]
    {
        buf.mov_reg(STATE, Operand::Reg(Reg::Rcx), OpSize::Q);
        buf.mov_reg(MEM_BASE, Operand::Reg(Reg::Rdx), OpSize::Q);
        buf.mov_reg(MEM_VA, Operand::Reg(Reg::R8), OpSize::Q);
    }
    #[cfg(not(target_os = "windows"))]
    {
        buf.mov_reg(STATE, Operand::Reg(Reg::Rdi), OpSize::Q);
        buf.mov_reg(MEM_BASE, Operand::Reg(Reg::Rsi), OpSize::Q);
        buf.mov_reg(MEM_VA, Operand::Reg(Reg::Rdx), OpSize::Q);
    }
    let entry_disp = buf.len();
    for (idx, (pc, word, d)) in instrs.iter().enumerate() {
        buf.mark_label(idx as u32);
        if target_idxs.contains(&idx) {
            ctx.cache.invalidate();
        }
        translate_instr(&mut buf, &mut ctx, *d, *pc, *word, idx)?;
    }
    match end {
        BlockEnd::LegacyFallthrough => {
            ctx.flush_flags(&mut buf);
            buf.mark_label(end_label);
            buf.mov_imm(Reg::Rax, end_pc as i64, OpSize::Q);
            buf.mov_to(Operand::Mem(Mem::new(STATE, PC_DISP)), Reg::Rax, OpSize::Q);
            emit_return_x0(&mut buf);
        }
        BlockEnd::EngineFallthrough => {
            ctx.flush_flags(&mut buf);
            ctx.emit_slot_jmp(&mut buf, end_pc);
        }
        BlockEnd::EngineTerminated => {}
    }
    buf.resolve().map_err(TranslateError::Encode)?;
    Ok(LoweredBlock {
        bytes: buf.as_bytes().to_vec(),
        slot_sites: ctx.slot_sites,
        entry_disp,
    })
}

fn branch_target_of(pc: u64, d: Decoded) -> Option<u64> {
    let off = match d {
        Decoded::Branch { imm_words, .. }
        | Decoded::BranchCond { imm_words, .. }
        | Decoded::CompareBranch { imm_words, .. }
        | Decoded::TestBranch { imm_words, .. } => i64::from(imm_words) * 4,
        _ => return None,
    };
    Some(pc.wrapping_add(off as u64))
}

fn emit_return_x0(buf: &mut CodeBuffer) {
    buf.mov_from(
        Reg::Rax,
        Operand::Mem(Mem::new(STATE, x_disp(0))),
        OpSize::Q,
    );
    buf.pop_reg(MEM_VA);
    buf.pop_reg(MEM_BASE);
    buf.pop_reg(STATE);
    buf.ret();
}

fn resolve_target(
    pc_to_label: &HashMap<u64, u32>,
    end_label: u32,
    end_pc: u64,
    at_pc: u64,
    target: u64,
) -> Result<u32, TranslateError> {
    if target == end_pc {
        Ok(end_label)
    } else {
        pc_to_label
            .get(&target)
            .copied()
            .ok_or(TranslateError::BranchOutsideBlock { pc: at_pc, target })
    }
}

#[allow(clippy::too_many_arguments)]
fn translate_instr(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    d: Decoded,
    pc: u64,
    word: u32,
    idx: usize,
) -> Result<(), TranslateError> {
    let unsupported = |what: &'static str| TranslateError::Unsupported { pc, word, what };

    // Flag classification at instruction entry (lazy NZCV):
    // - consumers materialise pending flags first;
    // - clobberers materialise pending flags before their first
    //   flag-modifying host op;
    // - a new producer drops the previous pending capture (dead flags:
    //   nothing consumed them in between, by construction of the paths);
    // - neutrals (moves to registers/memory, plain branches) leave both
    //   host flags and the pending state untouched.
    enum FlagClass {
        Consumer,
        Producer,
        Clobberer,
        Neutral,
    }
    let class = match &d {
        Decoded::BranchCond { .. } | Decoded::Csel { .. } => FlagClass::Consumer,
        Decoded::AddSubImm {
            set_flags: true, ..
        } => FlagClass::Producer,
        Decoded::LogicalImm { opc: 3, .. } => FlagClass::Producer,
        Decoded::ShiftedReg {
            kind: ShiftKind::AddSub {
                set_flags: true, ..
            },
            ..
        } => FlagClass::Producer,
        Decoded::ShiftedReg {
            kind: ShiftKind::Logical { opc: 3 },
            ..
        } => FlagClass::Producer,
        Decoded::MovWide {
            kind: MovKind::Movz,
            ..
        }
        | Decoded::Adr { imm: 0, .. }
        | Decoded::Branch { .. }
        | Decoded::BranchReg { .. }
        | Decoded::Hint => FlagClass::Neutral,
        _ => FlagClass::Clobberer,
    };
    match class {
        FlagClass::Consumer | FlagClass::Clobberer => ctx.flush_flags(buf),
        FlagClass::Producer => {
            ctx.flags_pending = None;
        }
        FlagClass::Neutral => {}
    }

    // Helper for conditional-boundary exits (engine mode): taken edge via
    // a local trampoline to a linkage slot; not-taken falls through to the
    // dispatcher exit for the next guest PC.
    macro_rules! engine_cond_boundary {
        ($cc:expr, $target:expr, $next_pc:expr) => {{
            let tramp = 30_000 + (idx as u32) * 2;
            buf.jcc_label($cc, tramp);
            ctx.emit_exit_imm(buf, EXIT_NEXT, $next_pc);
            buf.mark_label(tramp);
            ctx.emit_slot_jmp(buf, $target);
        }};
    }

    match d {
        Decoded::Hint => {
            buf.nop();
            Ok(())
        }
        Decoded::MovWide {
            sf,
            kind,
            hw,
            imm16,
            rd,
        } => {
            let shifted = u64::from(imm16) << (hw * 16);
            match kind {
                MovKind::Movz => {
                    buf.mov_imm(Reg::Rax, shifted as i64, OpSize::Q);
                }
                MovKind::Movn => {
                    buf.mov_imm(Reg::Rcx, shifted as i64, OpSize::Q);
                    buf.alu_imm(AluOp::Xor, Reg::Rcx, -1, OpSize::Q);
                    if sf {
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::Q);
                    } else {
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::D);
                    }
                }
                MovKind::Movk => {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rd, false);
                    buf.mov_imm(Reg::Rcx, !(0xFFFFu64 << (hw * 16)) as i64, OpSize::Q);
                    buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                    buf.mov_imm(Reg::Rcx, shifted as i64, OpSize::Q);
                    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                    if !sf {
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rax), OpSize::D);
                    }
                }
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            }
            Ok(())
        }
        Decoded::AddSubImm {
            sf,
            sub,
            set_flags,
            imm,
            rn,
            rd,
        } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
            let op = if sub { AluOp::Sub } else { AluOp::Add };
            if imm <= i32::MAX as u64 {
                buf.alu_imm(op, Reg::Rax, imm as i64, size(sf));
            } else {
                buf.mov_imm(Reg::Rcx, imm as i64, OpSize::Q);
                buf.alu_reg(op, Operand::Reg(Reg::Rax), Reg::Rcx, size(sf));
            }
            if set_flags {
                ctx.flags_pending = Some(sub);
                store_guest(buf, Reg::Rax, rd, false);
                if rd != 31 {
                    ctx.cache.note_store(rd, false, Reg::Rax);
                }
            } else {
                store_guest(buf, Reg::Rax, rd, true);
                ctx.cache.note_store(rd, true, Reg::Rax);
            }
            Ok(())
        }
        Decoded::LogicalImm {
            sf,
            opc,
            imm,
            rn,
            rd,
        } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            buf.mov_imm(Reg::Rcx, imm as i64, OpSize::Q);
            let op = match opc {
                0 | 3 => AluOp::And,
                1 => AluOp::Or,
                _ => AluOp::Xor,
            };
            buf.alu_reg(op, Operand::Reg(Reg::Rax), Reg::Rcx, size(sf));
            if opc == 3 {
                ctx.flags_pending = Some(false);
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            }
            Ok(())
        }
        Decoded::ShiftedReg {
            sf,
            kind,
            shift_type,
            imm6,
            rm,
            rn,
            rd,
        } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
            let width = if sf { 64 } else { 32 };
            if imm6 > 0 {
                ctx.cache.invalidate_host(Reg::Rcx);
            }
            match shift_type {
                0 => {
                    if imm6 > 0 {
                        buf.shift_imm(ShiftOp::Shl, Reg::Rcx, imm6 as u8, size(sf));
                    }
                }
                1 => {
                    if imm6 > 0 {
                        buf.shift_imm(ShiftOp::Shr, Reg::Rcx, imm6 as u8, size(sf));
                    }
                }
                2 => {
                    if imm6 > 0 {
                        buf.shift_imm(ShiftOp::Sar, Reg::Rcx, imm6 as u8, size(sf));
                    }
                }
                3 => {
                    if matches!(kind, ShiftKind::AddSub { .. }) {
                        return Err(unsupported("ROR shift in ADD/SUB shifted register"));
                    }
                    if imm6 > 0 {
                        buf.shift_imm(ShiftOp::Rol, Reg::Rcx, (width - imm6) as u8, size(sf));
                    }
                }
                _ => unreachable!(),
            }
            let (op, set_flags, sp_aware, invert_carry) = match kind {
                ShiftKind::AddSub { sub, set_flags } => (
                    if sub { AluOp::Sub } else { AluOp::Add },
                    set_flags,
                    !set_flags,
                    sub,
                ),
                ShiftKind::Logical { opc } => (
                    match opc {
                        0 | 3 => AluOp::And,
                        1 => AluOp::Or,
                        _ => AluOp::Xor,
                    },
                    opc == 3,
                    false,
                    false,
                ),
            };
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, sp_aware);
            buf.alu_reg(op, Operand::Reg(Reg::Rax), Reg::Rcx, size(sf));
            if set_flags {
                ctx.flags_pending = Some(invert_carry);
            }
            store_guest(buf, Reg::Rax, rd, sp_aware);
            if rd != 31 || sp_aware {
                ctx.cache.note_store(rd, sp_aware, Reg::Rax);
            }
            Ok(())
        }
        Decoded::AddSubExtended { .. } => {
            Err(unsupported("ADD/SUB extended register (later lowering)"))
        }
        Decoded::Multiply {
            sf,
            kind,
            rm,
            ra,
            rn,
            rd,
        } => {
            let (sub, wide) = match kind {
                MulKind::Madd { sub } => (sub, false),
                MulKind::Smaddl { sub } => (sub, true),
                MulKind::Umaddl { sub } => (sub, true),
            };
            load_guest_c(buf, &mut ctx.cache, Reg::Rdx, ra, false);
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            if wide {
                match kind {
                    MulKind::Smaddl { .. } => {
                        buf.movsxd(Reg::Rax, Operand::Reg(Reg::Rax));
                    }
                    _ => buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rax), OpSize::D),
                }
            }
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
            if wide {
                match kind {
                    MulKind::Smaddl { .. } => {
                        buf.movsxd(Reg::Rcx, Operand::Reg(Reg::Rcx));
                    }
                    _ => buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rcx), OpSize::D),
                }
            }
            let w = if wide { OpSize::Q } else { size(sf) };
            buf.imul_reg(Reg::Rax, Reg::Rcx, w);
            if sub {
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rdx), Reg::Rax, w);
                buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rdx), OpSize::Q);
            } else {
                buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rdx, w);
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            }
            Ok(())
        }
        Decoded::Csel {
            sf,
            kind,
            rm,
            cond,
            rn,
            rd,
        } => {
            let taken_label = 10_000 + (idx as u32) * 2;
            let done_label = taken_label + 1;
            emit_cond_true(buf, cond);
            ctx.cache.invalidate();
            buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
            buf.jcc_label(Cc::Ne, taken_label);
            match kind {
                CselKind::Sel => load_guest_c(buf, &mut ctx.cache, Reg::Rax, rm, false),
                CselKind::Inc => {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                    buf.alu_imm(AluOp::Add, Reg::Rax, 1, size(sf));
                }
                CselKind::Inv => {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rm, false);
                    buf.alu_imm(AluOp::Xor, Reg::Rax, -1, size(sf));
                }
                CselKind::Neg => {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rm, false);
                    buf.alu_imm(AluOp::Xor, Reg::Rax, -1, size(sf));
                    buf.alu_imm(AluOp::Add, Reg::Rax, 1, size(sf));
                }
            }
            buf.jmp_label(done_label);
            buf.mark_label(taken_label);
            match kind {
                CselKind::Sel | CselKind::Inv | CselKind::Neg => {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false)
                }
                CselKind::Inc => load_guest_c(buf, &mut ctx.cache, Reg::Rax, rm, false),
            }
            buf.mark_label(done_label);
            if !sf {
                buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rax), OpSize::D);
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            }
            Ok(())
        }
        Decoded::Adr { adrp, imm, rd } => {
            let base = if adrp { pc & !0xFFF } else { pc };
            buf.mov_imm(Reg::Rax, base as i64, OpSize::Q);
            if imm != 0 {
                if imm >= i32::MIN as i64 && imm <= i32::MAX as i64 {
                    buf.alu_imm(AluOp::Add, Reg::Rax, imm, OpSize::Q);
                } else {
                    buf.mov_imm(Reg::Rcx, imm, OpSize::Q);
                    buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
                }
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            }
            Ok(())
        }
        Decoded::Branch { link, imm_words } => {
            let target = pc.wrapping_add((i64::from(imm_words) * 4) as u64);
            if link {
                buf.mov_imm(Reg::Rax, (pc + 4) as i64, OpSize::Q);
                store_guest(buf, Reg::Rax, 30, false);
                ctx.cache.note_store(30, false, Reg::Rax);
            }
            match ctx.mode {
                LowerMode::Legacy => {
                    let label =
                        resolve_target(&ctx.pc_to_label, ctx.end_label, ctx.end_pc, pc, target)?;
                    ctx.flush_flags(buf);
                    buf.jmp_label(label);
                }
                LowerMode::Engine => {
                    ctx.flush_flags(buf);
                    if let Some(&label) = ctx.pc_to_label.get(&target) {
                        buf.jmp_label(label);
                    } else {
                        ctx.emit_slot_jmp(buf, target);
                    }
                }
            }
            Ok(())
        }
        Decoded::BranchCond { cond, imm_words } => {
            let target = pc.wrapping_add((i64::from(imm_words) * 4) as u64);
            let internal = ctx.pc_to_label.get(&target).copied();
            emit_cond_true(buf, cond);
            ctx.cache.invalidate();
            buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
            match (ctx.mode, internal) {
                (_, Some(label)) => buf.jcc_label(Cc::Ne, label),
                (LowerMode::Engine, None) => {
                    engine_cond_boundary!(Cc::Ne, target, pc + 4);
                }
                (LowerMode::Legacy, None) => {
                    let label =
                        resolve_target(&ctx.pc_to_label, ctx.end_label, ctx.end_pc, pc, target)?;
                    buf.jcc_label(Cc::Ne, label);
                }
            }
            Ok(())
        }
        Decoded::CompareBranch {
            sf,
            nonzero,
            imm_words,
            rt,
        } => {
            let target = pc.wrapping_add((i64::from(imm_words) * 4) as u64);
            let internal = ctx.pc_to_label.get(&target).copied();
            let cc = if nonzero { Cc::Ne } else { Cc::E };
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rt, false);
            buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, size(sf));
            match (ctx.mode, internal) {
                (_, Some(label)) => buf.jcc_label(cc, label),
                (LowerMode::Engine, None) => {
                    engine_cond_boundary!(cc, target, pc + 4);
                }
                (LowerMode::Legacy, None) => {
                    let label =
                        resolve_target(&ctx.pc_to_label, ctx.end_label, ctx.end_pc, pc, target)?;
                    buf.jcc_label(cc, label);
                }
            }
            Ok(())
        }
        Decoded::TestBranch {
            nonzero,
            bit,
            imm_words,
            rt,
        } => {
            let target = pc.wrapping_add((i64::from(imm_words) * 4) as u64);
            let internal = ctx.pc_to_label.get(&target).copied();
            let cc = if nonzero { Cc::Ne } else { Cc::E };
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rt, false);
            buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
            if bit > 0 {
                buf.shift_imm(ShiftOp::Shr, Reg::Rcx, bit as u8, OpSize::Q);
            }
            buf.test_imm(Reg::Rcx, 1, OpSize::Q);
            match (ctx.mode, internal) {
                (_, Some(label)) => buf.jcc_label(cc, label),
                (LowerMode::Engine, None) => {
                    engine_cond_boundary!(cc, target, pc + 4);
                }
                (LowerMode::Legacy, None) => {
                    let label =
                        resolve_target(&ctx.pc_to_label, ctx.end_label, ctx.end_pc, pc, target)?;
                    buf.jcc_label(cc, label);
                }
            }
            Ok(())
        }
        Decoded::BranchReg { link, is_ret, rn } => {
            if ctx.mode == LowerMode::Engine {
                ctx.flush_flags(buf);
                if is_ret {
                    let ret_reg = if rn == 31 { 30 } else { rn };
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, ret_reg, false);
                    ctx.emit_exit_in_rax(buf, EXIT_RETURN);
                } else {
                    if link {
                        load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rn, false);
                        buf.mov_imm(Reg::Rax, (pc + 4) as i64, OpSize::Q);
                        store_guest(buf, Reg::Rax, 30, false);
                        buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::Q);
                    } else {
                        load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                    }
                    ctx.emit_exit_in_rax(buf, EXIT_INDIRECT);
                }
                return Ok(());
            }
            if !is_ret {
                return Err(unsupported("indirect branch BR/BLR in baseline slice"));
            }
            ctx.flush_flags(buf);
            let ret_reg = if rn == 31 { 30 } else { rn };
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, ret_reg, false);
            buf.mov_to(Operand::Mem(Mem::new(STATE, PC_DISP)), Reg::Rax, OpSize::Q);
            emit_return_x0(buf);
            Ok(())
        }
        Decoded::LoadStoreUnsigned {
            size_log2,
            kind,
            offset,
            rn,
            rt,
            fp,
        } => {
            if fp {
                return Err(unsupported("FP/SIMD load/store in baseline slice"));
            }
            lower_ldst(buf, ctx, pc, idx, size_log2, kind, rn, rt, offset as i64)
        }
        Decoded::LoadStoreUnscaled {
            size_log2,
            kind,
            imm9,
            mode,
            rn,
            rt,
            fp,
        } => {
            if fp {
                return Err(unsupported("FP/SIMD load/store in baseline slice"));
            }
            if mode != 0 {
                return Err(unsupported("pre/post-index load/store in baseline slice"));
            }
            lower_ldst(buf, ctx, pc, idx, size_log2, kind, rn, rt, imm9)
        }
    }
}

/// Lower a GPR load/store with a constant signed byte offset from `rn`.
/// Host address = MEM_BASE + (guest_addr - MEM_VA), computed in rax.
/// In engine mode with a known memory length, the guest address is
/// bounds-checked natively first (`(addr - mem_va) <= len - access`,
/// unsigned, which also rejects below-base wraps); a violation exits via
/// EXIT_MEMORY_FAULT with `state.pc` set to this instruction.
#[allow(clippy::too_many_arguments)]
fn lower_ldst(
    buf: &mut CodeBuffer,
    ctx: &mut LowerCtx,
    pc: u64,
    idx: usize,
    size_log2: u32,
    kind: LdStKind,
    rn: u8,
    rt: u8,
    offset: i64,
) -> Result<(), TranslateError> {
    let access = 1usize << size_log2;
    let access_size = match access {
        1 => OpSize::B,
        2 => OpSize::W,
        4 => OpSize::D,
        _ => OpSize::Q,
    };
    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
    if offset != 0 {
        buf.alu_imm(AluOp::Add, Reg::Rax, offset, OpSize::Q);
        ctx.cache.invalidate_host(Reg::Rax);
    }
    if let Some(mem_len) = ctx.mem_len {
        debug_assert_eq!(ctx.mode, LowerMode::Engine);
        let max_off = mem_len.saturating_sub(access as u64);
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
    buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), MEM_VA, OpSize::Q);
    buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), MEM_BASE, OpSize::Q);
    ctx.cache.invalidate_host(Reg::Rax);
    let addr = Operand::Mem(Mem::new(Reg::Rax, 0));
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
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
