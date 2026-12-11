//! Baseline ARM64 → x86-64 translator (vertical slice) and its native
//! execution contract.
//!
//! Contract (see `docs/architecture/translation.md` + ADR-0001):
//! a translated block is a native function
//! `extern "system" fn(state: *mut GuestState, mem_base: *const u8, mem_va: u64) -> u64`
//! (SysV: rdi/rsi/rdx; Win64: rcx/rdx/r8 — the prologue moves the argument
//! registers into callee-saved `rbx`/`r12`/`r13`, which it preserves, saves
//! `rsi`/`rdi` (FP lowering uses RSI as a GPR scratch), and
//! saves/restores callee-saved `xmm6`–`xmm15` around the body because the
//! FP/SIMD lowering uses the whole XMM file as scratch).
//! Guest registers live in [`GuestState`]; the baseline lowering loads
//! operands into host scratch registers (`rax`/`rcx`/`rdx`/`r8`–`r11`,
//! all caller-saved and clobberable under the internal convention) per
//! instruction — no interpreter calls are emitted, ever. Guest memory
//! accesses are translated as `mem_base + (guest_va - mem_va)`; in engine
//! mode every access is bounds-checked against `[mem_va, mem_va + mem_len)`.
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

// SAFETY: only called with pointers to generated code whose signature
// matches this type; callers uphold the state/mem contract.
type NativeFn = unsafe extern "system" fn(*mut GuestState, *const u8, u64, u64) -> u64;

/// Engine exit codes returned in rax by engine-mode blocks.
pub(super) const EXIT_NEXT: u32 = 0;
pub(super) const EXIT_RETURN: u32 = 1;
pub(super) const EXIT_INDIRECT: u32 = 2;
pub(super) const EXIT_MEMORY_FAULT: u32 = 3;
/// Block-entry budget gate tripped: `state.budget_remaining` went
/// negative before executing the block at `state.pc`.
pub(super) const EXIT_BUDGET: u32 = 4;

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
    pub next_label: u32,
    /// Arena host base address (engine mode; epilogue stub lives at +0).
    pub arena_base: u64,
    pub block_off: usize,
}

impl LowerCtx {
    pub(super) fn flush_flags(&mut self, buf: &mut CodeBuffer) {
        if let Some(invert) = self.flags_pending.take() {
            emit_capture_flags(buf, invert);
            // Capture uses rcx/rdx/r8/r9/r10 as temps (rax is preserved).
            self.cache.invalidate_host(Reg::Rcx);
            self.cache.invalidate_host(Reg::Rdx);
            self.cache.invalidate_host(Reg::R8);
            self.cache.invalidate_host(Reg::R9);
            self.cache.invalidate_host(Reg::R10);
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
    /// Offset just after the prologue (engine mode: the budget gate,
    /// which falls through to the first guest instruction).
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
    // Backward-target indices (target at or before the branching
    // instruction): internal loop headers. Engine mode emits a
    // budget gate at these labels so in-block loops still reach
    // the dispatcher (budget/quantum) instead of spinning host-side.
    let mut backward_idxs: HashSet<usize> = HashSet::new();
    for (i, (pc, _, d)) in instrs.iter().enumerate() {
        if let Some(t) = branch_target_of(*pc, *d)
            && let Some(&ti) = pc_to_label.get(&t)
        {
            target_idxs.insert(ti as usize);
            if ti as usize <= i {
                backward_idxs.insert(ti as usize);
            }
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
        next_label: 100_000,
        arena_base,
        block_off,
    };
    let mut buf = CodeBuffer::new();
    // Prologue (internal calling convention).
    buf.push_reg(STATE);
    buf.push_reg(MEM_BASE);
    buf.push_reg(MEM_VA);
    // Preserve Win64 callee-saved RSI/RDI: FP compare lowering uses
    // RSI as a GPR scratch for FP absolute-value masks.
    buf.push_reg(Reg::Rdi);
    buf.push_reg(Reg::Rsi);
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
    // Preserve callee-saved XMM6..XMM15 (see module contract): the body
    // may use the whole XMM file as scratch.
    emit_xmm_saves(&mut buf);
    let entry_disp = buf.len();
    // Label 0 (first instruction) binds at the block entry itself,
    // i.e. BEFORE the budget gate below. An internal jump to the
    // first instruction (self-loop / loop header at block start)
    // must re-run the gate; marking label 0 after the gate let
    // such loops bypass it and spin in host code forever.
    buf.mark_label(0);
    if mode == LowerMode::Engine {
        // Budget gate at the post-prologue entry: chained edges and
        // dispatcher entries both land here, so looping through
        // chained blocks still decrements. Block-granular: the gate
        // refuses to start a block that would cross the budget, so
        // executed instructions never exceed it (under-execution at
        // the boundary is < MAX_BLOCK_INSTRS). rax is scratch here
        // (register cache is invalid at block entry by construction).
        let body_label = ctx.fresh_label();
        buf.mov_from(
            Reg::Rax,
            Operand::Mem(Mem::new(STATE, BUDGET_DISP)),
            OpSize::Q,
        );
        buf.alu_imm(AluOp::Sub, Reg::Rax, instrs.len() as i64, OpSize::Q);
        buf.mov_to(
            Operand::Mem(Mem::new(STATE, BUDGET_DISP)),
            Reg::Rax,
            OpSize::Q,
        );
        buf.jcc_label(Cc::Ns, body_label);
        ctx.emit_exit_imm(&mut buf, EXIT_BUDGET, instrs[0].0);
        buf.mark_label(body_label);
    }
    for (idx, (pc, word, d)) in instrs.iter().enumerate() {
        if idx == 0 {
            // Label 0 already bound at the block entry (see above);
            // fallthrough from the prologue/gate runs this first
            // instruction directly.
        } else if mode == LowerMode::Engine && backward_idxs.contains(&idx) {
            // Mid-block loop header: fallthrough jumps OVER the
            // gate; backward/internal jumps land on it and are
            // charged before re-executing the loop body. Exit
            // resumes at the header PC (write-through state).
            let skip_label = ctx.fresh_label();
            buf.jmp_label(skip_label);
            buf.mark_label(idx as u32);
            let ok_label = ctx.fresh_label();
            buf.mov_from(
                Reg::Rax,
                Operand::Mem(Mem::new(STATE, BUDGET_DISP)),
                OpSize::Q,
            );
            buf.alu_imm(AluOp::Sub, Reg::Rax, instrs.len() as i64, OpSize::Q);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, BUDGET_DISP)),
                Reg::Rax,
                OpSize::Q,
            );
            buf.jcc_label(Cc::Ns, ok_label);
            ctx.emit_exit_imm(&mut buf, EXIT_BUDGET, *pc);
            buf.mark_label(ok_label);
            buf.mark_label(skip_label);
        } else {
            buf.mark_label(idx as u32);
        }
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
    emit_xmm_restores(buf);
    buf.pop_reg(Reg::Rsi);
    buf.pop_reg(Reg::Rdi);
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
        Decoded::AddSubExtended {
            set_flags: true, ..
        } => FlagClass::Producer,
        Decoded::ShiftedReg {
            kind: ShiftKind::Logical { opc: 3, .. },
            ..
        } => FlagClass::Producer,
        Decoded::MovWide {
            kind: MovKind::Movz,
            ..
        }
        | Decoded::Adr { imm: 0, .. }
        | Decoded::Branch { .. }
        | Decoded::BranchReg { .. }
        | Decoded::Hint
        | Decoded::Barrier => FlagClass::Neutral,
        _ => FlagClass::Clobberer,
    };
    // FP/SIMD arms use GPR scratch registers (rax/rcx/rdx/r8) as temps
    // for immediates, masks and lane staging; any cached guest-register
    // residency in those registers is invalid across them. This must
    // cover every FP/SIMD arm with GPR scratch usage (Dp2/Dp3/Compare
    // included): a missed arm forwards stale scratch as a guest value.
    if matches!(
        d,
        Decoded::SimdCopy { .. }
            | Decoded::SimdModImm { .. }
            | Decoded::SimdLogical { .. }
            | Decoded::SimdThreeSame { .. }
            | Decoded::SimdMisc { .. }
            | Decoded::SimdCmpZero { .. }
            | Decoded::FpConv { .. }
            | Decoded::FpDp1 { .. }
            | Decoded::FpDp2 { .. }
            | Decoded::FpDp3 { .. }
            | Decoded::FpCompare { .. }
            | Decoded::FpMovImm { .. }
    ) {
        ctx.cache.invalidate();
    }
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
        Decoded::Barrier => {
            // DMB/DSB/ISB: nop ONLY under the current
            // single-threaded execution model. Concurrent guest
            // execution would require real barrier semantics
            // (ARM DDI0487); do not reuse this lowering there.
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
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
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
            // Immediate form: Rn=31 is SP when not flag-setting,
            // ZR for ADDS/SUBS (CMP/CMN).
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, !set_flags);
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
                } else {
                    ctx.cache.invalidate_host(Reg::Rax);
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
            // Logical immediate: Rn=31 is always ZR (all four
            // forms); Rd=31 is SP for AND/ORR/EOR (opc 0,1,2) and
            // ZR for ANDS (opc=3) - ARM pseudocode: `if d == 31
            // then SP = ZeroExtend(result)`. Regression: `and sp,
            // x9, #~0x7f` frame alignment was discarded,
            // collapsing guest frames.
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
                store_guest(buf, Reg::Rax, rd, false);
                if rd != 31 {
                    ctx.cache.note_store(rd, false, Reg::Rax);
                } else {
                    ctx.cache.invalidate_host(Reg::Rax);
                }
            } else {
                // AND/ORR/EOR immediate: Rd=31 writes SP.
                store_guest(buf, Reg::Rax, rd, true);
                ctx.cache.note_store(rd, true, Reg::Rax);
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
            if matches!(kind, ShiftKind::Logical { inv: true, .. }) {
                // BIC/ORN/EON/BICS: invert the shifted Rm operand.
                buf.alu_imm(AluOp::Xor, Reg::Rcx, -1, size(sf));
                ctx.cache.invalidate_host(Reg::Rcx);
            }
            let (op, set_flags, sp_aware, invert_carry) = match kind {
                ShiftKind::AddSub { sub, set_flags } => (
                    if sub { AluOp::Sub } else { AluOp::Add },
                    set_flags,
                    // Shifted-register ADD/SUB has no SP operand: X31
                    // is ZR for Rn and Rd in both flag-setting and
                    // non-flag-setting forms (SP exists only in the
                    // immediate and extended-register encodings).
                    // Treating Rn=31 as SP here made `neg w0, w19`
                    // (SUB W0, ZR, W19) compute SP-W19 in _uv_mutex_init,
                    // failing NodeMobile's CHECK_EQ(uv_mutex_init) gate.
                    false,
                    sub,
                ),
                ShiftKind::Logical { opc, .. } => (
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
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
            }
            Ok(())
        }
        Decoded::AddSubExtended {
            sf,
            sub,
            set_flags,
            rm,
            option,
            imm3,
            rn,
            rd,
        } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
            match option {
                0b000 => {
                    buf.movzx(Reg::Rcx, Operand::Reg(Reg::Rcx), OpSize::B);
                }
                0b001 => {
                    buf.movzx(Reg::Rcx, Operand::Reg(Reg::Rcx), OpSize::W);
                }
                0b010 => {
                    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rcx), OpSize::D);
                }
                0b011 => {}
                0b100 => {
                    buf.movsx(Reg::Rcx, Operand::Reg(Reg::Rcx), OpSize::B);
                }
                0b101 => {
                    buf.movsx(Reg::Rcx, Operand::Reg(Reg::Rcx), OpSize::W);
                }
                0b110 => {
                    buf.movsxd(Reg::Rcx, Operand::Reg(Reg::Rcx));
                }
                _ => {}
            }
            if imm3 > 0 {
                buf.shift_imm(ShiftOp::Shl, Reg::Rcx, imm3 as u8, OpSize::Q);
            }
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, !set_flags);
            let op = if sub { AluOp::Sub } else { AluOp::Add };
            buf.alu_reg(op, Operand::Reg(Reg::Rax), Reg::Rcx, size(sf));
            if set_flags {
                ctx.flags_pending = Some(sub);
                store_guest(buf, Reg::Rax, rd, false);
                if rd != 31 {
                    ctx.cache.note_store(rd, false, Reg::Rax);
                } else {
                    ctx.cache.invalidate_host(Reg::Rax);
                }
            } else {
                store_guest(buf, Reg::Rax, rd, true);
                ctx.cache.note_store(rd, true, Reg::Rax);
            }
            Ok(())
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
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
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
                    // CSINC false-branch: Rm + 1 (ARM pseudocode:
                    // cond ? Rn : Rm+1).
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rm, false);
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
                // CSINC true-branch: Rn (no increment).
                CselKind::Inc => load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false),
            }
            buf.mark_label(done_label);
            if !sf {
                buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rax), OpSize::D);
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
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
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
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
            ctx.cache.invalidate_host(Reg::Rcx);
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
        Decoded::FpMovImm { ftype, imm8, rd } => {
            let bits = match ftype {
                0 => crate::isa::expand_fp_imm(imm8, 8, 23),
                1 => crate::isa::expand_fp_imm(imm8, 11, 52),
                _ => crate::isa::expand_fp_imm(imm8, 5, 10),
            };
            buf.mov_imm(Reg::Rax, bits as i64, OpSize::Q);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, v_disp(rd))),
                Reg::Rax,
                OpSize::Q,
            );
            buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, v_disp(rd) + 8)),
                Reg::Rax,
                OpSize::Q,
            );
            Ok(())
        }
        Decoded::FpDp2 {
            ftype,
            opcode,
            rm,
            rn,
            rd,
        } => {
            if ftype == 3 {
                return Err(unsupported("half-precision FP arithmetic in slice"));
            }
            let is_d = ftype == 1;
            let p = if is_d { 0xF2 } else { 0xF3 };
            load_fp_into(buf, Reg::Rax, rn, ftype);
            load_fp_into(buf, Reg::Rcx, rm, ftype);
            match opcode {
                0 => buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx)),
                1 => buf.fp_arith(p, 0x5E, Reg::Rax, Operand::Reg(Reg::Rcx)),
                2 => buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx)),
                3 => buf.fp_arith(p, 0x5C, Reg::Rax, Operand::Reg(Reg::Rcx)),
                4 => emit_fp_maxmin(buf, ctx, ftype, false, false),
                5 => emit_fp_maxmin(buf, ctx, ftype, true, false),
                6 => emit_fp_maxmin(buf, ctx, ftype, false, true),
                7 => emit_fp_maxmin(buf, ctx, ftype, true, true),
                8 => {
                    buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
                    emit_sign_xor(buf, Reg::Rax, Reg::Rdx, Reg::Rdi, ftype);
                }
                _ => return Err(unsupported("FP DP2 opcode not in slice")),
            }
            store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if is_d { 8 } else { 4 });
            Ok(())
        }
        Decoded::FpDp3 {
            ftype,
            neg,
            sub,
            rm,
            ra,
            rn,
            rd,
        } => {
            if ftype == 3 {
                return Err(unsupported("half-precision FP fused ops in slice"));
            }
            let is_d = ftype == 1;
            let p = if is_d { 0xF2 } else { 0xF3 };
            load_fp_into(buf, Reg::Rax, rn, ftype);
            load_fp_into(buf, Reg::Rcx, rm, ftype);
            load_fp_into(buf, Reg::Rdx, ra, ftype);
            buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
            if neg {
                // Temp must not be xmm2: it holds the accumulator operand.
                emit_sign_xor(buf, Reg::Rax, Reg::Rdi, Reg::Rsi, ftype);
            }
            buf.fp_arith(
                p,
                if sub { 0x5C } else { 0x58 },
                Reg::Rax,
                Operand::Reg(Reg::Rdx),
            );
            store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if is_d { 8 } else { 4 });
            Ok(())
        }
        Decoded::FpDp1 { ftype, grp, rn, rd } => {
            if ftype == 3 {
                return Err(unsupported("half-precision FP DP1 in slice"));
            }
            let is_d = ftype == 1;
            let p = if is_d { 0xF2 } else { 0xF3 };
            load_fp_into(buf, Reg::Rax, rn, ftype);
            let mut dest_ftype = ftype;
            match grp {
                0b000000 => {}
                0b000001 => {
                    // FABS
                    if is_d {
                        buf.mov_imm(Reg::Rcx, 0x7FFF_FFFF_FFFF_FFFFu64 as i64, OpSize::Q);
                        buf.movq_xmm_gpr(Reg::Rcx, Reg::Rcx, true);
                        buf.andpd(Reg::Rax, Operand::Reg(Reg::Rcx));
                    } else {
                        buf.mov_imm(Reg::Rcx, 0x7FFF_FFFFu32 as i32 as i64, OpSize::D);
                        buf.movq_xmm_gpr(Reg::Rcx, Reg::Rcx, false);
                        buf.andps(Reg::Rax, Operand::Reg(Reg::Rcx));
                    }
                }
                0b000010 => emit_sign_xor(buf, Reg::Rax, Reg::Rdx, Reg::Rdi, ftype),
                0b000011 => {
                    buf.fp_arith(p, 0x51, Reg::Rax, Operand::Reg(Reg::Rax));
                }
                0b001000 | 0b001110 | 0b001111 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                    }
                }
                0b001001 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 1);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 1);
                    }
                }
                0b001010 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 2);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 2);
                    }
                }
                0b001011 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                    }
                }
                0b001100 => emit_frint_away(buf, ctx, ftype),
                0b010000 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                        buf.cvttsd2si(Reg::Rax, Operand::Reg(Reg::Rax), false);
                        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                        buf.cvttss2si(Reg::Rax, Operand::Reg(Reg::Rax), false);
                        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    }
                }
                0b010001 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                        buf.cvttsd2si(Reg::Rax, Operand::Reg(Reg::Rax), false);
                        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                        buf.cvttss2si(Reg::Rax, Operand::Reg(Reg::Rax), false);
                        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    }
                }
                0b010010 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                        buf.cvttsd2si(Reg::Rax, Operand::Reg(Reg::Rax), true);
                        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), true);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 3);
                        buf.cvttss2si(Reg::Rax, Operand::Reg(Reg::Rax), true);
                        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), true);
                    }
                }
                0b010011 => {
                    if is_d {
                        buf.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                        buf.cvttsd2si(Reg::Rax, Operand::Reg(Reg::Rax), true);
                        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), true);
                    } else {
                        buf.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 0);
                        buf.cvttss2si(Reg::Rax, Operand::Reg(Reg::Rax), true);
                        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), true);
                    }
                }
                0b000100 | 0b000101 | 0b000111 => {
                    dest_ftype = match (ftype, grp & 0x3) {
                        (0, 1) => {
                            buf.fp_arith(0xF3, 0x5A, Reg::Rax, Operand::Reg(Reg::Rax));
                            1
                        }
                        (1, 0) => {
                            buf.fp_arith(0xF2, 0x5A, Reg::Rax, Operand::Reg(Reg::Rax));
                            0
                        }
                        _ => return Err(unsupported("FP precision conversion shape")),
                    };
                }
                _ => return Err(unsupported("FP DP1 group not in slice")),
            }
            store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if dest_ftype == 1 { 8 } else { 4 });
            Ok(())
        }
        Decoded::FpCompare {
            ftype,
            rm,
            rn,
            ccmp,
            cond,
            nzcv_imm,
            zero,
        } => {
            if ftype == 3 {
                return Err(unsupported("half-precision FP compare in slice"));
            }
            let is_d = ftype == 1;
            if ccmp {
                // Evaluate the condition FIRST: emit_cond_true writes
                // its 0/1 result into Rax, which is also xmm0 — loading
                // Rn into xmm0 beforehand (previous order) destroyed
                // the operand and compared the condition bits instead.
                emit_cond_true(buf, cond);
                ctx.cache.invalidate();
                buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
                let cmp_label = ctx.fresh_label();
                let done_label = ctx.fresh_label();
                buf.jcc_label(Cc::Ne, cmp_label);
                buf.mov_imm(Reg::Rax, nzcv_imm as i64, OpSize::D);
                buf.mov_to(
                    Operand::Mem(Mem::new(STATE, NZCV_DISP)),
                    Reg::Rax,
                    OpSize::D,
                );
                buf.jmp_label(done_label);
                buf.mark_label(cmp_label);
                load_fp_into(buf, Reg::Rax, rn, ftype);
                if zero {
                    buf.pxor(Reg::Rcx, Reg::Rcx);
                } else {
                    load_fp_into(buf, Reg::Rcx, rm, ftype);
                }
                emit_fp_compare_to_nzcv(buf, ctx, is_d);
                buf.mark_label(done_label);
                ctx.flags_pending = None;
                return Ok(());
            }
            load_fp_into(buf, Reg::Rax, rn, ftype);
            if zero {
                buf.pxor(Reg::Rcx, Reg::Rcx);
            } else {
                load_fp_into(buf, Reg::Rcx, rm, ftype);
            }
            emit_fp_compare_to_nzcv(buf, ctx, is_d);
            ctx.flags_pending = None;
            Ok(())
        }
        Decoded::FpConv {
            sf,
            ftype,
            rmode,
            opcode,
            rn,
            rd,
        } => {
            let is_d = ftype == 1;
            match opcode {
                7 => {
                    // FMOV general: GPR -> FP low bits.
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                    if ftype == 3 {
                        buf.alu_imm(AluOp::And, Reg::Rax, 0xFFFF, OpSize::D);
                        buf.movq_xmm_gpr(Reg::Rax, Reg::Rax, false);
                        store_fp_scalar_from_xmm(buf, rd, Reg::Rax, 4);
                    } else if sf {
                        buf.movq_xmm_gpr(Reg::Rax, Reg::Rax, true);
                        store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if is_d { 8 } else { 4 });
                    } else {
                        buf.movq_xmm_gpr(Reg::Rax, Reg::Rax, false);
                        store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if is_d { 8 } else { 4 });
                    }
                }
                6 => {
                    // FMOV general: FP -> GPR low bits.
                    if ftype == 3 {
                        buf.movzx(
                            Reg::Rax,
                            Operand::Mem(Mem::new(STATE, v_disp(rn))),
                            OpSize::W,
                        );
                    } else {
                        load_fp_into(buf, Reg::Rax, rn, ftype);
                        buf.movq_gpr_xmm(Reg::Rax, Reg::Rax, sf && is_d);
                    }
                    store_guest(buf, Reg::Rax, rd, false);
                    if rd != 31 {
                        ctx.cache.note_store(rd, false, Reg::Rax);
                    } else {
                        ctx.cache.invalidate_host(Reg::Rax);
                    }
                }
                2 => {
                    // SCVTF
                    if ftype == 3 {
                        return Err(unsupported("half-precision SCVTF in slice"));
                    }
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                    if is_d {
                        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), sf);
                    } else {
                        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), sf);
                    }
                    store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if is_d { 8 } else { 4 });
                }
                3 => {
                    // UCVTF: 32-bit unsigned via sign-split; 64-bit via helper.
                    if ftype == 3 {
                        return Err(unsupported("UCVTF half in slice"));
                    }
                    if sf {
                        load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                        emit_ucvtf64(buf, ctx, ftype);
                        store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if is_d { 8 } else { 4 });
                        return Ok(());
                    }
                    load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                    let small_label = ctx.fresh_label();
                    let done_label = ctx.fresh_label();
                    buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::D);
                    buf.jcc_label(Cc::Ns, small_label);
                    buf.alu_imm(AluOp::Sub, Reg::Rax, i32::MIN as i64, OpSize::D);
                    if is_d {
                        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    } else {
                        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    }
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
                    if is_d {
                        buf.fp_arith(0xF2, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx));
                    } else {
                        buf.fp_arith(0xF3, 0x58, Reg::Rax, Operand::Reg(Reg::Rcx));
                    }
                    buf.jmp_label(done_label);
                    buf.mark_label(small_label);
                    if is_d {
                        buf.cvtsi2sd(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    } else {
                        buf.cvtsi2ss(Reg::Rax, Operand::Reg(Reg::Rax), false);
                    }
                    buf.mark_label(done_label);
                    store_fp_scalar_from_xmm(buf, rd, Reg::Rax, if is_d { 8 } else { 4 });
                }
                0 | 1 | 4 | 5 => {
                    if ftype == 3 {
                        return Err(unsupported("half-precision float-to-int in slice"));
                    }
                    let unsigned = opcode == 1 || opcode == 5;
                    let eff_rmode = if opcode >= 4 { 4 } else { rmode };
                    load_fp_into(buf, Reg::Rax, rn, ftype);
                    if unsigned {
                        if eff_rmode > 3 {
                            return Err(unsupported("unsigned FCVTP/M/A in slice"));
                        }
                        emit_fcvt_unsigned(buf, ctx, ftype, sf, eff_rmode);
                    } else {
                        emit_fcvt_signed(buf, ctx, ftype, sf, eff_rmode);
                    }
                    store_guest(buf, Reg::Rax, rd, false);
                    if rd != 31 {
                        ctx.cache.note_store(rd, false, Reg::Rax);
                    } else {
                        ctx.cache.invalidate_host(Reg::Rax);
                    }
                }
                _ => return Err(unsupported("FP conversion opcode not in slice")),
            }
            Ok(())
        }
        Decoded::SimdCopy {
            kind,
            q,
            imm5,
            imm4,
            rm,
            rn,
            rd,
        } => {
            use crate::arm64::CopyKind;
            let width: u32 = if q { 128 } else { 64 };
            match kind {
                CopyKind::Ext => {
                    let k = imm4;
                    if k >= width / 8 {
                        return Err(unsupported("EXT byte index out of range"));
                    }
                    // Concat qwords [rn_lo, rn_hi, rm_lo, rm_hi] in
                    // rax/rcx/rdx/r8; result = concat >> (k*8), low 2 words.
                    load_v128(buf, Reg::Rax, Reg::Rcx, rn);
                    load_v128(buf, Reg::Rdx, Reg::R8, rm);
                    let srcs = [Reg::Rax, Reg::Rcx, Reg::Rdx, Reg::R8];
                    for dest_word in 0..2u32 {
                        let src_word = (k / 8) + dest_word;
                        let byte_shift = (k % 8) * 8;
                        let dst = if dest_word == 0 { Reg::Rax } else { Reg::Rcx };
                        if byte_shift == 0 {
                            if srcs[src_word as usize] != dst {
                                buf.mov_reg(dst, Operand::Reg(srcs[src_word as usize]), OpSize::Q);
                            }
                        } else {
                            buf.mov_reg(dst, Operand::Reg(srcs[src_word as usize]), OpSize::Q);
                            buf.shift_imm(ShiftOp::Shr, dst, byte_shift as u8, OpSize::Q);
                            if src_word + 1 < 4 {
                                buf.mov_reg(
                                    Reg::R9,
                                    Operand::Reg(srcs[(src_word + 1) as usize]),
                                    OpSize::Q,
                                );
                                buf.shift_imm(
                                    ShiftOp::Shl,
                                    Reg::R9,
                                    (64 - byte_shift) as u8,
                                    OpSize::Q,
                                );
                                buf.alu_reg(AluOp::Or, Operand::Reg(dst), Reg::R9, OpSize::Q);
                            }
                        }
                    }
                    if !q {
                        buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rcx), Reg::Rcx, OpSize::Q);
                    }
                    store_v128(buf, rd, Reg::Rax, Reg::Rcx);
                }
                CopyKind::DupElem
                | CopyKind::DupGen
                | CopyKind::InsGen
                | CopyKind::Smov
                | CopyKind::Umov
                | CopyKind::InsElem => {
                    let tz = imm5.trailing_zeros();
                    let esize: u32 = 8 << tz;
                    let index = imm5 >> (tz + 1);
                    let lane_bytes = esize / 8;
                    match kind {
                        CopyKind::DupElem => {
                            load_lane(buf, Reg::Rax, rn, index * lane_bytes, esize);
                            for lane in 0..width / esize {
                                store_lane(buf, rd, lane * lane_bytes, esize, Reg::Rax);
                            }
                        }
                        CopyKind::DupGen => {
                            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                            emit_and_mask(buf, Reg::Rax, esize, true);
                            for lane in 0..width / esize {
                                store_lane(buf, rd, lane * lane_bytes, esize, Reg::Rax);
                            }
                        }
                        CopyKind::InsGen => {
                            if !q {
                                return Err(unsupported("INS general requires Q=1"));
                            }
                            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rn, false);
                            store_lane(buf, rd, index * lane_bytes, esize, Reg::Rcx);
                        }
                        CopyKind::Smov => {
                            if esize > 32 {
                                return Err(unsupported("SMOV element size > 32"));
                            }
                            load_lane_sx(buf, Reg::Rax, rn, index * lane_bytes, esize);
                            store_guest(buf, Reg::Rax, rd, false);
                            if rd != 31 {
                                ctx.cache.note_store(rd, false, Reg::Rax);
                            } else {
                                ctx.cache.invalidate_host(Reg::Rax);
                            }
                        }
                        CopyKind::Umov => {
                            load_lane(buf, Reg::Rax, rn, index * lane_bytes, esize);
                            store_guest(buf, Reg::Rax, rd, false);
                            if rd != 31 {
                                ctx.cache.note_store(rd, false, Reg::Rax);
                            } else {
                                ctx.cache.invalidate_host(Reg::Rax);
                            }
                        }
                        CopyKind::InsElem => {
                            let src_index = imm4 >> tz;
                            load_lane(buf, Reg::Rcx, rm, src_index * lane_bytes, esize);
                            store_lane(buf, rd, index * lane_bytes, esize, Reg::Rcx);
                        }
                        CopyKind::Ext => unreachable!(),
                    }
                }
            }
            Ok(())
        }
        Decoded::SimdModImm {
            q,
            op,
            cmode,
            imm8,
            bit29,
            bit11,
            rd,
        } => {
            let value: u128 = if cmode == 0b1111 {
                // FMOV vector immediate (lane replicated).
                let (lane_bits, lane_val): (u32, u128) = if bit29 == 1 {
                    if !q {
                        return Err(unsupported("FMOV vector D requires Q=1"));
                    }
                    (64, u128::from(crate::isa::expand_fp_imm(imm8, 11, 52)))
                } else if bit11 == 1 {
                    (16, u128::from(crate::isa::expand_fp_imm(imm8, 5, 10)))
                } else {
                    (32, u128::from(crate::isa::expand_fp_imm(imm8, 8, 23)))
                };
                let mut v: u128 = 0;
                let mut s = 0;
                while s < 128 {
                    v |= lane_val << s;
                    s += lane_bits;
                }
                v
            } else {
                // AdvSIMDExpandImm(op, cmode, imm8): spec-exact
                // expansion incl. cmode=1110/op=1 per-bit 64-bit
                // form and post-expansion MVNI inversion.
                let (lane_bits, lane_val) = crate::isa::expand_simd_imm(op, cmode, imm8);
                let lane_val = u128::from(lane_val);
                let mut v: u128 = 0;
                let mut s = 0;
                while s < 128 {
                    v |= lane_val << s;
                    s += lane_bits;
                }
                v
            };
            let value = if q {
                value
            } else {
                value & 0xFFFF_FFFF_FFFF_FFFF
            };
            buf.mov_imm(Reg::Rax, value as u64 as i64, OpSize::Q);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, v_disp(rd))),
                Reg::Rax,
                OpSize::Q,
            );
            buf.mov_imm(Reg::Rax, (value >> 64) as u64 as i64, OpSize::Q);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, v_disp(rd) + 8)),
                Reg::Rax,
                OpSize::Q,
            );
            Ok(())
        }
        Decoded::SimdLogical {
            q,
            u,
            b2321,
            rm,
            rn,
            rd,
        } => {
            // (u,biti21) -> op: AND(0,1) BIC(0,3) ORR(0,5) ORN(0,7) EOR(1,1) EON(1,3)
            let kind = match (u, b2321) {
                (0, 1) => 0,
                (0, 3) => 1,
                (0, 5) => 2,
                (0, 7) => 3,
                (1, 1) => 4,
                (1, 3) => 5,
                _ => return Err(unsupported("SIMD logical form")),
            };
            load_v128(buf, Reg::Rax, Reg::Rcx, rn);
            load_v128(buf, Reg::Rdx, Reg::R8, rm);
            for (dst, src) in [(Reg::Rax, Reg::Rdx), (Reg::Rcx, Reg::R8)] {
                match kind {
                    0 => {
                        buf.alu_reg(AluOp::And, Operand::Reg(dst), src, OpSize::Q);
                    }
                    1 => {
                        buf.mov_reg(Reg::R9, Operand::Reg(src), OpSize::Q);
                        buf.alu_imm(AluOp::Xor, Reg::R9, -1, OpSize::Q);
                        buf.alu_reg(AluOp::And, Operand::Reg(dst), Reg::R9, OpSize::Q);
                    }
                    2 => {
                        buf.alu_reg(AluOp::Or, Operand::Reg(dst), src, OpSize::Q);
                    }
                    3 => {
                        buf.alu_reg(AluOp::Or, Operand::Reg(dst), src, OpSize::Q);
                        buf.alu_imm(AluOp::Xor, dst, -1, OpSize::Q);
                    }
                    4 => {
                        buf.alu_reg(AluOp::Xor, Operand::Reg(dst), src, OpSize::Q);
                    }
                    _ => {
                        buf.alu_reg(AluOp::Xor, Operand::Reg(dst), src, OpSize::Q);
                        buf.alu_imm(AluOp::Xor, dst, -1, OpSize::Q);
                    }
                }
            }
            if !q {
                buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rcx), Reg::Rcx, OpSize::Q);
            }
            store_v128(buf, rd, Reg::Rax, Reg::Rcx);
            Ok(())
        }
        Decoded::SimdThreeSame {
            q,
            u,
            scalar,
            size,
            opcode,
            rm,
            rn,
            rd,
        } => lower_simd_three_same(buf, ctx, pc, idx, q, u, scalar, size, opcode, rm, rn, rd),
        Decoded::SimdPermute {
            q,
            scalar,
            size,
            kind,
            second,
            rm,
            rn,
            rd,
        } => lower_simd_permute(buf, q, scalar, size, kind, second, rm, rn, rd),
        Decoded::SimdCmpZero {
            q,
            u,
            scalar,
            size,
            op_bit,
            rn,
            rd,
        } => {
            let esize: u32 = 8 << size;
            let width_bits: u32 = if scalar {
                esize
            } else if q {
                128
            } else {
                64
            };
            let lanes = width_bits / esize;
            let cc = match (u, op_bit) {
                (false, 0) => Cc::G,
                (false, 1) => Cc::E,
                (true, 0) => Cc::Ge,
                _ => Cc::Le,
            };
            for lane in 0..lanes {
                load_lane_sx(buf, Reg::Rax, rn, lane * (esize / 8), esize);
                buf.alu_imm(AluOp::Cmp, Reg::Rax, 0, OpSize::Q);
                buf.setcc(cc, Reg::Rcx);
                buf.movzx(Reg::Rax, Operand::Reg(Reg::Rcx), OpSize::B);
                buf.neg_reg(Reg::Rax, OpSize::Q);
                store_lane(buf, rd, lane * (esize / 8), esize, Reg::Rax);
            }
            if scalar {
                zero_v_range(buf, rd, esize / 8);
            }
            Ok(())
        }
        Decoded::SimdMisc {
            q,
            u,
            scalar,
            size,
            op6,
            bit20,
            rn,
            rd,
        } => lower_simd_misc(buf, ctx, pc, word, q, u, scalar, size, op6, bit20, rn, rd),
        Decoded::LoadPair {
            fp,
            load,
            access,
            ldpsw,
            mode,
            offset,
            rn,
            rt,
            rt2,
        } => lower_pair(
            buf, ctx, pc, idx, fp, load, access, ldpsw, mode, offset, rn, rt, rt2,
        ),
        Decoded::Bitfield {
            sf,
            opc,
            immr,
            imms,
            rn,
            rd,
        } => {
            let datasize: u32 = if sf { 64 } else { 32 };
            let w = size(sf);
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            // Helper closures emit inline sequences on rax/rcx/rdx.
            match opc {
                // Architecturally: opc=00 SBFM, 01 BFM, 10 UBFM.
                2 => {
                    // UBFM
                    if imms >= immr {
                        let width = imms - immr + 1;
                        if immr > 0 {
                            buf.shift_imm(ShiftOp::Shr, Reg::Rax, immr as u8, w);
                        }
                        emit_and_mask(buf, Reg::Rax, width, sf);
                    } else {
                        emit_and_mask(buf, Reg::Rax, imms + 1, sf);
                        buf.shift_imm(ShiftOp::Shl, Reg::Rax, (datasize - immr) as u8, w);
                    }
                }
                0 => {
                    // SBFM
                    if imms >= immr {
                        let width = imms - immr + 1;
                        if immr > 0 {
                            buf.shift_imm(ShiftOp::Shr, Reg::Rax, immr as u8, w);
                        }
                        emit_and_mask(buf, Reg::Rax, width, sf);
                        if width < datasize {
                            buf.shift_imm(ShiftOp::Shl, Reg::Rax, (datasize - width) as u8, w);
                            buf.shift_imm(ShiftOp::Sar, Reg::Rax, (datasize - width) as u8, w);
                        }
                    } else {
                        let width = imms + 1;
                        let lsb = datasize - immr;
                        // rdx = sign-fill mask from field sign bit.
                        buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::Rax), w);
                        buf.shift_imm(ShiftOp::Shr, Reg::Rdx, imms as u8, w);
                        buf.alu_imm(AluOp::And, Reg::Rdx, 1, w);
                        buf.neg_reg(Reg::Rdx, w);
                        buf.shift_imm(ShiftOp::Shl, Reg::Rdx, (lsb + width) as u8, w);
                        emit_and_mask(buf, Reg::Rax, width, sf);
                        buf.shift_imm(ShiftOp::Shl, Reg::Rax, lsb as u8, w);
                        buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rdx, w);
                    }
                }
                _ => {
                    // BFM: dst in rdx (loaded before rax is consumed).
                    load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rd, false);
                    if imms >= immr {
                        let width = imms - immr + 1;
                        buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), w);
                        if immr > 0 {
                            buf.shift_imm(ShiftOp::Shr, Reg::Rcx, immr as u8, w);
                        }
                        emit_and_mask(buf, Reg::Rcx, width, sf);
                        // rdx &= ~mask(width)
                        buf.mov_imm(Reg::R8, (!mask_for(width, sf)) as i64, OpSize::Q);
                        buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rdx), Reg::R8, w);
                        buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rdx), Reg::Rcx, w);
                    } else {
                        let width = imms + 1;
                        let lsb = datasize - immr;
                        let full_mask = mask_for(width, sf) << lsb;
                        buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), w);
                        emit_and_mask(buf, Reg::Rcx, width, sf);
                        buf.shift_imm(ShiftOp::Shl, Reg::Rcx, lsb as u8, w);
                        buf.mov_imm(Reg::R8, (!full_mask) as i64, OpSize::Q);
                        buf.alu_reg(AluOp::And, Operand::Reg(Reg::Rdx), Reg::R8, w);
                        buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rdx), Reg::Rcx, w);
                    }
                    buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rdx), OpSize::Q);
                }
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
            }
            Ok(())
        }
        Decoded::Extr {
            sf,
            rm,
            imms,
            rn,
            rd,
        } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            if imms > 0 {
                let datasize: u32 = if sf { 64 } else { 32 };
                load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
                buf.shift_imm(ShiftOp::Shl, Reg::Rcx, (datasize - imms) as u8, size(sf));
                buf.shift_imm(ShiftOp::Shr, Reg::Rax, imms as u8, size(sf));
                buf.alu_reg(AluOp::Or, Operand::Reg(Reg::Rax), Reg::Rcx, size(sf));
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
            }
            Ok(())
        }
        Decoded::Ccmp {
            sf,
            is_add,
            imm_form,
            rm_or_imm5,
            cond,
            nzcv_imm,
            rn,
        } => {
            // cmp path materialises flags directly; not-taken path stores
            // the imm4 NZCV. Both paths leave pending=None afterwards.
            let cmp_label = 50_000 + (idx as u32) * 2;
            let done_label = cmp_label + 1;
            emit_cond_true(buf, cond);
            ctx.cache.invalidate();
            buf.test_reg(Operand::Reg(Reg::Rax), Reg::Rax, OpSize::Q);
            buf.jcc_label(Cc::Ne, cmp_label);
            buf.mov_imm(Reg::Rax, nzcv_imm as i64, OpSize::D);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, NZCV_DISP)),
                Reg::Rax,
                OpSize::D,
            );
            buf.jmp_label(done_label);
            buf.mark_label(cmp_label);
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            if imm_form {
                buf.mov_imm(Reg::Rcx, rm_or_imm5 as i64, OpSize::Q);
            } else {
                load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm_or_imm5 as u8, false);
            }
            let op = if is_add { AluOp::Add } else { AluOp::Sub };
            buf.alu_reg(op, Operand::Reg(Reg::Rax), Reg::Rcx, size(sf));
            emit_capture_flags(buf, !is_add);
            ctx.flags_pending = None;
            buf.mark_label(done_label);
            Ok(())
        }
        Decoded::Dp1Source { sf, opcode, rn, rd } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            let sz = size(sf);
            match opcode {
                0 => {
                    // RBIT: SWAR bit reversal.
                    for (m, s) in [
                        (0x5555_5555_5555_5555u64, 1u32),
                        (0x3333_3333_3333_3333, 2),
                        (0x0F0F_0F0F_0F0F_0F0F, 4),
                        (0x00FF_00FF_00FF_00FF, 8),
                        (0x0000_FFFF_0000_FFFF, 16),
                    ] {
                        swar_swap(buf, m, s, sz);
                    }
                    if sf {
                        swar_swap(buf, 0x0000_0000_FFFF_FFFF, 32, sz);
                    }
                }
                1 => swar_swap(buf, 0x00FF_00FF_00FF_00FF, 8, sz),
                2 if !sf => {
                    swar_swap(buf, 0x00FF_00FF, 8, sz);
                    swar_swap(buf, 0x0000_FFFF, 16, sz);
                }
                3 if sf => {
                    swar_swap(buf, 0x00FF_00FF_00FF_00FF, 8, sz);
                    swar_swap(buf, 0x0000_FFFF_0000_FFFF, 16, sz);
                    swar_swap(buf, 0x0000_0000_FFFF_FFFF, 32, sz);
                }
                4 => buf.lzcnt_reg_sized(Reg::Rax, Reg::Rax, sf),
                5 => {
                    // CLS: y = x ^ sign_mask(x); result = lzcnt(y) - 1.
                    let width = if sf { 64 } else { 32 };
                    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), sz);
                    buf.shift_imm(ShiftOp::Sar, Reg::Rcx, (width - 1) as u8, sz);
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rcx, sz);
                    buf.lzcnt_reg_sized(Reg::Rax, Reg::Rax, sf);
                    buf.alu_imm(AluOp::Sub, Reg::Rax, 1, sz);
                }
                _ => return Err(unsupported("DP1-source opcode not in slice")),
            }
            ctx.cache.invalidate_host(Reg::Rcx);
            ctx.cache.invalidate_host(Reg::Rdx);
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
            }
            Ok(())
        }
        Decoded::Dp2Source {
            sf,
            opcode,
            rm,
            rn,
            rd,
        } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
            let w = size(sf);
            let done_label = 60_000 + (idx as u32) * 4;
            let do_op_label = done_label + 1;
            match opcode {
                0b000010 => {
                    // UDIV: div by zero -> 0.
                    buf.test_reg(Operand::Reg(Reg::Rcx), Reg::Rcx, w);
                    buf.jcc_label(Cc::Ne, do_op_label);
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, w);
                    buf.jmp_label(done_label);
                    buf.mark_label(do_op_label);
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rdx), Reg::Rdx, w);
                    buf.div_reg(Reg::Rcx, w);
                }
                0b000011 => {
                    // SDIV: div by zero -> 0; INT_MIN/-1 wraps to INT_MIN.
                    buf.test_reg(Operand::Reg(Reg::Rcx), Reg::Rcx, w);
                    buf.jcc_label(Cc::Ne, do_op_label);
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rax), Reg::Rax, w);
                    buf.jmp_label(done_label);
                    buf.mark_label(do_op_label);
                    // overflow guard: divisor == -1 and dividend == INT_MIN
                    let guard_label = done_label + 2;
                    buf.alu_imm(AluOp::Cmp, Reg::Rcx, -1, w);
                    buf.jcc_label(Cc::Ne, guard_label);
                    if sf {
                        buf.mov_imm(Reg::Rdx, i64::MIN, OpSize::Q);
                    } else {
                        buf.mov_imm(Reg::Rdx, i32::MIN as i64, OpSize::Q);
                    }
                    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rdx, w);
                    buf.jcc_label(Cc::Ne, guard_label);
                    buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rdx), OpSize::Q);
                    buf.jmp_label(done_label);
                    buf.mark_label(guard_label);
                    buf.cqo(w);
                    buf.idiv_reg(Reg::Rcx, w);
                }
                0b001000..=0b001011 => {
                    // Variable shifts: count = rm & (width-1) in CL.
                    let shift_mask: i64 = if sf { 63 } else { 31 };
                    buf.alu_imm(AluOp::And, Reg::Rcx, shift_mask, OpSize::Q);
                    let sop = match opcode {
                        0b001000 => ShiftOp::Shl,
                        0b001001 => ShiftOp::Shr,
                        0b001010 => ShiftOp::Sar,
                        _ => ShiftOp::Ror,
                    };
                    buf.shift_cl(sop, Reg::Rax, w);
                }
                _ => {
                    return Err(unsupported(
                        "data-processing 2-source opcode (CRC etc. not in slice)",
                    ));
                }
            }
            buf.mark_label(done_label);
            // div/shift ops clobbered rcx/rdx scratch; drop any residency
            // in them before the result store re-notes `rd`.
            ctx.cache.invalidate_host(Reg::Rcx);
            ctx.cache.invalidate_host(Reg::Rdx);
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
            }
            Ok(())
        }
        Decoded::MulHigh { signed, rm, rn, rd } => {
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
            if signed {
                buf.imul_full_reg(Reg::Rcx, OpSize::Q);
            } else {
                buf.mul_reg(Reg::Rcx, OpSize::Q);
            }
            buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rdx), OpSize::Q);
            // mul wrote the high half through rdx; drop stale residency.
            ctx.cache.invalidate_host(Reg::Rcx);
            ctx.cache.invalidate_host(Reg::Rdx);
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
            }
            Ok(())
        }
        Decoded::LoadStoreRegOffset {
            kind,
            access,
            rm,
            option,
            shift,
            rn,
            rt,
            fp,
        } => {
            // Offset register into rcx (extended per option, then << shift).
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
            match option {
                0b000 | 0b001 => {
                    // RESERVED/LSL-prefixed forms share the UXTX path below
                    // for option 011; 000/001 are not valid extend encodings
                    // for the interpreter-shared path — mirror: only 011 counts
                    // as plain LSL. 000/001 fall to unsupported in interpreter
                    // register-offset handling (option match arms).
                    return Err(unsupported("load/store register-offset option 000/001"));
                }
                0b010 => {
                    buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rcx), OpSize::D);
                } // UXTW
                0b011 => {} // UXTX (LSL)
                0b110 => {
                    buf.movsxd(Reg::Rcx, Operand::Reg(Reg::Rcx));
                } // SXTW
                0b111 => {} // SXTX
                _ => {
                    return Err(unsupported("load/store register-offset extend option"));
                }
            }
            if shift > 0 {
                buf.shift_imm(ShiftOp::Shl, Reg::Rcx, shift as u8, OpSize::Q);
            }
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
            buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
            ctx.cache.invalidate_host(Reg::Rax);
            lower_ldst_access(buf, ctx, pc, idx, kind, access, rt, fp)
        }
        Decoded::Exclusive {
            access,
            load,
            pair,
            cas,
            cas_pair,
            rs,
            rn,
            rt,
            rt2,
        } => {
            if cas_pair {
                return Err(unsupported("CASP pair CAS in slice"));
            }
            // Single-threaded guest model (interpreter parity):
            // exclusive stores always succeed (status register = 0);
            // CAS performs a real compare-and-swap. Ordering bits
            // (acquire/release) are no-ops.
            ctx.cache.invalidate();
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
            let footprint = if pair { access * 2 } else { access };
            emit_bounds_check(buf, ctx, pc, idx, footprint as u64);
            buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), MEM_VA, OpSize::Q);
            buf.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), MEM_BASE, OpSize::Q);
            ctx.cache.invalidate_host(Reg::Rax);
            let addr = Operand::Mem(Mem::new(Reg::Rax, 0));
            let addr2 = Operand::Mem(Mem::new(Reg::Rax, access as i32));
            let size = match access {
                1 => OpSize::B,
                2 => OpSize::W,
                4 => OpSize::D,
                _ => OpSize::Q,
            };
            let load_to = |buf: &mut CodeBuffer, dst: Reg, op: Operand| match access {
                1 => buf.movzx(dst, op, OpSize::B),
                2 => buf.movzx(dst, op, OpSize::W),
                _ => buf.mov_from(dst, op, size),
            };
            if cas {
                load_to(buf, Reg::Rcx, addr);
                load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rs, false);
                if access < 8 {
                    let mask = (1u64 << (access * 8)) - 1;
                    buf.alu_imm(AluOp::And, Reg::Rdx, mask as i64, OpSize::Q);
                }
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::Q);
                let done_label = ctx.fresh_label();
                buf.jcc_label(Cc::Ne, done_label);
                load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rt, false);
                buf.mov_to(addr, Reg::Rdx, size);
                buf.mark_label(done_label);
                store_guest(buf, Reg::Rcx, rt, false);
                if rt != 31 {
                    ctx.cache.note_store(rt, false, Reg::Rcx);
                } else {
                    ctx.cache.invalidate_host(Reg::Rcx);
                }
            } else if load {
                load_to(buf, Reg::Rcx, addr);
                if pair {
                    load_to(buf, Reg::Rdx, addr2);
                }
                store_guest(buf, Reg::Rcx, rt, false);
                if rt != 31 {
                    ctx.cache.note_store(rt, false, Reg::Rcx);
                } else {
                    ctx.cache.invalidate_host(Reg::Rcx);
                }
                if pair {
                    store_guest(buf, Reg::Rdx, rt2, false);
                    if rt2 != 31 {
                        ctx.cache.note_store(rt2, false, Reg::Rdx);
                    } else {
                        ctx.cache.invalidate_host(Reg::Rdx);
                    }
                }
            } else {
                load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rt, false);
                buf.mov_to(addr, Reg::Rcx, size);
                if pair {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rt2, false);
                    buf.mov_to(addr2, Reg::Rdx, size);
                }
                buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rcx), Reg::Rcx, OpSize::Q);
                store_guest(buf, Reg::Rcx, rs, false);
            }
            Ok(())
        }
        Decoded::LoadStoreUnsigned {
            kind,
            access,
            offset,
            rn,
            rt,
            fp,
            ..
        } => lower_ldst(
            buf,
            ctx,
            pc,
            idx,
            kind,
            access,
            rn,
            rt,
            offset as i64,
            0,
            fp,
        ),
        Decoded::LoadStoreUnscaled {
            kind,
            access,
            imm9,
            mode,
            rn,
            rt,
            fp,
            ..
        } => lower_ldst(buf, ctx, pc, idx, kind, access, rn, rt, imm9, mode, fp),
    }
}

fn mask_for(width: u32, sf: bool) -> u64 {
    let datasize: u32 = if sf { 64 } else { 32 };
    if width >= datasize {
        if sf { u64::MAX } else { 0xFFFF_FFFF }
    } else {
        (1u64 << width) - 1
    }
}

/// `and reg, mask(width)` using r8 as the immediate temp.
fn emit_and_mask(buf: &mut CodeBuffer, reg: Reg, width: u32, sf: bool) {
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
fn swar_swap(buf: &mut CodeBuffer, mask: u64, sh: u32, sz: OpSize) {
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
fn emit_bounds_check(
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

/// Store an FP scalar result held in xmm `src` (Reg idx used as xmm number)
/// into vector register `vreg`, zeroing the lanes above the access size.
fn store_fp_scalar_from_xmm(buf: &mut CodeBuffer, vreg: u8, src: Reg, access: u32) {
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
fn fp_load_xmm0(buf: &mut CodeBuffer, addr: Operand, access: u32) {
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
fn lower_ldst_access(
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
fn lower_ldst(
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
fn lower_pair(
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

/// Flip the sign bit of an FP scalar in XMM `dst` using XMM temp `tmp_xmm`
/// (loaded from GPR `tmp_gpr`).
fn emit_sign_xor(buf: &mut CodeBuffer, dst: Reg, tmp_xmm: Reg, tmp_gpr: Reg, ftype: u32) {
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
fn emit_load_fp_const(buf: &mut CodeBuffer, dst_xmm: Reg, tmp_gpr: Reg, bits: u64, is_d: bool) {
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
fn emit_fp_maxmin(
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
fn emit_fp_compare_to_nzcv(buf: &mut CodeBuffer, ctx: &mut LowerCtx, is_d: bool) {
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
fn emit_frint_away(buf: &mut CodeBuffer, ctx: &mut LowerCtx, ftype: u32) {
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

fn emit_cvt_int(buf: &mut CodeBuffer, ftype: u32, sf: bool, trunc: bool) {
    let is_d = ftype == 1;
    match (trunc, is_d) {
        (true, true) => buf.cvttsd2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
        (true, false) => buf.cvttss2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
        (false, true) => buf.cvtsd2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
        (false, false) => buf.cvtss2si(Reg::Rax, Operand::Reg(Reg::Rax), sf),
    }
}

fn emit_cvtsi_to_xmm1(buf: &mut CodeBuffer, ftype: u32, sf: bool) {
    if ftype == 1 {
        buf.cvtsi2sd(Reg::Rcx, Operand::Reg(Reg::Rax), sf);
    } else {
        buf.cvtsi2ss(Reg::Rcx, Operand::Reg(Reg::Rax), sf);
    }
}

/// Signed float->int conversion. Source in xmm0; result in rax.
/// rmode: 0=N (nearest even), 1=P (ceil), 2=M (floor), 3=Z (trunc), 4=A (away).
/// NaN -> 0; overflow saturates (host cvt sentinel corrected by range check).
fn emit_fcvt_signed(buf: &mut CodeBuffer, ctx: &mut LowerCtx, ftype: u32, sf: bool, rmode: u32) {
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
fn emit_ucvtf64(buf: &mut CodeBuffer, ctx: &mut LowerCtx, ftype: u32) {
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
fn emit_fcvt_unsigned(buf: &mut CodeBuffer, ctx: &mut LowerCtx, ftype: u32, sf: bool, rmode: u32) {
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

impl LowerCtx {
    pub(super) fn fresh_label(&mut self) -> u32 {
        let l = self.next_label;
        self.next_label += 2;
        l
    }
}

fn op_size(esize: u32) -> OpSize {
    match esize {
        8 => OpSize::B,
        16 => OpSize::W,
        32 => OpSize::D,
        _ => OpSize::Q,
    }
}

fn load_lane(buf: &mut CodeBuffer, dst: Reg, vreg: u8, byte_off: u32, esize: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    match esize {
        8 => buf.movzx(dst, m, OpSize::B),
        16 => buf.movzx(dst, m, OpSize::W),
        32 => buf.mov_from(dst, m, OpSize::D),
        _ => buf.mov_from(dst, m, OpSize::Q),
    }
}

fn load_lane_sx(buf: &mut CodeBuffer, dst: Reg, vreg: u8, byte_off: u32, esize: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    match esize {
        8 => buf.movsx(dst, m, OpSize::B),
        16 => buf.movsx(dst, m, OpSize::W),
        32 => buf.movsxd(dst, m),
        _ => buf.mov_from(dst, m, OpSize::Q),
    }
}

fn store_lane(buf: &mut CodeBuffer, vreg: u8, byte_off: u32, esize: u32, src: Reg) {
    buf.mov_to(
        Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32)),
        src,
        op_size(esize),
    );
}

fn zero_v_range(buf: &mut CodeBuffer, vreg: u8, from_byte: u32) {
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

fn load_fp_lane(buf: &mut CodeBuffer, dst: Reg, vreg: u8, byte_off: u32, ftype: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    if ftype == 1 {
        buf.movsd_load(dst, m);
    } else {
        buf.movss_load(dst, m);
    }
}

fn store_fp_lane(buf: &mut CodeBuffer, vreg: u8, byte_off: u32, src: Reg, access: u32) {
    let m = Operand::Mem(Mem::new(STATE, v_disp(vreg) + byte_off as i32));
    match access {
        4 => buf.movss_store(m, src),
        8 => buf.movsd_store(m, src),
        _ => buf.movups_store(m, src),
    }
}

#[allow(clippy::too_many_arguments)] // register-shaped SIMD operands
fn lower_simd_permute(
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
        load_lane(buf, Reg::Rax, sreg, sidx * (esize / 8), esize);
        store_lane(buf, rd, i * (esize / 8), esize, Reg::Rax);
    }
    if width_bits < 128 {
        zero_v_range(buf, rd, width_bits / 8);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn lower_simd_three_same(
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
        let half = lanes / 2;
        for i in 0..half {
            let (sreg, sidx) = if q && i >= half / 2 {
                (rm, i - half / 2)
            } else {
                (rn, i)
            };
            load_lane(buf, Reg::Rax, sreg, 2 * sidx * (esize / 8), esize);
            load_lane(buf, Reg::Rcx, sreg, (2 * sidx + 1) * (esize / 8), esize);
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
                // SABD with saturation on overflow.
                load_lane_sx(buf, Reg::Rax, rn, off, esize);
                load_lane_sx(buf, Reg::Rcx, rm, off, esize);
                buf.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                let sat_label = ctx.fresh_label();
                let done_label = ctx.fresh_label();
                buf.jcc_label(Cc::O, sat_label);
                buf.alu_imm(AluOp::Cmp, Reg::Rax, 0, wop);
                buf.jcc_label(Cc::Ns, done_label);
                buf.neg_reg(Reg::Rax, wop);
                buf.jmp_label(done_label);
                buf.mark_label(sat_label);
                let maxpos: i64 = if esize >= 64 {
                    i64::MAX
                } else {
                    ((1u64 << (esize - 1)) - 1) as i64
                };
                buf.mov_imm(Reg::Rax, maxpos, OpSize::Q);
                buf.mark_label(done_label);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b01110, true) => {
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane(buf, Reg::Rcx, rm, off, esize);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rax), Reg::Rcx, wop);
                let done_label = ctx.fresh_label();
                buf.jcc_label(Cc::Ae, done_label);
                buf.neg_reg(Reg::Rax, wop);
                buf.mark_label(done_label);
                store_lane(buf, rd, off, esize, Reg::Rax);
            }
            (0b01000, _) => {
                // SSHL (u=0) / USHL (u=1): shift amount from rm lane (signed).
                load_lane(buf, Reg::Rax, rn, off, esize);
                load_lane_sx(buf, Reg::Rcx, rm, off, esize);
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
    if scalar {
        zero_v_range(buf, rd, esize / 8);
    }
    Ok(())
}

/// rax = value, rcx = signed shift amount (already sign-extended lane).
/// Result in rax. Amount clamped by range checks to lane semantics.
fn emit_shift_by_lane(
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
fn lower_simd_fp_three_same(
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
        let half = flanes / 2;
        for i in 0..half {
            let (sreg, sidx) = if q && i >= half / 2 {
                (rm, i - half / 2)
            } else {
                (rn, i)
            };
            load_fp_lane(buf, Reg::Rax, sreg, 2 * sidx * access, ftype);
            load_fp_lane(buf, Reg::Rcx, sreg, (2 * sidx + 1) * access, ftype);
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
        if scalar {
            zero_v_range(buf, rd, access);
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
            (0b11010, true, _) => {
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
                buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
                buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rdx));
            }
            (0b11001, false, _) => {
                buf.fp_arith(p, 0x59, Reg::Rax, Operand::Reg(Reg::Rcx));
                emit_sign_xor(buf, Reg::Rax, Reg::Rdi, Reg::Rsi, ftype);
                buf.fp_arith(p, 0x58, Reg::Rax, Operand::Reg(Reg::Rdx));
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
    if scalar {
        zero_v_range(buf, rd, access);
    }
    Ok(())
}

/// Expand a half-precision bit pattern in eax (zero-extended) to f32 bits
/// in eax, using generated scalar instructions (no F16C dependency).
/// Handles subnormals, infinities, and NaNs (quieted).
fn emit_half_to_f32(buf: &mut CodeBuffer, ctx: &mut LowerCtx) {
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
fn lower_simd_misc(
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
            let grp: u32 = if u { 4 } else { 8 };
            for p in 0..width_bits / 8 {
                let src_p = (p / grp) * grp + (grp - 1 - (p % grp));
                load_lane(buf, Reg::Rax, rn, src_p, 8);
                store_lane(buf, rd, p, 8, Reg::Rax);
            }
        }
        0b000001 => {
            if u || size != 0 {
                return Err(unsupported("REV16 requires U=0,size=0"));
            }
            for p in 0..width_bits / 8 {
                let src_p = (p / 2) * 2 + (1 - (p % 2));
                load_lane(buf, Reg::Rax, rn, src_p, 8);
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
                -(1i64 << (esize - 1))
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
            for i in 0..src_lanes {
                load_lane_sx(buf, Reg::Rax, rn, i * (src_esize / 8), src_esize);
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
                for i in 0..src_lanes {
                    load_fp_lane(buf, Reg::Rax, rn, i * 8, 1);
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
            if scalar {
                zero_v_range(buf, rd, 8);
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
            if scalar {
                zero_v_range(buf, rd, 8);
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
                        if scalar {
                            zero_v_range(buf, rd, 8);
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
            if scalar {
                zero_v_range(buf, rd, fesize / 8);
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
            if scalar {
                zero_v_range(buf, rd, 8);
            }
        }
        _ => return Err(unsupported("SIMD misc op6 not in slice yet")),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
