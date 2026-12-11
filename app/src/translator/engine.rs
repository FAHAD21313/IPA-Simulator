//! Dynamic translation engine: on-demand basic-block discovery, an
//! in-memory translation cache in a W^X code arena, direct block chaining
//! through RW linkage slots, and a dispatcher that resolves imports,
//! indirect targets, and block misses.
//!
//! Warm path: `block A --jmp [slot]--> block B` entirely in native code;
//! the Rust dispatcher runs only on cache misses, unresolved edges,
//! returns, indirect branches, imports, and faults. There is no
//! interpreter fallback in this engine: unsupported code stops loudly
//! with an `EngineOutcome` (directive §11).
//!
//! Threading note: the dispatcher is single-threaded in this milestone.
//! The arena flips RW↔RX only while no block is executing, which is the
//! documented invariant that keeps W^X strict; concurrent execution
//! (per-thread arenas or epoch publication) is the Milestone-3 design.

use super::state::PC_DISP;

use std::collections::HashMap;

use crate::arm64::{Decoded, decode};
use crate::loader::LoadedImage;
use crate::translator::state::GuestState;
use crate::translator::{
    BlockEnd, EXIT_BUDGET, EXIT_INDIRECT, EXIT_MEMORY_FAULT, EXIT_NEXT, EXIT_RETURN, LowerMode,
    SlotSite, TranslateError, lower_block_inner,
};
use crate::x86_64::exec_mem::CodeArena;

#[cfg(test)]
mod tests;

pub const MAX_BLOCK_INSTRS: usize = 64;
const ARENA_CAP: usize = 8 * 1024 * 1024;

/// Arena offset of the shared exit epilogue stub (restores the XMM
/// callee-saved file saved by the prologue, then
/// `pop r13; pop r12; pop rbx; ret` — mirrors the prologue pushes).
/// The stub bytes are generated with `CodeBuffer` in `DynEngine::new`.
const EPI_OFF: usize = 0;

/// Shared guest-process context: one loaded image plus its memory facts.
/// Per-thread architectural state lives in `GuestState` (caller-owned).
pub struct GuestProcessCtx {
    pub image: LoadedImage,
    mem_base: *const u8,
    mem_va: u64,
    mem_len: usize,
}

impl GuestProcessCtx {
    pub fn new(image: LoadedImage) -> Self {
        let (mem_base, mem_va, mem_len) = image.memory.host_base();
        GuestProcessCtx {
            image,
            mem_base,
            mem_va,
            mem_len,
        }
    }

    pub fn mem_va(&self) -> u64 {
        self.mem_va
    }

    pub fn in_exec_range(&self, pc: u64) -> bool {
        // No recorded ranges (should not happen via load_images): fall back
        // to "any readable guest address" rather than rejecting everything.
        self.image.exec_ranges.is_empty()
            || self
                .image
                .exec_ranges
                .iter()
                .any(|&(s, e)| pc >= s && pc < e)
    }

    pub fn word_at(&self, pc: u64) -> Option<u32> {
        self.image.memory.read_u32(pc).ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminator {
    Fallthrough,
    Direct,
    Cond,
    Call,
    Ret,
    Indirect,
    Svc,
    Unsupported { word: u32 },
}

pub struct DiscoveredBlock {
    pub start: u64,
    pub instrs: Vec<(u64, u32, Decoded)>,
    pub term: Terminator,
}

#[derive(Debug)]
pub enum EngineOutcome {
    MainReturned,
    GuestExit(i32),
    SvcStop { pc: u64 },
    MemoryFault { pc: u64 },
    Unsupported { pc: u64, word: u32, why: String },
    UnsupportedImport { symbol: String, pc: u64 },
    BudgetExceeded,
    InternalError(String),
}

impl std::fmt::Display for EngineOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineOutcome::MainReturned => write!(f, "main returned (ret to 0)"),
            EngineOutcome::GuestExit(c) => write!(f, "guest _exit({c})"),
            EngineOutcome::SvcStop { pc } => write!(f, "svc stop at pc 0x{pc:x}"),
            EngineOutcome::MemoryFault { pc } => {
                write!(f, "guest memory fault at pc 0x{pc:x}")
            }
            EngineOutcome::Unsupported { pc, word, why } => {
                write!(f, "unsupported at pc 0x{pc:x} word 0x{word:08x}: {why}")
            }
            EngineOutcome::UnsupportedImport { symbol, pc } => {
                write!(f, "unsupported import {symbol} at pc 0x{pc:x}")
            }
            EngineOutcome::BudgetExceeded => write!(f, "block-entry budget exceeded"),
            EngineOutcome::InternalError(e) => write!(f, "engine internal error: {e}"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct EngineStats {
    pub blocks_compiled: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    /// Dispatcher loop iterations (block dispatches + import handlings).
    pub dispatcher_entries: usize,
    /// Native block executions entered *via the dispatcher* (chained
    /// transitions do not increment this; see dispatcher_entries).
    pub block_entries: usize,
    pub callouts: usize,
    /// Sum over dispatcher-entered blocks of their instruction counts
    /// (entry-weighted; internal loop iterations count once per entry).
    pub instructions_weighted: u64,
    /// Interpreter fallbacks taken by this engine: always 0 by design
    /// (unsupported code stops loudly instead of falling back).
    pub fallback_count: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct EngineConfig {
    pub chaining: bool,
    pub max_block_entries: u64,
    /// Guest-instruction budget enforced by the generated block-entry
    /// gate (chained loops included). `u64::MAX` effectively disables.
    /// Reset into `state.budget_remaining` at every `run()` call.
    pub max_instructions: u64,
    /// Optional host-event pump invoked from the dispatcher loop
    /// every `pump_interval` dispatcher entries (keeps the host
    /// window responsive during long guest execution). The engine
    /// stays decoupled from any concrete window backend: callers
    /// pass a plain function pointer (e.g. `window::pump_nonblocking`).
    pub pump: Option<fn()>,
    pub pump_interval: u64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            chaining: true,
            max_block_entries: 100_000_000,
            max_instructions: u64::MAX,
            pump: None,
            pump_interval: 512,
        }
    }
}

struct CompiledBlock {
    #[allow(dead_code)] // provenance for diagnostics
    guest_start: u64,
    arena_off: usize,
    /// Post-prologue entry (chained-edge target), arena offset.
    entry_off: usize,
    instr_count: usize,
}

/// Discover one basic block starting at `start` from guest memory.
/// Stops after a control-transfer instruction (inclusive), before an
/// SVC / undecodable word / import target (exclusive), at an unmapped or
/// non-executable boundary, or after `MAX_BLOCK_INSTRS` instructions.
pub fn discover(ctx: &GuestProcessCtx, start: u64) -> Result<DiscoveredBlock, EngineOutcome> {
    let mut instrs: Vec<(u64, u32, Decoded)> = Vec::new();
    let mut pc = start;
    let term = loop {
        if instrs.len() >= MAX_BLOCK_INSTRS {
            break Terminator::Fallthrough;
        }
        if !ctx.in_exec_range(pc) {
            if instrs.is_empty() {
                return Err(EngineOutcome::Unsupported {
                    pc,
                    word: 0,
                    why: "pc outside executable guest ranges".into(),
                });
            }
            break Terminator::Fallthrough;
        }
        // Import targets end the block before the stub itself.
        if ctx.image.in_stub_range(pc) || ctx.image.trampoline_info(pc).is_some() {
            break Terminator::Fallthrough;
        }
        let Some(word) = ctx.word_at(pc) else {
            if instrs.is_empty() {
                return Err(EngineOutcome::Unsupported {
                    pc,
                    word: 0,
                    why: "pc not readable in guest memory".into(),
                });
            }
            break Terminator::Fallthrough;
        };
        if word & 0xFFE0_001F == 0xD400_0001 {
            break Terminator::Svc;
        }
        let decoded = match decode(word) {
            Ok(d) => d,
            Err(_) => break Terminator::Unsupported { word },
        };
        let t = match decoded {
            Decoded::Branch { link: false, .. } => Some(Terminator::Direct),
            Decoded::Branch { link: true, .. } => Some(Terminator::Call),
            Decoded::BranchCond { .. }
            | Decoded::CompareBranch { .. }
            | Decoded::TestBranch { .. } => Some(Terminator::Cond),
            Decoded::BranchReg { is_ret: true, .. } => Some(Terminator::Ret),
            Decoded::BranchReg { .. } => Some(Terminator::Indirect),
            _ => None,
        };
        instrs.push((pc, word, decoded));
        pc += 4;
        if let Some(t) = t {
            break t;
        }
    };
    Ok(DiscoveredBlock {
        start,
        instrs,
        term,
    })
}

pub struct DynEngine {
    ctx: GuestProcessCtx,
    arena: CodeArena,
    cache: HashMap<u64, usize>,
    blocks: Vec<CompiledBlock>,
    /// guest target -> linkage slot indices awaiting that block.
    pending: HashMap<u64, Vec<usize>>,
    next_slot: usize,
    pub config: EngineConfig,
    pub stats: EngineStats,
}

// SAFETY: only called with pointers to generated arena code whose
// signature matches this type; callers uphold the state/mem contract.
type EngineFn = unsafe extern "system" fn(*mut GuestState, *const u8, u64, u64) -> u64;

enum ImportAction {
    Continue,
    Exit(i32),
    Unsupported,
}

impl DynEngine {
    pub fn new(image: LoadedImage) -> Result<Self, EngineOutcome> {
        let ctx = GuestProcessCtx::new(image);
        let mut arena = CodeArena::new(ARENA_CAP).map_err(EngineOutcome::InternalError)?;
        // Publish the shared epilogue stub at offset 0, then go RX.
        let mut epi = crate::x86_64::CodeBuffer::new();
        crate::translator::state::emit_xmm_restores(&mut epi);
        epi.pop_reg(crate::x86_64::Reg::R13);
        epi.pop_reg(crate::x86_64::Reg::R12);
        epi.pop_reg(crate::x86_64::Reg::Rbx);
        epi.ret();
        arena
            .append(epi.as_bytes())
            .map_err(EngineOutcome::InternalError)?;
        arena.set_rx(true).map_err(EngineOutcome::InternalError)?;
        Ok(DynEngine {
            ctx,
            arena,
            cache: HashMap::new(),
            blocks: Vec::new(),
            pending: HashMap::new(),
            next_slot: 0,
            config: EngineConfig::default(),
            stats: EngineStats::default(),
        })
    }

    pub fn ctx(&self) -> &GuestProcessCtx {
        &self.ctx
    }

    pub fn ctx_mut(&mut self) -> &mut GuestProcessCtx {
        &mut self.ctx
    }

    fn import_at(&self, pc: u64) -> Option<(String, String)> {
        if self.ctx.image.in_stub_range(pc) {
            Some(self.ctx.image.resolve_stub(pc))
        } else {
            self.ctx.image.trampoline_info(pc)
        }
    }

    fn alloc_slot(&mut self) -> Result<usize, EngineOutcome> {
        let idx = self.next_slot;
        if idx >= self.arena.linkage_slots() {
            return Err(EngineOutcome::InternalError(
                "linkage slots exhausted".into(),
            ));
        }
        self.next_slot += 1;
        Ok(idx)
    }

    /// Exit stub for an unresolved edge: sets pc := target, returns NEXT.
    fn exit_stub_bytes(&self, stub_off: usize, target: u64) -> Vec<u8> {
        let mut v = Vec::with_capacity(27);
        v.push(0x48);
        v.push(0xB8);
        v.extend_from_slice(&target.to_le_bytes());
        v.push(0x48);
        v.push(0x89);
        v.push(0x83);
        v.extend_from_slice(&PC_DISP.to_le_bytes());
        v.push(0xB8);
        v.extend_from_slice(&EXIT_NEXT.to_le_bytes());
        let rel = EPI_OFF as i64 - (stub_off as i64 + v.len() as i64 + 5);
        v.push(0xE9);
        v.extend_from_slice(&(rel as i32).to_le_bytes());
        v
    }

    fn compile_at(&mut self, start: u64) -> Result<usize, EngineOutcome> {
        let disc = discover(&self.ctx, start)?;
        if disc.instrs.is_empty() {
            return Err(match disc.term {
                Terminator::Svc => EngineOutcome::SvcStop { pc: start },
                Terminator::Unsupported { word } => EngineOutcome::Unsupported {
                    pc: start,
                    word,
                    why: "undecodable instruction at block entry".into(),
                },
                _ => EngineOutcome::Unsupported {
                    pc: start,
                    word: 0,
                    why: "empty block".into(),
                },
            });
        }
        // Every terminator except RET/indirect needs a live fallthrough
        // exit after it: conditional branches fall through on the
        // not-taken path (including internal-target loops), and
        // Direct/Call with internal targets leave it dead-but-harmless.
        // RET/indirect already exit via the epilogue stub.
        let end = match disc.term {
            Terminator::Ret | Terminator::Indirect => BlockEnd::EngineTerminated,
            _ => BlockEnd::EngineFallthrough,
        };
        // Compile epoch: arena RW while appending, RX before any execution.
        self.arena
            .set_rx(false)
            .map_err(EngineOutcome::InternalError)?;
        let compiled = self.compile_inner(&disc, end);
        // Restore RX on every path (success or failure).
        let _ = self.arena.set_rx(true);
        let idx = compiled?;
        Ok(idx)
    }

    fn compile_inner(
        &mut self,
        disc: &DiscoveredBlock,
        end: BlockEnd,
    ) -> Result<usize, EngineOutcome> {
        self.arena.align16();
        let block_off = self.arena.cursor();
        let lowered = lower_block_inner(
            &disc.instrs,
            LowerMode::Engine,
            Some(self.ctx.mem_len as u64),
            self.arena.base_addr(),
            block_off,
            end,
        )
        .map_err(|e| match e {
            TranslateError::Decode { pc, word, why } => {
                EngineOutcome::Unsupported { pc, word, why }
            }
            TranslateError::Unsupported { pc, word, what } => EngineOutcome::Unsupported {
                pc,
                word,
                why: what.to_string(),
            },
            other => EngineOutcome::InternalError(other.to_string()),
        })?;
        let bytes = lowered.bytes;
        // Resolve slot sites: patch disp32 to linkage slots, append exit
        // stubs for unresolved targets, point slots at targets or stubs.
        let mut slot_writes: Vec<(usize, u64)> = Vec::new();
        // Block bytes first so stub offsets follow them in the arena.
        let written_off = self
            .arena
            .append(&bytes)
            .map_err(|e| EngineOutcome::InternalError(format!("arena append block: {e}")))?;
        debug_assert_eq!(written_off, block_off);
        if std::env::var_os("IPA_SIM_ENGINE_DEBUG").is_some() {
            eprintln!(
                "compile block {:#x} arena_base={:#x} off={} entry_off={} len={} bytes={}",
                disc.start,
                self.arena.base_addr(),
                block_off,
                block_off + lowered.entry_disp,
                bytes.len(),
                bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
            );
        }
        for site in &lowered.slot_sites {
            self.resolve_site(site, block_off, &mut slot_writes)?;
        }
        for (idx, value) in slot_writes {
            self.arena.write_slot(idx, value);
        }
        let block_idx = self.blocks.len();
        let entry_off = block_off + lowered.entry_disp;
        self.blocks.push(CompiledBlock {
            guest_start: disc.start,
            arena_off: block_off,
            entry_off,
            instr_count: disc.instrs.len(),
        });
        self.cache.insert(disc.start, block_idx);
        self.stats.blocks_compiled += 1;
        // Link any pending edges that targeted this block.
        if self.config.chaining
            && let Some(slots) = self.pending.remove(&disc.start)
        {
            let addr = self.arena.base_addr() + entry_off as u64;
            for slot in slots {
                self.arena.write_slot(slot, addr);
            }
        }
        Ok(block_idx)
    }

    fn resolve_site(
        &mut self,
        site: &SlotSite,
        block_off: usize,
        slot_writes: &mut Vec<(usize, u64)>,
    ) -> Result<(), EngineOutcome> {
        let slot_idx = self.alloc_slot()?;
        let slot_addr = self.arena.slot_addr(slot_idx);
        // Patch disp32 in the already-appended arena bytes: the arena is
        // still RW in this epoch, so write through the mapping directly.
        let rip_after = self.arena.base_addr() as i64 + block_off as i64 + site.disp_pos as i64 + 4;
        let disp = slot_addr as i64 - rip_after;
        let disp32 = i32::try_from(disp)
            .map_err(|_| EngineOutcome::InternalError("linkage slot out of rel32 range".into()))?;
        // SAFETY: arena is RW in the compile epoch; site offsets come from
        // the just-lowered block bytes.
        unsafe {
            let p = self
                .arena
                .ptr_at(block_off + site.disp_pos)
                .cast_mut()
                .cast::<i32>();
            p.write_unaligned(disp32);
        }
        let target_addr = if self.config.chaining {
            if let Some(&blk) = self.cache.get(&site.target) {
                Some(self.arena.base_addr() + self.blocks[blk].entry_off as u64)
            } else {
                None
            }
        } else {
            None
        };
        match target_addr {
            Some(addr) => slot_writes.push((slot_idx, addr)),
            None => {
                self.arena.align16();
                let stub_off = self.arena.cursor();
                let stub = self.exit_stub_bytes(stub_off, site.target);
                self.arena
                    .append(&stub)
                    .map_err(|e| EngineOutcome::InternalError(format!("arena append stub: {e}")))?;
                slot_writes.push((slot_idx, self.arena.base_addr() + stub_off as u64));
                if self.config.chaining {
                    self.pending.entry(site.target).or_default().push(slot_idx);
                }
            }
        }
        Ok(())
    }

    fn execute_block(&self, blk: usize, state: &mut GuestState) -> u32 {
        debug_assert!(self.arena.is_rx(), "arena must be RX during execution");
        let off = self.blocks[blk].arena_off;
        // SAFETY: block code was generated by this engine and published RX;
        // mem_base/mem_va/mem_len describe the guest flat span for the
        // duration of the call (ctx owns the image; no resize occurs).
        let f: EngineFn = unsafe { std::mem::transmute(self.arena.ptr_at(off)) };
        // SAFETY: as above.
        let r = unsafe {
            f(
                state as *mut GuestState,
                self.ctx.mem_base,
                self.ctx.mem_va,
                self.ctx.mem_len as u64,
            )
        };
        r as u32
    }

    fn handle_import(&mut self, symbol: &str, state: &mut GuestState) -> ImportAction {
        self.stats.callouts += 1;
        let (a, b, c) = (state.x[0], state.x[1], state.x[2]);
        let img = &mut self.ctx.image;
        let result: u64 = match symbol {
            "_exit" => return ImportAction::Exit((a & 0xFF) as i32),
            "_abort" => return ImportAction::Exit(134),
            // Minimal libc++ iostream model for guest-owned stream
            // objects: base ctors/dtors are no-ops returning `this`
            // (the guest derived ctor installs the vtable pointer
            // itself); sentry construction marks the sentry good
            // (libc++ layout: stream ref at +0, bool ok at +8).
            // Virtual streambuf dispatch through guest vtables for
            // objects whose storage this model does not own remains
            // unsupported and stops loudly.
            s if crate::loader::is_iostream_ctor_dtor(s) => {
                if s.contains("6sentryC1") {
                    img.memory.write_bytes(a + 8, &[1]).ok();
                }
                a
            }
            // No pthread keys are modelled (pthread_key_create is
            // unsupported), so every key reads as NULL in this
            // single-threaded engine.
            "_pthread_getspecific" => 0,
            "_malloc" => img.host_malloc(a),
            "_calloc" => img.host_calloc(a, b),
            "_realloc" => img.host_realloc(a, b),
            "_free" => 0,
            "_memcpy" | "___memcpy_chk" => {
                img.mem_copy(a, b, c);
                a
            }
            "_memmove" => {
                let bytes = img.memory.read_bytes(b, c as usize).unwrap_or_default();
                img.memory.write_bytes(a, &bytes).ok();
                a
            }
            "_strcmp" => {
                let x = img.cstring_bytes(a);
                let y = img.cstring_bytes(b);
                crate::loader::cpp_bytes_cmp(&x, &y) as u64
            }
            "_strncmp" => {
                let n = c as usize;
                let mut x = img.cstring_bytes(a);
                let mut y = img.cstring_bytes(b);
                x.truncate(n);
                y.truncate(n);
                crate::loader::cpp_bytes_cmp(&x, &y) as u64
            }
            "_sscanf" => {
                // Darwin variadic: pointer args are stack slots from sp.
                let args: Vec<u64> = (0..6)
                    .map(|i| img.memory.read_u64(state.sp + i * 8).unwrap_or(0))
                    .collect();
                img.guest_sscanf(a, b, &args) as u64
            }
            "_mach_timebase_info" => {
                // x86 mach_absolute_time is nanoseconds: numer=denom=1.
                img.memory.write_bytes(a, &1u32.to_le_bytes()).ok();
                img.memory.write_bytes(a + 4, &1u32.to_le_bytes()).ok();
                0
            }
            // Single-threaded engine invariant: no guest thread can
            // contend, so lock/unlock are no-ops over zero-initialised
            // storage (interpreter parity). cond_wait returns as a
            // spurious wakeup, which POSIX permits.
            "_pthread_mutex_init" | "_pthread_cond_init" => {
                img.mem_set(a, 0, 64);
                0
            }
            "_pthread_mutexattr_init" => {
                img.mem_set(a, 0, 8);
                0
            }
            "_pthread_mutex_lock"
            | "_pthread_mutex_unlock"
            | "_pthread_mutex_trylock"
            | "_pthread_mutex_destroy"
            | "_pthread_mutexattr_settype"
            | "_pthread_mutexattr_destroy"
            | "_pthread_cond_destroy"
            | "_pthread_cond_signal"
            | "_pthread_cond_broadcast"
            | "_pthread_cond_wait" => 0,
            "_printf" | "_fprintf" => {
                // Darwin variadic: args are stack slots from sp.
                let fmt_va = if symbol == "_printf" { a } else { b };
                let fmt = img.cstring_bytes(fmt_va);
                let (ints, fps) = crate::loader::darwin_varargs(img, state.sp, &fmt);
                let bytes = crate::loader::format_guest_printf(&fmt, &ints, &fps, &|p| {
                    img.cstring_bytes(p)
                });
                eprint!("{}", String::from_utf8_lossy(&bytes));
                bytes.len() as u64
            }
            "_sprintf" => {
                let fmt = img.cstring_bytes(b);
                let (ints, fps) = crate::loader::darwin_varargs(img, state.sp, &fmt);
                let bytes = crate::loader::format_guest_printf(&fmt, &ints, &fps, &|p| {
                    img.cstring_bytes(p)
                });
                img.memory.write_bytes(a, &bytes).ok();
                img.memory.write_bytes(a + bytes.len() as u64, &[0]).ok();
                bytes.len() as u64
            }
            "_snprintf" => {
                let fmt = img.cstring_bytes(c);
                let (ints, fps) = crate::loader::darwin_varargs(img, state.sp, &fmt);
                let bytes = crate::loader::format_guest_printf(&fmt, &ints, &fps, &|p| {
                    img.cstring_bytes(p)
                });
                if b > 0 {
                    let n = (bytes.len()).min((b - 1) as usize);
                    img.memory.write_bytes(a, &bytes[..n]).ok();
                    img.memory.write_bytes(a + n as u64, &[0]).ok();
                }
                bytes.len() as u64
            }
            "_fflush" => 0, // formatted output is written through immediately
            "_puts" => {
                let s = img.cstring_bytes(a);
                eprintln!("{}", String::from_utf8_lossy(&s));
                0
            }
            "_fputs" => {
                let s = img.cstring_bytes(a);
                eprint!("{}", String::from_utf8_lossy(&s));
                0
            }
            "_putchar" => {
                eprint!("{}", (a as u8) as char);
                a & 0xFF
            }
            "_fwrite" => {
                let bytes = img
                    .memory
                    .read_bytes(a, (b * c) as usize)
                    .unwrap_or_default();
                eprint!("{}", String::from_utf8_lossy(&bytes));
                c
            }
            "_backtrace" => {
                // Walk the guest frame-pointer chain (x29 -> saved fp/lr).
                let want = (b as i64 as i32).max(0) as usize;
                let mut fp = state.x[29];
                let mut n = 0usize;
                while n < want && fp != 0 && n < 1024 {
                    let Ok(saved_fp) = img.memory.read_u64(fp) else {
                        break;
                    };
                    let Ok(lr) = img.memory.read_u64(fp + 8) else {
                        break;
                    };
                    if img.memory.write_u64(a + (n as u64) * 8, lr).is_err() {
                        break;
                    }
                    n += 1;
                    if saved_fp <= fp {
                        break;
                    }
                    fp = saved_fp;
                }
                n as u64
            }
            "_dladdr" => {
                // struct Dl_info { fname, fbase, sname, saddr } (32 bytes).
                let found = img.exec_ranges.iter().find(|&&(lo, hi)| a >= lo && a < hi);
                match found {
                    Some(&(lo, _hi)) => {
                        let name = img.executable_name().as_bytes().to_vec();
                        let fname = img.host_malloc(name.len() as u64 + 1);
                        img.memory.write_bytes(fname, &name).ok();
                        img.memory.write_bytes(fname + name.len() as u64, &[0]).ok();
                        img.memory.write_u64(b, fname).ok();
                        img.memory.write_u64(b + 8, lo).ok();
                        img.memory.write_u64(b + 16, 0).ok();
                        img.memory.write_u64(b + 24, 0).ok();
                        1
                    }
                    None => 0,
                }
            }
            "_getpagesize" => 4096,
            "_getpid" => u64::from(std::process::id()),
            "_sysctlbyname" => img.sysctlbyname(a, b, c),
            "__availability_version_check" => img.availability_check(a, b),
            "__ZNSt3__112__next_primeEm" => crate::isa::next_prime_u64(a),
            "_memset" => {
                img.mem_set(a, b as u8, c);
                a
            }
            "_bzero" => {
                // void bzero(void *s, size_t n); interpreter yields x0=0.
                img.mem_set(a, 0, b);
                0
            }
            "_strlen" => img.cstring_bytes(a).len() as u64,
            "_strchr" => {
                let s = img.cstring_bytes(a);
                let ch = b as u8;
                if ch == 0 {
                    a + s.len() as u64
                } else if let Some(i) = s.iter().position(|&x| x == ch) {
                    a + i as u64
                } else {
                    0
                }
            }
            "_strrchr" => {
                let s = img.cstring_bytes(a);
                let ch = b as u8;
                if ch == 0 {
                    a + s.len() as u64
                } else if let Some(i) = s.iter().rposition(|&x| x == ch) {
                    a + i as u64
                } else {
                    0
                }
            }
            "_memchr" => {
                let s = img.memory.read_bytes(a, c as usize).unwrap_or_default();
                match s.iter().position(|&x| x == b as u8) {
                    Some(i) => a + i as u64,
                    None => 0,
                }
            }
            "_memcmp" => {
                let x = img.memory.read_bytes(a, c as usize).unwrap_or_default();
                let y = img.memory.read_bytes(b, c as usize).unwrap_or_default();
                crate::loader::cpp_bytes_cmp(&x, &y) as u64
            }
            "_strdup" => {
                let s = img.cstring_bytes(a);
                let p = img.host_malloc(s.len() as u64 + 1);
                img.memory.write_bytes(p, &s).ok();
                img.memory.write_bytes(p + s.len() as u64, &[0]).ok();
                p
            }
            "_strcpy" => {
                let s = img.cstring_bytes(b);
                img.memory.write_bytes(a, &s).ok();
                img.memory.write_bytes(a + s.len() as u64, &[0]).ok();
                a
            }
            "_strncpy" => {
                let s = img.cstring_bytes(b);
                let mut buf = vec![0u8; c as usize];
                let n = s.len().min(c as usize);
                buf[..n].copy_from_slice(&s[..n]);
                img.memory.write_bytes(a, &buf).ok();
                a
            }
            "_strcat" => {
                let d = img.cstring_bytes(a);
                let s = img.cstring_bytes(b);
                img.memory.write_bytes(a + d.len() as u64, &s).ok();
                img.memory
                    .write_bytes(a + (d.len() + s.len()) as u64, &[0])
                    .ok();
                a
            }
            "_write" => img.host_write(a, b, c),
            "___toupper" | "_toupper" => {
                let c = a as u32;
                if c < 128 && (c as u8).is_ascii_lowercase() {
                    (c - 32) as u64
                } else {
                    a
                }
            }
            "___tolower" | "_tolower" => {
                let c = a as u32;
                if c < 128 && (c as u8).is_ascii_uppercase() {
                    (c + 32) as u64
                } else {
                    a
                }
            }
            "_cos" | "_sin" => {
                let x = f64::from_bits(state.v[0] as u64);
                let r = if symbol == "_cos" { x.cos() } else { x.sin() };
                state.v[0] = u128::from(r.to_bits());
                r.to_bits()
            }
            "_cosf" | "_sinf" => {
                let x = f32::from_bits(state.v[0] as u32);
                let r = if symbol == "_cosf" { x.cos() } else { x.sin() };
                state.v[0] = u128::from(r.to_bits());
                u64::from(r.to_bits())
            }
            // ObjC/Swift retain family: identity return (policy parity
            // with the interpreter's IDENTITY_RETURN_SYMBOLS).
            "_objc_retain"
            | "_objc_retainAutorelease"
            | "_objc_retainAutoreleaseReturnValue"
            | "_objc_retainAutoreleasedReturnValue"
            | "_objc_autorelease"
            | "_swift_retain"
            | "_swift_retain_n"
            | "_swift_bridgeObjectRetain" => a,
            "__Znwm" | "__Znam" | "__ZnwmRKSt9nothrow_t" => img.host_malloc(a),
            // libc++ __shared_weak_count refcount ops. Layout: vptr
            // at +0, shared_owners at +8, weak_owners at +16 (atomic
            // longs). Decrement-only modelling: when weak hits 0 the
            // virtual __on_zero_weak would destroy the control block;
            // our bump allocator leaks storage regardless, and guest
            // destructors with side effects are not run by this model
            // (documented limitation; both backends agree).
            "__ZNSt3__119__shared_weak_count16__release_sharedEv"
            | "__ZNSt3__119__shared_weak_count14__release_weakEv"
            | "__ZNSt3__119__shared_weak_count12__add_sharedEv"
            | "__ZNSt3__119__shared_weak_count10__add_weakEv" => {
                let off = if symbol.contains("weak") { 16 } else { 8 };
                let cur = img.memory.read_u64(a + off).unwrap_or(0);
                let next = if symbol.contains("release") {
                    cur.wrapping_sub(1)
                } else {
                    cur.wrapping_add(1)
                };
                img.memory.write_u64(a + off, next).ok();
                0
            }
            "__ZdlPv" | "__ZdaPv" | "__cxa_atexit" | "___cxa_atexit" | "__cxa_finalize"
            | "___cxa_finalize" | "_atexit" => 0,
            _ => {
                // libc++ std::string family (pattern-matched in loader).
                if crate::loader::cpp_string_symbol_known(symbol) {
                    let regs = [
                        state.x[0], state.x[1], state.x[2], state.x[3], state.x[4], state.x[5],
                        state.x[6], state.x[7],
                    ];
                    match img.cpp_string_call(symbol, &regs, state.x[8]) {
                        Some(v) => v,
                        None => return ImportAction::Unsupported,
                    }
                } else {
                    return ImportAction::Unsupported;
                }
            }
        };
        state.x[0] = result;
        state.pc = state.x[30];
        ImportAction::Continue
    }

    /// Run guest code from `entry` until a terminal outcome.
    /// `state` carries architectural registers in/out across block exits
    /// (materialised at every dispatcher boundary by construction).
    pub fn run(&mut self, entry: u64, state: &mut GuestState) -> EngineOutcome {
        state.budget_remaining = self.config.max_instructions.min(i64::MAX as u64) as i64;
        let debug = std::env::var_os("IPA_SIM_ENGINE_DEBUG").is_some();
        if state.sp == 0 {
            state.sp = self.ctx.image.memory.stack_top();
        }
        state.pc = entry;
        let mut pc = entry;
        loop {
            if debug {
                eprintln!(
                    "engine dispatch pc={pc:#x} sp={:#x} x30={:#x}",
                    state.sp, state.x[30]
                );
            }
            self.stats.dispatcher_entries += 1;
            if let Some(pump) = self.config.pump
                && self.config.pump_interval > 0
                && (self.stats.dispatcher_entries as u64).is_multiple_of(self.config.pump_interval)
            {
                pump();
            }
            if self.stats.block_entries as u64 > self.config.max_block_entries {
                return EngineOutcome::BudgetExceeded;
            }
            if state.sp < self.ctx.image.memory.stack_floor() {
                return EngineOutcome::MemoryFault { pc };
            }
            if let Some((symbol, _lib)) = self.import_at(pc) {
                return match self.handle_import(&symbol, state) {
                    ImportAction::Continue => {
                        pc = state.pc;
                        // x30==0 after an import is the run sentinel
                        // (tail-called import in an initializer frame):
                        // the guest has returned to its caller-of-record.
                        if pc == 0 {
                            return EngineOutcome::MainReturned;
                        }
                        continue;
                    }
                    ImportAction::Exit(code) => EngineOutcome::GuestExit(code),
                    ImportAction::Unsupported => EngineOutcome::UnsupportedImport { symbol, pc },
                };
            }
            if let Some(w) = self.ctx.word_at(pc)
                && w & 0xFFE0_001F == 0xD400_0001
            {
                return EngineOutcome::SvcStop { pc };
            }
            let blk = match self.cache.get(&pc) {
                Some(&i) => {
                    self.stats.cache_hits += 1;
                    i
                }
                None => {
                    self.stats.cache_misses += 1;
                    match self.compile_at(pc) {
                        Ok(i) => i,
                        Err(o) => return o,
                    }
                }
            };
            self.stats.block_entries += 1;
            self.stats.instructions_weighted += self.blocks[blk].instr_count as u64;
            let code = self.execute_block(blk, state);
            if debug {
                eprintln!(
                    "engine block exit code={code} pc={:#x} x0={} x1={}",
                    state.pc, state.x[0], state.x[1]
                );
            }
            match code {
                EXIT_NEXT | EXIT_INDIRECT => {
                    pc = state.pc;
                }
                EXIT_RETURN => {
                    pc = state.pc;
                    if pc == 0 {
                        return EngineOutcome::MainReturned;
                    }
                }
                EXIT_BUDGET => {
                    return EngineOutcome::BudgetExceeded;
                }
                EXIT_MEMORY_FAULT => {
                    return EngineOutcome::MemoryFault { pc: state.pc };
                }
                _ => {
                    return EngineOutcome::InternalError(format!(
                        "bad block exit code {code} from pc 0x{pc:x}"
                    ));
                }
            }
        }
    }
}
