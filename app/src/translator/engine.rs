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

use std::collections::{HashMap, HashSet};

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
const ARENA_CAP: usize = 16 * 1024 * 1024;

/// Arena offset of the shared exit epilogue stub (restores the XMM
/// callee-saved file saved by the prologue, then
/// `pop r13; pop r12; pop rbx; ret` — mirrors the prologue pushes).
/// The stub bytes are generated with `CodeBuffer` in `DynEngine::new`.
const EPI_OFF: usize = 0;

/// Sentinel guest PC used as x30 for host-initiated guest callbacks
/// (e.g. a `pthread_once` init routine): when guest execution returns
/// to it, the dispatcher pops the callback stack and resumes the
/// import caller. Far outside every loaded guest VA range.
const GUEST_CALLBACK_SENTINEL: u64 = 0xFFFF_FFFF_FFFF_FFF8;

/// Callback-stack return-value marker: preserve the guest callback's
/// x0 (descriptor access functions return canonical metadata there)
/// instead of overwriting it with a stored value.
const PRESERVE_X0: u64 = u64::MAX;

/// UI-launch callback marker: on sentinel return, advance the
/// modelled UIApplicationMain lifecycle stage machine instead of
/// resuming the guest caller.
const UI_PRESERVE_X0: u64 = u64::MAX - 1;

/// Guest-IMP callback marker: preserve the IMP's x0 return value
/// verbatim on sentinel return (real objc_msgSend dispatch).
const GUEST_IMP_PRESERVE_X0: u64 = u64::MAX - 2;

/// Spawned-thread start-routine exit marker: sentinel return
/// completes the thread (x0 = exit value).
const THREAD_EXIT_MARKER: u64 = u64::MAX - 3;

/// Deterministic scheduling quantum in guest instructions:
/// chained blocks respect it via the per-block budget gate
/// (EXIT_BUDGET returns to the dispatcher at slice expiry).
const THREAD_SLICE_INSTRS: i64 = 100_000;

/// UIApplicationMain launch stages (legacy delegate path plus the
/// scene path when the bundle declares scene configurations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiStage {
    WillFinish,
    DidFinish,
    SceneConfig,
    SceneConnect,
    Appearance(u8),
    Pump,
}

/// In-flight modelled launch state (host-side; guest registers
/// are not relied on across callback jumps except callee-saved).
#[derive(Debug, Clone, Copy)]
struct UiLaunch {
    stage: UiStage,
    app: u64,
    delegate: u64,
    delegate_class: u64,
    scene: u64,
    session: u64,
    scene_delegate: u64,
    scene_delegate_class: u64,
    options: u64,
    config_obj: u64,
    caller_lr: u64,
    idle_turns: u32,
    appeared: bool,
}

/// Saved execution context of a suspended guest thread.
struct ThreadCtx {
    state: GuestState,
    callbacks: Vec<(u64, u64)>,
    ui_launch: Option<UiLaunch>,
}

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
    /// Interactive persistence: the modelled UIApplicationMain
    /// run loop stays alive (blocking host-pump slices, no
    /// busy-wait) until the host window closes, mirroring UIKit
    /// where UIApplicationMain never returns during normal
    /// execution. False (default deterministic mode): the
    /// launch pump drains virtual-clock work and then returns.
    pub ui_persistent: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            chaining: true,
            max_block_entries: 100_000_000,
            max_instructions: u64::MAX,
            pump: None,
            pump_interval: 512,
            ui_persistent: false,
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
    /// Length of the shared epilogue stub at arena offset 0; arena
    /// flushes reset the cursor here.
    epi_len: usize,
    /// In-flight modelled UIApplicationMain launch, if any.
    ui_launch: Option<UiLaunch>,
    /// (return PC, result-for-x0) of host-initiated guest callbacks
    /// in flight (innermost last); completed when execution reaches
    /// `GUEST_CALLBACK_SENTINEL`.
    callback_stack: Vec<(u64, u64)>,
    /// pthread_once control addresses already fired (host-side mirror
    /// of the guest __state byte, in case it lives in protected memory).
    once_done: HashSet<u64>,
    /// Suspended guest-thread contexts by handle (0 = main).
    thread_ctxs: std::collections::BTreeMap<u64, ThreadCtx>,
    /// Currently loaded guest thread handle (0 = main).
    current_handle: u64,
    /// Remaining global instruction budget across all threads.
    global_budget_left: i64,
    /// Current slice allowance charged against budget_remaining.
    slice_allowance: i64,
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
        epi.pop_reg(crate::x86_64::Reg::Rsi);
        epi.pop_reg(crate::x86_64::Reg::Rdi);
        epi.pop_reg(crate::x86_64::Reg::R13);
        epi.pop_reg(crate::x86_64::Reg::R12);
        epi.pop_reg(crate::x86_64::Reg::Rbx);
        epi.ret();
        arena
            .append(epi.as_bytes())
            .map_err(EngineOutcome::InternalError)?;
        let epi_len = arena.cursor();
        arena.set_rx(true).map_err(EngineOutcome::InternalError)?;
        Ok(DynEngine {
            ctx,
            arena,
            cache: HashMap::new(),
            blocks: Vec::new(),
            pending: HashMap::new(),
            next_slot: 0,
            epi_len,
            ui_launch: None,
            callback_stack: Vec::new(),
            once_done: HashSet::new(),
            thread_ctxs: std::collections::BTreeMap::new(),
            current_handle: 0,
            global_budget_left: 0,
            slice_allowance: 0,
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

    /// Save the live CPU/callback context into the current
    /// thread's slot (swap semantics with load below).
    fn save_ctx(&mut self, state: &GuestState) {
        let ctx = ThreadCtx {
            state: state.clone(),
            callbacks: std::mem::take(&mut self.callback_stack),
            ui_launch: self.ui_launch.take(),
        };
        self.thread_ctxs.insert(self.current_handle, ctx);
    }

    /// Load a thread context into the live state; fresh
    /// threads start at their start routine with an exit
    /// sentinel frame. Returns the pc to dispatch next.
    fn load_ctx(&mut self, handle: u64, state: &mut GuestState) -> u64 {
        self.current_handle = handle;
        self.ctx.image.set_current_thread(handle);
        if let Some(ctx) = self.thread_ctxs.remove(&handle) {
            *state = ctx.state;
            self.callback_stack = ctx.callbacks;
            self.ui_launch = ctx.ui_launch;
        } else {
            // Fresh spawned thread (handle 0 never reaches here).
            let info = self.ctx.image.thread_info(handle);
            *state = GuestState::default();
            state.sp = info.as_ref().map(|t| t.stack_top).unwrap_or(0);
            state.pc = info.as_ref().map(|t| t.start_routine).unwrap_or(0);
            state.x[0] = info.map(|t| t.arg).unwrap_or(0);
            state.x[30] = GUEST_CALLBACK_SENTINEL;
            self.callback_stack = vec![(0, THREAD_EXIT_MARKER)];
            self.ui_launch = None;
        }
        if let Some(code) = self.ctx.image.take_resume_code(handle) {
            state.x[0] = code;
        }
        self.slice_allowance = self.global_budget_left.min(THREAD_SLICE_INSTRS);
        state.budget_remaining = self.slice_allowance;
        state.pc
    }

    /// Switch to the next runnable thread after the current
    /// one (saving the current context first unless it exited).
    /// Err on deadlock (nothing runnable, no timed waiter to
    /// expire).
    fn switch_to_next(
        &mut self,
        state: &mut GuestState,
        save_current: bool,
    ) -> Result<u64, EngineOutcome> {
        let cur = self.current_handle;
        if save_current {
            self.save_ctx(state);
        }
        let next = self.ctx.image.thread_next_runnable(cur);
        if let Some(next) = next {
            // Only-current-runnable also goes through load_ctx
            // so callbacks/ui_launch saved above are restored.
            return Ok(self.load_ctx(next, state));
        }
        // Nothing runnable: expire one timed waiter if any.
        if self.ctx.image.expire_timed_waiter()
            && let Some(next) = self.ctx.image.thread_next_runnable(cur)
        {
            return Ok(self.load_ctx(next, state));
        }
        Err(EngineOutcome::InternalError(format!(
            "guest deadlock: no runnable thread (current {cur:#x} blocked/exited)"
        )))
    }

    /// Jump to a guest lifecycle IMP through the sentinel callback
    /// stack, marking the return for `ui_advance`.
    #[allow(clippy::too_many_arguments)] // register-shaped ObjC call
    fn ui_jump(
        &mut self,
        state: &mut GuestState,
        imp: u64,
        self_obj: u64,
        sel_va: u64,
        arg2: u64,
        arg3: u64,
        arg4: u64,
    ) {
        let caller_lr = self.ui_launch.as_ref().map_or(0, |u| u.caller_lr);
        self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
        state.x[0] = self_obj;
        state.x[1] = sel_va;
        state.x[2] = arg2;
        state.x[3] = arg3;
        state.x[4] = arg4;
        state.x[30] = GUEST_CALLBACK_SENTINEL;
        state.pc = imp;
    }

    /// Finish the modelled launch: resume the UIApplicationMain
    /// caller with result 0 in x0.
    fn ui_finish(&mut self, state: &mut GuestState, ret_pc: u64) {
        self.ui_launch = None;
        state.x[0] = 0;
        state.pc = ret_pc;
    }

    /// Execute one due run-loop unit of work (CF timer, main-queue
    /// block, or due dispatch_after block) as a UI-stage callback.
    /// Returns true when a jump was staged.
    fn ui_pump_once(&mut self, state: &mut GuestState) -> bool {
        let caller_lr = self.ui_launch.as_ref().map_or(0, |u| u.caller_lr);
        let now = self.ctx.image.ca_current_media_time();
        if let Some((callback, info)) = self.ctx.image.due_timer(now) {
            self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
            state.x[0] = info;
            state.x[30] = GUEST_CALLBACK_SENTINEL;
            state.pc = callback;
            return true;
        }
        if let Some(block) = self.ctx.image.dispatch_pop_main_block()
            && let Some(invoke) = self.ctx.image.block_invoke(block)
        {
            self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
            state.x[0] = block;
            state.x[30] = GUEST_CALLBACK_SENTINEL;
            state.pc = invoke;
            return true;
        }
        if let Some(block) = self.ctx.image.dispatch_pop_due_after(now)
            && let Some(invoke) = self.ctx.image.block_invoke(block)
        {
            self.callback_stack.push((caller_lr, UI_PRESERVE_X0));
            state.x[0] = block;
            state.x[30] = GUEST_CALLBACK_SENTINEL;
            state.pc = invoke;
            return true;
        }
        false
    }

    /// Advance the modelled UIApplicationMain lifecycle.
    /// `result` is the just-completed callback's Bool result
    /// (Some) or None when entering a stage for the first time.
    /// Sets `state.pc` to the next guest IMP to run, or finishes
    /// (pc = caller return address, x0 = 0).
    fn ui_advance(
        &mut self,
        state: &mut GuestState,
        ret_pc: u64,
        mut result: Option<bool>,
        raw_x0: u64,
    ) {
        for _ in 0..128 {
            let Some(mut launch) = self.ui_launch.take() else {
                return;
            };
            match launch.stage {
                UiStage::WillFinish => {
                    if result.is_none() {
                        if let Some((imp, sel)) = self.ctx.image.find_imp(
                            launch.delegate_class,
                            "application:willFinishLaunchingWithOptions:",
                        ) {
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, launch.delegate, sel, launch.app, 0, 0);
                            return;
                        }
                        result = Some(true);
                    }
                    if result == Some(false) {
                        self.ui_finish(state, ret_pc);
                        return;
                    }
                    launch.stage = UiStage::DidFinish;
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::DidFinish => {
                    if result.is_none() {
                        if let Some((imp, sel)) = self.ctx.image.find_imp(
                            launch.delegate_class,
                            "application:didFinishLaunchingWithOptions:",
                        ) {
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, launch.delegate, sel, launch.app, 0, 0);
                            return;
                        }
                        result = Some(true);
                    }
                    if result == Some(false) {
                        self.ui_finish(state, ret_pc);
                        return;
                    }
                    launch.stage = if self.ctx.image.has_scene_configurations {
                        UiStage::SceneConfig
                    } else {
                        UiStage::Appearance(0)
                    };
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::SceneConfig => {
                    if launch.scene == 0 {
                        if let Some(cls) = self.ctx.image.external_class("UIWindowScene") {
                            launch.scene = self.ctx.image.alloc_object(cls).unwrap_or(0);
                        }
                        if let Some(cls) = self.ctx.image.external_class("UISceneSession") {
                            launch.session = self.ctx.image.alloc_object(cls).unwrap_or(0);
                        }
                        if let Some(cls) = self.ctx.image.external_class("UISceneConnectionOptions")
                        {
                            launch.options = self.ctx.image.alloc_object(cls).unwrap_or(0);
                        }
                    }
                    if result.is_none() {
                        if let Some((imp, sel)) = self.ctx.image.find_imp(
                            launch.delegate_class,
                            "application:configurationForConnectingSceneSession:options:",
                        ) {
                            let (session, options) = (launch.session, launch.options);
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, launch.delegate, sel, session, options, 0);
                            return;
                        }
                    } else if raw_x0 != 0 {
                        // Returned UISceneConfiguration object: record
                        // its delegate class for the connect stage.
                        launch.config_obj = raw_x0;
                        let dc = self.ctx.image.config_delegate_class_of(raw_x0);
                        if dc != 0 {
                            launch.scene_delegate_class = dc;
                        }
                    }
                    launch.stage = UiStage::SceneConnect;
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::SceneConnect => {
                    if result.is_none() {
                        if launch.scene_delegate == 0 {
                            // Resolution order: configuration's
                            // delegateClass, manifest class name,
                            // then the app delegate itself when it
                            // implements the scene-delegate method.
                            let mut cls = launch.scene_delegate_class;
                            if cls == 0 {
                                cls = self
                                    .ctx
                                    .image
                                    .scene_delegate_class_name
                                    .clone()
                                    .map(|n| self.ctx.image.objc_class_by_name(&n))
                                    .unwrap_or(0);
                            }
                            let mut dlg = 0u64;
                            if cls != 0 {
                                launch.scene_delegate_class = cls;
                                dlg = self.ctx.image.alloc_object(cls).unwrap_or(0);
                            } else if self
                                .ctx
                                .image
                                .find_imp(
                                    launch.delegate_class,
                                    "scene:willConnectToSession:options:",
                                )
                                .is_some()
                            {
                                launch.scene_delegate_class = launch.delegate_class;
                                dlg = launch.delegate;
                            }
                            launch.scene_delegate = dlg;
                        }
                        if launch.scene_delegate != 0
                            && let Some((imp, sel)) = self.ctx.image.find_imp(
                                launch.scene_delegate_class,
                                "scene:willConnectToSession:options:",
                            )
                        {
                            let (dlg, scene, session, options) = (
                                launch.scene_delegate,
                                launch.scene,
                                launch.session,
                                launch.options,
                            );
                            self.ui_launch = Some(launch);
                            self.ui_jump(state, imp, dlg, sel, scene, session, options);
                            return;
                        }
                    }
                    launch.stage = UiStage::Appearance(0);
                    self.ui_launch = Some(launch);
                    result = None;
                }
                UiStage::Appearance(step) => {
                    if result.is_some() {
                        launch.stage = UiStage::Appearance(step + 1);
                        self.ui_launch = Some(launch);
                        result = None;
                        continue;
                    }
                    if launch.appeared || step >= 3 {
                        launch.stage = UiStage::Pump;
                        self.ui_launch = Some(launch);
                        continue;
                    }
                    let Some(root) = self.ctx.image.key_window_root() else {
                        launch.stage = UiStage::Pump;
                        self.ui_launch = Some(launch);
                        continue;
                    };
                    let selname =
                        ["viewDidLoad", "viewWillAppear:", "viewDidAppear:"][step as usize];
                    let root_class = self.ctx.image.memory.read_u64(root).unwrap_or(0);
                    if let Some((imp, sel)) = self.ctx.image.find_imp(root_class, selname) {
                        self.ui_launch = Some(launch);
                        self.ui_jump(state, imp, root, sel, 0, 0, 0);
                        return;
                    }
                    launch.stage = UiStage::Appearance(step + 1);
                    self.ui_launch = Some(launch);
                }
                UiStage::Pump => {
                    if self.ui_pump_once(state) {
                        return;
                    }
                    if let Some(next) = self.ctx.image.next_due_media_time() {
                        self.ctx.image.advance_media_clock(next);
                        self.ui_launch = Some(launch);
                        continue;
                    }
                    launch.idle_turns += 1;
                    let idle = launch.idle_turns;
                    self.ui_launch = Some(launch);
                    if self.config.ui_persistent {
                        // Interactive: block briefly on the host
                        // window (no busy-wait) until it closes;
                        // UIApplicationMain never returns otherwise.
                        if crate::window::pump_slice(0.016) {
                            self.ui_finish(state, ret_pc);
                            return;
                        }
                        continue;
                    }
                    if self.config.pump.is_some() {
                        if let Some(pump) = self.config.pump {
                            pump();
                        }
                        if !crate::window::window_shown() || idle > 40 {
                            self.ui_finish(state, ret_pc);
                            return;
                        }
                        continue;
                    }
                    self.ui_finish(state, ret_pc);
                    return;
                }
            }
        }
        self.ui_finish(state, ret_pc);
    }

    /// Discard every compiled block and reset the arena to just the
    /// epilogue stub. Only safe at a dispatcher boundary (no block
    /// executing; guest registers materialised in `GuestState`):
    /// the cache/pending maps are dropped first so no stale arena
    /// offsets remain reachable, then the cursor rewinds.
    fn flush_arena(&mut self) -> Result<(), EngineOutcome> {
        self.arena
            .set_rx(false)
            .map_err(EngineOutcome::InternalError)?;
        self.cache.clear();
        self.blocks.clear();
        self.pending.clear();
        self.next_slot = 0;
        self.arena.reset_cursor(self.epi_len);
        self.arena
            .set_rx(true)
            .map_err(EngineOutcome::InternalError)?;
        Ok(())
    }

    /// True when the arena is close enough to either capacity limit
    /// (code bytes or linkage slots) that compiling another block
    /// could exhaust it mid-compile.
    fn arena_near_full(&self) -> bool {
        self.next_slot + 256 >= self.arena.linkage_slots()
            || self.arena.cursor() + 1024 * 1024 >= self.arena.cap()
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
            "___error" => img.errno_ptr(),
            "_posix_memalign" => img.posix_memalign(a, b, c),
            "_strerror_r" => img.strerror_r(a, b, c),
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
            "_pthread_attr_init" => img.pthread_attr_init(a),
            "_pthread_attr_destroy" => 0,
            "_pthread_attr_setdetachstate" => img.pthread_attr_setdetachstate(a, b),
            "_pthread_attr_setstacksize"
            | "_pthread_attr_setguardsize"
            | "_pthread_attr_setinheritsched" => 0,
            "_pthread_attr_getdetachstate" => {
                if b != 0 {
                    img.memory
                        .write_u64(b, img.pthread_attr_getdetachstate_value(a))
                        .ok();
                }
                0
            }
            "_pthread_create" => img.pthread_create(a, b, c, state.x[3]),
            "__tlv_atexit" => img.tlv_atexit(a, b, c),
            "_pthread_once" => {
                // Darwin pthread_once_t: { long __sig; volatile uchar
                // __state; ... } zero-initialized. Run the init routine
                // (guest callback) exactly once via the sentinel stack.
                let done = img.memory.read_bytes(a + 8, 1).map(|v| v[0]).unwrap_or(1);
                if done != 0 || b == 0 || self.once_done.contains(&a) {
                    0
                } else {
                    img.memory.write_bytes(a + 8, &[1]).ok();
                    self.once_done.insert(a);
                    self.callback_stack.push((state.x[30], 0));
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = b;
                    return ImportAction::Continue;
                }
            }
            "_dlsym" => {
                let name = img.memory.read_cstring(b).unwrap_or_default();
                img.resolve_dlsym(&name)
            }
            "_$s10Foundation17NSLocalizedString_9tableName6bundle5value7commentS2S_SSSgSo8NSBundleCS2StF" =>
            {
                // No localization tables in this model: Foundation
                // falls back to `value`, or to the key itself when the
                // value string is empty. Swift String args are
                // (buffer, countAndFlags) register pairs (value at x5/x6).
                let value_empty = state.x[6] == 0
                    || (state.x[6] >> 60 == 0xE && state.x[6] & 0x0FFF_FFFF_FFFF_FFFF == 0);
                if value_empty {
                    a
                } else {
                    state.x[1] = state.x[6];
                    state.x[5]
                }
            }
            "_NSLocalizedString" => {
                // C API: (key, table, bundle, value, comment) NSString*.
                match img.cfstring_text(c) {
                    Some(v) if !v.is_empty() => c,
                    _ => a,
                }
            }
            "_dispatch_once_f" => {
                // libdispatch once token: ~0 = done. Run the routine
                // (x2) with the context (x1) exactly once; mark the
                // token before the jump (single-threaded model).
                if img.memory.read_u64(a).unwrap_or(u64::MAX) == u64::MAX || c == 0 {
                    0
                } else {
                    img.memory.write_u64(a, u64::MAX).ok();
                    self.callback_stack.push((state.x[30], 0));
                    state.x[0] = b;
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = c;
                    return ImportAction::Continue;
                }
            }
            "_UIApplicationMain"
            | "_$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF" => {
                // Launch the app delegate's didFinishLaunching IMP via
                // the sentinel callback stack (interpreter parity with
                // begin_ui_main): Swift passes the delegate class name
                // as a String pair in x4/x5 (Swift 6.0.3 _StringObject
                // layout); the C API passes an NSString* in x3.
                let name = img
                    .decode_string_pair(state.x[4], state.x[5])
                    .and_then(|b| String::from_utf8(b).ok())
                    .filter(|s| !s.is_empty())
                    .or_else(|| img.cfstring_text(state.x[3]).map(str::to_owned))
                    .or_else(|| img.memory.read_cstring(state.x[3]));
                let launched = name
                    .and_then(|n| img.lookup_class(&n))
                    .and_then(|class_va| {
                        let app_class = img.external_class("UIApplication")?;
                        let app = img.alloc_object(app_class)?;
                        let delegate = img.alloc_object(class_va)?;
                        Some((app, delegate, class_va))
                    });
                match launched {
                    Some((app, delegate, delegate_class)) => {
                        img.note_uiapplication(app, delegate);
                        self.ui_launch = Some(UiLaunch {
                            stage: UiStage::WillFinish,
                            app,
                            delegate,
                            delegate_class,
                            scene: 0,
                            session: 0,
                            scene_delegate: 0,
                            scene_delegate_class: 0,
                            options: 0,
                            config_obj: 0,
                            caller_lr: state.x[30],
                            idle_turns: 0,
                            appeared: false,
                        });
                        let caller_lr = state.x[30];
                        self.ui_advance(state, caller_lr, None, 0);
                        return ImportAction::Continue;
                    }
                    None => 0,
                }
            }
            "_objc_allocWithZone" | "_objc_alloc" => img.alloc_object(a).unwrap_or(0),
            "_$sSa10FoundationE19_bridgeToObjectiveCSo7NSArrayCyF" => {
                img.array_bridge_to_nsarray(a).unwrap_or(0)
            }
            "_objc_opt_self" => img.objc_opt_self(a).unwrap_or(0),
            "_objc_release" => 0,
            "_CFRunLoopGetMain" | "_CFRunLoopGetCurrent" => img.main_runloop().unwrap_or(0),
            "_CFRunLoopAddSource" | "_CFRunLoopAddTimer" => {
                img.cf_timer_activate(b);
                img.runloop_add_source()
            }
            "_CFRunLoopTimerCreate" => img
                .cf_timer_create(
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    state.x[3],
                    state.x[4],
                )
                .unwrap_or(0),
            "_CADisplayLinkCreateWithTarget" => img.displaylink_create(a, b).unwrap_or(0),
            "_CFRunLoopRemoveSource" => img.runloop_remove_source(),
            "_CFRunLoopStop" => {
                img.runloop_stop();
                0
            }
            "_CFRunLoopWakeUp" => {
                img.runloop_wake_up();
                0
            }
            "_CFRunLoopRunInMode" => {
                let timeout = f64::from_bits(state.v[0] as u64);
                let now = img.ca_current_media_time();
                if let Some((callback, info)) = img.due_timer(now) {
                    self.callback_stack.push((state.x[30], 4));
                    state.x[0] = info;
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = callback;
                    return ImportAction::Continue;
                }
                if let Some(block) = img.dispatch_pop_main_block()
                    && let Some(invoke) = img.block_invoke(block)
                {
                    self.callback_stack.push((state.x[30], 4));
                    state.x[0] = block;
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = invoke;
                    return ImportAction::Continue;
                }
                if let Some(block) = img.dispatch_pop_due_after(now)
                    && let Some(invoke) = img.block_invoke(block)
                {
                    self.callback_stack.push((state.x[30], 4));
                    state.x[0] = block;
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = invoke;
                    return ImportAction::Continue;
                }
                if img.runloop_take_stopped() {
                    2
                } else if img.runloop_take_wakeup() || crate::window::take_pending_events() > 0 {
                    4
                } else {
                    let secs = if timeout.is_finite() && timeout > 0.0 {
                        timeout.min(0.05)
                    } else {
                        0.0
                    };
                    if crate::window::pump_slice(secs) {
                        1
                    } else {
                        3
                    }
                }
            }
            "_CFRunLoopRun" => {
                let mut result = 3;
                for _ in 0..3 {
                    result = if img.runloop_take_stopped() {
                        2
                    } else if img.runloop_take_wakeup() || crate::window::take_pending_events() > 0
                    {
                        4
                    } else if crate::window::pump_slice(0.05) {
                        1
                    } else {
                        3
                    };
                    if result != 3 {
                        break;
                    }
                }
                result
            }
            "_dispatch_queue_create" => img.dispatch_queue_create(b).unwrap_or(0),
            "_dispatch_get_main_queue" => img
                .dispatch_queue(crate::loader::DispatchQueueKind::Main)
                .unwrap_or(0),
            "_dispatch_get_global_queue" => img
                .dispatch_queue(crate::loader::DispatchQueueKind::Global)
                .unwrap_or(0),
            "_dispatch_time" => {
                let base = if a == 0 { img.dispatch_now_ns() } else { a };
                base.wrapping_add(b)
            }
            "_dispatch_release" => 0,
            "_CFDataCreate" => img.cfdata_create(b, c).unwrap_or(0),
            "_CFDataGetLength" => img
                .cfdata_bytes(a)
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0),
            "_CFDataGetBytePtr" => img.cfdata_get_byte_ptr(a).unwrap_or(0),
            "_CFStringCreateWithCString" => img.cfstring_create_with_cstring(b).unwrap_or(0),
            "_CFStringGetLength" => img
                .cfstring_text(a)
                .map(|s| s.chars().count() as u64)
                .unwrap_or(0),
            "_CFAttributedStringCreate" => img.cf_attributed_string_create(b, c).unwrap_or(0),
            "_CFDictionaryCreateMutable" => img.cf_dictionary_create().unwrap_or(0),
            "_CFDictionarySetValue" => {
                img.cf_dictionary_set(a, b, c);
                0
            }
            "_CFRelease" => 0,
            "_CGColorCreateDeviceRGB" | "_CGColorCreateGenericRGB" | "_CGColorCreateSRGB" => img
                .cgcolor_create(
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                )
                .unwrap_or(0),
            "_CGColorGetComponents" => {
                if let Some(cs) = img.cgcolor_components(a) {
                    for (i, v) in cs.iter().enumerate() {
                        img.memory.write_u64(b + (i as u64) * 8, v.to_bits()).ok();
                    }
                }
                0
            }
            "_CGColorGetRed" | "_CGColorGetGreen" | "_CGColorGetBlue" | "_CGColorGetAlpha" => {
                let idx = match symbol {
                    "_CGColorGetRed" => 0,
                    "_CGColorGetGreen" => 1,
                    "_CGColorGetBlue" => 2,
                    _ => 3,
                };
                let v = img
                    .cgcolor_components(a)
                    .map(|cs| cs[idx].to_bits())
                    .unwrap_or(0);
                state.v[0] = u128::from(v);
                v
            }
            "_CATransactionBegin" => {
                img.ca_transaction_begin();
                0
            }
            "_CATransactionCommit" => {
                img.ca_transaction_commit();
                0
            }
            "_CATransactionFlush" => {
                img.ca_transaction_flush();
                0
            }
            "_CGDataProviderCreateWithData" => img.cg_provider_create_with_data(b, c).unwrap_or(0),
            "_CGDataProviderCreateWithCFData" => img.cg_provider_create_with_cfdata(a).unwrap_or(0),
            "_CGDataProviderCopyData" => img.cg_provider_copy_cfdata(a).unwrap_or(0),
            "_CGImageCreate" => img
                .cgimage_create(a, b, c, state.x[3], state.x[4], state.x[6])
                .unwrap_or(0),
            "_CGImageCreateWithImageInRect" => {
                let rect = [
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                ];
                img.cgimage_create_with_rect(a, rect).unwrap_or(0)
            }
            "_CGImageGetWidth" => img.cgimage(a).map(|i| i.width).unwrap_or(0),
            "_CGImageGetHeight" => img.cgimage(a).map(|i| i.height).unwrap_or(0),
            "_CGImageGetBitsPerComponent" => {
                img.cgimage(a).map(|i| i.bits_per_component).unwrap_or(0)
            }
            "_CGImageGetBitsPerPixel" => img.cgimage(a).map(|i| i.bits_per_pixel).unwrap_or(0),
            "_CGImageGetBytesPerRow" => img.cgimage(a).map(|i| i.bytes_per_row).unwrap_or(0),
            "_CGBitmapContextCreate" => img.bitmap_context_create(b, c).unwrap_or(0),
            "_CGBitmapContextCreateImage" => img.bitmap_context_create_image(a).unwrap_or(0),
            "_CGContextSetFillColorWithColor" => {
                let rgba = img.cgcolor_components(b).unwrap_or([0.0, 0.0, 0.0, 1.0]);
                img.cg_context_set_fill_color(a, rgba);
                0
            }
            "_CGContextSetRGBFillColor" => {
                let rgba = [
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                ];
                img.cg_context_set_fill_color(a, rgba);
                0
            }
            "_CGContextFillRect" | "_CGContextClearRect" => {
                let rect = [
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                ];
                if symbol == "_CGContextFillRect" {
                    img.cg_context_fill_rect(a, rect);
                } else {
                    img.cg_context_clear_rect(a, rect);
                }
                0
            }
            "_CGContextDrawImage" => {
                let rect = [
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                ];
                img.cg_context_draw_image(a, rect, b);
                0
            }
            "_CGContextSaveGState" => {
                img.cg_context_save_gstate(a);
                0
            }
            "_CGContextRestoreGState" => {
                img.cg_context_restore_gstate(a);
                0
            }
            "_CGContextTranslateCTM" => {
                let m = [
                    1.0,
                    0.0,
                    0.0,
                    1.0,
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                ];
                img.cg_context_concat_transform(a, m);
                0
            }
            "_CGContextScaleCTM" => {
                let m = [
                    f64::from_bits(state.v[0] as u64),
                    0.0,
                    0.0,
                    f64::from_bits(state.v[1] as u64),
                    0.0,
                    0.0,
                ];
                img.cg_context_concat_transform(a, m);
                0
            }
            "_CGContextRotateCTM" => {
                let ang = f64::from_bits(state.v[0] as u64);
                let m = [ang.cos(), ang.sin(), -ang.sin(), ang.cos(), 0.0, 0.0];
                img.cg_context_concat_transform(a, m);
                0
            }
            "_CGContextConcatCTM" => {
                let m = [
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                    f64::from_bits(state.v[4] as u64),
                    f64::from_bits(state.v[5] as u64),
                ];
                img.cg_context_concat_transform(a, m);
                0
            }
            "_CTFontCreateWithName" => img
                .ct_font_create(a, f64::from_bits(state.v[0] as u64))
                .unwrap_or(0),
            "_CTLineCreateWithAttributedString" => img.ct_line_create(a).unwrap_or(0),
            "_CTLineDraw" => {
                img.ct_line_draw(a, b);
                0
            }
            "_CGAffineTransformMakeTranslation"
            | "_CGAffineTransformMakeScale"
            | "_CGAffineTransformMakeRotation"
            | "_CGAffineTransformConcat" => {
                let d = |i: usize| f64::from_bits(state.v[i] as u64);
                let m: [f64; 6] = match symbol {
                    "_CGAffineTransformMakeTranslation" => [1.0, 0.0, 0.0, 1.0, d(0), d(1)],
                    "_CGAffineTransformMakeScale" => [d(0), 0.0, 0.0, d(1), 0.0, 0.0],
                    "_CGAffineTransformMakeRotation" => {
                        let ang = d(0);
                        [ang.cos(), ang.sin(), -ang.sin(), ang.cos(), 0.0, 0.0]
                    }
                    _ => {
                        let m1 = [d(0), d(1), d(2), d(3), d(4), d(5)];
                        let m2 = [d(6), d(7), d(8), d(9), d(10), d(11)];
                        crate::loader::affine_concat(&m1, &m2)
                    }
                };
                let sret = state.x[8];
                if sret != 0 {
                    for (i, v) in m.iter().enumerate() {
                        img.memory
                            .write_u64(sret + (i as u64) * 8, v.to_bits())
                            .ok();
                    }
                }
                sret
            }
            "_swift_getObjCClassFromMetadata" | "_swift_getObjCClassMetadata" => {
                img.swift_get_objc_class(a).unwrap_or(0)
            }
            "_NSStringFromClass" => img.ns_string_from_class(a).unwrap_or(0),
            "_objc_msgSend" => {
                // Real dispatch first: guest IMPs in the receiver
                // class method lists run as guest callbacks.
                if let Some(sel_name) = img.memory.read_cstring(b)
                    && let Some((imp, _sel)) = img.objc_resolve_imp(a, &sel_name)
                {
                    self.callback_stack
                        .push((state.x[30], GUEST_IMP_PRESERVE_X0));
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = imp;
                    return ImportAction::Continue;
                }
                let fp = [
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                ];
                let r = img.objc_msg_send(
                    a, b, false, fp, state.x[8], c, state.x[3], state.x[4], state.x[5],
                );
                if matches!(
                    img.memory.read_cstring(b).as_deref(),
                    Some("pointSize" | "scale" | "nativeScale")
                ) {
                    state.v[0] = u128::from(r);
                }
                r
            }
            "_objc_msgSendSuper2" | "_objc_msgSendSuper" => {
                // Super dispatch: receiver/class from the objc_super
                // struct in x0; guest IMPs run first when present.
                let sup_obj = img.memory.read_u64(a).unwrap_or(0);
                let super_field = img.memory.read_u64(a + 8).unwrap_or(0);
                // Apple objc4 (objc-msg-arm.s): _objc_msgSendSuper
                // searches from super->class inclusive, while
                // _objc_msgSendSuper2's field is the SUBCLASS of the
                // class to search - lookup starts at
                // super->class->superclass.
                let sup_cls = if symbol == "_objc_msgSendSuper2" {
                    img.memory.read_u64(super_field + 8).unwrap_or(0)
                } else {
                    super_field
                };
                if let Some(sel_name) = img.memory.read_cstring(b)
                    && sup_cls != 0
                    && let Some((imp, _sel)) = img.find_imp(sup_cls, &sel_name)
                {
                    self.callback_stack
                        .push((state.x[30], GUEST_IMP_PRESERVE_X0));
                    state.x[0] = sup_obj;
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = imp;
                    return ImportAction::Continue;
                }
                let fp = [
                    f64::from_bits(state.v[0] as u64),
                    f64::from_bits(state.v[1] as u64),
                    f64::from_bits(state.v[2] as u64),
                    f64::from_bits(state.v[3] as u64),
                ];
                let r = img.objc_msg_send(
                    a, b, true, fp, state.x[8], c, state.x[3], state.x[4], state.x[5],
                );
                if matches!(
                    img.memory.read_cstring(b).as_deref(),
                    Some("pointSize" | "scale" | "nativeScale")
                ) {
                    state.v[0] = u128::from(r);
                }
                r
            }
            crate::cpu::BRIDGE_TO_OBJECTIVE_C => img.bridge_to_objective_c(a, b).unwrap_or(0),
            "_$s10Foundation6LocaleV18preferredLanguagesSaySSGvgZ" => {
                img.locale_preferred_languages().unwrap_or(0)
            }
            "__tlv_bootstrap" => img.tlv_bootstrap(a).unwrap_or(0),
            "_CCRandomGenerateBytes" => img.cc_random_generate_bytes(a, b),
            "_CACurrentMediaTime" => {
                let t = img.ca_current_media_time();
                state.v[0] = u128::from(t.to_bits());
                t.to_bits()
            }
            "_$sSS18_fromUTF8RepairingySS6result_Sb11repairsMadetSRys5UInt8VGFZ" => {
                match img.string_from_utf8_repairing(a, b) {
                    Some((buffer, len, repairs)) => {
                        state.x[1] = len;
                        state.x[2] = repairs;
                        buffer
                    }
                    None => 0,
                }
            }
            crate::cpu::BRIDGE_FROM_OBJECTIVE_C => match img.bridge_string(a) {
                Some((ptr, len)) => {
                    state.x[1] = len;
                    ptr
                }
                None => 0,
            },
            "_$sScMMa" => img.main_actor_metadata(),
            "_$s10Foundation13__DataStorageCMa" => img.data_storage_metadata(),
            "_$s10Foundation13__DataStorageC6lengthACSi_tcfc" => img.data_storage_init(a),
            // __DataStorage getters take self in x20 at every guest
            // call site (masked storage pointer loaded into x20
            // immediately before each call).
            "_$s10Foundation13__DataStorageC6_bytesSvSgvg" => img.data_storage_bytes(state.x[20]),
            "_$s10Foundation13__DataStorageC7_offsetSivg" => img.data_storage_offset(state.x[20]),
            "_$s10Foundation13__DataStorageC7_lengthSivg" => img.data_storage_length(state.x[20]),
            "_$s10Foundation13__DataStorageC5bytes6length4copy11deallocator6offsetACSvSg_SiSbySv_SitcSgSitcfc" => {
                img.data_storage_init_with_bytes(a, b, state.x[5])
            }
            "_$s10Foundation4DataV19_bridgeToObjectiveCSo6NSDataCyF" => {
                img.data_bridge_to_objective_c(a, b).unwrap_or(0)
            }
            "_sel_registerName" => img.sel_register_name(a),
            "_objc_getClass" => img.objc_get_class(a),
            "_sel_getName" => img.sel_get_name(a),
            "_simulator_tlv_fast_thunk" => img.tlv_fast_thunk(a),
            "_dyld_image_count" => img.dyld_image_count(),
            "_dyld_get_image_header" => img.dyld_image_header(a),
            "_dyld_get_image_vmaddr_slide" => img.dyld_image_slide(a),
            "_dyld_get_image_name" => img.dyld_image_name(a),
            "_swift_dynamicCastObjCClass" => img.swift_dynamic_cast_objc_class(a, b),
            "_objc_autoreleaseReturnValue" => a,
            "_swift_dynamicCastClassUnconditional" => {
                img.swift_dynamic_cast_class_unconditional(a, b)
            }
            "_$s10Foundation3URLVMa" => img.url_metadata(),
            "_swift_bridgeObjectRetain_n" => a,
            "_swift_getObjectType" => img.swift_get_object_type(a),
            "_$sSS6appendyySSF" => {
                img.string_append(state.x[20], a, b);
                0
            }
            "_$ss11_StringGutsV4growyySiF" => {
                img.string_guts_grow(state.x[20], a);
                0
            }
            "_swift_once" => {
                // swift_once(token, fn, context): run fn(context)
                // exactly once; token word ~0 marks done.
                if img.memory.read_u64(a).unwrap_or(u64::MAX) == u64::MAX || b == 0 {
                    0
                } else {
                    img.memory.write_u64(a, u64::MAX).ok();
                    self.callback_stack.push((state.x[30], 0));
                    state.x[0] = c;
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = b;
                    return ImportAction::Continue;
                }
            }
            "_$s10Foundation4DataV36_unconditionallyBridgeFromObjectiveCyACSo6NSDataCSgFZ" => {
                let (w0, w1, w2) = img.data_unconditionally_bridge(a);
                state.x[1] = w1;
                state.x[2] = w2;
                w0
            }
            "_$ss13_StringObjectV10sharedUTF8SRys5UInt8VGvg" => {
                match img.string_shared_utf8(a, b) {
                    Some((ptr, count)) => {
                        state.x[1] = count;
                        ptr
                    }
                    None => 0,
                }
            }
            "_$sScM6sharedScMvgZ" | "_$sScA15unownedExecutorScevgTj" => {
                img.main_actor().unwrap_or(0)
            }
            "_swift_task_isCurrentExecutor" => u64::from(img.is_main_actor(a)),
            "_swift_task_reportUnexpectedExecutor" => 0,
            "_swift_allocObject" => img.swift_alloc_object(a, b, c),
            "_swift_initStaticObject" => img.swift_init_static_object(a),
            "_swift_getWitnessTable" => match img.prepare_witness_table(a, b) {
                crate::loader::WitnessOutcome::Ready(t) => t,
                crate::loader::WitnessOutcome::Instantiate { func, table } => {
                    self.callback_stack.push((state.x[30], table));
                    state.x[0] = table;
                    state.x[1] = b;
                    state.x[2] = c;
                    state.x[30] = GUEST_CALLBACK_SENTINEL;
                    state.pc = func;
                    return ImportAction::Continue;
                }
            },
            "_$sSa28_allocateBufferUninitialized15minimumCapacitys06_ArrayB0VyxGSi_tFZ" => {
                img.swift_allocate_buffer_uninitialized(a, b)
            }
            "_swift_getTypeByMangledNameInContext" | "_swift_getTypeByMangledName" => {
                match img.resolve_type_by_mangled(a, b) {
                    crate::loader::TypeMetadataOutcome::Ready(va) => va,
                    crate::loader::TypeMetadataOutcome::Access { func, .. } => {
                        self.callback_stack.push((state.x[30], PRESERVE_X0));
                        state.x[0] = 0;
                        state.x[1] = 0;
                        state.x[2] = 0;
                        state.x[3] = 0;
                        state.x[30] = GUEST_CALLBACK_SENTINEL;
                        state.pc = func;
                        return ImportAction::Continue;
                    }
                }
            }
            "_simulator_vw_initializeWithCopy" | "_simulator_vw_assignWithCopy" => {
                img.vw_initialize_with_copy(a, b, c)
            }
            "_simulator_vw_initializeWithTake" | "_simulator_vw_assignWithTake" => {
                img.vw_initialize_with_take(a, b, c)
            }
            "_simulator_vw_initializeBufferWithCopyOfBuffer" => {
                img.vw_initialize_buffer_with_copy(a, b, c)
            }
            "_simulator_vw_destroy" => 0,
            "_simulator_vw_getEnumTagSinglePayload" => img.vw_get_tag(a, b),
            "_simulator_vw_storeEnumTagSinglePayload" => img.vw_store_tag(a, b, c),
            "_$sSS10describingSSx_tclufC" => {
                let (ptr, len) = img.string_describing(a, b);
                state.x[1] = len;
                ptr
            }
            crate::cpu::COMMANDLINE_UNSAFE_ARGV => img.commandline_argv().unwrap_or(0),
            crate::cpu::COMMANDLINE_ARGC => img.commandline_argc(),
            "_os_log_create" => img.os_log_create(),
            "_os_log_enabled"
            | "_os_log_type_enabled"
            | "_os_log"
            | "_os_logv"
            | "_os_log_fallback"
            | "_os_log_with_type" => 0,
            "_getenv" => img.guest_getenv(a),
            "_setenv" => img.guest_setenv(a, b, c),
            "_unsetenv" => img.guest_unsetenv(a),
            "_malloc_size" => img.malloc_size(a),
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
            "_mach_absolute_time" | "_mach_continuous_time" => img.mach_time_ns(),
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
            "_pthread_mutex_init" => img.mutex_init(a, b),
            "_pthread_cond_init" => {
                img.mem_set(a, 0, 64);
                0
            }
            "_pthread_mutexattr_init" => {
                img.mem_set(a, 0, 8);
                0
            }
            "_pthread_rwlock_init" => {
                img.mem_set(a, 0, 72);
                0
            }
            "_pthread_rwlockattr_init" => {
                img.mem_set(a, 0, 24);
                0
            }
            "_pthread_rwlock_rdlock"
            | "_pthread_rwlock_wrlock"
            | "_pthread_rwlock_unlock"
            | "_pthread_rwlock_tryrdlock"
            | "_pthread_rwlock_trywrlock"
            | "_pthread_rwlock_destroy"
            | "_pthread_rwlockattr_destroy"
            | "_pthread_rwlockattr_setkind_np" => 0,
            "_pthread_mutex_lock" => match img.mutex_lock(a) {
                crate::loader::BlockOutcome::Done(c) => c,
                crate::loader::BlockOutcome::Blocked => 0,
            },
            "_pthread_mutex_unlock" => img.mutex_unlock(a),
            "_pthread_mutex_trylock" => img.mutex_trylock(a),
            "_pthread_mutex_destroy" => img.mutex_destroy(a),
            "_pthread_mutexattr_settype" => img.mutexattr_settype(a, b as u32),
            "_pthread_mutexattr_destroy" | "_pthread_cond_destroy" => 0,
            "_pthread_cond_signal" => img.cond_signal(a),
            "_pthread_cond_broadcast" => img.cond_broadcast(a),
            "_pthread_cond_wait" => match img.cond_wait(a, b) {
                crate::loader::BlockOutcome::Done(c) => c,
                crate::loader::BlockOutcome::Blocked => 0,
            },
            "_pthread_cond_timedwait" => match img.cond_timedwait(a, b) {
                crate::loader::BlockOutcome::Done(c) => c,
                crate::loader::BlockOutcome::Blocked => 0,
            },
            "_pthread_join" => match img.pthread_join(a, b) {
                crate::loader::BlockOutcome::Done(c) => c,
                crate::loader::BlockOutcome::Blocked => 0,
            },
            "_pthread_exit" => {
                img.thread_exit_current(a);
                a
            }
            "_pthread_self" => img.pthread_self(),
            "_pthread_equal" => u64::from(a == b),
            "_pthread_detach" => img.pthread_detach(a),
            "_pthread_threadid_np" => img.pthread_threadid_np(a),
            "_pthread_setname_np" => img.pthread_setname_np(a, b),
            "_pthread_getname_np" => img.pthread_getname_np(a, b, c),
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
            "___chkstk_darwin" | "__chkstk_darwin" => 0,
            "_getpid" => u64::from(std::process::id()),
            "___cxa_guard_acquire" | "__cxa_guard_acquire" => img.cxa_guard_acquire(a),
            "___cxa_guard_release" | "__cxa_guard_release" => {
                img.cxa_guard_release(a);
                0
            }
            "___cxa_guard_abort" | "__cxa_guard_abort" => {
                img.cxa_guard_abort(a);
                0
            }
            "_gettimeofday" => img.write_timeval(a, b),
            "_semaphore_create" => img.semaphore_create(b, state.x[3]),
            "_semaphore_signal" => img.semaphore_signal(a),
            "_semaphore_signal_all" => img.semaphore_signal_all(a),
            "_semaphore_wait" => img.semaphore_wait(a),
            "_semaphore_destroy" => img.semaphore_destroy(a),
            "_dispatch_semaphore_create" => img.dispatch_semaphore_create(a as i64),
            "_dispatch_semaphore_signal" => img.dispatch_semaphore_signal(a),
            "_dispatch_semaphore_wait" => match img.dispatch_semaphore_wait2(a, b) {
                crate::loader::BlockOutcome::Done(c) => c,
                crate::loader::BlockOutcome::Blocked => 0,
            },
            "_clock_gettime" => img.write_timespec(a, b),
            "_time" => {
                let secs = img.wall_clock().0 as u64;
                if a != 0 {
                    img.memory.write_u64(a, secs).ok();
                }
                secs
            }
            "_nanosleep" => {
                let sec = img.memory.read_u64(a).unwrap_or(0);
                let nsec = img.memory.read_u64(a + 8).unwrap_or(0);
                LoadedImage::guest_sleep_ns(sec.saturating_mul(1_000_000_000).saturating_add(nsec));
                0
            }
            "_usleep" => {
                LoadedImage::guest_sleep_ns(a.saturating_mul(1000));
                0
            }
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
            "_swift_bridgeObjectRelease" => 0,
            "_swift_instantiateGenericMetadata" => img.swift_instantiate_generic_metadata(a),
            "_swift_willThrow" => a,
            "_swift_allocError" => {
                let (bx, payload) = img.swift_alloc_error(a, b, c);
                state.x[1] = payload;
                bx
            }
            "_swift_getErrorValue" => {
                img.swift_get_error_value(a, b, c);
                0
            }
            "_swift_errorRetain" => a,
            "_swift_errorRelease" => 0,
            "_swift_release" => 0,
            "_swift_isUniquelyReferenced_nonNull_native"
            | "_swift_isUniquelyReferenced_nonNull" => img.swift_is_uniquely_referenced(a),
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
        self.current_handle = 0;
        self.ctx.image.set_current_thread(0);
        self.global_budget_left = self.config.max_instructions.min(i64::MAX as u64) as i64;
        self.slice_allowance = self.global_budget_left.min(THREAD_SLICE_INSTRS);
        state.budget_remaining = self.slice_allowance;
        let debug = std::env::var_os("IPA_SIM_ENGINE_DEBUG").is_some();
        if state.sp == 0 {
            state.sp = self.ctx.image.memory.stack_top();
        }
        state.pc = entry;
        let mut pc = entry;
        loop {
            if pc == GUEST_CALLBACK_SENTINEL {
                match self.callback_stack.pop() {
                    Some((_ret_pc, ret_val)) if ret_val == THREAD_EXIT_MARKER => {
                        // Spawned-thread start routine returned:
                        // x0 is its exit value.
                        let code = state.x[0];
                        self.ctx.image.thread_exit_current(code);
                        self.ctx.image.take_pending_exit();
                        let exited = self.current_handle;
                        self.thread_ctxs.remove(&exited);
                        match self.switch_to_next(state, false) {
                            Ok(pc2) => {
                                pc = pc2;
                                continue;
                            }
                            Err(o) => return o,
                        }
                    }
                    Some((0, _)) => return EngineOutcome::MainReturned,
                    Some((ret_pc, ret_val)) => {
                        if ret_val == UI_PRESERVE_X0 {
                            let raw = state.x[0];
                            let result = raw & 1 == 1;
                            self.ui_advance(state, ret_pc, Some(result), raw);
                            pc = state.pc;
                        } else if ret_val == GUEST_IMP_PRESERVE_X0 {
                            state.pc = ret_pc;
                            pc = ret_pc;
                        } else if ret_val == PRESERVE_X0 {
                            state.x[0] = self.ctx.image.complete_pending_access(state.x[0]);
                            state.pc = ret_pc;
                            pc = ret_pc;
                        } else {
                            state.x[0] = ret_val;
                            state.pc = ret_pc;
                            pc = ret_pc;
                        }
                        continue;
                    }
                    None => {
                        return EngineOutcome::InternalError(
                            "guest callback sentinel reached with empty callback stack".into(),
                        );
                    }
                }
            }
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
                if self.ctx.image.ca_take_dirty_snapshot() {
                    crate::window::set_render_layers(self.ctx.image.flatten_visible());
                }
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
                        // pthread_exit from the current thread:
                        // switch away (main-thread exit ends the run).
                        if let Some(code) = self.ctx.image.take_pending_exit() {
                            if self.current_handle == 0 {
                                return EngineOutcome::GuestExit((code & 0xFF) as i32);
                            }
                            let exited = self.current_handle;
                            self.thread_ctxs.remove(&exited);
                            match self.switch_to_next(state, false) {
                                Ok(pc2) => {
                                    pc = pc2;
                                    continue;
                                }
                                Err(o) => return o,
                            }
                        }
                        // Blocking modelled call: suspend current
                        // thread and schedule the next runnable.
                        if self.ctx.image.take_pending_block().is_some() {
                            match self.switch_to_next(state, true) {
                                Ok(pc2) => {
                                    pc = pc2;
                                    continue;
                                }
                                Err(o) => return o,
                            }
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
                    if self.arena_near_full()
                        && let Err(o) = self.flush_arena()
                    {
                        return o;
                    }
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
                    // Slice quantum expired (or global budget):
                    // charge usage, then round-robin switch.
                    let used = self.slice_allowance - state.budget_remaining;
                    self.global_budget_left -= used;
                    if self.global_budget_left <= 0 {
                        return EngineOutcome::BudgetExceeded;
                    }
                    match self.switch_to_next(state, true) {
                        Ok(pc2) => {
                            pc = pc2;
                        }
                        Err(o) => return o,
                    }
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
