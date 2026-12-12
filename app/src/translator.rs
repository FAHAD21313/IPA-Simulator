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
mod fp;
mod ldst;
use fp::*;
mod simd;
use ldst::*;
use simd::*;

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
    /// This is `unsafe fn` (Cycle 23 JIT-01): generated code is executed
    /// through a raw function pointer, so calling it from safe code with
    /// an undersized `mem_base` or a stale `state` was a host safety hole
    /// (audit crash words SIGSEGV'd through this safe API).
    pub unsafe fn execute(&self, state: &mut GuestState, mem_base: *const u8) -> u64 {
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
    // Cycle 20 FP-state entry sync: capture any MXCSR flags left by
    // a chained predecessor block into state.fpsr, then program
    // MXCSR from this thread's FPCR. Label 0 binds here (at
    // entry_disp), so dispatcher entries, chained slot edges and
    // internal jumps to the first instruction all pass through;
    // the prologue's set-only sync already cleared the host flags
    // on first entry, so that first capture merges zeros.
    emit_mxcsr_capture_and_sync(&mut buf);
    if mode == LowerMode::Engine {
        // Cycle 21 code-write invalidation: if converted stores
        // dirtied executable pages since the last dispatch, exit
        // to the dispatcher (which flushes the block cache)
        // instead of executing possibly-stale code here. This
        // covers chained slot edges that bypass the dispatch loop.
        // Residual limitation: a store followed by a forward
        // intra-block branch to already-translated instructions in
        // the SAME block still executes the stale translation
        // until the block exits (bounded by one block).
        let clean_label = ctx.fresh_label();
        buf.mov_from(
            Reg::Rcx,
            Operand::Mem(Mem::new(STATE, DIRTY_HI_DISP)),
            OpSize::Q,
        );
        buf.mov_from(
            Reg::Rdx,
            Operand::Mem(Mem::new(STATE, DIRTY_LO_DISP)),
            OpSize::Q,
        );
        buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::Q);
        buf.jcc_label(Cc::Be, clean_label);
        ctx.emit_exit_imm(&mut buf, EXIT_NEXT, instrs[0].0);
        buf.mark_label(clean_label);
    }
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
        // ADC/SBC consume Carry as an input (and produce flags
        // when set_flags): Consumer flushes any pending producer
        // flags into state.nzcv before the arm reads C. Producer
        // would drop the pending capture before the carry read.
        Decoded::AddSubCarry { .. } => FlagClass::Consumer,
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
        | Decoded::Clrex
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
            | Decoded::SimdShiftImm { .. }
            | Decoded::SimdByElem { .. }
            | Decoded::SimdThreeSame { .. }
            | Decoded::SimdMisc { .. }
            | Decoded::SimdCmpZero { .. }
            | Decoded::FpConv { .. }
            | Decoded::FpDp1 { .. }
            | Decoded::FpDp2 { .. }
            | Decoded::FpDp3 { .. }
            | Decoded::FpCompare { .. }
            | Decoded::FpMovImm { .. }
            | Decoded::FpSysReg { .. }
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
        Decoded::Clrex => {
            // Clear this thread's exclusive reservation (DDI0487).
            buf.mov_imm(Reg::Rax, 0, OpSize::Q);
            buf.mov_to(
                Operand::Mem(Mem::new(STATE, EXCL_DISP)),
                Reg::Rax,
                OpSize::Q,
            );
            ctx.cache.invalidate_host(Reg::Rax);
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
        Decoded::FpSysReg { write, fpsr, rt } => {
            // MRS/MSR FPCR/FPSR (Cycle 20). Writes are masked to
            // the writable fields (RES0/RAZ-WI read as zero); MSR
            // reads Rt through the ZR view (Rt=31 writes zero).
            // MSR to FPCR re-syncs MXCSR immediately (flags merge
            // first); MSR to FPSR replaces the register and clears
            // MXCSR flags set-only so stale hardware flags cannot
            // resurrect cleared exceptions (Cycle 20.1); MRS of
            // FPSR merges MXCSR flags first so a same-block read
            // observes this block's FP events.
            let disp = if fpsr { FPSR_DISP } else { FPCR_DISP };
            if write {
                let mask = if fpsr {
                    crate::isa::FPSR_WRITABLE_MASK
                } else {
                    crate::isa::FPCR_WRITABLE_MASK
                };
                load_guest_c(buf, &mut ctx.cache, Reg::Rax, rt, false);
                buf.alu_imm(AluOp::And, Reg::Rax, mask as i64, OpSize::D);
                buf.mov_to(Operand::Mem(Mem::new(STATE, disp)), Reg::Rax, OpSize::D);
                ctx.cache.invalidate_host(Reg::Rax);
                if !fpsr {
                    emit_mxcsr_capture_and_sync(buf);
                    for h in [Reg::Rcx, Reg::Rdx, Reg::R8, Reg::R9, Reg::R10, Reg::R11] {
                        ctx.cache.invalidate_host(h);
                    }
                } else {
                    // MSR FPSR REPLACES the register: discard any
                    // hardware flags accumulated in MXCSR so a later
                    // merge (MRS/epilogue/label-0) cannot resurrect
                    // exceptions the guest just cleared (Cycle 20.1).
                    // Set-only sync (no merge) clears MXCSR flags.
                    emit_mxcsr_set_from_fpcr(buf);
                    for h in [Reg::Rax, Reg::Rcx, Reg::Rdx, Reg::R9, Reg::R10, Reg::R11] {
                        ctx.cache.invalidate_host(h);
                    }
                }
            } else {
                if fpsr {
                    emit_fpsr_merge_from_mxcsr(buf);
                    for h in [Reg::Rcx, Reg::Rdx, Reg::R8] {
                        ctx.cache.invalidate_host(h);
                    }
                }
                buf.mov_from(Reg::Rax, Operand::Mem(Mem::new(STATE, disp)), OpSize::D);
                store_guest(buf, Reg::Rax, rt, false);
                if rt != 31 {
                    ctx.cache.note_store(rt, false, Reg::Rax);
                } else {
                    ctx.cache.invalidate_host(Reg::Rax);
                }
            }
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
            // Immediate form: Rn=31 is SP in all forms including
            // flag-setting (DDI0487 ADD immediate pseudocode:
            // operand1 = if n == 31 then SP). Rd=31 remains ZR
            // (discarded) when set_flags, SP otherwise. Cycle-19
            // SD-18 fix (was !set_flags, reading ZR for CMP SP).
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
            // Extended form: Rn=31 is SP in all forms too
            // (DDI0487 ADDS extended pseudocode, Cycle-19 SD-18).
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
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
        Decoded::AddSubCarry {
            sf,
            sub,
            set_flags,
            rm,
            rn,
            rd,
        } => {
            // ADC: Rd = Rn + Rm + C. SBC: Rd = Rn - Rm - (1-C).
            // Materialise NZCV first (carry input), then set host
            // CF explicitly: ADC consumes CF=C; SBB consumes
            // CF=borrow=(1-C). 32-bit ops zero-extend results.
            ctx.flush_flags(buf);
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
            load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
            buf.mov_from(
                Reg::Rdx,
                Operand::Mem(Mem::new(STATE, NZCV_DISP)),
                OpSize::Q,
            );
            buf.shift_imm(ShiftOp::Shr, Reg::Rdx, 1, OpSize::Q);
            buf.alu_imm(AluOp::And, Reg::Rdx, 1, OpSize::Q);
            if sub {
                buf.alu_imm(AluOp::Xor, Reg::Rdx, 1, OpSize::Q);
            }
            ctx.cache.invalidate_host(Reg::Rdx);
            let skip_label = ctx.fresh_label();
            buf.test_reg(Operand::Reg(Reg::Rdx), Reg::Rdx, OpSize::Q);
            buf.jcc_label(Cc::E, skip_label);
            buf.emit(&[0xF9]); // STC: host CF = 1
            buf.mark_label(skip_label);
            buf.alu_reg(
                if sub { AluOp::Sbb } else { AluOp::Adc },
                Operand::Reg(Reg::Rax),
                Reg::Rcx,
                size(sf),
            );
            if set_flags {
                // ARM C is inverted x86 CF for SBC (borrow), as for SUB.
                ctx.flags_pending = Some(sub);
            }
            store_guest(buf, Reg::Rax, rd, false);
            if rd != 31 {
                ctx.cache.note_store(rd, false, Reg::Rax);
            } else {
                ctx.cache.invalidate_host(Reg::Rax);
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
            load_fp_into(buf, Reg::Rax, rn, ftype);
            load_fp_into(buf, Reg::Rcx, rm, ftype);
            load_fp_into(buf, Reg::Rdx, ra, ftype);
            // DDI0487 DP3 formulation: result = op1' * Rm + addend',
            // op1' negated iff o1 != o0 (FMSUB/FNMADD), addend'
            // negated iff o1 (FNMADD/FNMSUB). Genuinely fused
            // (VFMADD213 when host FMA present, else software
            // single-rounding sequence in fp.rs).
            if neg != sub {
                emit_sign_xor(buf, Reg::Rax, Reg::R8, Reg::R9, ftype);
            }
            if neg {
                emit_sign_xor(buf, Reg::Rdx, Reg::R8, Reg::R9, ftype);
            }
            emit_fused_scalar(buf, ctx, is_d);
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
                            // Source vector is Rm here (decoder maps
                            // the Rn field into rm for INS-element).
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
                // AdvSIMDExpandImm raw expansion (Cycle 23 ISA-02/03).
                // Instruction selection by cmode<0>/op (bit29):
                // cmode even: MOVI (op=0) overwrite / MVNI (op=1)
                // overwrite with per-lane inversion (except the
                // cmode=1110/op=1 per-bit form, whose expansion
                // already encodes the immediate); cmode odd:
                // ORR (op=0) dest |= expanded / BIC (op=1)
                // dest &= ~expanded - the destination is READ
                // (previous code overwrote it like MOVI: ISA-02).
                let (lane_bits, lane_val) = crate::isa::expand_simd_imm(op, cmode, imm8);
                let is_write = cmode & 1 == 0;
                let lane_val: u64 = if is_write && op == 1 && cmode != 0b1110 {
                    let mask = if lane_bits >= 64 {
                        u64::MAX
                    } else {
                        (1u64 << lane_bits) - 1
                    };
                    !lane_val & mask
                } else {
                    lane_val
                };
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
            if cmode != 0b1111 && cmode & 1 == 1 {
                // ORR (op=0) / BIC (op=1): read-modify-write dest.
                load_v128(buf, Reg::R8, Reg::R9, rd);
                buf.mov_imm(Reg::Rax, value as u64 as i64, OpSize::Q);
                buf.mov_imm(Reg::Rcx, (value >> 64) as u64 as i64, OpSize::Q);
                if op == 0 {
                    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::R8), Reg::Rax, OpSize::Q);
                    buf.alu_reg(AluOp::Or, Operand::Reg(Reg::R9), Reg::Rcx, OpSize::Q);
                } else {
                    buf.alu_imm(AluOp::Xor, Reg::Rax, -1, OpSize::Q);
                    buf.alu_imm(AluOp::Xor, Reg::Rcx, -1, OpSize::Q);
                    buf.alu_reg(AluOp::And, Operand::Reg(Reg::R8), Reg::Rax, OpSize::Q);
                    buf.alu_reg(AluOp::And, Operand::Reg(Reg::R9), Reg::Rcx, OpSize::Q);
                }
                if !q {
                    // Q=0: destination upper half is zeroed (the
                    // expanded immediate's masked high half is 0,
                    // but OR/BIC must not preserve stale dest bits).
                    buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::R9), Reg::R9, OpSize::Q);
                }
                store_v128(buf, rd, Reg::R8, Reg::R9);
                ctx.cache.invalidate_host(Reg::R8);
                ctx.cache.invalidate_host(Reg::R9);
            } else {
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
            }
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
        Decoded::SimdShiftImm {
            q,
            u,
            scalar,
            immh,
            immb,
            opcode,
            rn,
            rd,
        } => lower_simd_shift_imm(buf, ctx, pc, q, u, scalar, immh, immb, opcode, rn, rd),
        Decoded::SimdByElem {
            q,
            u,
            scalar,
            size,
            l,
            m,
            rm_lo,
            opcode,
            h,
            rn,
            rd,
        } => lower_simd_by_elem(
            buf, ctx, pc, q, u, scalar, size, l, m, rm_lo, opcode, h, rn, rd,
        ),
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
                        if lsb + width >= datasize {
                            // Fill mask is empty; shifting by the
                            // datasize would be masked to 0 by x86.
                            buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rdx), Reg::Rdx, w);
                        } else {
                            buf.shift_imm(ShiftOp::Shl, Reg::Rdx, (lsb + width) as u8, w);
                        }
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
            if imms == 0 {
                // EXTR with lsb=0 extracts Rm exactly.
                load_guest_c(buf, &mut ctx.cache, Reg::Rax, rm, false);
                if !sf {
                    buf.mov_reg(Reg::Rax, Operand::Reg(Reg::Rax), OpSize::D);
                }
            } else if imms > 0 {
                load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, false);
                // EXTR: result = (Rm >> imms) | (Rn << (datasize-imms))
                // (concatenation Rn:Rm, extract at lsb=imms). The
                // operand order was reversed pre-Cycle-19.1.
                let datasize: u32 = if sf { 64 } else { 32 };
                load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rm, false);
                buf.shift_imm(ShiftOp::Shr, Reg::Rcx, imms as u8, size(sf));
                buf.shift_imm(ShiftOp::Shl, Reg::Rax, (datasize - imms) as u8, size(sf));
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
                2 if sf => {
                    // REV32 (64-bit form): reverse bytes within each
                    // 32-bit half independently (no halfword swap).
                    swar_swap(buf, 0x00FF_00FF_00FF_00FF, 8, sz);
                    swar_swap(buf, 0x0000_FFFF_0000_FFFF, 16, sz);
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
                    // 32-bit form must zero-extend (W writeback);
                    // a full Q mov would leave sign-extension junk.
                    buf.mov_reg(
                        Reg::Rax,
                        Operand::Reg(Reg::Rdx),
                        if sf { OpSize::Q } else { OpSize::D },
                    );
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
            acq_rel,
            rs,
            rn,
            rt,
            rt2,
        } => {
            // Cycle-18 spec semantics (DDI0487): CAS/CASP compare
            // Rs(/Rs+1), conditionally store Rt(/Rt+1), and write the
            // loaded value back to **Rs** (zero-extended); Rt is not
            // written. Load-exclusive sets this thread's reservation
            // (128-byte granule, tagged |1); store-exclusive succeeds
            // only while it still matches, else stores nothing and
            // reports status 1. Cycle 21: ANY store-exclusive
            // attempt while reserved clears the reservation (local
            // monitor -> Open, B2.12.1), successful or not.
            // Acquire/release bits are no-ops under cooperative
            // scheduling on one host thread.
            ctx.cache.invalidate();
            load_guest_c(buf, &mut ctx.cache, Reg::Rax, rn, true);
            let footprint = if pair || cas_pair { access * 2 } else { access };
            emit_bounds_check(buf, ctx, pc, idx, footprint as u64);
            // Cycle 21 permissions: CAS reads+writes (R|W), plain
            // load-exclusive reads (R), store-exclusive writes (W).
            // Checked before the reservation logic, mirroring the
            // bounds check order (a faulting STXR never reaches the
            // monitor update).
            let perm_need = if cas || cas_pair {
                crate::loader::guest_memory::PROT_R | crate::loader::guest_memory::PROT_W
            } else if load {
                crate::loader::guest_memory::PROT_R
            } else {
                crate::loader::guest_memory::PROT_W
            };
            emit_perm_check(
                buf,
                ctx,
                pc,
                footprint as u64,
                perm_need,
                !load || cas || cas_pair,
            );
            let store_excl = !load && !cas && !cas_pair && !acq_rel;
            let excl_fail = store_excl.then(|| ctx.fresh_label());
            let excl_done = store_excl.then(|| ctx.fresh_label());
            // Alignment (DDI0487 C6.2 STXR/LDXR/CAS "Aborts and
            // alignment"): loads/CAS/LDAR/STLR fault unconditionally
            // on misaligned addresses (strict-alignment model for
            // atomic accesses). Store-exclusive faults only when
            // the monitors pass (reservation covers the range);
            // otherwise it fails with status 1 (implementation
            // latitude chosen here) and clears the reservation.
            if footprint > 1 && ctx.mode == LowerMode::Engine {
                let aligned_label = ctx.fresh_label();
                buf.mov_reg(Reg::Rcx, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_imm(AluOp::And, Reg::Rcx, (footprint as i64) - 1, OpSize::Q);
                buf.alu_imm(AluOp::Cmp, Reg::Rcx, 0, OpSize::Q);
                buf.jcc_label(Cc::E, aligned_label);
                if let Some(fail_label) = excl_fail {
                    // Misaligned store-exclusive: fault iff pass.
                    buf.mov_from(
                        Reg::Rcx,
                        Operand::Mem(Mem::new(STATE, EXCL_DISP)),
                        OpSize::Q,
                    );
                    buf.test_reg(Operand::Reg(Reg::Rcx), Reg::Rcx, OpSize::Q);
                    buf.jcc_label(Cc::E, fail_label);
                    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::Rax), OpSize::Q);
                    buf.alu_imm(AluOp::And, Reg::Rdx, -128, OpSize::Q);
                    buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rcx), OpSize::Q);
                    buf.alu_imm(AluOp::And, Reg::R8, -2, OpSize::Q);
                    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rdx), Reg::R8, OpSize::Q);
                    buf.jcc_label(Cc::Ne, fail_label);
                    buf.mov_reg(Reg::Rdx, Operand::Reg(Reg::Rax), OpSize::Q);
                    buf.alu_imm(AluOp::Add, Reg::Rdx, footprint as i64, OpSize::Q);
                    buf.mov_reg(Reg::R8, Operand::Reg(Reg::Rcx), OpSize::Q);
                    buf.alu_imm(AluOp::And, Reg::R8, -2, OpSize::Q);
                    buf.alu_imm(AluOp::Add, Reg::R8, 128, OpSize::Q);
                    buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rdx), Reg::R8, OpSize::Q);
                    buf.jcc_label(Cc::A, fail_label);
                    ctx.emit_exit_imm(buf, EXIT_MEMORY_FAULT, pc);
                } else {
                    ctx.emit_exit_imm(buf, EXIT_MEMORY_FAULT, pc);
                }
                buf.mark_label(aligned_label);
                ctx.cache.invalidate_host(Reg::Rcx);
                ctx.cache.invalidate_host(Reg::Rdx);
                ctx.cache.invalidate_host(Reg::R8);
            }
            // Rax still holds the guest address here (transform below).
            if load && !cas && !cas_pair && !acq_rel {
                buf.mov_reg(Reg::R10, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_imm(AluOp::And, Reg::R10, -128, OpSize::Q);
                buf.alu_imm(AluOp::Add, Reg::R10, 1, OpSize::Q);
                buf.mov_to(
                    Operand::Mem(Mem::new(STATE, EXCL_DISP)),
                    Reg::R10,
                    OpSize::Q,
                );
            }
            if let Some(fail_label) = excl_fail {
                buf.mov_from(
                    Reg::R10,
                    Operand::Mem(Mem::new(STATE, EXCL_DISP)),
                    OpSize::Q,
                );
                buf.test_reg(Operand::Reg(Reg::R10), Reg::R10, OpSize::Q);
                buf.jcc_label(Cc::E, fail_label);
                buf.mov_reg(Reg::R11, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_imm(AluOp::And, Reg::R11, -128, OpSize::Q);
                buf.mov_reg(Reg::R9, Operand::Reg(Reg::R10), OpSize::Q);
                buf.alu_imm(AluOp::And, Reg::R9, -2, OpSize::Q);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::R9), Reg::R11, OpSize::Q);
                buf.jcc_label(Cc::Ne, fail_label);
                // Range cover: the whole footprint must lie inside
                // the reserved granule (pair straddling the granule
                // boundary fails rather than partially succeeding).
                buf.mov_reg(Reg::R11, Operand::Reg(Reg::Rax), OpSize::Q);
                buf.alu_imm(AluOp::Add, Reg::R11, footprint as i64, OpSize::Q);
                buf.mov_reg(Reg::R8, Operand::Reg(Reg::R9), OpSize::Q);
                buf.alu_imm(AluOp::Add, Reg::R8, 128, OpSize::Q);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::R11), Reg::R8, OpSize::Q);
                buf.jcc_label(Cc::A, fail_label);
                ctx.cache.invalidate_host(Reg::R8);
            }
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
            if acq_rel {
                // LDAR/STLR: plain load/store, no reservation/status.
                if load {
                    load_to(buf, Reg::Rcx, addr);
                    store_guest(buf, Reg::Rcx, rt, false);
                    if rt != 31 {
                        ctx.cache.note_store(rt, false, Reg::Rcx);
                    } else {
                        ctx.cache.invalidate_host(Reg::Rcx);
                    }
                } else {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rt, false);
                    buf.mov_to(addr, Reg::Rcx, size);
                }
            } else if cas {
                load_to(buf, Reg::Rcx, addr);
                load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rs, false);
                if access < 8 {
                    // 32-bit AND: imm32 zero-extends the result,
                    // clearing the upper half. A 64-bit AND with
                    // imm=0xFFFFFFFF would sign-extend to an
                    // all-ones mask (Cycle-18.1 defect).
                    let mask = (1u64 << (access * 8)) - 1;
                    buf.alu_imm(AluOp::And, Reg::Rdx, mask as i64, OpSize::D);
                }
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::Q);
                let done_label = ctx.fresh_label();
                buf.jcc_label(Cc::Ne, done_label);
                load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rt, false);
                buf.mov_to(addr, Reg::Rdx, size);
                buf.mark_label(done_label);
                // Loaded value goes back to Rs (DDI0487), not Rt.
                store_guest(buf, Reg::Rcx, rs, false);
                if rs != 31 {
                    ctx.cache.note_store(rs, false, Reg::Rcx);
                } else {
                    ctx.cache.invalidate_host(Reg::Rcx);
                }
            } else if cas_pair {
                load_to(buf, Reg::Rcx, addr);
                load_to(buf, Reg::R8, addr2);
                load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rs, false);
                load_guest_c(buf, &mut ctx.cache, Reg::R9, rs + 1, false);
                if access < 8 {
                    // 32-bit ANDs zero-extend (see CAS note above).
                    let mask = (1u64 << (access * 8)) - 1;
                    buf.alu_imm(AluOp::And, Reg::Rdx, mask as i64, OpSize::D);
                    buf.alu_imm(AluOp::And, Reg::R9, mask as i64, OpSize::D);
                }
                let done_label = ctx.fresh_label();
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::Rcx), Reg::Rdx, OpSize::Q);
                buf.jcc_label(Cc::Ne, done_label);
                buf.alu_reg(AluOp::Cmp, Operand::Reg(Reg::R8), Reg::R9, OpSize::Q);
                buf.jcc_label(Cc::Ne, done_label);
                load_guest_c(buf, &mut ctx.cache, Reg::R10, rt, false);
                buf.mov_to(addr, Reg::R10, size);
                load_guest_c(buf, &mut ctx.cache, Reg::R11, rt + 1, false);
                buf.mov_to(addr2, Reg::R11, size);
                buf.mark_label(done_label);
                store_guest(buf, Reg::Rcx, rs, false);
                if rs != 31 {
                    ctx.cache.note_store(rs, false, Reg::Rcx);
                } else {
                    ctx.cache.invalidate_host(Reg::Rcx);
                }
                store_guest(buf, Reg::R8, rs + 1, false);
                if rs + 1 != 31 {
                    ctx.cache.note_store(rs + 1, false, Reg::R8);
                } else {
                    ctx.cache.invalidate_host(Reg::R8);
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
                // Successful store-exclusive (gate above matched):
                // clear the reservation, then store, status = 0.
                buf.mov_imm(Reg::R10, 0, OpSize::Q);
                buf.mov_to(
                    Operand::Mem(Mem::new(STATE, EXCL_DISP)),
                    Reg::R10,
                    OpSize::Q,
                );
                load_guest_c(buf, &mut ctx.cache, Reg::Rcx, rt, false);
                buf.mov_to(addr, Reg::Rcx, size);
                if pair {
                    load_guest_c(buf, &mut ctx.cache, Reg::Rdx, rt2, false);
                    buf.mov_to(addr2, Reg::Rdx, size);
                }
                buf.alu_reg(AluOp::Xor, Operand::Reg(Reg::Rcx), Reg::Rcx, OpSize::Q);
                store_guest(buf, Reg::Rcx, rs, false);
                ctx.cache.invalidate_host(Reg::Rcx);
            }
            if let (Some(fail_label), Some(done_label)) = (excl_fail, excl_done) {
                buf.jmp_label(done_label);
                buf.mark_label(fail_label);
                // Local monitor transitions Exclusive -> Open on ANY
                // store-exclusive attempt while reserved (DDI0487
                // B2.12.1): clear the reservation on failure too.
                buf.mov_imm(Reg::Rdx, 0, OpSize::Q);
                buf.mov_to(
                    Operand::Mem(Mem::new(STATE, EXCL_DISP)),
                    Reg::Rdx,
                    OpSize::Q,
                );
                ctx.cache.invalidate_host(Reg::Rdx);
                buf.mov_imm(Reg::Rcx, 1, OpSize::Q);
                store_guest(buf, Reg::Rcx, rs, false);
                ctx.cache.invalidate_host(Reg::Rcx);
                buf.mark_label(done_label);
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

impl LowerCtx {
    pub(super) fn fresh_label(&mut self) -> u32 {
        let l = self.next_label;
        self.next_label += 2;
        l
    }
}

#[cfg(test)]
mod tests;
