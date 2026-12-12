use std::collections::VecDeque;

use crate::error::{AppError, AppResult, hex_word};
use crate::loader::LoadedImage;

pub const INSTRUCTION_LIMIT: u64 = 10_000_000;

/// Maximum consecutive import (stub/trampoline) events allowed with zero
/// executed guest instructions between them before `run_trace` declares a
/// dispatch loop and stops. Legitimate zero-progress chains are a handful
/// long (e.g. `dispatch_once_f` jumping straight to a trampoline work
/// function); the self-return defect documented in
/// `docs/ENGINEERING_AUDIT.md` §11 R2 produces them unboundedly, growing the
/// events vector until allocation failure because the instruction limit
/// (which counts only executed instructions) never fires.
pub const MAX_ZERO_PROGRESS_STUBS: usize = 4096;

#[cfg(test)]
mod conformance;
pub mod policy;
mod scheduler;
mod ui_launch;
pub use policy::{
    BRIDGE_FROM_OBJECTIVE_C, BRIDGE_TO_OBJECTIVE_C, COMMANDLINE_ARGC, COMMANDLINE_UNSAFE_ARGV,
    FirstExternal, ReturnPolicy, TraceOutcome, TraceStop, return_policy_for,
};

/// Execution failure inside the interpreter, classified for trace reporting.
#[derive(Debug)]
struct ExecError {
    stop: TraceStop,
    app: AppError,
}

type StepResult<T> = Result<T, ExecError>;

/// A guest CPU backend. The interpreter below is the phase-1 backend;
/// a JIT can implement the same trait later without touching the loader.
pub trait CpuBackend {
    fn run_to_first_external(&mut self) -> AppResult<FirstExternal>;
    fn run_trace(&mut self, max_calls: usize) -> TraceOutcome;
}

/// Saved caller state for a host-initiated guest call (`UIApplicationMain`
/// delegate launch); the guest IMP returns to the sentinel address 0.
#[derive(Clone)]
struct HostCallFrame {
    saved_x: [u64; 31],
    saved_sp: u64,
    saved_n: bool,
    saved_z: bool,
    saved_c: bool,
    saved_v: bool,
    saved_pc: u64,
    sentinel: u64,
    completion: FrameCompletion,
}

/// Modelled UIApplicationMain launch state (interpreter mirror of
/// the engine's UiLaunch; stage: 0 willFinish, 1 didFinish,
/// 2 sceneConfig, 3 sceneConnect, 4 appearance, 5 pump).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UiLaunchState {
    stage: u8,
    appearance_step: u8,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameCompletion {
    DispatchOnceToken(u64),
    PthreadOnce,
    WitnessReady(u64),
    AccessMetadata,
    UiTick,
    RunInMode,
    InitDone,
    UiStage(UiLaunchState),
    PreserveX0,
    /// Spawned-thread start routine returned (or pthread_exit):
    /// mark the thread exited and switch away.
    ThreadExit,
}

enum UiAdvanceResult {
    Jumped,
    Finished,
    WindowFailed,
}

enum CoopStep {
    Jumped,
    Stay,
    Resume,
}

enum UiBegin {
    Jumped,
    ShowNow,
    Failed,
}

pub struct Interpreter {
    x: [u64; 31],
    vec_regs: [u128; 32],
    sp: u64,
    pc: u64,
    n: bool,
    z: bool,
    c: bool,
    v: bool,
    executed: u64,
    prev_pc: Option<u64>,
    image: LoadedImage,
    window: Option<crate::window::WindowConfig>,
    host_frames: Vec<HostCallFrame>,
    coop_active: bool,
    coop_slices_left: i64,
    init_queue: VecDeque<u64>,
    guest_trace_enabled: bool,
    guest_trace: VecDeque<String>,
    /// Env-gated (`IPA_SIM_HISTOGRAM`) dynamic family counts.
    histogram: Option<std::collections::HashMap<&'static str, u64>>,
    /// Configurable execution budget (default INSTRUCTION_LIMIT).
    instruction_limit: u64,
    /// Suspended guest-thread contexts by handle (0 = main).
    thread_ctxs: std::collections::BTreeMap<u64, InterpCtx>,
    /// Currently loaded guest thread handle (0 = main).
    current_handle: u64,
    /// Exclusive-monitor reservation granule (128-byte aligned
    /// base) for the loaded thread; cleared by CLREX, successful
    /// STXR/STXP, and any guest-thread switch (Cycle 18 policy).
    excl_reservation: Option<u64>,
    /// FP control register of the loaded thread (Cycle 20),
    /// masked to `isa::FPCR_WRITABLE_MASK` on MSR writes.
    fpcr: u32,
    /// FP status register cumulative flags (Cycle 20), masked to
    /// `isa::FPSR_WRITABLE_MASK`.
    fpsr: u32,
    /// Cycle 22: set by the unwind dispatch when the unwind walks
    /// to a fatal/abort outcome; consumed at the dispatch point.
    unwind_abort: bool,
}

/// Saved execution context of a suspended guest thread
/// (interpreter mirror of the engine's ThreadCtx).
#[derive(Clone)]
struct InterpCtx {
    x: [u64; 31],
    vec_regs: [u128; 32],
    sp: u64,
    pc: u64,
    n: bool,
    z: bool,
    c: bool,
    v: bool,
    host_frames: Vec<HostCallFrame>,
    excl_reservation: Option<u64>,
    fpcr: u32,
    fpsr: u32,
}

fn sign_extend(value: u64, bits: u32) -> i64 {
    crate::isa::sign_extend(value, bits)
}

fn decode_bitmask(word: u32, sf: bool) -> Option<u64> {
    let n = (word >> 22) & 1 == 1;
    let immr = (word >> 16) & 0x3F;
    let imms = (word >> 10) & 0x3F;
    crate::isa::decode_bit_masks(n, immr, imms, if sf { 64 } else { 32 })
}

fn width_mask(sf: bool) -> u64 {
    crate::isa::width_mask(sf)
}

/// FCMP/FCCMP flag outcome (N, Z, C, V); unordered (any NaN)
/// yields (false, false, true, true).
fn fp_compare_flags(a: f64, b: f64) -> (bool, bool, bool, bool) {
    if a.is_nan() || b.is_nan() {
        return (false, false, true, true);
    }
    if a == b {
        (false, true, true, false)
    } else if a > b {
        (false, false, true, false)
    } else {
        (true, false, false, false)
    }
}

/// Quiet-bit OR for propagated NaNs (DDI0487 C3.8.9: FPMax/FPMin
/// return a quiet NaN when either operand is NaN). In the f64
/// domain; S/H operands arrive f32/f16-exact in f64, so the quiet
/// bit maps correctly on the way back down.
fn fp_quiet(x: f64) -> f64 {
    f64::from_bits(x.to_bits() | 0x0008_0000_0000_0000)
}

fn fp_is_snan(x: f64) -> bool {
    x.is_nan() && x.to_bits() & 0x0008_0000_0000_0000 == 0
}

/// Shared FMAX/FMIN selection (DDI0487 C3.8.9): numeric variants
/// return the numerical operand for a single quiet NaN but
/// propagate a quieted NaN for signaling NaNs or both-NaN;
/// non-numeric variants always propagate the first NaN quieted.
/// Opposite-signed zeros: max -> +0, min -> -0 (order-free);
/// same-sign zeros keep their sign.
fn fp_maxmin(a: f64, b: f64, numeric: bool, is_min: bool) -> f64 {
    if a.is_nan() || b.is_nan() {
        if numeric {
            if a.is_nan() && b.is_nan() {
                return fp_quiet(a);
            }
            if a.is_nan() {
                return if fp_is_snan(a) { fp_quiet(a) } else { b };
            }
            return if fp_is_snan(b) { fp_quiet(b) } else { a };
        }
        return fp_quiet(if a.is_nan() { a } else { b });
    }
    if a == 0.0 && b == 0.0 && a.is_sign_negative() != b.is_sign_negative() {
        return if is_min { -0.0 } else { 0.0 };
    }
    if is_min { a.min(b) } else { a.max(b) }
}

fn fp_max(a: f64, b: f64, numeric: bool) -> f64 {
    fp_maxmin(a, b, numeric, false)
}

fn fp_min(a: f64, b: f64, numeric: bool) -> f64 {
    fp_maxmin(a, b, numeric, true)
}

impl Interpreter {
    pub fn new(
        image: LoadedImage,
        entry_point: u64,
        window: Option<crate::window::WindowConfig>,
    ) -> Self {
        let init_queue: VecDeque<u64> = image.initializers.iter().copied().collect();
        Interpreter {
            x: [0; 31],
            vec_regs: [0; 32],
            sp: image.memory.stack_top(),
            pc: entry_point,
            n: false,
            z: false,
            c: false,
            v: false,
            executed: 0,
            prev_pc: None,
            image,
            window,
            host_frames: Vec::new(),
            coop_active: false,
            coop_slices_left: -1,
            init_queue,
            guest_trace_enabled: std::env::var_os("IPA_SIM_GUEST_TRACE").is_some(),
            guest_trace: VecDeque::new(),
            histogram: std::env::var_os("IPA_SIM_HISTOGRAM")
                .is_some()
                .then(std::collections::HashMap::new),
            instruction_limit: INSTRUCTION_LIMIT,
            thread_ctxs: std::collections::BTreeMap::new(),
            current_handle: 0,
            excl_reservation: None,
            fpcr: 0,
            fpsr: 0,
            unwind_abort: false,
        }
    }

    /// Override the execution budget (instruction limit) for this run.
    /// The default (10,000,000) preserves historical spec behaviour.
    pub fn set_instruction_limit(&mut self, limit: u64) {
        self.instruction_limit = limit;
    }

    #[allow(dead_code)]
    pub fn instruction_limit(&self) -> u64 {
        self.instruction_limit
    }

    /// Sorted (count desc) family histogram lines, if enabled.
    pub fn histogram_lines(&self) -> Vec<String> {
        let Some(h) = &self.histogram else {
            return Vec::new();
        };
        let mut v: Vec<(&'static str, u64)> = h.iter().map(|(k, c)| (*k, *c)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        v.iter().map(|(k, c)| format!("{c:>10}  {k}")).collect()
    }

    pub fn guest_trace_lines(&self) -> Vec<String> {
        self.guest_trace.iter().cloned().collect()
    }

    fn guest_trace_push(&mut self, cur: u64, word: u32) {
        if !self.guest_trace_enabled {
            return;
        }
        let mnemonic = crate::isa::decode_instruction(word).unwrap_or("<unknown>");
        self.guest_trace.push_back(format!(
            "{cur:#x}: {word:08x} {mnemonic} x0={:#x} x1={:#x} x2={:#x} x3={:#x} x4={:#x} x5={:#x} x6={:#x} x7={:#x} x8={:#x} x9={:#x} x19={:#x} x20={:#x} x21={:#x} x22={:#x} x23={:#x} x24={:#x} x25={:#x} x26={:#x} x27={:#x} x28={:#x} sp={:#x}",
            self.x[0],
            self.x[1],
            self.x[2],
            self.x[3],
            self.x[4],
            self.x[5],
            self.x[6],
            self.x[7],
            self.x[8],
            self.x[9],
            self.x[19],
            self.x[20],
            self.x[21],
            self.x[22],
            self.x[23],
            self.x[24],
            self.x[25],
            self.x[26],
            self.x[27],
            self.x[28],
            self.sp
        ));
        while self.guest_trace.len() > 10000 {
            self.guest_trace.pop_front();
        }
    }

    fn snapshot(&self) -> ([u64; 8], u64, u64) {
        let mut regs = [0u64; 8];
        regs.copy_from_slice(&self.x[..8]);
        (regs, self.sp, self.x[30])
    }

    fn reg_sp(&self, i: u32) -> u64 {
        if i == 31 { self.sp } else { self.x[i as usize] }
    }

    fn reg_zr(&self, i: u32) -> u64 {
        if i == 31 { 0 } else { self.x[i as usize] }
    }

    fn set_reg_sp(&mut self, i: u32, v: u64) {
        if i == 31 {
            self.sp = v;
        } else {
            self.x[i as usize] = v;
        }
    }

    fn set_reg_zr(&mut self, i: u32, v: u64) {
        if i != 31 {
            self.x[i as usize] = v;
        }
    }

    /// Cycle 20: accumulate FPSR cumulative flags for an FP event,
    /// honouring trap-enable suppression (DDI0487: with the
    /// corresponding FPCR.*E bit set the PE does not update the
    /// cumulative bit; the trap itself is not modelled, SD-20).
    fn fp_raise(&mut self, bits: u32) {
        use crate::isa::{FPSR_DZC, FPSR_IDC, FPSR_IOC, FPSR_IXC, FPSR_OFC, FPSR_UFC};
        const MAP: [(u32, u32); 6] = [
            (FPSR_IOC, 1 << 8),  // IOE
            (FPSR_DZC, 1 << 9),  // DZE
            (FPSR_OFC, 1 << 10), // OFE
            (FPSR_UFC, 1 << 11), // UFE
            (FPSR_IXC, 1 << 12), // IXE
            (FPSR_IDC, 1 << 15), // IDE
        ];
        for (bit, enable) in MAP {
            if bits & bit != 0 && self.fpcr & enable == 0 {
                self.fpsr |= bit;
            }
        }
    }

    /// Cycle-20 FP event detection for two-operand scalar ops:
    /// IOC when an invalid operation produces a NaN from non-NaN
    /// inputs; DZC for finite-nonzero / 0 division; OFC|IXC for
    /// overflow to infinity from finite inputs (divide-by-zero
    /// excluded: DZC only). `result` is the domain-rounded value
    /// (f32/f16 cast applied by the caller for S/H forms).
    fn fp_flags_binary(&mut self, a: f64, b: f64, result: f64, is_div: bool) {
        use crate::isa::{FPSR_DZC, FPSR_IOC, FPSR_IXC, FPSR_OFC};
        let mut bits = 0u32;
        if result.is_nan() && !a.is_nan() && !b.is_nan() {
            bits |= FPSR_IOC;
        }
        if is_div && b == 0.0 && a.is_finite() && a != 0.0 {
            bits |= FPSR_DZC;
        }
        if result.is_infinite() && a.is_finite() && b.is_finite() && bits & FPSR_DZC == 0 {
            bits |= FPSR_OFC | FPSR_IXC;
        }
        self.fp_raise(bits);
    }

    fn fault(&self, pc: u64, addr: u64) -> AppError {
        AppError::execution(format!("memory fault at pc 0x{pc:x} accessing 0x{addr:x}"))
    }

    fn fault_exec(&self, pc: u64, addr: u64) -> ExecError {
        ExecError {
            stop: TraceStop::MemoryFault,
            app: self.fault(pc, addr),
        }
    }

    fn load_int(&mut self, pc: u64, addr: u64, size: usize) -> StepResult<u64> {
        // Bind interception applies only to lazily-allocated data/class
        // binds. Function binds are materialised into guest memory at
        // load, so their loads read memory directly — intercepting them
        // here returned trampoline addresses for stack slots that happen
        // to coincide with GOT VAs (Stremio x30 corruption root cause).
        if size == 8
            && !self.image.is_function_bind(addr)
            && let Some(value) = self.image.bind_load_value(addr)
        {
            return Ok(value);
        }
        let bytes = self
            .image
            .memory
            .read_bytes(addr, size)
            .map_err(|f| self.fault_exec(pc, f.addr))?;
        let mut v: u64 = 0;
        for (i, b) in bytes.iter().enumerate() {
            v |= u64::from(*b) << (i * 8);
        }
        Ok(v)
    }

    fn store_int(&mut self, pc: u64, addr: u64, size: usize, value: u64) -> StepResult<()> {
        let mut bytes = [0u8; 8];
        bytes[..size].copy_from_slice(&value.to_le_bytes()[..size]);
        self.image
            .memory
            .write_bytes(addr, &bytes[..size])
            .map_err(|f| self.fault_exec(pc, f.addr))
    }

    fn set_flags_logic(&mut self, result: u64, sf: bool) {
        let r = result & width_mask(sf);
        self.n = sf && r >> 63 != 0 || !sf && r >> 31 != 0;
        self.z = r == 0;
        self.c = false;
        self.v = false;
    }

    fn flags_add(&mut self, a: u64, b: u64, result: u64, sf: bool) {
        let _ = result;
        let f = crate::isa::add_with_flags(a, b, sf).1;
        self.n = f.n;
        self.z = f.z;
        self.c = f.c;
        self.v = f.v;
    }

    fn flags_sub(&mut self, a: u64, b: u64, result: u64, sf: bool) {
        let _ = result;
        let f = crate::isa::sub_with_flags(a, b, sf).1;
        self.n = f.n;
        self.z = f.z;
        self.c = f.c;
        self.v = f.v;
    }

    fn cond_true(&self, cond: u32) -> bool {
        crate::isa::condition_holds(cond, self.n, self.z, self.c, self.v)
    }

    fn shifted(&self, value: u64, shift_type: u32, amount: u32, sf: bool) -> u64 {
        crate::isa::shifted_operand(value, shift_type, amount, sf)
    }

    /// One `CFRunLoopRunInMode` turn: stopped (2) takes priority,
    /// then a pending wakeup (4 = handled source); otherwise host
    /// messages are pumped for a bounded slice (capped at 50 ms per
    /// turn in this single-threaded host model) and the turn times
    /// out (3), or finishes (1) if the host window was closed.
    fn runloop_run_in_mode(&mut self, timeout_secs: f64) -> u64 {
        if self.image.runloop_take_stopped() {
            return 2;
        }
        if self.image.runloop_take_wakeup() {
            return 4;
        }
        if crate::window::take_pending_events() > 0 {
            return 4;
        }
        // Cooperative first-frame path: show the host window on the
        // first guest run-loop turn and refresh its layer snapshot
        // whenever the guest committed new layer state.
        if self.window.is_some() && !crate::window::window_shown() {
            crate::window::set_render_layers(self.image.flatten_visible());
            if let Some(config) = &self.window {
                crate::window::show_window(config);
            }
        } else if self.image.ca_take_dirty_snapshot() {
            crate::window::set_render_layers(self.image.flatten_visible());
        }
        let secs = if timeout_secs.is_finite() && timeout_secs > 0.0 {
            timeout_secs.min(0.05)
        } else {
            0.0
        };
        if crate::window::pump_slice(secs) {
            return 1;
        }
        3
    }

    /// Next due guest callback for cooperative UI pumping:
    /// a due run-loop timer (C callback with info in x0), else a
    /// due display link (ObjC IMP with target/selector/displaylink
    /// in x0/x1/x2). Returns (pc, x0, x1, x2).
    fn next_coop_callback(&mut self) -> Option<(u64, u64, u64, u64)> {
        let now = self.image.ca_current_media_time();
        if let Some((callback, info)) = self.image.due_timer(now) {
            return Some((callback, info, 0, 0));
        }
        if let Some((target, sel, link_id)) = self.image.due_displaylink(now) {
            let isa = self.image.memory.read_u64(target).ok()?;
            let (imp, sel_va) = self.image.find_imp(isa, &sel)?;
            return Some((imp, target, sel_va, link_id));
        }
        if let Some(block) = self.image.dispatch_pop_main_block()
            && let Some(invoke) = self.image.block_invoke(block)
        {
            return Some((invoke, block, 0, 0));
        }
        if let Some(block) = self.image.dispatch_pop_due_after(now)
            && let Some(invoke) = self.image.block_invoke(block)
        {
            return Some((invoke, block, 0, 0));
        }
        None
    }

    /// One cooperative UI slice while the guest is suspended at
    /// the UIApplicationMain return point: pump host messages for
    /// 16 ms, refresh the layer snapshot when the guest committed,
    /// and jump to the next due guest callback if any.
    fn coop_step(&mut self) -> CoopStep {
        if crate::window::pump_slice(0.016) {
            crate::window::destroy_window();
            return CoopStep::Resume;
        }
        if self.coop_slices_left == 0 {
            crate::window::destroy_window();
            return CoopStep::Resume;
        }
        if self.coop_slices_left > 0 {
            self.coop_slices_left -= 1;
        }
        if self.image.ca_take_dirty_snapshot() {
            crate::window::set_render_layers(self.image.flatten_visible());
        }
        if let Some((pc, x0, x1, x2)) = self.next_coop_callback() {
            self.host_frames.push(HostCallFrame {
                saved_x: self.x,
                saved_sp: self.sp,
                saved_n: self.n,
                saved_z: self.z,
                saved_c: self.c,
                saved_v: self.v,
                saved_pc: self.pc,
                sentinel: 0,
                completion: FrameCompletion::UiTick,
            });
            self.x[0] = x0;
            self.x[1] = x1;
            self.x[2] = x2;
            self.x[30] = 0;
            self.pc = pc;
            return CoopStep::Jumped;
        }
        CoopStep::Stay
    }

    /// `CFRunLoopRun`: repeated turns until stopped/finished; in
    /// this host model bounded to three timed-out turns so a guest
    /// expecting an externally-signalled source cannot spin forever.
    fn runloop_run(&mut self) -> u64 {
        let mut rounds = 0;
        loop {
            let result = self.runloop_run_in_mode(f64::INFINITY);
            if result != 3 {
                return result;
            }
            rounds += 1;
            if rounds >= 3 {
                return 1;
            }
        }
    }

    /// Shared scalar load/store for a computed address. `size` is already
    /// the log2 of the access size, `opc` is bits 23:22 of the encoding.
    fn scalar_io(
        &mut self,
        word: u32,
        pc: u64,
        size: u32,
        opc: u32,
        rt: u32,
        addr: u64,
    ) -> StepResult<()> {
        let nbytes = 1usize << size;
        if opc == 0 {
            let value = self.reg_zr(rt);
            return self.store_int(pc, addr, nbytes, value);
        }
        let raw = self.load_int(pc, addr, nbytes)?;
        let value = match (size, opc) {
            (_, 1) => raw,
            (0, 2) => i64::from(raw as u8 as i8 as i32) as u64,
            (0, 3) => (raw as u8 as i8 as i64) as u64,
            (1, 2) => i64::from(raw as u16 as i16 as i32) as u64,
            (1, 3) => (raw as u16 as i16 as i64) as u64,
            (2, 2) => (raw as u32 as i32 as i64) as u64,
            _ => {
                return Err(Self::unsupported(word, pc));
            }
        };
        self.set_reg_zr(rt, value);
        Ok(())
    }

    fn scalar_io_fp(
        &mut self,
        word: u32,
        pc: u64,
        size: u32,
        opc: u32,
        rt: u32,
        addr: u64,
    ) -> StepResult<()> {
        let nbytes: usize = match (size, opc) {
            (0, 0) | (0, 1) => 1,
            (1, 0) | (1, 1) => 2,
            (2, 0) | (2, 1) => 4,
            (3, 0) | (3, 1) => 8,
            (0, 2) | (0, 3) => 16,
            _ => return Err(Self::unsupported(word, pc)),
        };
        if opc & 1 == 1 {
            let bytes = self
                .image
                .memory
                .read_bytes(addr, nbytes)
                .map_err(|f| self.fault_exec(pc, f.addr))?;
            let mut value: u128 = 0;
            for (i, b) in bytes.iter().enumerate() {
                value |= u128::from(*b) << (i * 8);
            }
            self.vec_regs[rt as usize] = value;
        } else {
            let bytes = self.vec_regs[rt as usize].to_le_bytes();
            self.image
                .memory
                .write_bytes(addr, &bytes[..nbytes])
                .map_err(|f| self.fault_exec(pc, f.addr))?;
        }
        Ok(())
    }

    fn unsupported(word: u32, pc: u64) -> ExecError {
        ExecError {
            stop: TraceStop::UnsupportedInstruction,
            app: AppError::execution(format!(
                "unsupported instruction {} at pc 0x{pc:x}",
                hex_word(word)
            )),
        }
    }

    fn step(&mut self, word: u32, cur: u64) -> StepResult<()> {
        // FP/SIMD pair load/store (STP/LDP with V=1).
        if word >> 27 & 0x7 == 0b101 && word >> 26 & 1 == 1 && word >> 25 & 1 == 0 {
            let opc = word >> 30 & 0x3;
            let access: usize = match opc {
                0 => 4,
                1 => 8,
                2 => 16,
                _ => return Err(Self::unsupported(word, cur)),
            };
            let load = word >> 22 & 1 == 1;
            let mode = (word >> 23) & 0x3;
            let imm7 = sign_extend(u64::from((word >> 15) & 0x7F), 7);
            let offset = (imm7 * access as i64) as u64;
            let rt2 = (word >> 10) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rt = word & 0x1F;
            let base = self.reg_sp(rn);
            let addr = match mode {
                1 => base,
                3 => base.wrapping_add(offset),
                _ => base.wrapping_add(offset),
            };
            if load {
                for (reg, off) in [(rt, 0u64), (rt2, access as u64)] {
                    let a = addr.wrapping_add(off);
                    let bytes = self
                        .image
                        .memory
                        .read_bytes(a, access)
                        .map_err(|f| self.fault_exec(cur, f.addr))?;
                    let mut value: u128 = 0;
                    for (i, b) in bytes.iter().enumerate() {
                        value |= u128::from(*b) << (i * 8);
                    }
                    self.vec_regs[reg as usize] = value;
                }
            } else {
                for (reg, off) in [(rt, 0u64), (rt2, access as u64)] {
                    let a = addr.wrapping_add(off);
                    let bytes = self.vec_regs[reg as usize].to_le_bytes();
                    self.image
                        .memory
                        .write_bytes(a, &bytes[..access])
                        .map_err(|f| self.fault_exec(cur, f.addr))?;
                }
            }
            match mode {
                1 => self.set_reg_sp(rn, base.wrapping_add(offset)),
                3 => self.set_reg_sp(rn, addr),
                _ => {}
            }
            return Ok(());
        }

        // Pair load/store (STP/LDP, 64- and 32-bit).
        if word & 0x3E00_0000 == 0x2800_0000 {
            let sf = word >> 30 & 0x3 == 2;
            if !sf && (word >> 30) & 0x3 == 1 {
                return Err(Self::unsupported(word, cur));
            }
            let load = word >> 22 & 1 == 1;
            let mode = (word >> 23) & 0x3;
            let imm7 = sign_extend(u64::from((word >> 15) & 0x7F), 7);
            let rt2 = (word >> 10) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rt = word & 0x1F;
            let scale: u32 = if (word >> 30) & 0x3 == 2 { 3 } else { 2 };
            let offset = (imm7 << scale) as u64;
            let base = self.reg_sp(rn);
            let addr = match mode {
                1 => base,                      // post-index
                3 => base.wrapping_add(offset), // pre-index
                2 => base.wrapping_add(offset), // signed offset
                _ => return Err(Self::unsupported(word, cur)),
            };
            let size = 1usize << scale;
            if load {
                let v1 = self.load_int(cur, addr, size)?;
                let v2 = self.load_int(cur, addr.wrapping_add(size as u64), size)?;
                self.set_reg_zr(rt, v1);
                self.set_reg_zr(rt2, v2);
            } else {
                let v1 = self.reg_zr(rt);
                let v2 = self.reg_zr(rt2);
                self.store_int(cur, addr, size, v1)?;
                self.store_int(cur, addr.wrapping_add(size as u64), size, v2)?;
            }
            match mode {
                1 => self.set_reg_sp(rn, base.wrapping_add(offset)),
                3 => self.set_reg_sp(rn, addr),
                _ => {}
            }
            return Ok(());
        }

        // Load/store exclusive, acquire/release, and CAS family
        // (DDI0487; Cycle-18 spec semantics). Ordering bits are
        // no-ops under cooperative scheduling on one host thread.
        // Exclusive monitor: per-thread reservation over a
        // 128-byte granule, cleared by CLREX, successful
        // STXR/STXP, and any guest-thread switch (scheduler;
        // implementation-defined spurious-failure allowance).
        if word >> 24 & 0x3F == 0x08 {
            let size = word >> 30;
            let o2 = word >> 23 & 1 == 1;
            let load = word >> 22 & 1 == 1;
            let o1 = word >> 21 & 1 == 1;
            let rs = (word >> 16) & 0x1F;
            let rt2 = (word >> 10) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rt = word & 0x1F;
            let base = self.reg_sp(rn);
            if o1 && o2 {
                // CAS family: Rt2 must be 11111 (else reserved).
                if rt2 != 31 {
                    return Err(Self::unsupported(word, cur));
                }
                let nbytes = 1usize << size;
                // Cycle 21: CAS requires natural alignment.
                if !base.is_multiple_of(nbytes as u64) {
                    return Err(self.fault_exec(cur, base));
                }
                let old = self.load_int(cur, base, nbytes)?;
                let mask = if nbytes >= 8 {
                    u64::MAX
                } else {
                    (1u64 << (nbytes * 8)) - 1
                };
                let desired = self.reg_zr(rt);
                if old == self.reg_zr(rs) & mask {
                    self.store_int(cur, base, nbytes, desired)?;
                }
                // Loaded value returns in Rs (zero-extended); Rt untouched.
                self.set_reg_zr(rs, old);
                return Ok(());
            }
            if o1 && rt2 == 31 && size < 2 {
                // CASP: bit31=0 (size<2), Rs/Rt even (else reserved).
                // size>=2 with Rt2=31 is LDXP/STXP (XZR second
                // register), handled by the pair path below.
                if rs % 2 == 1 || rt % 2 == 1 {
                    return Err(Self::unsupported(word, cur));
                }
                let elem = 4usize << size;
                // Cycle 21: CASP requires 16-byte (4-byte-elem: 8) alignment.
                if !base.is_multiple_of((2 * elem) as u64) {
                    return Err(self.fault_exec(cur, base));
                }
                let mask = if elem >= 8 {
                    u64::MAX
                } else {
                    (1u64 << (elem * 8)) - 1
                };
                let old_lo = self.load_int(cur, base, elem)?;
                let old_hi = self.load_int(cur, base.wrapping_add(elem as u64), elem)?;
                let exp = (self.reg_zr(rs) & mask, self.reg_zr(rs + 1) & mask);
                let des = (self.reg_zr(rt), self.reg_zr(rt + 1));
                if old_lo == exp.0 && old_hi == exp.1 {
                    // Pre-validate the full footprint (pair atomicity
                    // vs faults: no partial pair write).
                    self.image
                        .memory
                        .check_range(base, (2 * elem) as u64, crate::loader::guest_memory::PROT_W)
                        .map_err(|f| self.fault_exec(cur, f.addr))?;
                    self.store_int(cur, base, elem, des.0)?;
                    self.store_int(cur, base.wrapping_add(elem as u64), elem, des.1)?;
                }
                self.set_reg_zr(rs, old_lo);
                self.set_reg_zr(rs + 1, old_hi);
                return Ok(());
            }
            if o2 {
                // LDAR/STLR family (o1=0 here): Rs/Rt2 fixed 11111;
                // plain load/store, no reservation or status.
                if rs != 31 || rt2 != 31 {
                    return Err(Self::unsupported(word, cur));
                }
                let access = 1usize << size;
                // Cycle 21: LDAR/STLR require natural alignment
                // (strict-alignment model for atomic accesses).
                if !base.is_multiple_of(access as u64) {
                    return Err(self.fault_exec(cur, base));
                }
                if load {
                    let v = self.load_int(cur, base, access)?;
                    self.set_reg_zr(rt, v);
                } else {
                    let v = self.reg_zr(rt);
                    self.store_int(cur, base, access, v)?;
                }
                return Ok(());
            }
            let pair = o1;
            let access: usize = if pair {
                match size {
                    2 => 4,
                    3 => 8,
                    _ => return Err(Self::unsupported(word, cur)),
                }
            } else {
                1usize << size
            };
            let granule = base & !0x7Fu64;
            let footprint = if pair { access * 2 } else { access };
            let misaligned = !base.is_multiple_of(footprint as u64);
            // MonitorsPass: reservation exists and the whole
            // footprint lies inside the reserved 128-byte granule.
            let pass = self.excl_reservation == Some(granule)
                && base
                    .checked_add(footprint as u64)
                    .is_some_and(|e| e <= granule + 128);
            if load {
                // Cycle 21: load-exclusive requires alignment.
                if misaligned {
                    return Err(self.fault_exec(cur, base));
                }
                let v1 = self.load_int(cur, base, access)?;
                let v2 = if pair {
                    self.load_int(cur, base.wrapping_add(access as u64), access)?
                } else {
                    0
                };
                self.excl_reservation = Some(granule);
                if pair {
                    self.set_reg_zr(rt2, v2);
                }
                self.set_reg_zr(rt, v1);
            } else {
                // Store-exclusive alignment (DDI0487 C6.2.450):
                // fault only when MonitorsPass is TRUE; otherwise
                // the attempt fails with status 1 (chosen latitude).
                if misaligned && pass {
                    return Err(self.fault_exec(cur, base));
                }
                // Local monitor -> Open on ANY attempt while
                // reserved (B2.12.1): clear unconditionally.
                self.excl_reservation = None;
                let success = pass && !misaligned;
                if success {
                    // Pre-validate pair footprint (no partial writes).
                    self.image
                        .memory
                        .check_range(base, footprint as u64, crate::loader::guest_memory::PROT_W)
                        .map_err(|f| self.fault_exec(cur, f.addr))?;
                    let v1 = self.reg_zr(rt);
                    self.store_int(cur, base, access, v1)?;
                    if pair {
                        let v2 = self.reg_zr(rt2);
                        self.store_int(cur, base.wrapping_add(access as u64), access, v2)?;
                    }
                }
                if rs != 31 {
                    self.set_reg_zr(rs, u64::from(!success));
                }
            }
            return Ok(());
        }

        // Bitfield moves: SBFM/BFM/UBFM immediate (incl. ASR/LSR/LSL,
        // sign/zero-extend, extract and insert aliases).
        if word & 0x1F80_0000 == 0x1300_0000 {
            let sf = word >> 31 == 1;
            let opc = (word >> 29) & 0x3;
            let n = word >> 22 & 1;
            if n != u64::from(word >> 31) as u32 || opc == 3 {
                return Err(Self::unsupported(word, cur));
            }
            let immr = (word >> 16) & 0x3F;
            let imms = (word >> 10) & 0x3F;
            if !sf && (immr >> 5 == 1 || imms >> 5 == 1) {
                return Err(Self::unsupported(word, cur));
            }
            let datasize: u32 = if sf { 64 } else { 32 };
            let mask_all = width_mask(sf);
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let src = self.reg_zr(rn) & mask_all;
            let dst = self.reg_zr(rd) & mask_all;
            let mask_for = |width: u32| -> u64 {
                if width >= datasize {
                    mask_all
                } else {
                    (1u64 << width) - 1
                }
            };
            let result = match opc {
                // Architecturally: opc=00 SBFM, 01 BFM, 10 UBFM.
                2 => {
                    // UBFM: extract (imms>=immr) or insert-low (LSL form).
                    if imms >= immr {
                        let width = imms - immr + 1;
                        (src >> immr) & mask_for(width)
                    } else {
                        let lsb = datasize - immr;
                        ((src & mask_for(imms + 1)) << lsb) & mask_all
                    }
                }
                0 => {
                    // SBFM: extract with sign extension, or insert with
                    // sign fill above the inserted field.
                    if imms >= immr {
                        let width = imms - immr + 1;
                        let field = (src >> immr) & mask_for(width);
                        sign_extend(field, width) as u64 & mask_all
                    } else {
                        let lsb = datasize - immr;
                        let width = imms + 1;
                        let field = src & mask_for(width);
                        let shifted = (field << lsb) & mask_all;
                        if field >> (width - 1) & 1 == 1 {
                            let fill = if lsb + width >= 64 {
                                0
                            } else {
                                (!0u64 << (lsb + width)) & mask_all
                            };
                            shifted | fill
                        } else {
                            shifted
                        }
                    }
                }
                _ => {
                    // BFM: insert low bits (imms<immr, BFI form) or extract
                    // into the low bits of the destination (BFXIL form).
                    if imms >= immr {
                        let width = imms - immr + 1;
                        let m = mask_for(width);
                        (dst & !m) | ((src >> immr) & m)
                    } else {
                        let lsb = datasize - immr;
                        let width = imms + 1;
                        let m = mask_for(width) << lsb;
                        (dst & !m) | ((src & mask_for(width)) << lsb)
                    }
                }
            };
            self.set_reg_zr(rd, result & mask_all);
            return Ok(());
        }

        // EXTR (incl. ROR immediate when Rn == Rm). Pattern must
        // match the decoder's (0x1FA0_0000/0x1380_0000) so 32-bit
        // EXTR (N=0) is not rejected (Cycle-19 audit finding).
        if word & 0x1FA0_0000 == 0x1380_0000 {
            let sf = word >> 31 == 1;
            let n = word >> 22 & 1;
            if n != u64::from(word >> 31) as u32 {
                return Err(Self::unsupported(word, cur));
            }
            let rm = (word >> 16) & 0x1F;
            let imms = (word >> 10) & 0x3F;
            if !sf && imms >> 5 == 1 {
                return Err(Self::unsupported(word, cur));
            }
            let datasize: u32 = if sf { 64 } else { 32 };
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            // EXTR: (Rm >> imms) | (Rn << (datasize-imms)), inputs
            // masked to datasize first (Cycle-19.1 operand-order fix).
            let mask = width_mask(sf);
            let rn_v = self.reg_zr(rn) & mask;
            let rm_v = self.reg_zr(rm) & mask;
            let result = if imms == 0 {
                rm_v
            } else {
                ((rm_v >> imms) | (rn_v << (datasize - imms))) & mask
            };
            self.set_reg_zr(rd, result);
            return Ok(());
        }

        // Logical immediate (AND/ORR/EOR/ANDS with bitmask immediates).
        if word & 0x1F80_0000 == 0x1200_0000 {
            let sf = word >> 31 == 1;
            let opc = (word >> 29) & 0x3;
            let Some(mask) = decode_bitmask(word, sf) else {
                return Err(Self::unsupported(word, cur));
            };
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            // Logical immediate: Rn=31 is always ZR (all four
            // forms); Rd=31 is SP for AND/ORR/EOR (opc 0,1,2) and
            // ZR for ANDS (opc=3) - ARM pseudocode: `if d == 31
            // then SP = ZeroExtend(result)`. Regression: `and sp,
            // x9, #~0x7f` frame alignment was discarded,
            // collapsing guest frames.
            let a = self.reg_zr(rn);
            let result = match opc {
                0 => a & mask,
                1 => a | mask,
                2 => a ^ mask,
                _ => a & mask,
            };
            let result = result & width_mask(sf);
            if opc == 3 {
                self.set_flags_logic(result, sf);
                self.set_reg_zr(rd, result);
            } else if rd == 31 {
                self.set_reg_sp(rd, result);
            } else {
                self.set_reg_zr(rd, result);
            }
            return Ok(());
        }

        // FP/SIMD scalar unsigned-immediate load/store (V=1).
        if word >> 24 & 0x3F == 0x3D {
            let size = word >> 30;
            let opc = (word >> 22) & 0x3;
            let scale: u64 = if size == 0 && opc >= 2 {
                16
            } else {
                1u64 << size
            };
            let imm12 = u64::from((word >> 10) & 0xFFF) * scale;
            let rn = (word >> 5) & 0x1F;
            let rt = word & 0x1F;
            let addr = self.reg_sp(rn).wrapping_add(imm12);
            return self.scalar_io_fp(word, cur, size, opc, rt, addr);
        }

        // Advanced SIMD shift by immediate (Cycle 23 ISA-01):
        // 0 Q U 011110 immh immb opcode 1 Rn Rd. Mirrors the
        // decoder's Decoded::SimdShiftImm classes.
        if word >> 31 == 0
            && (word >> 23) & 0x3F == 0b011110
            && word >> 10 & 1 == 1
            && (word >> 19) & 0xF != 0
            && ((word >> 28) & 1 == 0 || word >> 30 & 1 == 1)
        {
            let q = word >> 30 & 1 == 1;
            let u = word >> 29 & 1 == 1;
            let scalar = word >> 28 & 1 == 1;
            let immh = (word >> 19) & 0xF;
            let immb = (word >> 16) & 0x7;
            let opcode = (word >> 11) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let t: u32 = (immh << 3) | immb;
            let mut esize: u32 = 8;
            while t >= 2 * esize {
                esize *= 2;
            }
            let src128 = self.vec_regs[rn as usize];
            let dst128 = self.vec_regs[rd as usize];
            let emask = |e: u32| -> u128 {
                if e >= 128 {
                    u128::MAX
                } else if e >= 64 {
                    u64::MAX as u128
                } else {
                    (1u128 << e) - 1
                }
            };
            let lane =
                |v: u128, i: u32, e: u32| -> u64 { ((v >> (i * e)) as u64) & (emask(e) as u64) };
            let sx = |v: u64, e: u32| -> i128 { crate::isa::sign_extend(v, e) as i128 };
            let sat_s = |v: i128, e: u32| -> u64 {
                let max = (1i128 << (e - 1)) - 1;
                let min = -(1i128 << (e - 1));
                (v.clamp(min, max) as u64) & (emask(e) as u64)
            };
            let sat_u = |v: i128, e: u32| -> u64 {
                let max = ((1u128 << e) - 1) as i128;
                (v.clamp(0, max) as u64) & (emask(e) as u64)
            };
            let mut out: u128 = 0;
            // Narrowing group.
            if matches!(opcode, 0b10000..=0b10011) {
                if scalar || immh >= 8 {
                    return Err(Self::unsupported(word, cur));
                }
                let (signed, rounding, saturate) = match (opcode, u) {
                    (0b10000, false) => (true, false, false),
                    (0b10001, false) => (true, true, false),
                    (0b10010, false) => (true, false, true),
                    (0b10011, false) => (true, true, true),
                    (0b10010, true) => (false, false, true),
                    (0b10011, true) => (false, true, true),
                    _ => return Err(Self::unsupported(word, cur)),
                };
                let shift = 2 * esize - t;
                let src_esize = esize * 2;
                let src = if q { src128 >> 64 } else { src128 };
                for i in 0..(64 / esize) {
                    let v = lane(src, i, src_esize);
                    let r: u64 = if signed {
                        let mut x = sx(v, src_esize);
                        if rounding && shift > 0 {
                            x += 1i128 << (shift - 1);
                        }
                        let r = x >> shift;
                        if saturate {
                            sat_s(r, esize)
                        } else {
                            (r as u64) & (emask(esize) as u64)
                        }
                    } else {
                        let mut x = u128::from(v);
                        if rounding && shift > 0 {
                            x += 1u128 << (shift - 1);
                        }
                        let r = x >> shift;
                        if saturate {
                            sat_u(r as i128, esize)
                        } else {
                            (r as u64) & (emask(esize) as u64)
                        }
                    };
                    out |= u128::from(r) << (i * esize);
                }
                self.vec_regs[rd as usize] = out;
                return Ok(());
            }
            // Long group.
            if opcode == 0b10100 {
                if scalar {
                    return Err(Self::unsupported(word, cur));
                }
                let dest_esize = esize * 2;
                let lanes = 128 / dest_esize;
                let shift = t - esize;
                let src = if q { src128 >> 64 } else { src128 };
                for i in 0..lanes {
                    let v = lane(src, i, esize);
                    let r: u64 = if u {
                        ((u128::from(v)) << shift) as u64
                    } else {
                        ((sx(v, esize) << shift) as u64) & (emask(dest_esize) as u64)
                    };
                    out |= u128::from(r & (emask(dest_esize) as u64)) << (i * dest_esize);
                }
                self.vec_regs[rd as usize] = out;
                return Ok(());
            }
            let width_bits: u32 = if scalar {
                esize
            } else if q {
                128
            } else {
                64
            };
            let lanes = width_bits / esize;
            if opcode >> 2 == 0 {
                // Right-shift group.
                let o1 = (opcode >> 1) & 1 == 1;
                let o0 = opcode & 1 == 1;
                let signed = !u;
                let shift = 2 * esize - t;
                for i in 0..lanes {
                    let v = lane(src128, i, esize);
                    let r: u64 = if signed {
                        let mut x = sx(v, esize);
                        if o1 && shift > 0 {
                            x += 1i128 << (shift - 1);
                        }
                        let sh = x >> shift;
                        if o0 {
                            ((sx(lane(dst128, i, esize), esize) + sh) as u64)
                                & (emask(esize) as u64)
                        } else {
                            (sh as u64) & (emask(esize) as u64)
                        }
                    } else {
                        let mut x = u128::from(v);
                        if o1 && shift > 0 {
                            x += 1u128 << (shift - 1);
                        }
                        let sh = x >> shift;
                        if o0 {
                            ((u128::from(lane(dst128, i, esize)) + sh) as u64)
                                & (emask(esize) as u64)
                        } else {
                            (sh as u64) & (emask(esize) as u64)
                        }
                    };
                    out |= u128::from(r) << (i * esize);
                }
            } else {
                match opcode {
                    0b01000 => {
                        // SRI.
                        if !u {
                            return Err(Self::unsupported(word, cur));
                        }
                        let shift = 2 * esize - t;
                        let mask: u128 = emask(esize) >> shift;
                        for i in 0..lanes {
                            let s = u128::from(lane(src128, i, esize)) >> shift;
                            let d = u128::from(lane(dst128, i, esize));
                            let r = (d & !mask) | s;
                            out |= (r & emask(esize)) << (i * esize);
                        }
                    }
                    0b01010 if !u => {
                        // SHL.
                        let shift = t - esize;
                        for i in 0..lanes {
                            let v = lane(src128, i, esize);
                            let r = ((u128::from(v)) << shift) as u64;
                            out |= u128::from(r & (emask(esize) as u64)) << (i * esize);
                        }
                    }
                    0b01010 => {
                        // SLI.
                        let shift = t - esize;
                        let mask: u128 = (emask(esize) << shift) & emask(esize);
                        for i in 0..lanes {
                            let s = (u128::from(lane(src128, i, esize)) << shift) & emask(esize);
                            let d = u128::from(lane(dst128, i, esize));
                            let r = (d & !mask) | s;
                            out |= (r & emask(esize)) << (i * esize);
                        }
                    }
                    0b01110 | 0b01100 => {
                        // Saturating left shifts.
                        let signed_in = !(u && opcode == 0b01110);
                        let signed_out = !u;
                        if opcode == 0b01100 && !u {
                            return Err(Self::unsupported(word, cur));
                        }
                        let shift = t - esize;
                        for i in 0..lanes {
                            let v = lane(src128, i, esize);
                            let r: u64 = if signed_out {
                                sat_s(sx(v, esize) << shift, esize)
                            } else if signed_in {
                                sat_u(sx(v, esize) << shift, esize)
                            } else {
                                let x = (u128::from(v)) << shift;
                                if x > emask(esize) {
                                    emask(esize) as u64
                                } else {
                                    x as u64
                                }
                            };
                            out |= u128::from(r & (emask(esize) as u64)) << (i * esize);
                        }
                    }
                    _ => return Err(Self::unsupported(word, cur)),
                }
            }
            self.vec_regs[rd as usize] = out;
            return Ok(());
        }

        // Advanced SIMD by indexed element (Cycle 23 ISA-01).
        if word >> 31 == 0
            && (word >> 24) & 0x1F == 0x0F
            && word >> 10 & 1 == 0
            && ((word >> 28) & 1 == 0 || word >> 30 & 1 == 1)
        {
            let q = word >> 30 & 1 == 1;
            let u = word >> 29 & 1 == 1;
            let scalar = word >> 28 & 1 == 1;
            let size = (word >> 22) & 0x3;
            let l = (word >> 21) & 1;
            let m = (word >> 20) & 1;
            let rm_lo = (word >> 16) & 0xF;
            let opcode = (word >> 12) & 0xF;
            let h = (word >> 11) & 1;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let is_fp_sd = size >= 2 && (opcode == 0b1001 || ((opcode & 0b1101) == 0b0001 && !u));
            let src128 = self.vec_regs[rn as usize];
            let dst128 = self.vec_regs[rd as usize];
            let emask = |e: u32| -> u128 {
                if e >= 64 {
                    u64::MAX as u128
                } else {
                    (1u128 << e) - 1
                }
            };
            let lane =
                |v: u128, i: u32, e: u32| -> u64 { ((v >> (i * e)) as u64) & (emask(e) as u64) };
            let sx = |v: u64, e: u32| -> i128 { crate::isa::sign_extend(v, e) as i128 };
            if is_fp_sd {
                let is_d = size & 1 == 1;
                let (index, rm): (u32, u32) = if is_d {
                    if l != 0 {
                        return Err(Self::unsupported(word, cur));
                    }
                    (h, (m << 4) | rm_lo)
                } else {
                    (((h << 1) | l), ((m << 4) | rm_lo))
                };
                let fesize: u32 = if is_d { 64 } else { 32 };
                let rm128 = self.vec_regs[rm as usize];
                let elem_bits = lane(rm128, index, fesize);
                let elem: f64 = if is_d {
                    f64::from_bits(elem_bits)
                } else {
                    f64::from(f32::from_bits(elem_bits as u32))
                };
                let width_bits: u32 = if scalar {
                    fesize
                } else if q {
                    128
                } else {
                    64
                };
                let lanes = width_bits / fesize;
                let mut out: u128 = 0;
                for i in 0..lanes {
                    let xbits = lane(src128, i, fesize);
                    let x: f64 = if is_d {
                        f64::from_bits(xbits)
                    } else {
                        f64::from(f32::from_bits(xbits as u32))
                    };
                    let r: f64 = match (opcode, u) {
                        (0b1001, _) => x * elem,
                        (0b0001, false) | (0b0101, false) => {
                            let dbits = lane(dst128, i, fesize);
                            let d: f64 = if is_d {
                                f64::from_bits(dbits)
                            } else {
                                f64::from(f32::from_bits(dbits as u32))
                            };
                            if opcode == 0b0001 {
                                x.mul_add(elem, d)
                            } else {
                                (-x).mul_add(elem, d)
                            }
                        }
                        _ => return Err(Self::unsupported(word, cur)),
                    };
                    let bits = if is_d {
                        u128::from(r.to_bits())
                    } else {
                        u128::from((r as f32).to_bits())
                    };
                    out |= (bits & emask(fesize)) << (i * fesize);
                }
                self.vec_regs[rd as usize] = out;
                return Ok(());
            }
            if size == 0 {
                return Err(Self::unsupported(word, cur));
            }
            let (index, rm): (u32, u32) = match size {
                1 => (((h << 2) | (l << 1) | m), rm_lo),
                2 => (((h << 1) | l), ((m << 4) | rm_lo)),
                _ => return Err(Self::unsupported(word, cur)),
            };
            let esize: u32 = 8 << size;
            let is_long = matches!((opcode, u), (0b1010, _) | (0b0010, _) | (0b0110, _));
            if is_long && scalar {
                return Err(Self::unsupported(word, cur));
            }
            let dest_esize = if is_long { esize * 2 } else { esize };
            let width_bits: u32 = if scalar {
                dest_esize
            } else if q {
                128
            } else {
                64
            };
            let lanes = width_bits / dest_esize;
            let rm128 = self.vec_regs[rm as usize];
            let elem = lane(rm128, index, esize);
            let signed_long = is_long && !u;
            let sat_s = |v: i128, e: u32| -> u64 {
                let max = (1i128 << (e - 1)) - 1;
                let min = -(1i128 << (e - 1));
                (v.clamp(min, max) as u64) & (emask(e) as u64)
            };
            let mut out: u128 = 0;
            for i in 0..lanes {
                let v = lane(src128, i, esize);
                let r: u64 = match (opcode, u) {
                    (0b1000, false) => v.wrapping_mul(elem) & (emask(esize) as u64),
                    (0b0000, true) => {
                        (lane(dst128, i, esize).wrapping_add(v.wrapping_mul(elem)))
                            & (emask(esize) as u64)
                    }
                    (0b0100, true) => {
                        (lane(dst128, i, esize).wrapping_sub(v.wrapping_mul(elem)))
                            & (emask(esize) as u64)
                    }
                    (0b1010, _) => {
                        let p: i128 = if signed_long {
                            sx(v, esize) * sx(elem, esize)
                        } else {
                            (u128::from(v) * u128::from(elem)) as i128
                        };
                        (p as u64) & (emask(dest_esize) as u64)
                    }
                    (0b0010, _) => {
                        let acc = lane(dst128, i, dest_esize);
                        if signed_long {
                            ((sx(acc, dest_esize) + sx(v, esize) * sx(elem, esize)) as u64)
                                & (emask(dest_esize) as u64)
                        } else {
                            (acc.wrapping_add(v.wrapping_mul(elem))) & (emask(dest_esize) as u64)
                        }
                    }
                    (0b0110, _) => {
                        let acc = lane(dst128, i, dest_esize);
                        if signed_long {
                            ((sx(acc, dest_esize) - sx(v, esize) * sx(elem, esize)) as u64)
                                & (emask(dest_esize) as u64)
                        } else {
                            (acc.wrapping_sub(v.wrapping_mul(elem))) & (emask(dest_esize) as u64)
                        }
                    }
                    (0b1100, false) | (0b1101, false) => {
                        let prod = (sx(v, esize) * sx(elem, esize)) << 1;
                        let prod = if opcode == 0b1101 {
                            prod + (1i128 << (esize - 1))
                        } else {
                            prod
                        };
                        sat_s(prod >> esize, esize)
                    }
                    _ => return Err(Self::unsupported(word, cur)),
                };
                out |= u128::from(r & (emask(dest_esize) as u64)) << (i * dest_esize);
            }
            self.vec_regs[rd as usize] = out;
            return Ok(());
        }

        // Advanced SIMD modified immediate (MOVI/MVNI/ORR/BIC/FMOV
        // vector). Full template: bits28:19 = 0111100000, bit10=1
        // (Cycle 23 ISA-01/ISA-04: op is bit29, not bit23).
        if word >> 31 == 0 && (word >> 19) & 0x3FF == 0b0111100000 && word >> 10 & 1 == 1 {
            let q = word >> 30 & 1 == 1;
            let op = word >> 29 & 1;
            let cmode = (word >> 12) & 0xF;
            if cmode == 0b1111 {
                // FMOV (vector, immediate): bits24-19 == 100000;
                // lane type from bit29 (D) / bit11 (H) / otherwise S.
                if (word >> 19) & 0x3F != 0b100000 {
                    return Err(Self::unsupported(word, cur));
                }
                let imm8 = (((word >> 16) & 0x7) << 5) | ((word >> 5) & 0x1F);
                let rd = word & 0x1F;
                let (lane_bits, lane_val): (u32, u128) = if word >> 29 & 1 == 1 {
                    if !q {
                        return Err(Self::unsupported(word, cur));
                    }
                    (64, u128::from(crate::isa::expand_fp_imm(imm8, 11, 52)))
                } else if word >> 11 & 1 == 1 {
                    (16, u128::from(crate::isa::expand_fp_imm(imm8, 5, 10)))
                } else {
                    (32, u128::from(crate::isa::expand_fp_imm(imm8, 8, 23)))
                };
                let mut value: u128 = 0;
                let mut s = 0;
                while s < 128 {
                    value |= lane_val << s;
                    s += lane_bits;
                }
                self.vec_regs[rd as usize] = if q {
                    value
                } else {
                    value & 0xFFFF_FFFF_FFFF_FFFF
                };
                return Ok(());
            }
            let imm8_raw = (((word >> 16) & 0x7) << 5) | ((word >> 5) & 0x1F);
            let rd = word & 0x1F;
            // AdvSIMDExpandImm raw expansion (Cycle 23 ISA-02/03/04).
            // cmode even: MOVI/MVNI overwrite (MVNI inverts the lane
            // except the cmode=1110/op=1 per-bit form); cmode odd:
            // ORR (op=0) dest |= expanded, BIC (op=1) dest &= ~expanded.
            let expanded: u128 = {
                let (lane_bits, lane_val) = crate::isa::expand_simd_imm(op, cmode, imm8_raw);
                let lane_val: u64 = if cmode & 1 == 0 && op == 1 && cmode != 0b1110 {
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
            let value: u128 = if cmode & 1 == 1 {
                let dest = self.vec_regs[rd as usize];
                if op == 0 {
                    dest | expanded
                } else {
                    dest & !expanded
                }
            } else {
                expanded
            };
            self.vec_regs[rd as usize] = if q {
                value
            } else {
                value & 0xFFFF_FFFF_FFFF_FFFF
            };
            return Ok(());
        }

        // ZIP/UZP/TRN permute (vector): U=0, bit21=0, bit10=0,
        // opcode bits15:11 in {3,5,7,11,13,15}. Must precede the
        // SIMD-copy block below, whose size=00 EXT template
        // otherwise captures these encodings. Scalar forms are
        // handled in the three-same block further down.
        if word >> 31 == 0 && word >> 24 & 0x1F == 0x0E && word >> 29 & 1 == 0 {
            let pop = (word >> 11) & 0x1F;
            if word >> 21 & 1 == 0 && word >> 10 & 1 == 0 && matches!(pop, 3 | 5 | 7 | 11 | 13 | 15)
            {
                let q = word >> 30 & 1 == 1;
                let size = (word >> 22) & 0x3;
                let pesize: u32 = 8 << size;
                let pwidth: u32 = if q { 128 } else { 64 };
                let rm = (word >> 16) & 0x1F;
                let rn = (word >> 5) & 0x1F;
                let rd = word & 0x1F;
                let a = self.vec_regs[rn as usize];
                let b = self.vec_regs[rm as usize];
                let lanes = pwidth / pesize;
                let half = lanes / 2;
                let elem = |v: u128, i: u32| -> u64 {
                    let m: u64 = if pesize >= 64 {
                        u64::MAX
                    } else {
                        (1u64 << pesize) - 1
                    };
                    ((v >> (i * pesize)) as u64) & m
                };
                let mut out: u128 = 0;
                for i in 0..lanes {
                    let second_off = if pop >> 3 & 1 == 1 { half } else { 0 };
                    let val = match pop & 7 {
                        7 => {
                            if i % 2 == 0 {
                                elem(a, second_off + i / 2)
                            } else {
                                elem(b, second_off + i / 2)
                            }
                        }
                        3 => {
                            let base = pop >> 3 & 1;
                            if i < half {
                                elem(a, 2 * i + base)
                            } else {
                                elem(b, 2 * (i - half) + base)
                            }
                        }
                        _ => {
                            let base = 2 * (i / 2) + (pop >> 3 & 1);
                            if i % 2 == 0 {
                                elem(a, base)
                            } else {
                                elem(b, base)
                            }
                        }
                    };
                    out |= (val as u128) << (i * pesize);
                }
                self.vec_regs[rd as usize] = out;
                return Ok(());
            }
        }

        // Advanced SIMD copy: DUP/INS/UMOV/SMOV (ASIMDINS) and EXT.
        // imm5 encodes destination element size/index: trailing-zero
        // count tz gives esize = 8<<tz, index = imm5 >> (tz+1).
        if word >> 31 == 0
            && word >> 24 & 0x1F == 0x0E
            && word >> 25 & 0x7 == 0x7
            && word >> 23 & 0x3 == 0
            && word >> 15 & 1 == 0
        {
            let q = word >> 30 & 1 == 1;
            let u = word >> 29 & 1;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let width_bits: u32 = if q { 128 } else { 64 };
            if word >> 10 & 1 == 0 && word >> 21 & 1 == 0 {
                // EXT: byte extract from concatenated Rn:Rm.
                if u != 1 {
                    return Err(Self::unsupported(word, cur));
                }
                let rm = (word >> 16) & 0x1F;
                let imm4 = (word >> 11) & 0xF;
                if imm4 >= width_bits / 8 {
                    return Err(Self::unsupported(word, cur));
                }
                let mut all = [0u8; 32];
                all[..16].copy_from_slice(&self.vec_regs[rn as usize].to_le_bytes());
                all[16..].copy_from_slice(&self.vec_regs[rm as usize].to_le_bytes());
                let mut out: u128 = 0;
                for i in 0..(width_bits / 8) {
                    out |= u128::from(all[imm4 as usize + i as usize]) << (i * 8);
                }
                self.vec_regs[rd as usize] = out;
                return Ok(());
            }
            if word >> 10 & 1 == 1 && word >> 21 & 1 == 0 {
                let imm5 = (word >> 16) & 0x1F;
                let imm4 = (word >> 11) & 0xF;
                if imm5 == 0 {
                    return Err(Self::unsupported(word, cur));
                }
                let tz = imm5.trailing_zeros();
                let esize: u32 = 8 << tz;
                let index = imm5 >> (tz + 1);
                let lane_mask: u128 = if esize >= 128 {
                    u128::MAX
                } else {
                    (1u128 << esize) - 1
                };
                let get_lane = |v: u128, idx: u32| -> u128 { (v >> (idx * esize)) & lane_mask };
                match (u, imm4) {
                    (0, 0) => {
                        // DUP (element): broadcast vector element.
                        let elem = get_lane(self.vec_regs[rn as usize], index);
                        let mut out: u128 = 0;
                        let mut s = 0;
                        while s < width_bits {
                            out |= elem << s;
                            s += esize;
                        }
                        self.vec_regs[rd as usize] = out;
                    }
                    (0, 1) => {
                        // DUP (general): broadcast GPR element.
                        let elem = u128::from(self.reg_zr(rn)) & lane_mask;
                        let mut out: u128 = 0;
                        let mut s = 0;
                        while s < width_bits {
                            out |= elem << s;
                            s += esize;
                        }
                        self.vec_regs[rd as usize] = out;
                    }
                    (0, 3) => {
                        // INS (general): insert GPR element (Q must be 1).
                        if !q {
                            return Err(Self::unsupported(word, cur));
                        }
                        let elem = u128::from(self.reg_zr(rn)) & lane_mask;
                        let cur = self.vec_regs[rd as usize];
                        self.vec_regs[rd as usize] =
                            (cur & !(lane_mask << (index * esize))) | (elem << (index * esize));
                    }
                    (0, 5) | (0, 7) => {
                        // SMOV (imm4=5) / UMOV (imm4=7): element to GPR.
                        if imm4 == 5 && esize > 32 {
                            return Err(Self::unsupported(word, cur));
                        }
                        if imm4 == 7 && esize > 64 {
                            return Err(Self::unsupported(word, cur));
                        }
                        let elem = get_lane(self.vec_regs[rn as usize], index);
                        let value: u64 = if imm4 == 5 {
                            crate::isa::sign_extend(elem as u64, esize) as u64
                        } else {
                            elem as u64
                        };
                        self.set_reg_zr(rd, value);
                    }
                    (1, _) => {
                        // INS (element): source index = imm4 >> tz.
                        let src_index = imm4 >> tz;
                        let elem = get_lane(self.vec_regs[rn as usize], src_index);
                        let cur = self.vec_regs[rd as usize];
                        self.vec_regs[rd as usize] =
                            (cur & !(lane_mask << (index * esize))) | (elem << (index * esize));
                    }
                    _ => return Err(Self::unsupported(word, cur)),
                }
                return Ok(());
            }
        }

        // Advanced SIMD vector logical (AND/BIC/ORR/ORN/EOR/EON).
        if word >> 31 == 0 && word >> 24 & 0x1F == 0x0E && word >> 10 & 0x3F == 7 {
            let q = word >> 30 & 1 == 1;
            let u = word >> 29 & 1;
            let b2321 = (word >> 21) & 0x7;
            let rm = (word >> 16) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let a = self.vec_regs[rn as usize];
            let b = self.vec_regs[rm as usize];
            let full: u128 = match (u, b2321) {
                (0, 1) => a & b,
                (0, 3) => a & !b,
                (0, 5) => a | b,
                (0, 7) => a | !b,
                (1, 1) => a ^ b,
                (1, 3) => a ^ !b,
                _ => return Err(Self::unsupported(word, cur)),
            };
            self.vec_regs[rd as usize] = if q {
                full
            } else {
                full & 0xFFFF_FFFF_FFFF_FFFF
            };
            return Ok(());
        }

        // FP data-processing (1/2/3-source) and compares.
        // (bit21 is the DP3 o1 bit; DP1/DP2/compare forms fix it to 1
        // and check it in their sub-branches below.)
        if word >> 31 == 0
            && word >> 29 & 0x3 == 0
            && word >> 28 & 1 == 1
            && word >> 25 & 0x7 == 0x7
        {
            let ftype = (word >> 22) & 0x3;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let get_f = |r: u32| -> f64 {
                let v = self.vec_regs[r as usize];
                match ftype {
                    0 => f32::from_bits(v as u32) as f64,
                    1 => f64::from_bits(v as u64),
                    _ => crate::isa::half_to_f64(v as u16),
                }
            };
            let set_f = |slot: &mut Self, r: u32, val: f64| {
                slot.vec_regs[r as usize] = match ftype {
                    0 => u128::from((val as f32).to_bits()),
                    1 => u128::from(val.to_bits()),
                    _ => u128::from(crate::isa::f64_to_half(val)),
                };
            };
            if word >> 24 & 1 == 1 {
                // DP3: FMADD/FMSUB/FNMADD/FNMSUB.
                let neg = word >> 21 & 1 == 1;
                let sub = word >> 15 & 1 == 1;
                let rm = (word >> 16) & 0x1F;
                let ra = (word >> 10) & 0x1F;
                let (a, b, c) = (get_f(rn), get_f(rm), get_f(ra));
                // DDI0487 DP3 formulation: op1 negated iff o1 != o0
                // (FMSUB/FNMADD), addend negated iff o1 (FNMADD/
                // FNMSUB); single fused rounding via mul_add.
                let op1 = if neg != sub { -a } else { a };
                let add = if neg { -c } else { c };
                let fused = match ftype {
                    0 => f64::from((op1 as f32).mul_add(b as f32, add as f32)),
                    _ => op1.mul_add(b, add),
                };
                // Cycle-20 FPSR events (interpreter subset, SD-21).
                let domain = if ftype == 0 {
                    f64::from(fused as f32)
                } else {
                    fused
                };
                if domain.is_nan() && !a.is_nan() && !b.is_nan() && !c.is_nan() {
                    self.fp_raise(crate::isa::FPSR_IOC);
                }
                if domain.is_infinite() && a.is_finite() && b.is_finite() && c.is_finite() {
                    self.fp_raise(crate::isa::FPSR_OFC | crate::isa::FPSR_IXC);
                }
                set_f(self, rd, fused);
                return Ok(());
            }
            // FCMP / FCCMP (bits13-10 distinguish; bit11 form).
            let cmp_form = (word >> 10) & 0x3;
            if cmp_form == 0b01 && word >> 21 & 1 == 1 {
                // FCCMP: cond bits15-12, nzcv bits3-0, op bit4=0.
                if word >> 4 & 1 == 1 {
                    return Err(Self::unsupported(word, cur));
                }
                let cond = (word >> 12) & 0xF;
                let rm = (word >> 16) & 0x1F;
                let (a, b) = (get_f(rn), get_f(rm));
                if self.cond_true(cond) {
                    let f = fp_compare_flags(a, b);
                    self.n = f.0;
                    self.z = f.1;
                    self.c = f.2;
                    self.v = f.3;
                    if a.is_nan() || b.is_nan() {
                        self.fp_raise(crate::isa::FPSR_IOC);
                    }
                } else {
                    let imm4 = word & 0xF;
                    self.n = imm4 & 0x8 != 0;
                    self.z = imm4 & 0x4 != 0;
                    self.c = imm4 & 0x2 != 0;
                    self.v = imm4 & 0x1 != 0;
                }
                return Ok(());
            }
            if (word >> 10) & 0xF == 0b1000 && word >> 21 & 1 == 1 && word >> 12 & 1 == 0 {
                // FCMP: opc bits4-3 must be 0; op bits15-14: 00 reg, 01 zero.
                if word >> 3 & 0x3 != 0 {
                    return Err(Self::unsupported(word, cur));
                }
                let op = (word >> 14) & 0x3;
                let a = get_f(rn);
                let b = if op == 0 {
                    get_f((word >> 16) & 0x1F)
                } else if op == 1 {
                    0.0
                } else {
                    return Err(Self::unsupported(word, cur));
                };
                let f = fp_compare_flags(a, b);
                self.n = f.0;
                self.z = f.1;
                self.c = f.2;
                self.v = f.3;
                if a.is_nan() || b.is_nan() {
                    self.fp_raise(crate::isa::FPSR_IOC);
                }
                return Ok(());
            }
            if word >> 10 & 0x3 == 0b10 && word >> 21 & 1 == 1 {
                // DP2 arithmetic.
                let opcode = (word >> 12) & 0xF;
                let rm = (word >> 16) & 0x1F;
                let (a, b) = (get_f(rn), get_f(rm));
                let result = match opcode {
                    0 => a * b,
                    1 => a / b,
                    2 => a + b,
                    3 => a - b,
                    4 => fp_max(a, b, false),
                    5 => fp_min(a, b, false),
                    6 => fp_max(a, b, true),
                    7 => fp_min(a, b, true),
                    8 => -(a * b),
                    _ => return Err(Self::unsupported(word, cur)),
                };
                // Cycle-20 FPSR events (interpreter subset, SD-21).
                let domain = match ftype {
                    0 => f64::from(result as f32),
                    2 => crate::isa::half_to_f64(crate::isa::f64_to_half(result)),
                    _ => result,
                };
                self.fp_flags_binary(a, b, domain, opcode == 1);
                set_f(self, rd, result);
                return Ok(());
            }
            if word >> 10 & 0x1F == 0b10000 && word >> 21 & 1 == 1 {
                // DP1: bits20-15 group.
                let grp = (word >> 15) & 0x3F;
                let a = get_f(rn);
                let result = match grp {
                    0b000000 => a,
                    0b000001 => a.abs(),
                    0b000010 => -a,
                    0b000011 => a.sqrt(),
                    0b001000 | 0b001110 | 0b001111 => a.round_ties_even(),
                    0b001001 => a.ceil(),
                    0b001010 => a.floor(),
                    0b001011 => a.trunc(),
                    0b001100 => a.signum() * (a.abs() + 0.5).floor(),
                    0b010000 | 0b010001 => {
                        // FRINT32Z/X: round to i32 then back.
                        let v = if grp == 0b010000 {
                            crate::isa::fp_to_i64(a, 3)
                        } else {
                            crate::isa::fp_to_i64(a, 0)
                        };
                        v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as f64
                    }
                    0b010010 | 0b010011 => {
                        if grp == 0b010010 {
                            crate::isa::fp_to_i64(a, 3) as f64
                        } else {
                            crate::isa::fp_to_i64(a, 0) as f64
                        }
                    }
                    0b000100 | 0b000101 | 0b000111 => {
                        // FCVT: value unchanged here; precision
                        // conversion happens in the store below.
                        a
                    }
                    _ => return Err(Self::unsupported(word, cur)),
                };
                // Cycle-20 FPSR events: FSQRT of negative -> IOC;
                // FRINTX (001111) signals inexact when it rounds.
                if grp == 0b000011 && a < 0.0 {
                    self.fp_raise(crate::isa::FPSR_IOC);
                }
                if grp == 0b001111 && a.is_finite() && result.is_finite() && result != a {
                    self.fp_raise(crate::isa::FPSR_IXC);
                }
                // FCVT group (0001xx except BFCVT 000110) needs a
                // precision-changing store, handled below.
                if (grp >> 2) == 0b0001 && grp != 0b000110 {
                    let dest_ftype = match (ftype, grp & 0x3) {
                        (0, 1) => 1,
                        (1, 0) => 0,
                        (3, 0) => 0,
                        (3, 1) => 1,
                        (0, 3) | (1, 3) => 3,
                        _ => return Err(Self::unsupported(word, cur)),
                    };
                    self.vec_regs[rd as usize] = match dest_ftype {
                        0 => u128::from((a as f32).to_bits()),
                        1 => u128::from(a.to_bits()),
                        _ => u128::from(crate::isa::f64_to_half(a)),
                    };
                    return Ok(());
                }
                set_f(self, rd, result);
                return Ok(());
            }
        }

        // FMOV scalar immediate (single/double/half).
        if word >> 29 & 0x7 == 0
            && word >> 28 & 1 == 1
            && word >> 25 & 0x7 == 0x7
            && word >> 24 & 1 == 0
            && word >> 21 & 1 == 1
            && word >> 10 & 0x7 == 0b100
            && word >> 5 & 0x1F == 0
        {
            let ftype = (word >> 22) & 0x3;
            let imm8 = (word >> 13) & 0xFF;
            let rd = word & 0x1F;
            let bits = match ftype {
                0 => crate::isa::expand_fp_imm(imm8, 8, 23),
                1 => crate::isa::expand_fp_imm(imm8, 11, 52),
                3 => crate::isa::expand_fp_imm(imm8, 5, 10),
                _ => return Err(Self::unsupported(word, cur)),
            };
            self.vec_regs[rd as usize] = u128::from(bits);
            return Ok(());
        }

        // FP data-processing (1-source): FMOV general and
        // float<->integer conversions (single/double, all rounding
        // modes, saturating; fixed-point scale forms unsupported).
        if word >> 28 & 1 == 1
            && word >> 29 & 0x3 == 0
            && word >> 25 & 0x7 == 0x7
            && word >> 24 & 1 == 0
            && word >> 21 & 1 == 1
            && word >> 10 & 0x3F == 0
        {
            let sf = word >> 31 == 1;
            let ftype = (word >> 22) & 0x3;
            let rmode_in = (word >> 19) & 0x3;
            let opcode = (word >> 16) & 0x7;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            // Operand float value for ftype 0 (f32) / 1 (f64).
            let src_f64 = |v: u128| -> Option<f64> {
                match ftype {
                    0 => Some(f32::from_bits(v as u32) as f64),
                    1 => Some(f64::from_bits(v as u64)),
                    _ => None,
                }
            };
            // sf selects the integer width; ftype the float width
            // (independent). Half forms (ftype=3) only occur as
            // FMOV general with sf=1 here.
            let valid_shape = (ftype == 0 || ftype == 1) || (ftype == 3 && sf);
            if !valid_shape {
                return Err(Self::unsupported(word, cur));
            }
            match (rmode_in, opcode) {
                (0, 7) => {
                    // FMOV (general): GPR -> FP register (low bits).
                    let bits = self.reg_zr(rn);
                    self.vec_regs[rd as usize] = if ftype == 3 {
                        u128::from(bits & 0xFFFF)
                    } else if sf {
                        u128::from(bits)
                    } else {
                        u128::from(bits as u32)
                    };
                }
                (0, 6) => {
                    // FMOV (general): FP register -> GPR (low bits).
                    let v = self.vec_regs[rn as usize];
                    self.set_reg_zr(
                        rd,
                        if ftype == 3 {
                            v as u64 & 0xFFFF
                        } else if sf {
                            v as u64
                        } else {
                            v as u32 as u64
                        },
                    );
                }
                (0, 2) | (0, 3) => {
                    // SCVTF / UCVTF: signed/unsigned int -> float.
                    let raw = self.reg_zr(rn);
                    let f: f64 = if opcode == 2 {
                        if sf {
                            (raw as i64) as f64
                        } else {
                            (raw as u32 as i32) as f64
                        }
                    } else if sf {
                        raw as f64
                    } else {
                        (raw as u32) as f64
                    };
                    self.vec_regs[rd as usize] = match ftype {
                        0 => u128::from((f as f32).to_bits()),
                        1 => u128::from(f.to_bits()),
                        _ => u128::from(crate::isa::f64_to_half(f)),
                    };
                }
                (0, 0)
                | (1, 0)
                | (2, 0)
                | (3, 0)
                | (0, 1)
                | (1, 1)
                | (2, 1)
                | (3, 1)
                | (0, 4)
                | (0, 5) => {
                    // FCVT* float -> int (opcode1/5 unsigned, 4 away signed).
                    let Some(x) = src_f64(self.vec_regs[rn as usize]) else {
                        return Err(Self::unsupported(word, cur));
                    };
                    let unsigned = matches!(opcode, 1 | 5);
                    let rmode = if opcode >= 4 { 4 } else { rmode_in };
                    let value: u64 = if unsigned {
                        let v = crate::isa::fp_to_u64(x, rmode);
                        if sf { v } else { v.min(u64::from(u32::MAX)) }
                    } else {
                        let v = crate::isa::fp_to_i64(x, rmode);
                        if sf {
                            v as u64
                        } else {
                            (v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32) as u32 as u64
                        }
                    };
                    self.set_reg_zr(rd, value);
                }
                _ => return Err(Self::unsupported(word, cur)),
            }
            return Ok(());
        }

        // Advanced SIMD three-same integer + compare (vector and
        // scalar) and compare-with-zero forms. Template: bit31=0,
        // bits27-25=111, bit24=0; three-same has bit21=1,bit10=1;
        // zero forms have bits21-17=10000, bits16-13=0100, bit11=1,
        // bit10=0. FP three-same encodings remain unsupported.
        if word >> 31 == 0 && word >> 25 & 0x7 == 0x7 && word >> 24 & 1 == 0 {
            let q = word >> 30 & 1 == 1;
            let u = word >> 29 & 1 == 1;
            let scalar = word >> 28 & 1 == 1;
            let size = (word >> 22) & 0x3;
            let esize: u32 = 8 << size;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let width_bits: u32 = if scalar {
                esize
            } else if q {
                128
            } else {
                64
            };
            let lane = |v: u128, i: u32| -> u64 {
                let m: u64 = if esize >= 64 {
                    u64::MAX
                } else {
                    (1u64 << esize) - 1
                };
                ((v >> (i * esize)) as u64) & m
            };
            let sx = |v: u64| -> i128 { crate::isa::sign_extend(v, esize) as i128 };
            let mask128: u128 = if esize >= 128 {
                u128::MAX
            } else {
                (1u128 << esize) - 1
            };
            let is_zero_form = (word >> 17) & 0x1F == 0b10000
                && (word >> 13) & 0xF == 0b0100
                && word >> 11 & 1 == 1
                && word >> 10 & 1 == 0;
            if is_zero_form {
                let op_bit = word >> 12 & 1;
                let a = self.vec_regs[rn as usize];
                let mut out: u128 = 0;
                let lanes = width_bits / esize;
                for i in 0..lanes {
                    let x = lane(a, i);
                    let truth = match (u, op_bit) {
                        (false, 0) => sx(x) > 0,
                        (false, 1) => x == 0,
                        (true, 0) => sx(x) >= 0,
                        _ => sx(x) <= 0,
                    };
                    if truth {
                        out |= mask128 << (i * esize);
                    }
                }
                self.vec_regs[rd as usize] = out;
                return Ok(());
            }
            // ZIP/UZP/TRN permute (U=0, bit21=0, bit10=0).
            if !u && word >> 21 & 1 == 0 && word >> 10 & 1 == 0 {
                let pop = (word >> 11) & 0x1F;
                if matches!(pop, 3 | 5 | 7 | 11 | 13 | 15) && (!scalar || size == 3) {
                    let (pesize, pwidth): (u32, u32) = if scalar {
                        (32, 64)
                    } else {
                        (esize, width_bits)
                    };
                    let rm = (word >> 16) & 0x1F;
                    let a = self.vec_regs[rn as usize];
                    let b = self.vec_regs[rm as usize];
                    let lanes = pwidth / pesize;
                    let half = lanes / 2;
                    let elem = |v: u128, i: u32| -> u64 {
                        let m: u64 = if pesize >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << pesize) - 1
                        };
                        ((v >> (i * pesize)) as u64) & m
                    };
                    let mut out: u128 = 0;
                    for i in 0..lanes {
                        let second_off = if pop >> 3 & 1 == 1 { half } else { 0 };
                        let val = match pop & 7 {
                            7 => {
                                if i % 2 == 0 {
                                    elem(a, second_off + i / 2)
                                } else {
                                    elem(b, second_off + i / 2)
                                }
                            }
                            3 => {
                                let base = pop >> 3 & 1;
                                if i < half {
                                    elem(a, 2 * i + base)
                                } else {
                                    elem(b, 2 * (i - half) + base)
                                }
                            }
                            _ => {
                                let base = 2 * (i / 2) + (pop >> 3 & 1);
                                if i % 2 == 0 {
                                    elem(a, base)
                                } else {
                                    elem(b, base)
                                }
                            }
                        };
                        out |= (val as u128) << (i * pesize);
                    }
                    self.vec_regs[rd as usize] = out;
                    return Ok(());
                }
            }
            if word >> 21 & 1 == 1 && word >> 10 & 1 == 1 {
                let rm = (word >> 16) & 0x1F;
                let opcode = (word >> 11) & 0x1F;
                let a = self.vec_regs[rn as usize];
                let b = self.vec_regs[rm as usize];
                let acc = self.vec_regs[rd as usize];
                let lanes = width_bits / esize;
                let sat_s = |v: i128| -> u64 {
                    let min = -(1i128 << (esize - 1));
                    let max = (1i128 << (esize - 1)) - 1;
                    (v.clamp(min, max) as u64) & (mask128 as u64)
                };
                let sat_u = |v: i128| -> u64 {
                    let max = if esize >= 64 {
                        u64::MAX as i128
                    } else {
                        (1i128 << esize) - 1
                    };
                    (v.clamp(0, max) as u64) & (mask128 as u64)
                };
                // FP three-same (opcode >= 11000): ftype is size bit0,
                // variant (add/sub, max/min) is size bit1.
                if opcode >= 0b11000 {
                    let is_double = size & 1 == 1;
                    let variant = (size >> 1) & 1;
                    let fesize: u32 = if is_double { 64 } else { 32 };
                    let flane = |v: u128, i: u32| -> f64 {
                        let raw = (v >> (i * fesize)) as u64;
                        if is_double {
                            f64::from_bits(raw)
                        } else {
                            f32::from_bits(raw as u32) as f64
                        }
                    };
                    let fmask: u128 = (1u128 << fesize) - 1;
                    let pairwise_fp = matches!(
                        (opcode, u, variant),
                        (0b11010, true, 0) | (0b11110, true, _) | (0b11000, true, _)
                    ) && !scalar;
                    let mut fout: u128 = 0;
                    if pairwise_fp {
                        // Every destination lane: 0..half from Rn
                        // pairs, half..lanes from Rm pairs (a/b are
                        // register snapshots, so aliasing is safe;
                        // fout starts at 0, zeroing the upper half
                        // of 64-bit forms).
                        let lanes = width_bits / fesize;
                        let half = lanes / 2;
                        for i in 0..lanes {
                            let (src, idx) = if i < half { (a, i) } else { (b, i - half) };
                            let x = flane(src, 2 * idx);
                            let y = flane(src, 2 * idx + 1);
                            let r = match (opcode, variant) {
                                (0b11010, _) => x + y,
                                (0b11110, 0) => fp_max(x, y, false),
                                (0b11110, _) => fp_min(x, y, false),
                                (0b11000, 0) => fp_max(x, y, true),
                                _ => fp_min(x, y, true),
                            };
                            let bits = if is_double {
                                u128::from(r.to_bits())
                            } else {
                                u128::from((r as f32).to_bits())
                            };
                            fout |= (bits & fmask) << (i * fesize);
                        }
                        self.vec_regs[rd as usize] = fout;
                        return Ok(());
                    }
                    // FP compares: FCMEQ/FCMGE/FCMGT/FACGE/FACGT.
                    let fp_cmp: Option<u8> = match (opcode, u, variant) {
                        (0b11100, false, 0) => Some(0),
                        (0b11100, true, 0) => Some(1),
                        (0b11100, true, _) => Some(2),
                        (0b11101, true, 0) => Some(3),
                        (0b11101, true, _) => Some(4),
                        _ => None,
                    };
                    if let Some(kind) = fp_cmp {
                        let flanes = if scalar { 1 } else { width_bits / fesize };
                        let mut cout: u128 = 0;
                        for i in 0..flanes {
                            let (x, y) = (flane(a, i), flane(b, i));
                            let truth = match kind {
                                0 => x == y,
                                1 => x >= y,
                                2 => x > y,
                                3 => x.abs() >= y.abs(),
                                _ => x.abs() > y.abs(),
                            };
                            if truth {
                                cout |= fmask << (i * fesize);
                            }
                        }
                        self.vec_regs[rd as usize] = cout;
                        return Ok(());
                    }
                    let flanes = if scalar { 1 } else { width_bits / fesize };
                    for i in 0..flanes {
                        let x = flane(a, i);
                        let y = flane(b, i);
                        let d = flane(acc, i);
                        let r: f64 = match (opcode, u, variant) {
                            (0b11000, false, 0) => fp_max(x, y, true),
                            (0b11000, false, _) => fp_min(x, y, true),
                            (0b11010, false, 0) => x + y,
                            (0b11010, false, _) => x - y,
                            // Scalar FADDP (variant 0; vector form goes
                            // through pairwise_fp above): plain add.
                            (0b11010, true, 0) => x + y,
                            // FABD (variant 1).
                            (0b11010, true, _) => (x - y).abs(),
                            (0b11011, false, _) => x * y,
                            (0b11011, true, _) => x * y,
                            (0b11110, false, 0) => fp_max(x, y, false),
                            (0b11110, false, _) => fp_min(x, y, false),
                            (0b11111, true, _) => x / y,
                            (0b11111, false, 0) => 2.0 / y - x,
                            (0b11111, false, _) => (3.0 - x * y) * (0.5 * y),
                            (0b11001, false, 0) => x.mul_add(y, d),
                            (0b11001, false, _) => (-x).mul_add(y, d),
                            _ => return Err(Self::unsupported(word, cur)),
                        };
                        let bits = if is_double {
                            u128::from(r.to_bits())
                        } else {
                            u128::from((r as f32).to_bits())
                        };
                        fout |= (bits & fmask) << (i * fesize);
                    }
                    // FP compares produce all-ones/zero lanes.
                    let cmp_result: Option<bool> = match (opcode, u, variant) {
                        (0b11100, false, 0) => Some(flane(a, 0) == flane(b, 0)),
                        _ => None,
                    };
                    let _ = cmp_result;
                    self.vec_regs[rd as usize] = fout;
                    return Ok(());
                }
                // Pairwise ops (ADDP/SMAXP/minp) handled separately.
                let pairwise =
                    matches!((opcode, u), (0b10111, _) | (0b10100, _) | (0b10101, _)) && !scalar;
                if pairwise {
                    // ADDP/SMAXP/SMINP vector: lanes 0..half from Rn
                    // pairs, half..lanes from Rm pairs (snapshots
                    // a/b make aliasing safe; out=0 zeroes the upper
                    // half of 64-bit forms).
                    let half = lanes / 2;
                    let mut out: u128 = 0;
                    for i in 0..lanes {
                        let s = if i < half { a } else { b };
                        let idx = if i < half { i } else { i - half };
                        let x = lane(s, 2 * idx);
                        let y = lane(s, 2 * idx + 1);
                        let r: u64 = match opcode {
                            0b10111 => x.wrapping_add(y) & (mask128 as u64),
                            0b10100 => {
                                if u {
                                    x.max(y)
                                } else {
                                    sx(x).max(sx(y)) as u64
                                }
                            }
                            _ => {
                                if u {
                                    x.min(y)
                                } else {
                                    sx(x).min(sx(y)) as u64
                                }
                            }
                        };
                        out |= u128::from(r & (mask128 as u64)) << (i * esize);
                    }
                    self.vec_regs[rd as usize] = out;
                    return Ok(());
                }
                let mut out: u128 = 0;
                for i in 0..lanes {
                    let x = lane(a, i);
                    let y = lane(b, i);
                    let d = lane(acc, i);
                    let r: u64 = match (opcode, u) {
                        (0b00000, false) => ((sx(x) + sx(y)) >> 1) as u64,
                        (0b00000, true) => (x + y) >> 1,
                        (0b00010, false) => ((sx(x) + sx(y) + 1) >> 1) as u64,
                        (0b00010, true) => (x + y + 1) >> 1,
                        (0b00100, false) => ((sx(x) - sx(y)) >> 1) as u64,
                        (0b00100, true) => x.wrapping_sub(y) >> 1,
                        (0b00001, false) => sat_s(sx(x) + sx(y)),
                        (0b00001, true) => sat_u(x as i128 + y as i128),
                        (0b00101, false) => sat_s(sx(x) - sx(y)),
                        (0b00101, true) => sat_u(x as i128 - y as i128),
                        (0b00110, false) => u64::from(sx(x) > sx(y)) * (mask128 as u64),
                        (0b00111, false) => u64::from(sx(x) >= sx(y)) * (mask128 as u64),
                        (0b00110, true) => u64::from(x > y) * (mask128 as u64),
                        (0b00111, true) => u64::from(x >= y) * (mask128 as u64),
                        (0b10001, false) => u64::from(x & y != 0) * (mask128 as u64),
                        (0b10001, true) => u64::from(x == y) * (mask128 as u64),
                        (0b10000, false) => x.wrapping_add(y),
                        (0b10000, true) => x.wrapping_sub(y),
                        (0b10010, false) => d.wrapping_add(x.wrapping_mul(y)),
                        (0b10010, true) => d.wrapping_sub(x.wrapping_mul(y)),
                        (0b10011, false) => x.wrapping_mul(y),
                        (0b10011, true) => {
                            // PMUL: carry-less multiply truncated.
                            let mut res: u64 = 0;
                            let mut yy = y;
                            let mut xx = x;
                            while yy != 0 {
                                if yy & 1 == 1 {
                                    res ^= xx;
                                }
                                xx <<= 1;
                                yy >>= 1;
                            }
                            res
                        }
                        (0b01100, false) => sx(x).max(sx(y)) as u64,
                        (0b01100, true) => x.max(y),
                        (0b01101, false) => sx(x).min(sx(y)) as u64,
                        (0b01101, true) => x.min(y),
                        // SABD: full unsigned element-width absolute
                        // difference (no saturation of the difference).
                        (0b01110, false) => {
                            u64::try_from((sx(x) - sx(y)).unsigned_abs()).unwrap_or(u64::MAX)
                        }
                        (0b01110, true) => x.abs_diff(y),
                        // SABA: wrapping (non-saturating) signed
                        // accumulate of |x-y| at element width.
                        (0b01111, false) => {
                            let temp = (sx(x) - sx(y)).unsigned_abs();
                            (sx(d) + temp as i128) as u64 & (mask128 as u64)
                        }
                        // UABA: wrapping unsigned accumulate (no
                        // saturation, no QC; see SABA note).
                        (0b01111, true) => d.wrapping_add(x.abs_diff(y)) & (mask128 as u64),
                        (0b10110, false) => {
                            let v = (sx(x) * sx(y)) << 1;
                            sat_s(v >> esize)
                        }
                        (0b10110, true) => {
                            let v = (sx(x) * sx(y)) << 1;
                            sat_s((v + (1i128 << (esize - 1))) >> esize)
                        }
                        (0b01000, false) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                (sx(x) << amt) as u64
                            } else {
                                (sx(x) >> (-amt)) as u64
                            }
                        }
                        (0b01000, true) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                ((x as u128) << amt) as u64
                            } else {
                                ((x as u128) >> (-amt)) as u64
                            }
                        }
                        (0b01010, false) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                let add = if amt == 0 { 0 } else { 1i128 << (amt - 1) };
                                ((sx(x) + add) >> amt) as u64
                            } else {
                                (sx(x) << (-amt)) as u64
                            }
                        }
                        (0b01010, true) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                let add = if amt == 0 { 0u128 } else { 1u128 << (amt - 1) };
                                (((x as u128) + add) >> amt) as u64
                            } else {
                                ((x as u128) << (-amt)) as u64
                            }
                        }
                        (0b01001, false) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                sat_s(sx(x) << amt)
                            } else {
                                (sx(x) >> (-amt)) as u64
                            }
                        }
                        (0b01001, true) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                sat_u((x as i128) << amt)
                            } else {
                                ((x as u128) >> (-amt)) as u64
                            }
                        }
                        (0b01011, false) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                let add = if amt == 0 { 0 } else { 1i128 << (amt - 1) };
                                sat_s((sx(x) + add) >> amt)
                            } else {
                                sat_s(sx(x) << (-amt))
                            }
                        }
                        (0b01011, true) => {
                            let amt = i32::from(y as u8 as i8).clamp(-127, 127);
                            if amt >= 0 {
                                let add = if amt == 0 { 0 } else { 1i128 << (amt - 1) };
                                sat_u(((x as i128) + add) >> amt)
                            } else {
                                sat_u((x as i128) << (-amt))
                            }
                        }
                        _ => return Err(Self::unsupported(word, cur)),
                    };
                    out |= u128::from(r & (mask128 as u64)) << (i * esize);
                }
                self.vec_regs[rd as usize] = out;
                return Ok(());
            }
        }

        // CLREX: clear this thread's exclusive reservation.
        // CRm immediate in bits[11:8] (default imm=15).
        if word & 0xFFFF_F0FF == 0xD503_305F {
            self.excl_reservation = None;
            return Ok(());
        }

        // Hint space (NOP/YIELD/WFE/WFI/SEV/SEVL/DGH/DBG/BTI/
        // XPACLRI...): all hints are no-ops in this model.
        if word & 0xFFFF_F01F == 0xD503_201F {
            return Ok(());
        }

        // Barrier space (DMB/DSB/ISB): no-ops ONLY under the
        // current single-threaded model (no other guest thread can
        // observe reordering). Concurrent guest execution would
        // require real barrier semantics (ARM DDI0487).
        if word & 0xFFFF_F01F == 0xD503_301F {
            return Ok(());
        }

        // MRS/MSR (register) to FPCR/FPSR only (Cycle 20; mirrors
        // the decoder's Decoded::FpSysReg). Template bits31:22 =
        // 1101010100, L=bit21, op0=11, op1=011, CRn=CRm=0100,
        // op2 = 0 (FPCR) / 1 (FPSR). Checked after Hint/CLREX/
        // Barrier, which share the prefix. Rt=31 is XZR both ways.
        if word & 0xFFC0_0000 == 0xD500_0000
            && (word >> 19) & 0x3 == 0b11
            && (word >> 16) & 0x7 == 0b011
            && (word >> 12) & 0xF == 0b0100
            && (word >> 8) & 0xF == 0b0100
            && (word >> 5) & 0x7 <= 1
        {
            let rt = word & 0x1F;
            let is_fpsr = (word >> 5) & 0x7 == 1;
            if word >> 21 & 1 == 1 {
                // MRS
                let v = if is_fpsr { self.fpsr } else { self.fpcr };
                self.set_reg_zr(rt, u64::from(v));
            } else {
                // MSR: store masked (RES0/RAZ-WI bits read as zero).
                let v = self.reg_zr(rt) as u32;
                if is_fpsr {
                    self.fpsr = v & crate::isa::FPSR_WRITABLE_MASK;
                } else {
                    self.fpcr = v & crate::isa::FPCR_WRITABLE_MASK;
                }
            }
            return Ok(());
        }

        // Advanced SIMD miscellaneous (unary): REV/CNT/CLS/CLZ/ABS/
        // NEG/saturating abs-neg, SADDLP/UADALP pairwise-long,
        // narrowing/widening shifts, and vector float conversions,
        // FRINT rounds, reciprocal/sqrt estimates. Template:
        // bits28-24 = 01110 (vector) / 01111 (scalar), bit21=1,
        // bits11-10=10. Compare-with-zero forms are handled by the
        // three-same block above.
        if word >> 31 == 0
            && word >> 25 & 0x7 == 0x7
            && word >> 24 & 1 == 0
            && word >> 10 & 0x3 == 0b10
        {
            let q = word >> 30 & 1 == 1;
            let u = word >> 29 & 1 == 1;
            // Vector misc fixes bit21=1; scalar misc has bit21=0.
            let scalar = word >> 21 & 1 == 0;
            let size = (word >> 22) & 0x3;
            let op6 = (word >> 12) & 0x3F;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let esize: u32 = 8 << size;
            let width_bits: u32 = if scalar {
                esize
            } else if q {
                128
            } else {
                64
            };
            let a = self.vec_regs[rn as usize];
            let lane = |v: u128, i: u32, e: u32| -> u64 {
                let m: u64 = if e >= 64 { u64::MAX } else { (1u64 << e) - 1 };
                ((v >> (i * e)) as u64) & m
            };
            let sx = |v: u64, e: u32| -> i128 { crate::isa::sign_extend(v, e) as i128 };
            let lanes = width_bits / esize;
            let mut out: u128 = 0;
            let put = |out: &mut u128, i: u32, e: u32, val: u64| {
                if i * e >= 128 {
                    return;
                }
                let m: u128 = if e >= 128 {
                    u128::MAX
                } else {
                    (1u128 << e) - 1
                };
                *out |= (u128::from(val) & m) << (i * e);
            };
            match op6 {
                0b000000 => {
                    // REV64 (U=0) / REV32 (U=1): byte-reverse in groups.
                    let grp: u32 = if u { 32 } else { 64 };
                    let glanes = width_bits / grp;
                    for i in 0..glanes {
                        let v = lane(a, i, grp);
                        let r = if grp == 64 {
                            v.swap_bytes()
                        } else {
                            u64::from((v as u32).swap_bytes())
                        };
                        put(&mut out, i, grp, r);
                    }
                }
                0b000001 => {
                    // REV16 (U=0, size=00): byte-reverse in 16-bit groups.
                    if u || size != 0 {
                        return Err(Self::unsupported(word, cur));
                    }
                    for i in 0..width_bits / 16 {
                        let v = lane(a, i, 16);
                        put(&mut out, i, 16, ((v & 0xFF) << 8) | ((v >> 8) & 0xFF));
                    }
                }
                0b000101 => {
                    if !u {
                        // CNT: popcount per lane.
                        for i in 0..lanes {
                            put(&mut out, i, esize, lane(a, i, esize).count_ones() as u64);
                        }
                    } else if size == 0 {
                        // MVN: bitwise NOT per lane.
                        for i in 0..lanes {
                            put(&mut out, i, esize, !lane(a, i, esize));
                        }
                    } else if size == 1 {
                        // RBIT: reverse bits within the lane.
                        for i in 0..lanes {
                            put(
                                &mut out,
                                i,
                                esize,
                                lane(a, i, esize).reverse_bits() >> (64 - esize),
                            );
                        }
                    } else {
                        return Err(Self::unsupported(word, cur));
                    }
                }
                0b000100 => {
                    for i in 0..lanes {
                        let v = lane(a, i, esize);
                        let r = if u {
                            v.leading_zeros().saturating_sub(64 - esize)
                        } else {
                            let sign = (v >> (esize - 1)) & 1;
                            let mut n = 0u32;
                            while n < esize && ((v >> (esize - 1 - n)) & 1) == sign {
                                n += 1;
                            }
                            n.min(esize - 1)
                        };
                        put(&mut out, i, esize, r as u64);
                    }
                }
                0b000010 | 0b000110 => {
                    // SADDLP/UADDLP (000010) and SADALP/UADALP (000110,
                    // accumulate into Rd), widening pairwise sums.
                    if scalar {
                        return Err(Self::unsupported(word, cur));
                    }
                    let widened: u32 = esize * 2;
                    let count = width_bits / widened;
                    let acc = self.vec_regs[rd as usize];
                    for i in 0..count {
                        let x = lane(a, 2 * i, esize);
                        let y = lane(a, 2 * i + 1, esize);
                        let sum: u64 = if u {
                            x.wrapping_add(y)
                        } else {
                            (sx(x, esize) + sx(y, esize)) as u64
                        };
                        let base = if op6 == 0b000110 {
                            lane(acc, i, widened)
                        } else {
                            0
                        };
                        put(&mut out, i, widened, sum.wrapping_add(base));
                    }
                }
                0b000111 => {
                    // SQABS (U=0) / SQNEG (U=1), saturating.
                    let min = -(1i128 << (esize - 1));
                    let max = (1i128 << (esize - 1)) - 1;
                    for i in 0..lanes {
                        let v = sx(lane(a, i, esize), esize);
                        let r = if u { -v } else { v.abs() };
                        put(&mut out, i, esize, r.clamp(min, max) as u64);
                    }
                }
                0b001011 => {
                    for i in 0..lanes {
                        let v = lane(a, i, esize);
                        let r = if u {
                            v.wrapping_neg()
                        } else {
                            sx(v, esize).unsigned_abs() as u64
                        };
                        put(&mut out, i, esize, r);
                    }
                }
                0b001010 if !u && (word >> 20) & 0x3 == 0b10 => {
                    // CMLT (compare with zero, signed).
                    for i in 0..lanes {
                        if sx(lane(a, i, esize), esize) < 0 {
                            let m: u128 = (1u128 << esize) - 1;
                            out |= m << (i * esize);
                        }
                    }
                }
                0b010010..=0b010100 => {
                    // Narrowing (XTN/SQXTN/UQXTN/SQXTUN) and SHLL.
                    if scalar {
                        return Err(Self::unsupported(word, cur));
                    }
                    let src_esize = esize * 2;
                    let src_lanes = width_bits / src_esize;
                    // XTN2/SQXTN2/UQXTN2/SQXTUN2 write the high half;
                    // SHLL2 (op 010011 with Q) writes the low half.
                    let dest_off = if q && op6 != 0b010011 { src_lanes } else { 0 };
                    for i in 0..src_lanes {
                        let v = lane(a, i, src_esize);
                        let r: u64 = match op6 {
                            0b010011 => {
                                // SHLL/SHLL2: sign-extend then <<1 widened.
                                (sx(v, src_esize) << 1) as u64
                            }
                            0b010010 if !u => v,
                            0b010010 => {
                                let s = sx(v, src_esize);
                                s.clamp(0, (1i128 << esize) - 1) as u64
                            }
                            0b010100 if !u => {
                                let min = -(1i128 << (esize - 1));
                                let max = (1i128 << (esize - 1)) - 1;
                                sx(v, src_esize).clamp(min, max) as u64
                            }
                            _ => {
                                let max = (1i128 << esize) - 1;
                                if v as i128 > max { max as u64 } else { v }
                            }
                        };
                        put(&mut out, dest_off + i, esize, r);
                    }
                }
                0b010110 | 0b010111 => {
                    // FCVTN/FCVTL conversions (and FCVTXN for U=1,
                    // size=01; BFCVTN size=10 U=0 unsupported).
                    if scalar {
                        return Err(Self::unsupported(word, cur));
                    }
                    let widening = op6 == 0b010111;
                    let (src_esize, dst_esize): (u32, u32) = if widening {
                        match size {
                            0 => (32, 64),
                            1 => (16, 32),
                            _ => return Err(Self::unsupported(word, cur)),
                        }
                    } else {
                        match size {
                            0 => (32, 16),
                            1 => (64, 32),
                            _ => return Err(Self::unsupported(word, cur)),
                        }
                    };
                    let src_lanes = width_bits / src_esize;
                    let upper = q && widening;
                    let to_f64 = |bits: u64, e: u32| -> f64 {
                        match e {
                            16 => crate::isa::half_to_f64(bits as u16),
                            32 => f32::from_bits(bits as u32) as f64,
                            _ => f64::from_bits(bits),
                        }
                    };
                    let from_f64 = |v: f64, e: u32| -> u64 {
                        match e {
                            16 => u64::from(crate::isa::f64_to_half(v)),
                            32 => u64::from((v as f32).to_bits()),
                            _ => v.to_bits(),
                        }
                    };
                    let dst_lanes = width_bits / dst_esize;
                    let (src_start, src_count, dest_off) = if widening {
                        if upper {
                            (src_lanes / 2, src_lanes / 2, src_lanes / 2)
                        } else {
                            (0, src_lanes, 0)
                        }
                    } else if q {
                        (0, src_lanes, dst_lanes / 2)
                    } else {
                        (0, src_lanes, 0)
                    };
                    for i in 0..src_count {
                        let v = to_f64(lane(a, src_start + i, src_esize), src_esize);
                        put(&mut out, dest_off + i, dst_esize, from_f64(v, dst_esize));
                    }
                    if widening && !q {
                        // FCVTL (low) dest lanes beyond src count stay zero.
                    }
                }
                0b011011 if !u && (word >> 20) & 0x3 == 0b11 => {
                    // ADDV: sum of all lanes modulo esize.
                    let mut sum: u64 = 0;
                    for i in 0..lanes {
                        sum = sum.wrapping_add(lane(a, i, esize));
                    }
                    put(&mut out, 0, esize, sum);
                }
                0b001010 | 0b011010 if (word >> 20) & 0x3 == 0b11 => {
                    // SMAXV/UMAXV (001010) / SMINV/UMINV (011010).
                    let is_min = op6 == 0b011010;
                    let mut best = lane(a, 0, esize);
                    for i in 1..lanes {
                        let v = lane(a, i, esize);
                        best = if u {
                            if is_min { best.min(v) } else { best.max(v) }
                        } else if is_min {
                            sx(best, esize).min(sx(v, esize)) as u64
                        } else {
                            sx(best, esize).max(sx(v, esize)) as u64
                        };
                    }
                    put(&mut out, 0, esize, best);
                }
                0b011111 if u && size >= 2 => {
                    // FSQRT (vector, size>=2 forms).
                    let fesize: u32 = if size == 3 { 16 } else { 64 };
                    let flanes = if scalar { 1 } else { width_bits / fesize };
                    for i in 0..flanes {
                        let raw = lane(a, i, fesize);
                        let x = if fesize == 16 {
                            crate::isa::half_to_f64(raw as u16)
                        } else {
                            f64::from_bits(raw)
                        };
                        let bits: u64 = if fesize == 16 {
                            u64::from(crate::isa::f64_to_half(x.sqrt()))
                        } else {
                            x.sqrt().to_bits()
                        };
                        put(&mut out, i, fesize, bits);
                    }
                }
                0b011100 | 0b011101 if size >= 2 => {
                    // FRECPE/URSQRTE/FRSQRTE estimates (size>=2 forms;
                    // op011100 U1 = URSQRTE, op011101 U0 = FRECPE,
                    // U1 = FRSQRTE). Exact-math results are within
                    // the architectural accuracy bounds.
                    let fesize: u32 = if size == 3 { 16 } else { 64 };
                    let flanes = if scalar { 1 } else { width_bits / fesize };
                    for i in 0..flanes {
                        let raw = lane(a, i, fesize);
                        let x = if fesize == 16 {
                            crate::isa::half_to_f64(raw as u16)
                        } else {
                            f64::from_bits(raw)
                        };
                        let r = match (op6, u) {
                            (0b011101, false) => 1.0 / x,
                            (0b011101, true) => 1.0 / x.sqrt(),
                            _ => 1.0 / x.sqrt(),
                        };
                        let bits: u64 = if fesize == 16 {
                            u64::from(crate::isa::f64_to_half(r))
                        } else {
                            r.to_bits()
                        };
                        put(&mut out, i, fesize, bits);
                    }
                }
                0b011000..=0b011111 => {
                    // FRINT rounds and float<->int vector conversions.
                    let is_double = size == 1 || (size >= 2 && !matches!(op6, 0b011010..=0b011101));
                    let fesize: u32 = if size == 3 {
                        16
                    } else if is_double {
                        64
                    } else {
                        32
                    };
                    let flanes = if scalar { 1 } else { width_bits / fesize };
                    let getf = |i: u32| -> f64 {
                        let raw = lane(a, i, fesize);
                        match fesize {
                            16 => crate::isa::half_to_f64(raw as u16),
                            32 => f32::from_bits(raw as u32) as f64,
                            _ => f64::from_bits(raw),
                        }
                    };
                    let putf = |out: &mut u128, i: u32, v: f64| {
                        let bits: u64 = match fesize {
                            16 => u64::from(crate::isa::f64_to_half(v)),
                            32 => u64::from((v as f32).to_bits()),
                            _ => v.to_bits(),
                        };
                        put(out, i, fesize, bits);
                    };
                    match op6 {
                        0b011101 => {
                            // SCVTF (U=0) / UCVTF (U=1) vector.
                            for i in 0..flanes {
                                let raw = lane(a, i, fesize);
                                let v = if u {
                                    raw as f64
                                } else {
                                    sx(raw, fesize) as f64
                                };
                                putf(&mut out, i, v);
                            }
                        }
                        0b011010..=0b011100 => {
                            // FCVTNS/MS/AS (U=0) and NU/MU/AU (U=1),
                            // PS/PU/ZS/ZU for size>=2 via rmode below.
                            let rmode = match (op6, size >= 2) {
                                (0b011010, false) => 0,
                                (0b011011, false) => 2,
                                (0b011100, false) => 4,
                                (0b011010, true) => 1,
                                _ => 3,
                            };
                            for i in 0..flanes {
                                let v = getf(i);
                                let r = if u {
                                    crate::isa::fp_to_u64(v, rmode)
                                } else {
                                    crate::isa::fp_to_i64(v, rmode) as u64
                                };
                                put(&mut out, i, fesize, r);
                            }
                        }
                        0b011110 | 0b011111 => {
                            // FRINT32Z/X (011110) and FRINT64Z/X (011111).
                            let to32 = op6 == 0b011110;
                            let rmode = if u { 0 } else { 3 };
                            let _ = rmode;
                            for i in 0..flanes {
                                let v = getf(i);
                                let r = if to32 {
                                    if u {
                                        crate::isa::fp_to_i64(v, 0)
                                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                                            as f64
                                    } else {
                                        crate::isa::fp_to_i64(v, 3)
                                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                                            as f64
                                    }
                                } else if u {
                                    crate::isa::fp_to_i64(v, 0) as f64
                                } else {
                                    crate::isa::fp_to_i64(v, 3) as f64
                                };
                                putf(&mut out, i, r);
                            }
                        }
                        _ => {
                            // FRINTN/P/M/Z/A/I/X by (U,size,op6).
                            let rmode = match (op6, u, size >= 2) {
                                (0b011000, false, false) => 0,
                                (0b011001, false, false) => 2,
                                (0b011000, false, true) => 1,
                                (0b011001, false, true) => 3,
                                (0b011000, true, false) => 4,
                                (0b011001, true, false) => 0,
                                (0b011001, true, true) => 0,
                                _ => return Err(Self::unsupported(word, cur)),
                            };
                            for i in 0..flanes {
                                putf(&mut out, i, crate::isa::fp_round(getf(i), rmode));
                            }
                        }
                    }
                }
                0b001100..=0b001111 => {
                    // FP compare-with-zero (size>=2 forms) and
                    // FABS/FNEG vector (size>=2): unary FP misc.
                    let fesize: u32 = if size == 3 { 16 } else { 64 };
                    let flanes = if scalar { 1 } else { width_bits / fesize };
                    let getf = |i: u32| -> f64 {
                        let raw = lane(a, i, fesize);
                        if fesize == 16 {
                            crate::isa::half_to_f64(raw as u16)
                        } else {
                            f64::from_bits(raw)
                        }
                    };
                    let putf = |out: &mut u128, i: u32, v: f64| {
                        let bits: u64 = if fesize == 16 {
                            u64::from(crate::isa::f64_to_half(v))
                        } else {
                            v.to_bits()
                        };
                        put(out, i, fesize, bits);
                    };
                    match op6 {
                        0b001111 if !u => {
                            for i in 0..flanes {
                                putf(&mut out, i, getf(i).abs());
                            }
                        }
                        0b001111 => {
                            for i in 0..flanes {
                                putf(&mut out, i, -getf(i));
                            }
                        }
                        _ => {
                            for i in 0..flanes {
                                let x = getf(i);
                                let truth = match (op6, u) {
                                    (0b001100, false) => x > 0.0,
                                    (0b001101, false) => x == 0.0,
                                    (0b001110, false) => x < 0.0,
                                    (0b001100, true) => x >= 0.0,
                                    (0b001101, true) => x <= 0.0,
                                    _ => return Err(Self::unsupported(word, cur)),
                                };
                                if truth {
                                    let m: u128 = (1u128 << fesize) - 1;
                                    out |= m << (i * fesize);
                                }
                            }
                        }
                    }
                }
                0b000011 if (word >> 20) & 0x3 == 0b11 => {
                    // SADDLV (U=0) / UADDLV (U=1): widening sum of all lanes.
                    if scalar {
                        return Err(Self::unsupported(word, cur));
                    }
                    let sum: u128 = (0..lanes).fold(0u128, |acc, i| {
                        let v = lane(a, i, esize);
                        if u {
                            acc + u128::from(v)
                        } else {
                            acc.wrapping_add(sx(v, esize) as u128)
                        }
                    });
                    let widened = esize * 2;
                    let m: u128 = if widened >= 128 {
                        u128::MAX
                    } else {
                        (1u128 << widened) - 1
                    };
                    out = sum & m;
                }
                _ => return Err(Self::unsupported(word, cur)),
            }
            self.vec_regs[rd as usize] = out;
            return Ok(());
        }

        // Multiply family: MADD/MSUB, SMADDL/SMSUBL, UMADDL/UMSUBL,
        // SMULH/UMULH (bits 28:21 selects, bits 30:29 must be zero).
        if matches!((word >> 21) & 0xFF, 0xD8..=0xDE) && word >> 29 & 0x3 == 0 {
            let sf = word >> 31 == 1;
            let grp = (word >> 21) & 0xFF;
            let rm = (word >> 16) & 0x1F;
            let o0 = word >> 15 & 1 == 1;
            let ra = (word >> 10) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let n = self.reg_zr(rn);
            let m = self.reg_zr(rm);
            let acc = self.reg_zr(ra);
            let result: u64 = match grp {
                0xD8 => {
                    let mask = width_mask(sf);
                    let prod = (n & mask).wrapping_mul(m & mask);
                    if o0 {
                        acc.wrapping_sub(prod)
                    } else {
                        acc.wrapping_add(prod)
                    }
                }
                0xD9 | 0xDD => {
                    if !sf {
                        return Err(Self::unsupported(word, cur));
                    }
                    let prod: u64 = if grp == 0xD9 {
                        ((n as u32 as i32 as i64).wrapping_mul(m as u32 as i32 as i64)) as u64
                    } else {
                        u64::from(n as u32) * u64::from(m as u32)
                    };
                    if o0 {
                        acc.wrapping_sub(prod)
                    } else {
                        acc.wrapping_add(prod)
                    }
                }
                0xDA | 0xDE => {
                    if !sf || ra != 31 {
                        return Err(Self::unsupported(word, cur));
                    }
                    if grp == 0xDA {
                        crate::isa::smulh(n, m)
                    } else {
                        crate::isa::umulh(n, m)
                    }
                }
                _ => return Err(Self::unsupported(word, cur)),
            };
            self.set_reg_zr(rd, result & width_mask(sf));
            return Ok(());
        }

        // Data-processing (1-source): RBIT/REV/CLZ/CLS.
        if word & 0x7FE0_0000 == 0x5AC0_0000 {
            let sf = word >> 31 == 1;
            let opcode = (word >> 10) & 0x3F;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            if (word >> 16) & 0x1F != 0 {
                return Err(Self::unsupported(word, cur));
            }
            match crate::isa::dp1_source(opcode, sf, self.reg_zr(rn)) {
                Some(result) => {
                    self.set_reg_zr(rd, result & width_mask(sf));
                    return Ok(());
                }
                None => return Err(Self::unsupported(word, cur)),
            }
        }

        // Data-processing (2-source): UDIV/SDIV and variable shifts.
        if word & 0x7FE0_0000 == 0x1AC0_0000 {
            let sf = word >> 31 == 1;
            let opcode = (word >> 10) & 0x3F;
            let rm = (word >> 16) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let a = self.reg_zr(rn);
            let b = self.reg_zr(rm);
            let mask = width_mask(sf);
            let result: u64 = match opcode {
                0b000010 => crate::isa::udiv(a, b, sf),
                0b000011 => crate::isa::sdiv(a, b, sf),
                0b001000 => crate::isa::shifted_operand(a, 0, b as u32, sf),
                0b001001 => crate::isa::shifted_operand(a, 1, b as u32, sf),
                0b001010 => crate::isa::shifted_operand(a, 2, b as u32, sf),
                0b001011 => crate::isa::shifted_operand(a, 3, b as u32, sf),
                _ => return Err(Self::unsupported(word, cur)),
            };
            self.set_reg_zr(rd, result & mask);
            return Ok(());
        }

        // MOV wide immediate (MOVZ/MOVN/MOVK).
        if word & 0x1F80_0000 == 0x1280_0000 {
            let sf = word >> 31 == 1;
            let opc = (word >> 29) & 0x3;
            let hw = (word >> 21) & 0x3;
            if !sf && hw > 1 {
                return Err(Self::unsupported(word, cur));
            }
            let imm16 = u64::from((word >> 5) & 0xFFFF);
            let rd = word & 0x1F;
            let mask = width_mask(sf);
            let result = match opc {
                0 => !(imm16 << (hw * 16)), // MOVN
                2 => imm16 << (hw * 16),    // MOVZ
                3 => {
                    // MOVK
                    let old = self.reg_zr(rd);
                    let keep = !(0xFFFFu64 << (hw * 16));
                    (old & keep) | (imm16 << (hw * 16))
                }
                _ => return Err(Self::unsupported(word, cur)),
            };
            self.set_reg_zr(rd, result & mask);
            return Ok(());
        }

        // ADR / ADRP.
        if word & 0x1F00_0000 == 0x1000_0000 {
            let op = word >> 31;
            let imm_lo = u64::from((word >> 29) & 0x3);
            let imm_hi = u64::from((word >> 5) & 0x7FFFF);
            let imm = sign_extend((imm_hi << 2) | imm_lo, 21);
            let rd = word & 0x1F;
            let value = if op == 1 {
                (cur & !0xFFF).wrapping_add((imm << 12) as u64)
            } else {
                cur.wrapping_add(imm as u64)
            };
            self.set_reg_zr(rd, value);
            return Ok(());
        }

        // B / BL.
        if word & 0x7C00_0000 == 0x1400_0000 {
            let imm = sign_extend(u64::from(word & 0x3FF_FFFF), 26) << 2;
            if word >> 31 == 1 {
                self.x[30] = cur + 4;
            }
            self.pc = cur.wrapping_add(imm as u64);
            return Ok(());
        }

        // B.cond.
        if word & 0xFF00_0010 == 0x5400_0000 {
            let imm = sign_extend(u64::from((word >> 5) & 0x7FFFF), 19) << 2;
            if self.cond_true(word & 0xF) {
                self.pc = cur.wrapping_add(imm as u64);
            }
            return Ok(());
        }

        // CBZ / CBNZ.
        if word & 0x7E00_0000 == 0x3400_0000 {
            let imm = sign_extend(u64::from((word >> 5) & 0x7FFFF), 19) << 2;
            let rt = word & 0x1F;
            let nonzero = word >> 24 & 1 == 1;
            let is_zero = self.reg_zr(rt) == 0;
            if is_zero != nonzero {
                self.pc = cur.wrapping_add(imm as u64);
            }
            return Ok(());
        }

        // TBZ / TBNZ.
        if word & 0x7E00_0000 == 0x3600_0000 {
            let imm = sign_extend(u64::from((word >> 5) & 0x3FFF), 14) << 2;
            let rt = word & 0x1F;
            let bit = ((word >> 31) << 5) | ((word >> 19) & 0x1F);
            let set = (self.reg_zr(rt) >> bit) & 1 == 1;
            let nonzero = word >> 24 & 1 == 1;
            if set == nonzero {
                self.pc = cur.wrapping_add(imm as u64);
            }
            return Ok(());
        }

        // BR / BLR / RET.
        if word & 0xFFFF_FC1F == 0xD61F_0000
            || word & 0xFFFF_FC1F == 0xD63F_0000
            || word & 0xFFFF_FC1F == 0xD65F_0000
        {
            let rn = (word >> 5) & 0x1F;
            let target = if word & 0xFFFF_FC1F == 0xD65F_0000 && rn == 31 {
                self.x[30]
            } else {
                self.reg_sp(rn)
            };
            if word & 0xFFFF_FC1F == 0xD63F_0000 {
                self.x[30] = cur + 4;
            }
            self.pc = target;
            return Ok(());
        }

        // Unsigned-immediate load/store.
        if word & 0x3F00_0000 == 0x3900_0000 {
            let size = word >> 30;
            let opc = (word >> 22) & 0x3;
            let imm12 = u64::from((word >> 10) & 0xFFF) << size;
            let rn = (word >> 5) & 0x1F;
            let rt = word & 0x1F;
            let addr = self.reg_sp(rn).wrapping_add(imm12);
            return self.scalar_io(word, cur, size, opc, rt, addr);
        }

        // Immediate unscaled / pre- / post-index and register-offset load/store.
        if word & 0x3F00_0000 == 0x3800_0000 || word & 0x3F00_0000 == 0x3C00_0000 {
            let fp = word >> 26 & 1 == 1;
            let size = word >> 30;
            let opc = (word >> 22) & 0x3;
            let rn = (word >> 5) & 0x1F;
            let rt = word & 0x1F;
            let base = self.reg_sp(rn);
            if word >> 21 & 1 == 0 {
                let imm9 = sign_extend(u64::from((word >> 12) & 0x1FF), 9);
                let mode = (word >> 10) & 0x3;
                let addr = match mode {
                    0 => base.wrapping_add(imm9 as u64),
                    1 => base,                           // post-index
                    3 => base.wrapping_add(imm9 as u64), // pre-index
                    _ => return Err(Self::unsupported(word, cur)),
                };
                if fp {
                    self.scalar_io_fp(word, cur, size, opc, rt, addr)?;
                } else {
                    self.scalar_io(word, cur, size, opc, rt, addr)?;
                }
                match mode {
                    1 => self.set_reg_sp(rn, base.wrapping_add(imm9 as u64)),
                    3 => self.set_reg_sp(rn, addr),
                    _ => {}
                }
                return Ok(());
            }
            let rm = (word >> 16) & 0x1F;
            let option = (word >> 13) & 0x7;
            let shift_amt = if word >> 12 & 1 == 1 { size } else { 0 };
            let ext = match option {
                0b011 => self.reg_zr(rm),
                0b010 => u64::from(self.reg_zr(rm) as u32),
                0b110 => (self.reg_zr(rm) as u32 as i32 as i64) as u64,
                0b111 => self.reg_zr(rm) as i64 as u64,
                _ => return Err(Self::unsupported(word, cur)),
            };
            let addr = base.wrapping_add(ext << shift_amt);
            if fp {
                return self.scalar_io_fp(word, cur, size, opc, rt, addr);
            }
            return self.scalar_io(word, cur, size, opc, rt, addr);
        }

        // ADD/SUB immediate.
        if word & 0x1F00_0000 == 0x1100_0000 {
            let sf = word >> 31 == 1;
            let sub = word >> 30 & 1 == 1;
            let setflags = word >> 29 & 1 == 1;
            let shift = (word >> 22) & 0x3;
            if shift > 1 {
                return Err(Self::unsupported(word, cur));
            }
            let imm12 = u64::from((word >> 10) & 0xFFF) << (shift * 12);
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            // Rn=31 is SP in all ADD/SUB immediate forms,
            // including flag-setting (DDI0487; Cycle-19 SD-18).
            let a = self.reg_sp(rn);
            let result = if sub {
                a.wrapping_sub(imm12)
            } else {
                a.wrapping_add(imm12)
            };
            if setflags {
                if sub {
                    self.flags_sub(a, imm12, result, sf);
                } else {
                    self.flags_add(a, imm12, result, sf);
                }
                self.set_reg_zr(rd, result & width_mask(sf));
            } else {
                self.set_reg_sp(rd, result & width_mask(sf));
            }
            return Ok(());
        }

        // Conditional select family (CSEL/CSINC/CSINV/CSNEG + aliases).
        if word >> 21 & 0xFF == 0xD4 && word >> 29 & 1 == 0 && word >> 11 & 1 == 0 {
            let sf = word >> 31 == 1;
            let op = word >> 30 & 1;
            let rm = (word >> 16) & 0x1F;
            let cond = (word >> 12) & 0xF;
            let inc = word >> 10 & 1 == 1;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let mask = width_mask(sf);
            let a = self.reg_zr(rn) & mask;
            let b = self.reg_zr(rm) & mask;
            let taken = self.cond_true(cond);
            let result = match (op, inc) {
                (0, false) => {
                    if taken {
                        a
                    } else {
                        b
                    }
                }
                (0, true) => {
                    // CSINC: cond ? Rn : Rm+1 (ARM pseudocode).
                    if taken { a } else { b.wrapping_add(1) }
                }
                (1, false) => {
                    if taken {
                        a
                    } else {
                        !b
                    }
                }
                _ => {
                    if taken {
                        a
                    } else {
                        b.wrapping_neg()
                    }
                }
            };
            self.set_reg_zr(rd, result & mask);
            return Ok(());
        }

        // Conditional compare (CCMP/CCMN, register and immediate).
        // Encoding: sf, op (1=CCMP/subtract, 0=CCMN/add), S=1,
        // 11010010, Rm/imm5, cond, form bit11, Rn, nzcv imm4 (bits3:0).
        // If the condition holds, flags come from the compare;
        // otherwise NZCV is loaded from the imm4 field.
        if word >> 21 & 0xFF == 0xD2 && word >> 29 & 1 == 1 {
            if word >> 10 & 1 == 1 {
                return Err(Self::unsupported(word, cur));
            }
            let sf = word >> 31 == 1;
            let is_add = word >> 30 & 1 == 0;
            let cond = (word >> 12) & 0xF;
            let rn = (word >> 5) & 0x1F;
            let a = self.reg_zr(rn);
            if self.cond_true(cond) {
                let b = if word >> 11 & 1 == 1 {
                    u64::from((word >> 16) & 0x1F)
                } else {
                    self.reg_zr((word >> 16) & 0x1F)
                };
                let f = if is_add {
                    crate::isa::add_with_flags(a, b, sf).1
                } else {
                    crate::isa::sub_with_flags(a, b, sf).1
                };
                self.n = f.n;
                self.z = f.z;
                self.c = f.c;
                self.v = f.v;
            } else {
                let imm4 = word & 0xF;
                self.n = imm4 & 0x8 != 0;
                self.z = imm4 & 0x4 != 0;
                self.c = imm4 & 0x2 != 0;
                self.v = imm4 & 0x1 != 0;
            }
            return Ok(());
        }

        // ADC/SBC (add/subtract with carry): sf op S 11010000 Rm
        // 000000 Rn Rd. Carry-in is PSTATE.C; SBC subtracts (1-C).
        if word >> 21 & 0xFF == 0xD0 {
            let sf = word >> 31 == 1;
            let sub = word >> 30 & 1 == 1;
            let setflags = word >> 29 & 1 == 1;
            if (word >> 10) & 0x3F != 0 {
                return Err(Self::unsupported(word, cur));
            }
            let rm = (word >> 16) & 0x1F;
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let datasize = if sf { 64 } else { 32 };
            let mask = width_mask(sf);
            let a = self.reg_zr(rn) & mask;
            let b = self.reg_zr(rm) & mask;
            let carry = u64::from(self.c);
            let to_signed = |v: u64| -> i128 {
                if sf {
                    v as i64 as i128
                } else {
                    v as u32 as i32 as i128
                }
            };
            let limit = 1i128 << (datasize - 1);
            let (result, carry_out, overflow) = if !sub {
                let unsigned = a as u128 + b as u128 + carry as u128;
                let signed = to_signed(a) + to_signed(b) + carry as i128;
                (
                    (unsigned as u64) & mask,
                    unsigned > mask as u128,
                    signed < -limit || signed >= limit,
                )
            } else {
                let borrow = 1 - carry;
                let unsigned = a as i128 - b as i128 - borrow as i128;
                let signed = to_signed(a) - to_signed(b) - borrow as i128;
                (
                    (unsigned as u64) & mask,
                    unsigned >= 0,
                    signed < -limit || signed >= limit,
                )
            };
            if setflags {
                self.n = result >> (datasize - 1) & 1 == 1;
                self.z = result == 0;
                self.c = carry_out;
                self.v = overflow;
            }
            self.set_reg_zr(rd, result);
            return Ok(());
        }

        // ADD/SUB extended register (fixed bits[23:22] == 00).
        if word & 0x1F00_0000 == 0x0B00_0000 && word >> 21 & 1 == 1 && word >> 22 & 0x3 == 0 {
            let sf = word >> 31 == 1;
            let sub = word >> 30 & 1 == 1;
            let setflags = word >> 29 & 1 == 1;
            let rm = (word >> 16) & 0x1F;
            let option = (word >> 13) & 0x7;
            let imm3 = (word >> 10) & 0x7;
            if imm3 > 4 {
                return Err(Self::unsupported(word, cur));
            }
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let raw = self.reg_zr(rm);
            let ext: u64 = crate::isa::extend_operand(raw, option);
            let operand = if sf {
                ext << imm3
            } else {
                u64::from((ext as u32) << imm3)
            };
            // Rn=31 is SP in all extended forms too (Cycle-19 SD-18).
            let a = self.reg_sp(rn);
            let result = if sub {
                a.wrapping_sub(operand)
            } else {
                a.wrapping_add(operand)
            };
            if setflags {
                if sub {
                    self.flags_sub(a, operand, result, sf);
                } else {
                    self.flags_add(a, operand, result, sf);
                }
                self.set_reg_zr(rd, result & width_mask(sf));
            } else {
                self.set_reg_sp(rd, result & width_mask(sf));
            }
            return Ok(());
        }

        // ADD/SUB shifted register.
        if word & 0x1F00_0000 == 0x0B00_0000 && word >> 21 & 1 == 0 {
            let sf = word >> 31 == 1;
            let sub = word >> 30 & 1 == 1;
            let setflags = word >> 29 & 1 == 1;
            let shift_type = (word >> 22) & 0x3;
            let rm = (word >> 16) & 0x1F;
            let imm6 = (word >> 10) & 0x3F;
            if !sf && imm6 >= 32 {
                return Err(Self::unsupported(word, cur));
            }
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            if shift_type == 3 {
                // ROR is reserved for ADD/SUB shifted register.
                return Err(Self::unsupported(word, cur));
            }
            let a = self.reg_zr(rn);
            let b = self.shifted(self.reg_zr(rm), shift_type, imm6, sf);
            let result = if sub {
                a.wrapping_sub(b)
            } else {
                a.wrapping_add(b)
            };
            if setflags {
                if sub {
                    self.flags_sub(a, b, result, sf);
                } else {
                    self.flags_add(a, b, result, sf);
                }
                self.set_reg_zr(rd, result & width_mask(sf));
            } else {
                self.set_reg_zr(rd, result & width_mask(sf));
            }
            return Ok(());
        }

        // Logical shifted register (AND/ORR/EOR/ANDS, MOV reg via ORR).
        // Encoding bits 28:23 are 010100 (e.g. ORR X = 0xAA00_0000).
        if word & 0x1F00_0000 == 0x0A00_0000 {
            let sf = word >> 31 == 1;
            let opc = (word >> 29) & 0x3;
            let shift_type = (word >> 22) & 0x3;
            let rm = (word >> 16) & 0x1F;
            let imm6 = (word >> 10) & 0x3F;
            if !sf && imm6 >= 32 {
                return Err(Self::unsupported(word, cur));
            }
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            let mut b = self.shifted(self.reg_zr(rm), shift_type, imm6, sf);
            if word >> 21 & 1 == 1 {
                b = !b;
            }
            let a = self.reg_zr(rn);
            let result = match opc {
                0 => a & b,
                1 => a | b,
                2 => a ^ b,
                _ => a & b, // ANDS
            };
            let result = result & width_mask(sf);
            if opc == 3 {
                self.set_flags_logic(result, sf);
                self.set_reg_zr(rd, result);
            } else {
                self.set_reg_zr(rd, result);
            }
            return Ok(());
        }

        Err(Self::unsupported(word, cur))
    }
}

impl CpuBackend for Interpreter {
    fn run_to_first_external(&mut self) -> AppResult<FirstExternal> {
        loop {
            if self
                .host_frames
                .last()
                .is_some_and(|f| self.pc == f.sentinel)
            {
                if let Some(frame) = self.host_frames.pop() {
                    let result = self.x[0];
                    self.x = frame.saved_x;
                    self.sp = frame.saved_sp;
                    self.n = frame.saved_n;
                    self.z = frame.saved_z;
                    self.c = frame.saved_c;
                    self.v = frame.saved_v;
                    self.pc = frame.saved_pc;
                    if matches!(frame.completion, FrameCompletion::PthreadOnce) {
                        self.x[0] = 0;
                    }
                    if let FrameCompletion::WitnessReady(table) = frame.completion {
                        self.x[0] = table;
                    }
                    if matches!(frame.completion, FrameCompletion::AccessMetadata) {
                        self.x[0] = self.image.complete_pending_access(result);
                    }
                }
                continue;
            }
            if self.host_frames.is_empty() && !self.init_queue.is_empty() {
                let va = self.init_queue.pop_front().expect("checked non-empty");
                self.host_frames.push(HostCallFrame {
                    saved_x: self.x,
                    saved_sp: self.sp,
                    saved_n: self.n,
                    saved_z: self.z,
                    saved_c: self.c,
                    saved_v: self.v,
                    saved_pc: self.pc,
                    sentinel: 0,
                    completion: FrameCompletion::InitDone,
                });
                self.x[30] = 0;
                self.pc = va;
                continue;
            }
            if self.sp < self.image.memory.stack_floor() {
                return Err(self.fault(self.pc, self.sp));
            }
            if self.executed >= self.instruction_limit {
                return Err(AppError::execution(format!(
                    "instruction limit exceeded ({}) at pc 0x{:x}",
                    self.instruction_limit, self.pc
                )));
            }
            {
                let pc = self.pc;
                if self.image.in_stub_range(pc) {
                    let (symbol, library) = self.image.resolve_stub(pc);
                    let return_policy = return_policy_for(&symbol);
                    let (regs, sp, lr) = self.snapshot();
                    return Ok(FirstExternal::Stub {
                        symbol,
                        library,
                        return_policy,
                        stub: pc,
                        pc: self.prev_pc.unwrap_or(pc),
                        instructions_executed: self.executed,
                        regs,
                        sp,
                        lr,
                    });
                }
            }
            if let Some((symbol, library)) = self.image.trampoline_info(self.pc) {
                let pc = self.pc;
                let return_policy = return_policy_for(&symbol);
                let (regs, sp, lr) = self.snapshot();
                return Ok(FirstExternal::Stub {
                    symbol,
                    library,
                    return_policy,
                    stub: pc,
                    pc: self.prev_pc.unwrap_or(pc),
                    instructions_executed: self.executed,
                    regs,
                    sp,
                    lr,
                });
            }
            let cur = self.pc;
            let word = self
                .image
                .memory
                .read_u32_exec(cur)
                .map_err(|f| self.fault(cur, f.addr))?;
            if word & 0xFFE0_001F == 0xD400_0001 {
                let (regs, sp, lr) = self.snapshot();
                return Ok(FirstExternal::Svc {
                    immediate: u64::from((word >> 5) & 0xFFFF),
                    pc: cur,
                    instructions_executed: self.executed,
                    regs,
                    sp,
                    lr,
                });
            }
            self.pc = cur + 4;
            self.step(word, cur).map_err(|e| e.app)?;
            self.executed += 1;
            self.prev_pc = Some(cur);
        }
    }

    fn run_trace(&mut self, max_calls: usize) -> TraceOutcome {
        let mut events: Vec<FirstExternal> = Vec::new();
        let mut stub_calls: usize = 0;
        // Deterministic scheduling quantum (guest instructions).
        let mut slice_start: u64 = self.executed;
        // Zero-progress watchdog state (see MAX_ZERO_PROGRESS_STUBS): how
        // many consecutive stub events arrived with no guest instruction
        // executed since the previous stub event.
        let mut zero_progress_stubs: usize = 0;
        let mut executed_at_last_stub: Option<u64> = None;
        let outcome = |events: Vec<FirstExternal>,
                       stop_reason: TraceStop,
                       executed: u64,
                       error: Option<AppError>| TraceOutcome {
            events,
            stop_reason,
            instructions_executed: executed,
            error,
            exit_code: None,
        };
        loop {
            if self
                .host_frames
                .last()
                .is_some_and(|f| self.pc == f.sentinel)
            {
                let result = self.x[0];
                if let Some(frame) = self.host_frames.pop() {
                    let saved_x0 = frame.saved_x[0];
                    self.x = frame.saved_x;
                    self.sp = frame.saved_sp;
                    self.n = frame.saved_n;
                    self.z = frame.saved_z;
                    self.c = frame.saved_c;
                    self.v = frame.saved_v;
                    self.pc = frame.saved_pc;
                    self.x[0] = result;
                    match frame.completion {
                        FrameCompletion::UiTick | FrameCompletion::InitDone => {
                            // Callback/initializer return value is
                            // discarded; suspended state resumes as-is.
                            self.x[0] = saved_x0;
                        }
                        FrameCompletion::RunInMode => {
                            // A timer source was handled: report
                            // kCFRunLoopRunHandledSource (4).
                            self.x[0] = 4;
                        }
                        FrameCompletion::PthreadOnce => {
                            // __state was set before the jump; the
                            // modelled call returns 0.
                            self.x[0] = 0;
                        }
                        FrameCompletion::WitnessReady(table) => {
                            self.x[0] = table;
                        }
                        FrameCompletion::AccessMetadata => {
                            self.x[0] = self.image.complete_pending_access(result);
                        }
                        FrameCompletion::PreserveX0 => {
                            // Guest IMP return value already in x0.
                        }
                        FrameCompletion::UiStage(launch) => {
                            match self.ui_advance_interp(launch, Some(result & 1 == 1), result) {
                                UiAdvanceResult::Jumped | UiAdvanceResult::Finished => {}
                                UiAdvanceResult::WindowFailed => {
                                    let err = AppError::execution("failed to create host window");
                                    return outcome(
                                        events,
                                        TraceStop::HostWindowFailed,
                                        self.executed,
                                        Some(err),
                                    );
                                }
                            }
                        }
                        FrameCompletion::ThreadExit => {
                            // Spawned-thread start returned (or
                            // pthread_exit): x0/result is the exit
                            // value. Mark exited, drop its context,
                            // switch to the next runnable thread.
                            self.image.thread_exit_current(result);
                            self.image.take_pending_exit();
                            let exited = self.current_handle;
                            self.thread_ctxs.remove(&exited);
                            match self.switch_to_next(false) {
                                Ok(_pc) => {}
                                Err(e) => {
                                    return outcome(
                                        events,
                                        TraceStop::Deadlock,
                                        self.executed,
                                        Some(e),
                                    );
                                }
                            }
                        }
                        FrameCompletion::DispatchOnceToken(token) => {
                            if self.image.memory.write_u64(token, u64::MAX).is_err() {
                                let err = self.fault(frame.saved_pc, token);
                                return outcome(
                                    events,
                                    TraceStop::MemoryFault,
                                    self.executed,
                                    Some(err),
                                );
                            }
                        }
                    }
                }
                continue;
            }
            // Scheduling quantum: round-robin switch at slice
            // expiry (only when another thread is runnable).
            // Spawned threads always carry their ThreadExit
            // sentinel frame, so "no live host call in progress"
            // means every frame is a ThreadExit completion (a
            // UiStage/DispatchOnce frame would block switching).
            // Without this, a spinning spawned thread could never
            // be preempted (Cycle-18 interference-test finding).
            let only_thread_exit_frames = self
                .host_frames
                .iter()
                .all(|f| matches!(f.completion, FrameCompletion::ThreadExit));
            if self.executed.saturating_sub(slice_start) >= 100_000 && only_thread_exit_frames {
                match self.switch_to_next(true) {
                    Ok(_) => {
                        slice_start = self.executed;
                    }
                    Err(e) => {
                        return outcome(events, TraceStop::Deadlock, self.executed, Some(e));
                    }
                }
            }
            if self.host_frames.is_empty() && !self.init_queue.is_empty() {
                let va = self.init_queue.pop_front().expect("checked non-empty");
                self.host_frames.push(HostCallFrame {
                    saved_x: self.x,
                    saved_sp: self.sp,
                    saved_n: self.n,
                    saved_z: self.z,
                    saved_c: self.c,
                    saved_v: self.v,
                    saved_pc: self.pc,
                    sentinel: 0,
                    completion: FrameCompletion::InitDone,
                });
                self.x[30] = 0;
                self.pc = va;
                continue;
            }
            if self.coop_active && self.host_frames.is_empty() {
                match self.coop_step() {
                    CoopStep::Jumped | CoopStep::Stay => continue,
                    CoopStep::Resume => {
                        self.coop_active = false;
                    }
                }
            }
            if self.sp < self.image.memory.stack_floor() {
                let err = self.fault(self.pc, self.sp);
                return outcome(events, TraceStop::MemoryFault, self.executed, Some(err));
            }
            if self.executed >= self.instruction_limit {
                let err = AppError::execution(format!(
                    "instruction limit exceeded ({}) at pc 0x{:x}",
                    self.instruction_limit, self.pc
                ));
                return outcome(
                    events,
                    TraceStop::InstructionLimit,
                    self.executed,
                    Some(err),
                );
            }
            let stub_hit = {
                let pc = self.pc;
                if self.image.in_stub_range(pc) {
                    let (symbol, library) = self.image.resolve_stub(pc);
                    Some((symbol, library, pc))
                } else if let Some((symbol, library)) = self.image.trampoline_info(pc) {
                    Some((symbol, library, pc))
                } else {
                    None
                }
            };
            if let Some((symbol, library, pc)) = stub_hit {
                let mut return_policy = return_policy_for(&symbol);
                if symbol == crate::window::UIAPPLICATION_MAIN_SYMBOL && self.window.is_some() {
                    return_policy = ReturnPolicy::HostWindow;
                }
                let action_symbol = symbol.clone();
                let (regs, sp, lr) = self.snapshot();
                let branch_pc = self.prev_pc.unwrap_or(pc);
                events.push(FirstExternal::Stub {
                    symbol,
                    library,
                    return_policy,
                    stub: pc,
                    pc: branch_pc,
                    instructions_executed: self.executed,
                    regs,
                    sp,
                    lr,
                });
                if return_policy == ReturnPolicy::NeverReturn {
                    return TraceOutcome {
                        events,
                        stop_reason: TraceStop::Exit,
                        instructions_executed: self.executed,
                        error: None,
                        exit_code: Some(if action_symbol == "_abort" {
                            134
                        } else {
                            (regs[0] & 0xFF) as i32
                        }),
                    };
                }
                // Zero-progress watchdog: a stub event that arrives with the
                // same executed-instruction count as the previous stub event
                // means the previous dispatch jumped directly to this stub
                // without executing guest code. Bounded runs of those are
                // legitimate (host-frame jumps to trampolines); an unbounded
                // run is the self-return dispatch loop, which would otherwise
                // grow `events` until allocation failure because the
                // instruction limit never fires. Stop loudly instead; the
                // collected events (bounded by the threshold) are preserved.
                match executed_at_last_stub {
                    Some(prev) if prev == self.executed => zero_progress_stubs += 1,
                    _ => zero_progress_stubs = 0,
                }
                executed_at_last_stub = Some(self.executed);
                if zero_progress_stubs > MAX_ZERO_PROGRESS_STUBS {
                    let err = AppError::execution(format!(
                        "dispatch loop detected at pc 0x{pc:x} ({action_symbol}): \
                         {zero_progress_stubs} consecutive import events with no \
                         executed instructions"
                    ));
                    return outcome(events, TraceStop::DispatchLoop, self.executed, Some(err));
                }
                stub_calls += 1;
                if stub_calls >= max_calls {
                    return outcome(events, TraceStop::MaxCalls, self.executed, None);
                }
                // Placeholder return per policy: identity keeps x0,
                // zero clears it, host-window launches the delegate (or
                // shows the window) then returns. Imported functions are
                // not implemented yet.
                let mut jumped = false;
                match return_policy {
                    ReturnPolicy::Zero => self.x[0] = 0,
                    ReturnPolicy::Identity | ReturnPolicy::NeverReturn => {}
                    ReturnPolicy::Implemented => {
                        if action_symbol == "_dispatch_once_f" {
                            match self.image.memory.read_u64(regs[0]) {
                                Err(f) => {
                                    let err = self.fault(branch_pc, f.addr);
                                    return outcome(
                                        events,
                                        TraceStop::MemoryFault,
                                        self.executed,
                                        Some(err),
                                    );
                                }
                                Ok(token) if token == u64::MAX => {
                                    self.x[0] = 0;
                                }
                                Ok(_) => {
                                    self.host_frames.push(HostCallFrame {
                                        saved_x: self.x,
                                        saved_sp: self.sp,
                                        saved_n: self.n,
                                        saved_z: self.z,
                                        saved_c: self.c,
                                        saved_v: self.v,
                                        saved_pc: lr,
                                        sentinel: 0,
                                        completion: FrameCompletion::DispatchOnceToken(regs[0]),
                                    });
                                    self.x[0] = regs[1];
                                    self.x[30] = 0;
                                    self.pc = regs[2];
                                    jumped = true;
                                }
                            }
                        } else if action_symbol == "_pthread_once" {
                            // Darwin pthread_once_t __state byte at +8:
                            // run the guest init routine exactly once.
                            match self.image.memory.read_bytes(regs[0] + 8, 1) {
                                Err(f) => {
                                    let err = self.fault(branch_pc, f.addr);
                                    return outcome(
                                        events,
                                        TraceStop::MemoryFault,
                                        self.executed,
                                        Some(err),
                                    );
                                }
                                Ok(b) if b[0] != 0 || regs[1] == 0 => {
                                    self.x[0] = 0;
                                }
                                Ok(_) => {
                                    if let Err(f) = self.image.memory.write_bytes(regs[0] + 8, &[1])
                                    {
                                        let err = self.fault(branch_pc, f.addr);
                                        return outcome(
                                            events,
                                            TraceStop::MemoryFault,
                                            self.executed,
                                            Some(err),
                                        );
                                    }
                                    self.host_frames.push(HostCallFrame {
                                        saved_x: self.x,
                                        saved_sp: self.sp,
                                        saved_n: self.n,
                                        saved_z: self.z,
                                        saved_c: self.c,
                                        saved_v: self.v,
                                        saved_pc: lr,
                                        sentinel: 0,
                                        completion: FrameCompletion::PthreadOnce,
                                    });
                                    self.x[30] = 0;
                                    self.pc = regs[1];
                                    jumped = true;
                                }
                            }
                        } else if action_symbol == "_pthread_exit" {
                            // Terminate the current guest thread:
                            // jump to the sentinel with a ThreadExit
                            // frame; x0 (the exit value) is preserved
                            // as the completion result.
                            self.host_frames.push(HostCallFrame {
                                saved_x: self.x,
                                saved_sp: self.sp,
                                saved_n: self.n,
                                saved_z: self.z,
                                saved_c: self.c,
                                saved_v: self.v,
                                saved_pc: lr,
                                sentinel: 0,
                                completion: FrameCompletion::ThreadExit,
                            });
                            self.x[30] = 0;
                            self.pc = 0;
                            jumped = true;
                        } else if matches!(
                            action_symbol.as_str(),
                            "_objc_msgSend" | "_objc_msgSendSuper" | "_objc_msgSendSuper2"
                        ) {
                            // Real dispatch first: guest IMPs run as
                            // callbacks; modelled selectors fall
                            // through to the general modelled arm.
                            let is_super = action_symbol != "_objc_msgSend";
                            let (recv_obj, recv_cls) = if is_super {
                                // _objc_msgSendSuper2: super->class is
                                // the SUBCLASS of the class to search
                                // (Apple objc4 objc-msg-arm.s); step to
                                // its superclass before lookup.
                                let field = self.image.memory.read_u64(regs[0] + 8).unwrap_or(0);
                                let cls = if action_symbol == "_objc_msgSendSuper2" {
                                    self.image.memory.read_u64(field + 8).unwrap_or(0)
                                } else {
                                    field
                                };
                                (self.image.memory.read_u64(regs[0]).unwrap_or(0), cls)
                            } else {
                                (regs[0], self.image.memory.read_u64(regs[0]).unwrap_or(0))
                            };
                            let resolved = if recv_cls != 0 {
                                self.image
                                    .memory
                                    .read_cstring(regs[1])
                                    .and_then(|sel| self.image.find_imp(recv_cls, &sel))
                            } else {
                                None
                            };
                            if let Some((imp, _sel)) = resolved {
                                self.host_frames.push(HostCallFrame {
                                    saved_x: self.x,
                                    saved_sp: self.sp,
                                    saved_n: self.n,
                                    saved_z: self.z,
                                    saved_c: self.c,
                                    saved_v: self.v,
                                    saved_pc: lr,
                                    sentinel: 0,
                                    completion: FrameCompletion::PreserveX0,
                                });
                                self.x[0] = recv_obj;
                                self.x[30] = 0;
                                self.pc = imp;
                                jumped = true;
                            } else {
                                // Fall through to modelled dispatch
                                // below by re-entering the general
                                // match through the else chain: handled
                                // by the final else arm, so emulate by
                                // directly calling the modelled path.
                                let result = self.image.objc_msg_send(
                                    regs[0],
                                    regs[1],
                                    is_super,
                                    [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ],
                                    self.x[8],
                                    regs[2],
                                    self.x[3],
                                    self.x[4],
                                    self.x[5],
                                );
                                if matches!(
                                    self.image.memory.read_cstring(regs[1]).as_deref(),
                                    Some("pointSize" | "scale" | "nativeScale")
                                ) {
                                    self.vec_regs[0] = u128::from(result);
                                }
                                self.x[0] = result;
                            }
                        } else if action_symbol == "_swift_once" {
                            // swift_once(token, fn, context): run
                            // fn(context) exactly once; ~0 marks done.
                            match self.image.memory.read_u64(regs[0]) {
                                Err(f) => {
                                    let err = self.fault(branch_pc, f.addr);
                                    return outcome(
                                        events,
                                        TraceStop::MemoryFault,
                                        self.executed,
                                        Some(err),
                                    );
                                }
                                Ok(v) if v == u64::MAX || regs[1] == 0 => {
                                    self.x[0] = 0;
                                }
                                Ok(_) => {
                                    self.image.memory.write_u64(regs[0], u64::MAX).ok();
                                    self.host_frames.push(HostCallFrame {
                                        saved_x: self.x,
                                        saved_sp: self.sp,
                                        saved_n: self.n,
                                        saved_z: self.z,
                                        saved_c: self.c,
                                        saved_v: self.v,
                                        saved_pc: lr,
                                        sentinel: 0,
                                        completion: FrameCompletion::PthreadOnce,
                                    });
                                    self.x[0] = regs[2];
                                    self.x[30] = 0;
                                    self.pc = regs[1];
                                    jumped = true;
                                }
                            }
                        } else if matches!(
                            action_symbol.as_str(),
                            "_swift_getTypeByMangledNameInContext" | "_swift_getTypeByMangledName"
                        ) {
                            match self.image.resolve_type_by_mangled(regs[0], regs[1]) {
                                crate::loader::TypeMetadataOutcome::Ready(va) => {
                                    self.x[0] = va;
                                }
                                crate::loader::TypeMetadataOutcome::Access { func, .. } => {
                                    self.host_frames.push(HostCallFrame {
                                        saved_x: self.x,
                                        saved_sp: self.sp,
                                        saved_n: self.n,
                                        saved_z: self.z,
                                        saved_c: self.c,
                                        saved_v: self.v,
                                        saved_pc: lr,
                                        sentinel: 0,
                                        completion: FrameCompletion::AccessMetadata,
                                    });
                                    self.x[0] = 0;
                                    self.x[1] = 0;
                                    self.x[2] = 0;
                                    self.x[3] = 0;
                                    self.x[30] = 0;
                                    self.pc = func;
                                    jumped = true;
                                }
                            }
                        } else if action_symbol == "_swift_getWitnessTable" {
                            match self.image.prepare_witness_table(regs[0], regs[1]) {
                                crate::loader::WitnessOutcome::Ready(t) => {
                                    self.x[0] = t;
                                }
                                crate::loader::WitnessOutcome::Instantiate { func, table } => {
                                    self.host_frames.push(HostCallFrame {
                                        saved_x: self.x,
                                        saved_sp: self.sp,
                                        saved_n: self.n,
                                        saved_z: self.z,
                                        saved_c: self.c,
                                        saved_v: self.v,
                                        saved_pc: lr,
                                        sentinel: 0,
                                        completion: FrameCompletion::WitnessReady(table),
                                    });
                                    self.x[0] = table;
                                    self.x[1] = regs[1];
                                    self.x[2] = regs[2];
                                    self.x[30] = 0;
                                    self.pc = func;
                                    jumped = true;
                                }
                            }
                        } else if matches!(
                            action_symbol.as_str(),
                            "_dispatch_async"
                                | "_dispatch_sync"
                                | "_dispatch_async_f"
                                | "_dispatch_sync_f"
                                | "_dispatch_after"
                        ) {
                            // GCD block submission. Main-queue async
                            // blocks are deferred to run-loop turns;
                            // everything else runs now via a sentinel
                            // frame (single-threaded host model).
                            let (queue, block, invoke, arg) = match action_symbol.as_str() {
                                "_dispatch_after" => (regs[1], regs[2], None, regs[2]),
                                "_dispatch_async_f" | "_dispatch_sync_f" => {
                                    (regs[0], 0, Some(regs[2]), regs[1])
                                }
                                _ => (regs[0], regs[1], self.image.block_invoke(regs[1]), regs[1]),
                            };
                            if action_symbol == "_dispatch_after" {
                                let when = regs[0];
                                let now_ns = self.image.dispatch_now_ns();
                                let deadline = if when == 0 {
                                    self.image.ca_current_media_time()
                                } else {
                                    when as f64 / 1e9
                                };
                                let _ = now_ns;
                                self.image.dispatch_after_insert(deadline, block);
                                self.x[0] = 0;
                            } else if action_symbol == "_dispatch_async"
                                && self.image.dispatch_is_main_queue(queue)
                            {
                                self.image.dispatch_enqueue_main(block);
                                self.x[0] = 0;
                            } else if let Some(invoke) = invoke {
                                self.host_frames.push(HostCallFrame {
                                    saved_x: self.x,
                                    saved_sp: self.sp,
                                    saved_n: self.n,
                                    saved_z: self.z,
                                    saved_c: self.c,
                                    saved_v: self.v,
                                    saved_pc: lr,
                                    sentinel: 0,
                                    completion: FrameCompletion::UiTick,
                                });
                                self.x[0] = arg;
                                self.x[30] = 0;
                                self.pc = invoke;
                                jumped = true;
                            } else {
                                self.x[0] = 0;
                            }
                        } else {
                            let result = match action_symbol.as_str() {
                                "_objc_allocWithZone" | "_objc_alloc" => {
                                    Some(self.image.alloc_object(regs[0]).unwrap_or(0))
                                }
                                "_$sSa10FoundationE19_bridgeToObjectiveCSo7NSArrayCyF" => {
                                    Some(self.image.array_bridge_to_nsarray(regs[0]).unwrap_or(0))
                                }
                                "_objc_opt_self" => self.image.objc_opt_self(regs[0]),
                                "_$s10Foundation17NSLocalizedString_9tableName6bundle5value7commentS2S_SSSgSo8NSBundleCS2StF" =>
                                {
                                    // No localization tables: fall back to
                                    // the key when the value string (x5/x6)
                                    // is empty, else return the value pair.
                                    let value_empty = self.x[6] == 0
                                        || (self.x[6] >> 60 == 0xE
                                            && self.x[6] & 0x0FFF_FFFF_FFFF_FFFF == 0);
                                    if value_empty {
                                        Some(regs[0])
                                    } else {
                                        self.x[1] = self.x[6];
                                        Some(self.x[5])
                                    }
                                }
                                "_NSLocalizedString" => match self.image.cfstring_text(regs[2]) {
                                    Some(v) if !v.is_empty() => Some(regs[2]),
                                    _ => Some(regs[0]),
                                },
                                COMMANDLINE_UNSAFE_ARGV => self.image.commandline_argv(),
                                COMMANDLINE_ARGC => Some(self.image.commandline_argc()),
                                "_swift_getObjCClassFromMetadata"
                                | "_swift_getObjCClassMetadata" => {
                                    self.image.swift_get_objc_class(regs[0])
                                }
                                "_NSStringFromClass" => self.image.ns_string_from_class(regs[0]),
                                "_objc_msgSend" => {
                                    let fp = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ];
                                    let result = self.image.objc_msg_send(
                                        regs[0], regs[1], false, fp, self.x[8], regs[2], self.x[3],
                                        self.x[4], self.x[5],
                                    );
                                    if matches!(
                                        self.image.memory.read_cstring(regs[1]).as_deref(),
                                        Some("pointSize" | "scale" | "nativeScale")
                                    ) {
                                        self.vec_regs[0] = u128::from(result);
                                    }
                                    Some(result)
                                }
                                "_objc_msgSendSuper2" | "_objc_msgSendSuper" => {
                                    let fp = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ];
                                    let result = self.image.objc_msg_send(
                                        regs[0], regs[1], true, fp, self.x[8], regs[2], self.x[3],
                                        self.x[4], self.x[5],
                                    );
                                    if matches!(
                                        self.image.memory.read_cstring(regs[1]).as_deref(),
                                        Some("pointSize" | "scale" | "nativeScale")
                                    ) {
                                        self.vec_regs[0] = u128::from(result);
                                    }
                                    Some(result)
                                }
                                BRIDGE_TO_OBJECTIVE_C => {
                                    self.image.bridge_to_objective_c(regs[0], regs[1])
                                }
                                "_$s10Foundation6LocaleV18preferredLanguagesSaySSGvgZ" => {
                                    self.image.locale_preferred_languages()
                                }
                                "__tlv_bootstrap" => self.image.tlv_bootstrap(regs[0]),
                                "__Unwind_RaiseException"
                                | "__Unwind_Resume"
                                | "__Unwind_Resume_or_Rethrow" => {
                                    // Cycle 22: two-phase unwinding
                                    // (see loader/unwind.rs). Initial
                                    // PC = LR into the throwing frame.
                                    let mut uregs = crate::loader::unwind::UnwindRegs {
                                        gpr: self.x,
                                        sp: self.sp,
                                        pc: self.x[30],
                                    };
                                    let outcome = if action_symbol.contains("Resume") {
                                        self.image.unwind_resume(&mut uregs, regs[0])
                                    } else {
                                        self.image.unwind_raise(&mut uregs, regs[0])
                                    };
                                    match outcome {
                                        crate::loader::unwind::UnwindOutcome::Installed => {
                                            self.x = uregs.gpr;
                                            self.sp = uregs.sp;
                                            self.pc = uregs.pc;
                                            jumped = true;
                                            Some(uregs.gpr[0])
                                        }
                                        crate::loader::unwind::UnwindOutcome::EndOfStack(code) => {
                                            Some(u64::from(code))
                                        }
                                        crate::loader::unwind::UnwindOutcome::FatalAbort => {
                                            self.unwind_abort = true;
                                            Some(0)
                                        }
                                    }
                                }
                                "_malloc" => Some(self.image.guest_malloc(regs[0])),
                                "_mmap" => Some(
                                    match self.image.memory.guest_mmap(
                                        regs[0],
                                        regs[1],
                                        regs[2] as u8,
                                        regs[3],
                                        regs[4] as i64,
                                    ) {
                                        Ok(p) => p,
                                        Err(code) => {
                                            self.image.set_errno(u64::from(code));
                                            u64::MAX
                                        }
                                    },
                                ),
                                "_munmap" => {
                                    Some(match self.image.memory.munmap_range(regs[0], regs[1]) {
                                        Ok(()) => 0,
                                        Err(code) => {
                                            self.image.set_errno(u64::from(code));
                                            u64::MAX
                                        }
                                    })
                                }
                                "_mprotect" => Some(
                                    match self.image.memory.mprotect_range(
                                        regs[0],
                                        regs[1],
                                        regs[2] as u8,
                                    ) {
                                        Ok(()) => 0,
                                        Err(code) => {
                                            self.image.set_errno(u64::from(code));
                                            u64::MAX
                                        }
                                    },
                                ),
                                "_vm_allocate" => {
                                    // (task, addr*, size, flags) - size is a VALUE.
                                    Some(
                                        if regs[0] != 0
                                            && regs[0]
                                                != crate::loader::guest_memory::SIM_TASK_TOKEN
                                        {
                                            16 // KERN_INVALID_TASK
                                        } else {
                                            match self.image.memory.read_u64(regs[1]) {
                                                Err(_) => 1,
                                                // Validate the out-pointer is
                                                // WRITABLE before allocating;
                                                // rollback if writeback fails.
                                                Ok(_hint)
                                                    if self
                                                        .image
                                                        .memory
                                                        .check_range(
                                                            regs[1],
                                                            8,
                                                            crate::loader::guest_memory::PROT_W,
                                                        )
                                                        .is_err() =>
                                                {
                                                    1
                                                }
                                                Ok(hint) => {
                                                    match self
                                                        .image
                                                        .memory
                                                        .guest_vm_allocate(hint, regs[2], regs[3])
                                                    {
                                                        Ok((va, rounded)) => {
                                                            if self
                                                                .image
                                                                .memory
                                                                .write_u64(regs[1], va)
                                                                .is_err()
                                                            {
                                                                let _ = self
                                                                    .image
                                                                    .memory
                                                                    .vm_deallocate_range(
                                                                        va, rounded,
                                                                    );
                                                                1
                                                            } else {
                                                                0
                                                            }
                                                        }
                                                        Err(k) => {
                                                            if regs[2] == 0 {
                                                                let _ = self
                                                                    .image
                                                                    .memory
                                                                    .write_u64(regs[1], 0);
                                                            }
                                                            u64::from(k)
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                    )
                                }
                                "_vm_deallocate" => Some(
                                    if regs[0] != 0
                                        && regs[0] != crate::loader::guest_memory::SIM_TASK_TOKEN
                                    {
                                        16
                                    } else {
                                        match self
                                            .image
                                            .memory
                                            .vm_deallocate_range(regs[1], regs[2])
                                        {
                                            Ok(()) => 0,
                                            Err(k) => u64::from(k),
                                        }
                                    },
                                ),
                                "_vm_protect" => Some(
                                    if regs[0] != 0
                                        && regs[0] != crate::loader::guest_memory::SIM_TASK_TOKEN
                                    {
                                        16
                                    } else {
                                        match self.image.memory.vm_protect_range(
                                            regs[1],
                                            regs[2],
                                            regs[3] != 0,
                                            regs[4] as u8,
                                        ) {
                                            Ok(()) => 0,
                                            Err(k) => u64::from(k),
                                        }
                                    },
                                ),
                                "_mach_task_self" => {
                                    Some(crate::loader::guest_memory::SIM_TASK_TOKEN)
                                }
                                "_malloc_size" => Some(self.image.malloc_size(regs[0])),
                                "_getenv" => Some(self.image.guest_getenv(regs[0])),
                                "_os_log_create" => Some(self.image.os_log_create()),
                                "_os_log_enabled"
                                | "_os_log_type_enabled"
                                | "_os_log"
                                | "_os_logv"
                                | "_os_log_fallback"
                                | "_os_log_with_type" => Some(0),
                                "_setenv" => {
                                    Some(self.image.guest_setenv(regs[0], regs[1], regs[2]))
                                }
                                "_unsetenv" => Some(self.image.guest_unsetenv(regs[0])),
                                "_dlsym" => Some(self.image.resolve_dlsym(
                                    &self.image.memory.read_cstring(regs[1]).unwrap_or_default(),
                                )),
                                "_calloc" => Some(self.image.guest_calloc(regs[0], regs[1])),
                                "_realloc" => Some(self.image.guest_realloc(regs[0], regs[1])),
                                "_free" => {
                                    self.image.guest_free(regs[0]);
                                    Some(0)
                                }
                                "_CCRandomGenerateBytes" => {
                                    Some(self.image.cc_random_generate_bytes(regs[0], regs[1]))
                                }
                                "_write" => Some(self.image.host_write(regs[0], regs[1], regs[2])),
                                "_CFRunLoopGetMain" | "_CFRunLoopGetCurrent" => {
                                    self.image.main_runloop()
                                }
                                "_CFRunLoopAddSource" | "_CFRunLoopAddTimer" => {
                                    self.image.cf_timer_activate(regs[1]);
                                    Some(self.image.runloop_add_source())
                                }
                                "_CFRunLoopTimerCreate" => {
                                    let fire_at = f64::from_bits(self.vec_regs[0] as u64);
                                    let interval = f64::from_bits(self.vec_regs[1] as u64);
                                    self.image
                                        .cf_timer_create(fire_at, interval, regs[3], regs[4])
                                }
                                "_CADisplayLinkCreateWithTarget" => {
                                    self.image.displaylink_create(regs[0], regs[1])
                                }
                                "_CFRunLoopRemoveSource" => {
                                    Some(self.image.runloop_remove_source())
                                }
                                "_CFRunLoopStop" => {
                                    self.image.runloop_stop();
                                    Some(0)
                                }
                                "_CFRunLoopWakeUp" => {
                                    self.image.runloop_wake_up();
                                    Some(0)
                                }
                                "_CFRunLoopRunInMode" => {
                                    let timeout = f64::from_bits(self.vec_regs[0] as u64);
                                    let now = self.image.ca_current_media_time();
                                    if let Some((callback, info)) = self.image.due_timer(now) {
                                        self.host_frames.push(HostCallFrame {
                                            saved_x: self.x,
                                            saved_sp: self.sp,
                                            saved_n: self.n,
                                            saved_z: self.z,
                                            saved_c: self.c,
                                            saved_v: self.v,
                                            saved_pc: lr,
                                            sentinel: 0,
                                            completion: FrameCompletion::RunInMode,
                                        });
                                        self.x[0] = info;
                                        self.x[30] = 0;
                                        self.pc = callback;
                                        jumped = true;
                                        Some(info)
                                    } else if let Some(block) = self.image.dispatch_pop_main_block()
                                    {
                                        let invoke = self.image.block_invoke(block);
                                        match invoke {
                                            Some(invoke) => {
                                                self.host_frames.push(HostCallFrame {
                                                    saved_x: self.x,
                                                    saved_sp: self.sp,
                                                    saved_n: self.n,
                                                    saved_z: self.z,
                                                    saved_c: self.c,
                                                    saved_v: self.v,
                                                    saved_pc: lr,
                                                    sentinel: 0,
                                                    completion: FrameCompletion::RunInMode,
                                                });
                                                self.x[0] = block;
                                                self.x[30] = 0;
                                                self.pc = invoke;
                                                jumped = true;
                                                Some(block)
                                            }
                                            None => Some(self.runloop_run_in_mode(timeout)),
                                        }
                                    } else if let Some(block) =
                                        self.image.dispatch_pop_due_after(now)
                                    {
                                        let invoke = self.image.block_invoke(block);
                                        match invoke {
                                            Some(invoke) => {
                                                self.host_frames.push(HostCallFrame {
                                                    saved_x: self.x,
                                                    saved_sp: self.sp,
                                                    saved_n: self.n,
                                                    saved_z: self.z,
                                                    saved_c: self.c,
                                                    saved_v: self.v,
                                                    saved_pc: lr,
                                                    sentinel: 0,
                                                    completion: FrameCompletion::RunInMode,
                                                });
                                                self.x[0] = block;
                                                self.x[30] = 0;
                                                self.pc = invoke;
                                                jumped = true;
                                                Some(block)
                                            }
                                            None => Some(self.runloop_run_in_mode(timeout)),
                                        }
                                    } else {
                                        Some(self.runloop_run_in_mode(timeout))
                                    }
                                }
                                "_CFRunLoopRun" => Some(self.runloop_run()),
                                "_dispatch_queue_create" => {
                                    self.image.dispatch_queue_create(regs[1])
                                }
                                "_dispatch_get_main_queue" => self
                                    .image
                                    .dispatch_queue(crate::loader::DispatchQueueKind::Main),
                                "_dispatch_get_global_queue" => self
                                    .image
                                    .dispatch_queue(crate::loader::DispatchQueueKind::Global),
                                "_dispatch_time" => {
                                    let base = if regs[0] == 0 {
                                        self.image.dispatch_now_ns()
                                    } else {
                                        regs[0]
                                    };
                                    Some(base.wrapping_add(regs[1]))
                                }
                                "_dispatch_release" => Some(0),
                                "_$sScMMa" => Some(self.image.main_actor_metadata()),
                                "_$s10Foundation13__DataStorageCMa" => {
                                    Some(self.image.data_storage_metadata())
                                }
                                "_$s10Foundation13__DataStorageC6lengthACSi_tcfc" => {
                                    Some(self.image.data_storage_init(regs[0]))
                                }
                                "_$s10Foundation13__DataStorageC6_bytesSvSgvg" => {
                                    Some(self.image.data_storage_bytes(self.x[20]))
                                }
                                "_$s10Foundation13__DataStorageC7_offsetSivg" => {
                                    Some(self.image.data_storage_offset(self.x[20]))
                                }
                                "_$s10Foundation13__DataStorageC7_lengthSivg" => {
                                    Some(self.image.data_storage_length(self.x[20]))
                                }
                                "_$s10Foundation13__DataStorageC5bytes6length4copy11deallocator6offsetACSvSg_SiSbySv_SitcSgSitcfc" => {
                                    Some(
                                        self.image.data_storage_init_with_bytes(
                                            regs[0], regs[1], self.x[5],
                                        ),
                                    )
                                }
                                "_sel_registerName" => Some(self.image.sel_register_name(regs[0])),
                                "_objc_getClass" => Some(self.image.objc_get_class(regs[0])),
                                "_sel_getName" => Some(self.image.sel_get_name(regs[0])),
                                "_simulator_tlv_fast_thunk" => {
                                    Some(self.image.tlv_fast_thunk(regs[0]))
                                }
                                "_dyld_image_count" => Some(self.image.dyld_image_count()),
                                "_dyld_get_image_header" => {
                                    Some(self.image.dyld_image_header(regs[0]))
                                }
                                "_dyld_get_image_vmaddr_slide" => {
                                    Some(self.image.dyld_image_slide(regs[0]))
                                }
                                "_dyld_get_image_name" => Some(self.image.dyld_image_name(regs[0])),
                                "_objc_autoreleaseReturnValue" => Some(regs[0]),
                                "_$s10Foundation3URLVMa" => Some(self.image.url_metadata()),
                                "_swift_bridgeObjectRetain_n" => Some(regs[0]),
                                "_swift_getObjectType" => {
                                    Some(self.image.swift_get_object_type(regs[0]))
                                }
                                "___error" => Some(self.image.errno_ptr()),
                                "_posix_memalign" => {
                                    Some(self.image.posix_memalign(regs[0], regs[1], regs[2]))
                                }
                                "_strerror_r" => {
                                    Some(self.image.strerror_r(regs[0], regs[1], regs[2]))
                                }
                                "_$sSS6appendyySSF" => {
                                    self.image.string_append(self.x[20], regs[0], regs[1]);
                                    Some(0)
                                }
                                "_$ss11_StringGutsV4growyySiF" => {
                                    self.image.string_guts_grow(self.x[20], regs[0]);
                                    Some(0)
                                }
                                "_swift_dynamicCastClassUnconditional" => Some(
                                    self.image
                                        .swift_dynamic_cast_class_unconditional(regs[0], regs[1]),
                                ),
                                "_swift_dynamicCastObjCClass" => {
                                    Some(self.image.swift_dynamic_cast_objc_class(regs[0], regs[1]))
                                }
                                "_$s10Foundation4DataV36_unconditionallyBridgeFromObjectiveCyACSo6NSDataCSgFZ" =>
                                {
                                    let (w0, w1, w2) =
                                        self.image.data_unconditionally_bridge(regs[0]);
                                    self.x[1] = w1;
                                    self.x[2] = w2;
                                    Some(w0)
                                }
                                "_$s10Foundation4DataV19_bridgeToObjectiveCSo6NSDataCyF" => Some(
                                    self.image
                                        .data_bridge_to_objective_c(regs[0], regs[1])
                                        .unwrap_or(0),
                                ),
                                "_$ss13_StringObjectV10sharedUTF8SRys5UInt8VGvg" => {
                                    match self.image.string_shared_utf8(regs[0], regs[1]) {
                                        Some((ptr, count)) => {
                                            self.x[1] = count;
                                            Some(ptr)
                                        }
                                        None => None,
                                    }
                                }
                                "_$sScM6sharedScMvgZ" | "_$sScA15unownedExecutorScevgTj" => {
                                    self.image.main_actor()
                                }
                                "_swift_task_isCurrentExecutor" => {
                                    Some(u64::from(self.image.is_main_actor(regs[0])))
                                }
                                "_swift_task_reportUnexpectedExecutor" => Some(0),
                                "__Znwm" | "__Znam" | "__ZnwmRKSt9nothrow_t" => {
                                    Some(self.image.guest_malloc(regs[0]))
                                }
                                "__ZNSt3__112__next_primeEm" => {
                                    Some(crate::isa::next_prime_u64(regs[0]))
                                }
                                "__ZdlPv" | "__ZdaPv" => {
                                    self.image.guest_free(regs[0]);
                                    Some(0)
                                }
                                "__cxa_atexit" | "__cxa_finalize" => Some(0),
                                "_CGColorCreateDeviceRGB"
                                | "_CGColorCreateGenericRGB"
                                | "_CGColorCreateSRGB" => {
                                    let c = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ];
                                    self.image.cgcolor_create(c[0], c[1], c[2], c[3])
                                }
                                "_CGColorGetComponents" => {
                                    match self.image.cgcolor_components(regs[0]) {
                                        Some(cs) => {
                                            for (i, v) in cs.iter().enumerate() {
                                                self.image
                                                    .memory
                                                    .write_u64(
                                                        regs[1] + (i as u64) * 8,
                                                        v.to_bits(),
                                                    )
                                                    .ok();
                                            }
                                            Some(0)
                                        }
                                        None => Some(0),
                                    }
                                }
                                "_CGColorGetRed" | "_CGColorGetGreen" | "_CGColorGetBlue"
                                | "_CGColorGetAlpha" => {
                                    let idx = match action_symbol.as_str() {
                                        "_CGColorGetRed" => 0,
                                        "_CGColorGetGreen" => 1,
                                        "_CGColorGetBlue" => 2,
                                        _ => 3,
                                    };
                                    let v = self
                                        .image
                                        .cgcolor_components(regs[0])
                                        .map(|cs| cs[idx].to_bits())
                                        .unwrap_or(0);
                                    self.vec_regs[0] = u128::from(v);
                                    Some(v)
                                }
                                "_CATransactionBegin" => {
                                    self.image.ca_transaction_begin();
                                    Some(0)
                                }
                                "_CATransactionCommit" => {
                                    self.image.ca_transaction_commit();
                                    Some(0)
                                }
                                "_CATransactionFlush" => {
                                    self.image.ca_transaction_flush();
                                    Some(0)
                                }
                                "_CFDataCreate" => self.image.cfdata_create(regs[1], regs[2]),
                                "_CFDataGetLength" => Some(
                                    self.image
                                        .cfdata_bytes(regs[0])
                                        .map(|b| b.len() as u64)
                                        .unwrap_or(0),
                                ),
                                "_CFDataGetBytePtr" => self.image.cfdata_get_byte_ptr(regs[0]),
                                "_CFStringCreateWithCString" => {
                                    self.image.cfstring_create_with_cstring(regs[1])
                                }
                                "_CFStringGetLength" => Some(
                                    self.image
                                        .cfstring_text(regs[0])
                                        .map(|s| s.chars().count() as u64)
                                        .unwrap_or(0),
                                ),
                                "_CGDataProviderCreateWithData" => {
                                    self.image.cg_provider_create_with_data(regs[1], regs[2])
                                }
                                "_CGDataProviderCreateWithCFData" => {
                                    self.image.cg_provider_create_with_cfdata(regs[0])
                                }
                                "_CGDataProviderCopyData" => {
                                    self.image.cg_provider_copy_cfdata(regs[0])
                                }
                                "_CGImageCreate" => self.image.cgimage_create(
                                    regs[0], regs[1], regs[2], regs[3], regs[4], regs[6],
                                ),
                                "_CGImageCreateWithImageInRect" => {
                                    let rect = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ];
                                    self.image.cgimage_create_with_rect(regs[0], rect)
                                }
                                "_CGImageGetWidth" => {
                                    Some(self.image.cgimage(regs[0]).map(|i| i.width).unwrap_or(0))
                                }
                                "_CGImageGetHeight" => {
                                    Some(self.image.cgimage(regs[0]).map(|i| i.height).unwrap_or(0))
                                }
                                "_CGImageGetBitsPerComponent" => Some(
                                    self.image
                                        .cgimage(regs[0])
                                        .map(|i| i.bits_per_component)
                                        .unwrap_or(0),
                                ),
                                "_CGImageGetBitsPerPixel" => Some(
                                    self.image
                                        .cgimage(regs[0])
                                        .map(|i| i.bits_per_pixel)
                                        .unwrap_or(0),
                                ),
                                "_CGImageGetBytesPerRow" => Some(
                                    self.image
                                        .cgimage(regs[0])
                                        .map(|i| i.bytes_per_row)
                                        .unwrap_or(0),
                                ),
                                "_CGBitmapContextCreate" => {
                                    self.image.bitmap_context_create(regs[1], regs[2])
                                }
                                "_CGBitmapContextCreateImage" => {
                                    self.image.bitmap_context_create_image(regs[0])
                                }
                                "_CGContextSetFillColorWithColor" => {
                                    let rgba = self
                                        .image
                                        .cgcolor_components(regs[1])
                                        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                                    self.image.cg_context_set_fill_color(regs[0], rgba);
                                    Some(0)
                                }
                                "_CGContextSetRGBFillColor" => {
                                    let rgba = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ];
                                    self.image.cg_context_set_fill_color(regs[0], rgba);
                                    Some(0)
                                }
                                "_CGContextFillRect" | "_CGContextClearRect" => {
                                    let rect = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ];
                                    if action_symbol == "_CGContextFillRect" {
                                        self.image.cg_context_fill_rect(regs[0], rect);
                                    } else {
                                        self.image.cg_context_clear_rect(regs[0], rect);
                                    }
                                    Some(0)
                                }
                                "_CGContextDrawImage" => {
                                    let rect = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                    ];
                                    self.image.cg_context_draw_image(regs[0], rect, regs[1]);
                                    Some(0)
                                }
                                "_CGContextSaveGState" => {
                                    self.image.cg_context_save_gstate(regs[0]);
                                    Some(0)
                                }
                                "_CGContextRestoreGState" => {
                                    self.image.cg_context_restore_gstate(regs[0]);
                                    Some(0)
                                }
                                "_CGContextTranslateCTM" => {
                                    let m = [
                                        1.0,
                                        0.0,
                                        0.0,
                                        1.0,
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                    ];
                                    self.image.cg_context_concat_transform(regs[0], m);
                                    Some(0)
                                }
                                "_CGContextScaleCTM" => {
                                    let m = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        0.0,
                                        0.0,
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        0.0,
                                        0.0,
                                    ];
                                    self.image.cg_context_concat_transform(regs[0], m);
                                    Some(0)
                                }
                                "_CGContextRotateCTM" => {
                                    let a = f64::from_bits(self.vec_regs[0] as u64);
                                    let m = [a.cos(), a.sin(), -a.sin(), a.cos(), 0.0, 0.0];
                                    self.image.cg_context_concat_transform(regs[0], m);
                                    Some(0)
                                }
                                "_CGContextConcatCTM" => {
                                    let m = [
                                        f64::from_bits(self.vec_regs[0] as u64),
                                        f64::from_bits(self.vec_regs[1] as u64),
                                        f64::from_bits(self.vec_regs[2] as u64),
                                        f64::from_bits(self.vec_regs[3] as u64),
                                        f64::from_bits(self.vec_regs[4] as u64),
                                        f64::from_bits(self.vec_regs[5] as u64),
                                    ];
                                    self.image.cg_context_concat_transform(regs[0], m);
                                    Some(0)
                                }
                                "_CTFontCreateWithName" => {
                                    let size = f64::from_bits(self.vec_regs[0] as u64);
                                    self.image.ct_font_create(regs[0], size)
                                }
                                "_CFAttributedStringCreate" => {
                                    self.image.cf_attributed_string_create(regs[1], regs[2])
                                }
                                "_CFDictionaryCreateMutable" => self.image.cf_dictionary_create(),
                                "_CFDictionarySetValue" => {
                                    self.image.cf_dictionary_set(regs[0], regs[1], regs[2]);
                                    Some(0)
                                }
                                "_CTLineCreateWithAttributedString" => {
                                    self.image.ct_line_create(regs[0])
                                }
                                "_CTLineDraw" => {
                                    self.image.ct_line_draw(regs[0], regs[1]);
                                    Some(0)
                                }
                                "_CFRelease" => Some(0),
                                "_CGAffineTransformMakeTranslation"
                                | "_CGAffineTransformMakeScale"
                                | "_CGAffineTransformMakeRotation"
                                | "_CGAffineTransformConcat" => {
                                    let d = |i: usize| f64::from_bits(self.vec_regs[i] as u64);
                                    let m: [f64; 6] = match action_symbol.as_str() {
                                        "_CGAffineTransformMakeTranslation" => {
                                            [1.0, 0.0, 0.0, 1.0, d(0), d(1)]
                                        }
                                        "_CGAffineTransformMakeScale" => {
                                            [d(0), 0.0, 0.0, d(1), 0.0, 0.0]
                                        }
                                        "_CGAffineTransformMakeRotation" => {
                                            let a = d(0);
                                            [a.cos(), a.sin(), -a.sin(), a.cos(), 0.0, 0.0]
                                        }
                                        _ => {
                                            let m1 = [d(0), d(1), d(2), d(3), d(4), d(5)];
                                            let m2 = [d(6), d(7), d(8), d(9), d(10), d(11)];
                                            crate::loader::affine_concat(&m1, &m2)
                                        }
                                    };
                                    let sret = self.x[8];
                                    if sret != 0 {
                                        for (i, v) in m.iter().enumerate() {
                                            self.image
                                                .memory
                                                .write_u64(sret + (i as u64) * 8, v.to_bits())
                                                .ok();
                                        }
                                    }
                                    Some(sret)
                                }
                                "_CACurrentMediaTime" => {
                                    let t = self.image.ca_current_media_time();
                                    self.vec_regs[0] = u128::from(t.to_bits());
                                    Some(t.to_bits())
                                }
                                "_$sSS18_fromUTF8RepairingySS6result_Sb11repairsMadetSRys5UInt8VGFZ" => {
                                    match self.image.string_from_utf8_repairing(regs[0], regs[1]) {
                                        Some((buffer, len, repairs)) => {
                                            self.x[1] = len;
                                            self.x[2] = repairs;
                                            Some(buffer)
                                        }
                                        None => None,
                                    }
                                }
                                BRIDGE_FROM_OBJECTIVE_C => {
                                    match self.image.bridge_string(regs[0]) {
                                        Some((ptr, len)) => {
                                            self.x[1] = len;
                                            Some(ptr)
                                        }
                                        None => None,
                                    }
                                }
                                "_sysctlbyname" => {
                                    Some(self.image.sysctlbyname(regs[0], regs[1], regs[2]))
                                }
                                "_swift_instantiateGenericMetadata" => {
                                    Some(self.image.swift_instantiate_generic_metadata(regs[0]))
                                }
                                "_swift_isUniquelyReferenced_nonNull_native"
                                | "_swift_isUniquelyReferenced_nonNull" => {
                                    Some(self.image.swift_is_uniquely_referenced(regs[0]))
                                }
                                "_swift_willThrow" => Some(regs[0]),
                                "_swift_allocError" => {
                                    let (bx, payload) =
                                        self.image.swift_alloc_error(regs[0], regs[1], regs[2]);
                                    self.x[1] = payload;
                                    Some(bx)
                                }
                                "_swift_getErrorValue" => {
                                    self.image.swift_get_error_value(regs[0], regs[1], regs[2]);
                                    Some(0)
                                }
                                "_simulator_vw_initializeWithCopy"
                                | "_simulator_vw_assignWithCopy" => Some(
                                    self.image
                                        .vw_initialize_with_copy(regs[0], regs[1], regs[2]),
                                ),
                                "_simulator_vw_initializeWithTake"
                                | "_simulator_vw_assignWithTake" => Some(
                                    self.image
                                        .vw_initialize_with_take(regs[0], regs[1], regs[2]),
                                ),
                                "_simulator_vw_initializeBufferWithCopyOfBuffer" => Some(
                                    self.image
                                        .vw_initialize_buffer_with_copy(regs[0], regs[1], regs[2]),
                                ),
                                "_simulator_vw_destroy" => Some(0),
                                "_simulator_vw_getEnumTagSinglePayload" => {
                                    Some(self.image.vw_get_tag(regs[0], regs[1]))
                                }
                                "_simulator_vw_storeEnumTagSinglePayload" => {
                                    Some(self.image.vw_store_tag(regs[0], regs[1], regs[2]))
                                }
                                "_$sSS10describingSSx_tclufC" => {
                                    let (ptr, len) = self.image.string_describing(regs[0], regs[1]);
                                    self.x[1] = len;
                                    Some(ptr)
                                }
                                "_swift_errorRetain" => Some(regs[0]),
                                "_swift_errorRelease" => Some(0),
                                "_swift_allocObject" => {
                                    Some(self.image.swift_alloc_object(regs[0], regs[1], regs[2]))
                                }
                                "_swift_initStaticObject" => {
                                    Some(self.image.swift_init_static_object(regs[0]))
                                }
                                "_swift_getWitnessTable" => {
                                    // Handled by the special branch above
                                    // (instantiation may jump); unreachable
                                    // in practice, kept total.
                                    Some(self.image.swift_get_witness_table(regs[0], regs[1]))
                                }
                                "_$sSa28_allocateBufferUninitialized15minimumCapacitys06_ArrayB0VyxGSi_tFZ" => {
                                    Some(
                                        self.image
                                            .swift_allocate_buffer_uninitialized(regs[0], regs[1]),
                                    )
                                }
                                "__availability_version_check" => {
                                    Some(self.image.availability_check(regs[0], regs[1]))
                                }
                                "_swift_getTypeByMangledNameInContext"
                                | "_swift_getTypeByMangledName" => {
                                    Some(self.image.type_by_mangled_name(regs[0], regs[1]))
                                }
                                "_memcpy" | "___memcpy_chk" => {
                                    self.image.mem_copy(regs[0], regs[1], regs[2]);
                                    Some(regs[0])
                                }
                                "_memcmp" => {
                                    let x = self
                                        .image
                                        .memory
                                        .read_bytes(regs[0], regs[2] as usize)
                                        .unwrap_or_default();
                                    let y = self
                                        .image
                                        .memory
                                        .read_bytes(regs[1], regs[2] as usize)
                                        .unwrap_or_default();
                                    Some(crate::loader::cpp_bytes_cmp(&x, &y) as u64)
                                }
                                "_memmove" => {
                                    let bytes = self
                                        .image
                                        .memory
                                        .read_bytes(regs[1], regs[2] as usize)
                                        .unwrap_or_default();
                                    self.image.memory.write_bytes(regs[0], &bytes).ok();
                                    Some(regs[0])
                                }
                                "_memset" => {
                                    self.image.mem_set(regs[0], regs[1] as u8, regs[2]);
                                    Some(regs[0])
                                }
                                "_bzero" => {
                                    self.image.mem_set(regs[0], 0, regs[1]);
                                    Some(0)
                                }
                                "_strlen" => Some(self.image.cstring_bytes(regs[0]).len() as u64),
                                "_strcmp" => {
                                    let a = self.image.cstring_bytes(regs[0]);
                                    let b = self.image.cstring_bytes(regs[1]);
                                    Some(crate::loader::cpp_bytes_cmp(&a, &b) as u64)
                                }
                                "_strncmp" => {
                                    let n = regs[2] as usize;
                                    let mut a = self.image.cstring_bytes(regs[0]);
                                    let mut b = self.image.cstring_bytes(regs[1]);
                                    a.truncate(n);
                                    b.truncate(n);
                                    Some(crate::loader::cpp_bytes_cmp(&a, &b) as u64)
                                }
                                "_cos" | "_sin" => {
                                    let x = f64::from_bits(self.vec_regs[0] as u64);
                                    let r = if action_symbol.as_str() == "_cos" {
                                        x.cos()
                                    } else {
                                        x.sin()
                                    };
                                    self.vec_regs[0] = u128::from(r.to_bits());
                                    Some(r.to_bits())
                                }
                                "_cosf" | "_sinf" => {
                                    let x = f32::from_bits(self.vec_regs[0] as u32);
                                    let r = if action_symbol.as_str() == "_cosf" {
                                        x.cos()
                                    } else {
                                        x.sin()
                                    };
                                    self.vec_regs[0] = u128::from(r.to_bits());
                                    Some(u64::from(r.to_bits()))
                                }
                                "_sscanf" => {
                                    // Darwin variadic: pointer args are
                                    // stack slots from sp, not registers.
                                    let args: Vec<u64> = (0..6)
                                        .map(|i| {
                                            self.image.memory.read_u64(self.sp + i * 8).unwrap_or(0)
                                        })
                                        .collect();
                                    let v = self.image.guest_sscanf(regs[0], regs[1], &args);
                                    Some(v as u64)
                                }
                                "_strchr" => {
                                    let s = self.image.cstring_bytes(regs[0]);
                                    let ch = regs[1] as u8;
                                    if ch == 0 {
                                        Some(regs[0] + s.len() as u64)
                                    } else {
                                        Some(match s.iter().position(|&x| x == ch) {
                                            Some(i) => regs[0] + i as u64,
                                            None => 0,
                                        })
                                    }
                                }
                                "_strrchr" => {
                                    let s = self.image.cstring_bytes(regs[0]);
                                    let ch = regs[1] as u8;
                                    if ch == 0 {
                                        Some(regs[0] + s.len() as u64)
                                    } else {
                                        Some(match s.iter().rposition(|&x| x == ch) {
                                            Some(i) => regs[0] + i as u64,
                                            None => 0,
                                        })
                                    }
                                }
                                "_memchr" => {
                                    let s = self
                                        .image
                                        .memory
                                        .read_bytes(regs[0], regs[2] as usize)
                                        .unwrap_or_default();
                                    Some(match s.iter().position(|&x| x == regs[1] as u8) {
                                        Some(i) => regs[0] + i as u64,
                                        None => 0,
                                    })
                                }
                                "_strdup" => {
                                    let s = self.image.cstring_bytes(regs[0]);
                                    let p = self.image.host_malloc(s.len() as u64 + 1);
                                    self.image.memory.write_bytes(p, &s).ok();
                                    self.image.memory.write_bytes(p + s.len() as u64, &[0]).ok();
                                    Some(p)
                                }
                                "_strcpy" => {
                                    let s = self.image.cstring_bytes(regs[1]);
                                    self.image.memory.write_bytes(regs[0], &s).ok();
                                    self.image
                                        .memory
                                        .write_bytes(regs[0] + s.len() as u64, &[0])
                                        .ok();
                                    Some(regs[0])
                                }
                                "_strncpy" => {
                                    let s = self.image.cstring_bytes(regs[1]);
                                    let mut buf = vec![0u8; regs[2] as usize];
                                    let n = s.len().min(regs[2] as usize);
                                    buf[..n].copy_from_slice(&s[..n]);
                                    self.image.memory.write_bytes(regs[0], &buf).ok();
                                    Some(regs[0])
                                }
                                "_strcat" => {
                                    let d = self.image.cstring_bytes(regs[0]);
                                    let s = self.image.cstring_bytes(regs[1]);
                                    self.image
                                        .memory
                                        .write_bytes(regs[0] + d.len() as u64, &s)
                                        .ok();
                                    self.image
                                        .memory
                                        .write_bytes(regs[0] + (d.len() + s.len()) as u64, &[0])
                                        .ok();
                                    Some(regs[0])
                                }
                                "___toupper" | "_toupper" => {
                                    let c = regs[0] as u32;
                                    Some(if c < 128 && (c as u8).is_ascii_lowercase() {
                                        (c - 32) as u64
                                    } else {
                                        regs[0]
                                    })
                                }
                                "___tolower" | "_tolower" => {
                                    let c = regs[0] as u32;
                                    Some(if c < 128 && (c as u8).is_ascii_uppercase() {
                                        (c + 32) as u64
                                    } else {
                                        regs[0]
                                    })
                                }
                                "___chkstk_darwin" | "__chkstk_darwin" => Some(0),
                                "_getpid" => Some(u64::from(std::process::id())),
                                "___cxa_guard_acquire" | "__cxa_guard_acquire" => {
                                    Some(self.image.cxa_guard_acquire(regs[0]))
                                }
                                "___cxa_guard_release" | "__cxa_guard_release" => {
                                    self.image.cxa_guard_release(regs[0]);
                                    Some(0)
                                }
                                "___cxa_guard_abort" | "__cxa_guard_abort" => {
                                    self.image.cxa_guard_abort(regs[0]);
                                    Some(0)
                                }
                                "_gettimeofday" => Some(self.image.write_timeval(regs[0], regs[1])),
                                s if crate::loader::LoadedImage::is_modelled_sync_symbol(s) => {
                                    match self
                                        .image
                                        .modelled_sync_call(s, [regs[0], regs[1], regs[2], regs[3]])
                                    {
                                        Some(crate::loader::threads::SyncOutcome::Completed(
                                            code,
                                        )) => Some(code),
                                        Some(crate::loader::threads::SyncOutcome::Blocked) => {
                                            Some(0)
                                        }
                                        None => None,
                                    }
                                }
                                "_pthread_attr_destroy"
                                | "_pthread_attr_setdetachstate"
                                | "_pthread_attr_setstacksize"
                                | "_pthread_attr_setguardsize"
                                | "_pthread_attr_setinheritsched" => Some(0),
                                "_pthread_attr_getdetachstate" => {
                                    if regs[1] != 0 {
                                        self.image.memory.write_u64(regs[1], 0).ok();
                                    }
                                    Some(0)
                                }
                                "_pthread_create" => Some(
                                    self.image
                                        .pthread_create(regs[0], regs[1], regs[2], regs[3]),
                                ),
                                "__tlv_atexit" => {
                                    Some(self.image.tlv_atexit(regs[0], regs[1], regs[2]))
                                }
                                "_clock_gettime" => {
                                    Some(self.image.write_timespec(regs[0], regs[1]))
                                }
                                "_time" => {
                                    let secs = self.image.wall_clock().0 as u64;
                                    if regs[0] != 0 {
                                        self.image.memory.write_u64(regs[0], secs).ok();
                                    }
                                    Some(secs)
                                }
                                "_nanosleep" => {
                                    let sec = self.image.memory.read_u64(regs[0]).unwrap_or(0);
                                    let nsec = self.image.memory.read_u64(regs[0] + 8).unwrap_or(0);
                                    crate::loader::LoadedImage::guest_sleep_ns(
                                        sec.saturating_mul(1_000_000_000).saturating_add(nsec),
                                    );
                                    Some(0)
                                }
                                "_usleep" => {
                                    crate::loader::LoadedImage::guest_sleep_ns(
                                        regs[0].saturating_mul(1000),
                                    );
                                    Some(0)
                                }
                                "_getpagesize" => Some(self.image.profile.page_size),
                                "_sysconf" => {
                                    Some(if regs[0] == 30 {
                                        // _SC_PAGESIZE
                                        self.image.profile.page_size
                                    } else {
                                        self.image.set_errno(22);
                                        u64::MAX
                                    })
                                }
                                "_host_page_size" => {
                                    Some(
                                        if self
                                            .image
                                            .memory
                                            .write_u64(regs[1], self.image.profile.page_size)
                                            .is_ok()
                                        {
                                            0
                                        } else {
                                            1 // KERN_INVALID_ADDRESS
                                        },
                                    )
                                }
                                "_pthread_getspecific" => Some(0),
                                "__ZNSt3__119__shared_weak_count16__release_sharedEv"
                                | "__ZNSt3__119__shared_weak_count14__release_weakEv"
                                | "__ZNSt3__119__shared_weak_count12__add_sharedEv"
                                | "__ZNSt3__119__shared_weak_count10__add_weakEv" => {
                                    let off = if action_symbol.contains("weak") {
                                        16
                                    } else {
                                        8
                                    };
                                    let cur =
                                        self.image.memory.read_u64(regs[0] + off).unwrap_or(0);
                                    let next = if action_symbol.contains("release") {
                                        cur.wrapping_sub(1)
                                    } else {
                                        cur.wrapping_add(1)
                                    };
                                    self.image.memory.write_u64(regs[0] + off, next).ok();
                                    Some(0)
                                }
                                "_backtrace" => {
                                    let want = (regs[1] as i64 as i32).max(0) as usize;
                                    let mut fp = self.x[29];
                                    let mut n = 0usize;
                                    while n < want && fp != 0 && n < 1024 {
                                        let Ok(saved_fp) = self.image.memory.read_u64(fp) else {
                                            break;
                                        };
                                        let Ok(lr) = self.image.memory.read_u64(fp + 8) else {
                                            break;
                                        };
                                        if self
                                            .image
                                            .memory
                                            .write_u64(regs[0] + (n as u64) * 8, lr)
                                            .is_err()
                                        {
                                            break;
                                        }
                                        n += 1;
                                        if saved_fp <= fp {
                                            break;
                                        }
                                        fp = saved_fp;
                                    }
                                    Some(n as u64)
                                }
                                "_dladdr" => {
                                    let found = self
                                        .image
                                        .exec_ranges
                                        .iter()
                                        .find(|&&(lo, hi)| regs[0] >= lo && regs[0] < hi)
                                        .copied();
                                    match found {
                                        Some((lo, _hi)) => {
                                            let name =
                                                self.image.executable_name().as_bytes().to_vec();
                                            let fname =
                                                self.image.host_malloc(name.len() as u64 + 1);
                                            self.image.memory.write_bytes(fname, &name).ok();
                                            self.image
                                                .memory
                                                .write_bytes(fname + name.len() as u64, &[0])
                                                .ok();
                                            self.image.memory.write_u64(regs[1], fname).ok();
                                            self.image.memory.write_u64(regs[1] + 8, lo).ok();
                                            self.image.memory.write_u64(regs[1] + 16, 0).ok();
                                            self.image.memory.write_u64(regs[1] + 24, 0).ok();
                                            Some(1)
                                        }
                                        None => Some(0),
                                    }
                                }
                                "_printf" | "_fprintf" => {
                                    let fmt_va = if action_symbol == "_printf" {
                                        regs[0]
                                    } else {
                                        regs[1]
                                    };
                                    let fmt = self.image.cstring_bytes(fmt_va);
                                    let (ints, fps) =
                                        crate::loader::darwin_varargs(&self.image, self.sp, &fmt);
                                    let bytes = crate::loader::format_guest_printf(
                                        &fmt,
                                        &ints,
                                        &fps,
                                        &|p| self.image.cstring_bytes(p),
                                    );
                                    eprint!("{}", String::from_utf8_lossy(&bytes));
                                    Some(bytes.len() as u64)
                                }
                                "_sprintf" => {
                                    let fmt = self.image.cstring_bytes(regs[1]);
                                    let (ints, fps) =
                                        crate::loader::darwin_varargs(&self.image, self.sp, &fmt);
                                    let bytes = crate::loader::format_guest_printf(
                                        &fmt,
                                        &ints,
                                        &fps,
                                        &|p| self.image.cstring_bytes(p),
                                    );
                                    self.image.memory.write_bytes(regs[0], &bytes).ok();
                                    self.image
                                        .memory
                                        .write_bytes(regs[0] + bytes.len() as u64, &[0])
                                        .ok();
                                    Some(bytes.len() as u64)
                                }
                                "_snprintf" => {
                                    let fmt = self.image.cstring_bytes(regs[2]);
                                    let (ints, fps) =
                                        crate::loader::darwin_varargs(&self.image, self.sp, &fmt);
                                    let bytes = crate::loader::format_guest_printf(
                                        &fmt,
                                        &ints,
                                        &fps,
                                        &|p| self.image.cstring_bytes(p),
                                    );
                                    if regs[1] > 0 {
                                        let n = (bytes.len()).min((regs[1] - 1) as usize);
                                        self.image.memory.write_bytes(regs[0], &bytes[..n]).ok();
                                        self.image
                                            .memory
                                            .write_bytes(regs[0] + n as u64, &[0])
                                            .ok();
                                    }
                                    Some(bytes.len() as u64)
                                }
                                "_fflush" => Some(0),
                                "_puts" => {
                                    let s = self.image.cstring_bytes(regs[0]);
                                    eprintln!("{}", String::from_utf8_lossy(&s));
                                    Some(0)
                                }
                                "_fputs" => {
                                    let s = self.image.cstring_bytes(regs[0]);
                                    eprint!("{}", String::from_utf8_lossy(&s));
                                    Some(0)
                                }
                                "_putchar" => {
                                    eprint!("{}", regs[0] as u8 as char);
                                    Some(regs[0] & 0xFF)
                                }
                                "_fwrite" => {
                                    let bytes = self
                                        .image
                                        .memory
                                        .read_bytes(regs[0], (regs[1] * regs[2]) as usize)
                                        .unwrap_or_default();
                                    eprint!("{}", String::from_utf8_lossy(&bytes));
                                    Some(regs[2])
                                }
                                "_mach_absolute_time" | "_mach_continuous_time" => {
                                    Some(self.image.mach_time_ns())
                                }
                                "_mach_timebase_info" => {
                                    self.image
                                        .memory
                                        .write_bytes(regs[0], &1u32.to_le_bytes())
                                        .ok();
                                    self.image
                                        .memory
                                        .write_bytes(regs[0] + 4, &1u32.to_le_bytes())
                                        .ok();
                                    Some(0)
                                }
                                s if crate::loader::LoadedImage::is_modelled_sync_symbol(s) => {
                                    match self
                                        .image
                                        .modelled_sync_call(s, [regs[0], regs[1], regs[2], regs[3]])
                                    {
                                        Some(crate::loader::threads::SyncOutcome::Completed(
                                            code,
                                        )) => Some(code),
                                        Some(crate::loader::threads::SyncOutcome::Blocked) => {
                                            Some(0)
                                        }
                                        None => None,
                                    }
                                }
                                s if crate::loader::is_iostream_ctor_dtor(s) => {
                                    if s.contains("6sentryC1") {
                                        self.image.memory.write_bytes(regs[0] + 8, &[1]).ok();
                                    }
                                    Some(regs[0])
                                }
                                _ => self.image.cpp_string_call(
                                    action_symbol.as_str(),
                                    &regs,
                                    self.x[8],
                                ),
                            };
                            self.x[0] = result.unwrap_or(0);
                        }
                    }
                    ReturnPolicy::HostWindow => match self.begin_ui_main() {
                        UiBegin::Jumped => jumped = true,
                        UiBegin::ShowNow => {
                            crate::window::set_render_layers(self.image.flatten_visible());
                            let shown = match &self.window {
                                Some(config) => crate::window::show_window(config),
                                None => false,
                            };
                            if shown {
                                self.coop_active = true;
                                self.coop_slices_left = match &self.window {
                                    Some(c) if c.smoke => 30,
                                    _ => -1,
                                };
                            }
                            if !shown {
                                let err = AppError::execution("failed to create host window");
                                return outcome(
                                    events,
                                    TraceStop::HostWindowFailed,
                                    self.executed,
                                    Some(err),
                                );
                            }
                            self.x[0] = 0;
                        }
                        UiBegin::Failed => {
                            let err = AppError::execution("failed to create host window");
                            return outcome(
                                events,
                                TraceStop::HostWindowFailed,
                                self.executed,
                                Some(err),
                            );
                        }
                    },
                }
                if self.unwind_abort {
                    self.unwind_abort = false;
                    return TraceOutcome {
                        events,
                        stop_reason: TraceStop::Exit,
                        instructions_executed: self.executed,
                        error: None,
                        exit_code: Some(134),
                    };
                }
                if !jumped {
                    self.pc = lr;
                }
                // Blocking modelled call: suspend current thread.
                if self.image.take_pending_block().is_some() {
                    match self.switch_to_next(true) {
                        Ok(_) => {
                            slice_start = self.executed;
                        }
                        Err(e) => {
                            return outcome(events, TraceStop::Deadlock, self.executed, Some(e));
                        }
                    }
                }
                continue;
            }
            let cur = self.pc;
            // Cycle 21.1: instruction fetch requires the CURRENT
            // bitmap PROT_X (NX), unified with the engine's fetch
            // gate; R is not required for fetch (read_u32_exec).
            let word = match self.image.memory.read_u32_exec(cur) {
                Ok(w) => w,
                Err(f) => {
                    let err = self.fault(cur, f.addr);
                    return outcome(events, TraceStop::MemoryFault, self.executed, Some(err));
                }
            };
            self.guest_trace_push(cur, word);
            if let Some(h) = &mut self.histogram {
                *h.entry(crate::isa::instruction_family(word)).or_insert(0) += 1;
            }
            if word & 0xFFE0_001F == 0xD400_0001 {
                let (regs, sp, lr) = self.snapshot();
                events.push(FirstExternal::Svc {
                    immediate: u64::from((word >> 5) & 0xFFFF),
                    pc: cur,
                    instructions_executed: self.executed,
                    regs,
                    sp,
                    lr,
                });
                return outcome(events, TraceStop::Svc, self.executed, None);
            }
            self.pc = cur + 4;
            match self.step(word, cur) {
                Ok(()) => {
                    self.executed += 1;
                    self.prev_pc = Some(cur);
                }
                Err(e) => {
                    return outcome(events, e.stop, self.executed, Some(e.app));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_extend_imm21_negative() {
        assert_eq!(sign_extend(0x1F_FFFF, 21), -1);
        assert_eq!(sign_extend(0x10, 21), 0x10);
    }

    #[test]
    fn return_policies() {
        assert_eq!(return_policy_for("_objc_retain"), ReturnPolicy::Identity);
        assert_eq!(
            return_policy_for("_objc_retainAutoreleasedReturnValue"),
            ReturnPolicy::Identity
        );
        assert_eq!(return_policy_for("_swift_retain_n"), ReturnPolicy::Identity);
        assert_eq!(return_policy_for("_exit"), ReturnPolicy::NeverReturn);
        assert_eq!(return_policy_for("_objc_release"), ReturnPolicy::Zero);
        assert_eq!(
            return_policy_for("_objc_opt_self"),
            ReturnPolicy::Implemented
        );
        assert_eq!(
            return_policy_for(COMMANDLINE_UNSAFE_ARGV),
            ReturnPolicy::Implemented
        );
        assert_eq!(
            return_policy_for("_NSStringFromClass"),
            ReturnPolicy::Implemented
        );
        assert_eq!(
            return_policy_for(BRIDGE_FROM_OBJECTIVE_C),
            ReturnPolicy::Implemented
        );
        assert_eq!(
            return_policy_for("_objc_msgSendSuper2"),
            ReturnPolicy::Implemented
        );
        assert_eq!(return_policy_for("_hello_external"), ReturnPolicy::Zero);
    }

    #[test]
    fn csinc_semantics_match_arm_pseudocode() {
        // CSINC: cond ? Rn : Rm+1. Regression: the interpreter
        // previously swapped the operands.
        use crate::arm64::synth;
        use crate::macho::MachO;
        for (cmp_imm, want) in [(20u32, 10u64), (19u32, 21u64)] {
            let words = [
                synth::movz(true, 10, 0, 0),
                synth::movz(true, 20, 0, 1),
                synth::add_sub_imm(true, true, true, cmp_imm, false, 1, 31),
                synth::csel(true, 0, 1, 1, 0, 0, 2), // csinc x2,x0,x1,eq
                synth::ret(),
            ];
            let macho = MachO::parse(crate::translator::bench::synth_macho(&words), "synth")
                .expect("synth macho");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            let _ = interp.run_trace(10);
            assert_eq!(interp.x[2], want, "cmp_imm={cmp_imm}");
        }
    }

    #[test]
    fn logical_imm_rd31_is_sp_for_and_orr_eor_not_ands() {
        // Interpreter twin of the translator regression: AND/ORR/
        // EOR immediate Rd=31 writes SP; ANDS Rd=31 is ZR; Rn=31
        // is ZR in all forms (ARM pseudocode).
        use crate::arm64::synth;
        use crate::macho::MachO;
        let run_words = |words: &[u32]| -> (Interpreter, u64) {
            let macho = MachO::parse(crate::translator::bench::synth_macho(words), "synth")
                .expect("synth macho");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            // Preset sp inside the modelled stack with headroom.
            let sp = interp.sp - 0x800;
            interp.sp = sp;
            let _ = interp.run_trace(16);
            (interp, sp)
        };
        let words = [
            synth::movz(true, 0xBEEF, 0, 0),
            synth::add_sub_imm(true, true, false, 0x100, false, 31, 9),
            synth::logical_imm_raw(true, 0, true, 7, 56, 9, 31), // and sp,x9,#~0x7f
            synth::ldst_unsigned(3, 0, 8, 31, 0),                // str x0,[sp,#64]
            synth::ldst_unsigned(3, 1, 8, 31, 1),                // ldr x1,[sp,#64]
            synth::ret(),
        ];
        let (interp, _sp0) = run_words(&words);
        assert_eq!(interp.x[1], 0xBEEF);
        let words = [
            synth::movz(true, 0x1234, 0, 9),
            synth::logical_imm_raw(true, 3, false, 0, 0, 9, 31), // ands xzr,x9,#1
            synth::ret(),
        ];
        let (interp, _sp0) = run_words(&words);
        assert!(interp.z, "ands xzr must set Z");
    }

    #[test]
    fn spawned_thread_runs_under_quantum() {
        // Main thread spins forever; the scheduling quantum
        // must switch to the spawned thread, which stores a
        // marker and returns via ThreadExit. Interpreter twin
        // of the engine integration test.
        use crate::arm64::synth;
        use crate::macho::MachO;
        let words = [
            synth::branch(false, 0),
            synth::movz(true, 0x77, 0, 2),
            synth::ldst_unsigned(3, 0, 0, 0, 2), // str x2,[x0]
            synth::ret(),
        ];
        let macho = MachO::parse(crate::translator::bench::synth_macho(&words), "synth")
            .expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let counter = image.host_malloc(8);
        let out = image.host_malloc(8);
        assert_eq!(image.pthread_create(out, 0, entry + 4, counter), 0);
        let mut interp = Interpreter::new(image, entry, None);
        interp.instruction_limit = 2_000_000;
        let _ = interp.run_trace(1000);
        assert_eq!(
            interp.image.memory.read_u64(counter).expect("counter"),
            0x77
        );
    }

    #[test]
    fn width_masks() {
        assert_eq!(width_mask(true), u64::MAX);
        assert_eq!(width_mask(false), 0xFFFF_FFFF);
    }

    // ---- Cycle 18: interpreter atomic semantics (DDI0487) ----

    fn cas_word_i(size: u32, rs: u32, rt: u32, rn: u32) -> u32 {
        (size << 30)
            | (0x08 << 24)
            | (1 << 23)
            | (1 << 21)
            | (rs << 16)
            | (31 << 10)
            | (rn << 5)
            | rt
    }
    fn ldxr_word_i(size: u32, rt: u32, rn: u32) -> u32 {
        (size << 30) | (0x08 << 24) | (1 << 22) | (31 << 16) | (31 << 10) | (rn << 5) | rt
    }
    fn stxr_word_i(size: u32, rs: u32, rt: u32, rn: u32) -> u32 {
        (size << 30) | (0x08 << 24) | (rs << 16) | (31 << 10) | (rn << 5) | rt
    }

    #[test]
    fn cas32_rs_writeback_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        let w = vec![
            synth::mov_reg(5, 0),
            synth::movz(false, 0x3344, 0, 1),
            synth::movk(false, 0x1122, 1, 1),
            synth::movz(false, 0xCCDD, 0, 2),
            synth::movk(false, 0xAABB, 1, 2),
            cas_word_i(2, 1, 2, 5),
            synth::ldst_unsigned(3, 0, 2, 5, 1),
            synth::ldst_unsigned(3, 0, 3, 5, 2),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(64);
        image.memory.write_u64(cell, 0x1122_3344).expect("seed");
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(
            interp.image.memory.read_u64(cell).expect("cell"),
            0xAABB_CCDD
        );
        assert_eq!(
            interp.image.memory.read_u64(cell + 16).expect("rs"),
            0x1122_3344
        );
        assert_eq!(
            interp.image.memory.read_u64(cell + 24).expect("rt"),
            0xAABB_CCDD
        );
    }

    #[test]
    fn stxr_fails_after_clrex_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        let w = vec![
            synth::mov_reg(5, 0),
            ldxr_word_i(3, 1, 5),
            0xD503_305F,
            synth::movz(true, 0xF00D, 0, 2),
            synth::movk(true, 0xCAFE, 1, 2),
            stxr_word_i(3, 3, 2, 5),
            synth::ldst_unsigned(3, 0, 2, 5, 3),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(64);
        image.memory.write_u64(cell, 0x1234).expect("seed");
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(interp.image.memory.read_u64(cell).expect("cell"), 0x1234);
        assert_eq!(interp.image.memory.read_u64(cell + 16).expect("status"), 1);
    }

    #[test]
    fn exclusive_cross_thread_interference_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        let main_w = vec![
            synth::mov_reg(5, 0),
            synth::add_sub_imm(true, false, false, 64, false, 5, 5),
            synth::ldst_unsigned(3, 1, 0, 5, 1),
            synth::cbz(true, -1, 1),
            synth::movz(true, 0xF00D, 0, 3),
            synth::movk(true, 0xCAFE, 1, 3),
            synth::movk(true, 0xBEEF, 2, 3),
            synth::movk(true, 0xDEAD, 3, 3),
            synth::ldst_unsigned(3, 0, 0, 0, 3),
            synth::branch(false, 0),
        ];
        let thread_start_idx = main_w.len();
        let mut tw = vec![synth::mov_reg(5, 0), ldxr_word_i(3, 1, 5)];
        tw.extend([
            synth::movz(true, 1, 0, 2),
            synth::add_sub_imm(true, false, false, 64, false, 5, 6),
            synth::ldst_unsigned(3, 0, 0, 6, 2),
            synth::movz(true, 0xEA60, 0, 3),
            synth::add_sub_imm(true, true, true, 1, false, 3, 3),
            synth::b_cond(1, -1),
            synth::movz(true, 0x777, 0, 4),
            stxr_word_i(3, 7, 4, 5),
            synth::ldst_unsigned(3, 0, 10, 0, 7),
            synth::ret(),
        ]);
        let mut words = main_w;
        words.extend(tw);
        let macho = MachO::parse(crate::translator::bench::synth_macho(&words), "synth")
            .expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(128);
        image.memory.write_u64(cell, 0x1111).expect("seed");
        let out = image.host_malloc(8);
        assert_eq!(
            image.pthread_create(out, 0, entry + (thread_start_idx as u64) * 4, cell),
            0
        );
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        interp.instruction_limit = 4_000_000;
        let _ = interp.run_trace(100000);
        assert_eq!(
            interp.image.memory.read_u64(cell).expect("cell"),
            0xDEAD_BEEF_CAFE_F00D
        );
        assert_eq!(interp.image.memory.read_u64(cell + 80).expect("status"), 1);
    }

    #[test]
    fn cas32_expected_upper_bits_ignored_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        let w = vec![
            synth::mov_reg(5, 0),
            synth::movz(true, 0x3344, 0, 1),
            synth::movk(true, 0x1122, 1, 1),
            synth::movk(true, 0x0000, 2, 1),
            synth::movk(true, 0xDEAD, 3, 1),
            synth::movz(false, 0xDEF0, 0, 2),
            synth::movk(false, 0x9ABC, 1, 2),
            cas_word_i(2, 1, 2, 5),
            synth::ldst_unsigned(3, 0, 2, 5, 1),
            synth::ldst_unsigned(3, 0, 3, 5, 2),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(64);
        image.memory.write_u64(cell, 0x1122_3344).expect("seed");
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(
            interp.image.memory.read_u64(cell).expect("cell"),
            0x9ABC_DEF0
        );
        assert_eq!(
            interp.image.memory.read_u64(cell + 16).expect("rs"),
            0x1122_3344
        );
        assert_eq!(
            interp.image.memory.read_u64(cell + 24).expect("rt"),
            0x9ABC_DEF0
        );
    }

    #[test]
    fn cmp_sp_immediate_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        // Rn=31 is SP in flag-setting immediate forms too (SD-18):
        // ADDS X3, SP, #0 materialises SP; SUBS XZR, SP, #0 sees a
        // nonzero SP, so EQ is false and CSEL picks 0xBB. A ZR read
        // would produce X3=0 and EQ true (0xAA).
        let w = vec![
            synth::add_sub_imm(true, false, true, 0, false, 31, 3),
            synth::ldst_unsigned(3, 0, 0, 0, 3),
            synth::add_sub_imm(true, true, true, 0, false, 31, 31),
            synth::movz(true, 0xAA, 0, 1),
            synth::movz(true, 0xBB, 0, 2),
            synth::csel(true, 0, 0, 2, 0, 1, 3),
            synth::ldst_unsigned(3, 0, 1, 0, 3),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let top = image.memory.stack_top();
        let cell = image.host_malloc(32);
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(interp.image.memory.read_u64(cell).expect("sp"), top);
        assert_eq!(interp.image.memory.read_u64(cell + 8).expect("sel"), 0xBB);
    }

    #[test]
    fn adds_extended_sp_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        let adds_ext = (1u32 << 31)
            | (1 << 29)
            | (0x0B << 24)
            | (1 << 21)
            | (4 << 16)
            | (2 << 13)
            | (31 << 5)
            | 3;
        let w = vec![adds_ext, synth::ldst_unsigned(3, 0, 0, 0, 3), synth::ret()];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(32);
        let top = image.memory.stack_top();
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        interp.x[4] = 0x10;
        let _ = interp.run_trace(10000);
        assert_eq!(interp.image.memory.read_u64(cell).expect("sum"), top + 0x10);
    }

    #[test]
    fn adc_sbc_carry_semantics_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn adc_w(sub: bool, s: bool, rm: u32, rn: u32, rd: u32) -> u32 {
            (1 << 31)
                | (u32::from(sub) << 30)
                | (u32::from(s) << 29)
                | (0xD0 << 21)
                | (rm << 16)
                | (rn << 5)
                | rd
        }
        // ADDS XZR,MAX,#1 -> C=1; ADC X4,X2,X3 = 5+7+1 = 13.
        // SUBS XZR,XZR,#1 -> C=0; SBC X5,X2,X3 = 10-3-1 = 6 (with
        // X2/X3 reloaded between; order kept linear below).
        let w = vec![
            synth::movz(true, 0xFFFF, 0, 1),
            synth::movk(true, 0xFFFF, 1, 1),
            synth::movk(true, 0xFFFF, 2, 1),
            synth::movk(true, 0xFFFF, 3, 1),
            synth::add_sub_imm(true, false, true, 1, false, 1, 31),
            synth::movz(true, 5, 0, 2),
            synth::movz(true, 7, 0, 3),
            adc_w(false, false, 3, 2, 4),
            synth::ldst_unsigned(3, 0, 0, 0, 4),
            synth::movz(true, 0, 0, 1),
            synth::add_sub_imm(true, true, true, 1, false, 1, 31),
            synth::movz(true, 10, 0, 2),
            synth::movz(true, 3, 0, 3),
            adc_w(true, false, 3, 2, 5),
            synth::ldst_unsigned(3, 0, 1, 0, 5),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(32);
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(interp.image.memory.read_u64(cell).expect("adc"), 13);
        assert_eq!(interp.image.memory.read_u64(cell + 8).expect("sbc"), 6);
    }

    #[test]
    fn ccmp_taken_and_nztaken_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn ccmp_reg(sub: bool, rm: u32, cond: u32, nzcv: u32, rn: u32) -> u32 {
            (1 << 31)
                | (u32::from(sub) << 30)
                | (1 << 29)
                | (0xD2 << 21)
                | (rm << 16)
                | (cond << 12)
                | (rn << 5)
                | nzcv
        }
        let w = vec![
            synth::movz(true, 5, 0, 1),
            synth::add_sub_imm(true, true, true, 0, false, 1, 31),
            synth::movz(true, 7, 0, 3),
            synth::movz(true, 7, 0, 4),
            ccmp_reg(true, 4, 0, 0b1111, 3),
            synth::movz(true, 0xAA, 0, 6),
            synth::movz(true, 0xBB, 0, 7),
            synth::csel(true, 0, 0, 7, 0, 6, 5),
            synth::ldst_unsigned(3, 0, 0, 0, 5),
            ccmp_reg(true, 4, 1, 0, 3),
            synth::csel(true, 0, 0, 7, 0, 6, 5),
            synth::ldst_unsigned(3, 0, 1, 0, 5),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(32);
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(interp.image.memory.read_u64(cell).expect("taken"), 0xAA);
        assert_eq!(
            interp.image.memory.read_u64(cell + 8).expect("nztaken"),
            0xBB
        );
    }

    #[test]
    fn extr32_and_sdiv32_edges_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn dp2(sf: bool, opcode: u32, rm: u32, rn: u32, rd: u32) -> u32 {
            (u32::from(sf) << 31) | (0xD6 << 21) | (rm << 16) | (opcode << 10) | (rn << 5) | rd
        }
        // EXTR W3, W1, W1, #0 with garbage upper bits in X1.
        let extr0 = 0x1380_0000u32 | (1 << 16) | (1 << 5) | 3;
        let w = vec![
            synth::movz(true, 0x3344, 0, 1),
            synth::movk(true, 0x1122, 1, 1),
            synth::movk(true, 0x0000, 2, 1),
            synth::movk(true, 0xDEAD, 3, 1),
            extr0,
            synth::ldst_unsigned(3, 0, 0, 0, 3),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(32);
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(
            interp.image.memory.read_u64(cell).expect("extr"),
            0x1122_3344
        );

        // SDIV W3, W1, W2 = INT32_MIN / -1 -> 0x80000000 (zero-extended).
        let w = vec![
            synth::movz(false, 0x0000, 0, 1),
            synth::movk(false, 0x8000, 1, 1),
            synth::movz(false, 0xFFFF, 0, 2),
            synth::movk(false, 0xFFFF, 1, 2),
            dp2(false, 0b000011, 2, 1, 3),
            synth::ldst_unsigned(3, 0, 0, 0, 3),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(32);
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(
            interp.image.memory.read_u64(cell).expect("sdiv"),
            0x8000_0000
        );
    }

    #[test]
    fn extr_distinct_operands_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn extr_w(imms: u32, rn: u32, rm: u32, rd: u32) -> u32 {
            0x1380_0000 | (rm << 16) | (imms << 10) | (rn << 5) | rd
        }
        let w = vec![
            synth::movz(true, 0x3345, 0, 1),
            synth::movk(true, 0x1122, 1, 1),
            synth::movk(true, 0x0000, 2, 1),
            synth::movk(true, 0xDEAD, 3, 1),
            synth::movz(true, 0x7788, 0, 2),
            synth::movk(true, 0x5566, 1, 2),
            synth::movk(true, 0xBABE, 2, 2),
            synth::movk(true, 0xCAFE, 3, 2),
            extr_w(8, 1, 2, 3),
            synth::ldst_unsigned(3, 0, 0, 0, 3),
            extr_w(0, 1, 2, 4),
            synth::ldst_unsigned(3, 0, 1, 0, 4),
            extr_w(31, 1, 2, 6),
            synth::ldst_unsigned(3, 0, 2, 0, 6),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(32);
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(interp.image.memory.read_u64(cell).expect("e8"), 0x4555_6677);
        assert_eq!(
            interp.image.memory.read_u64(cell + 8).expect("e0"),
            0x5566_7788
        );
        assert_eq!(
            interp.image.memory.read_u64(cell + 16).expect("e31"),
            0x2244_668A
        );
    }

    #[test]
    fn rev32_64bit_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        let rev32 = (1u32 << 31) | 0x5AC0_0000 | (2 << 10) | (1 << 5) | 2;
        let w = vec![
            synth::movz(true, 0xCDEF, 0, 1),
            synth::movk(true, 0x89AB, 1, 1),
            synth::movk(true, 0x4567, 2, 1),
            synth::movk(true, 0x0123, 3, 1),
            synth::ldst_unsigned(3, 0, 1, 0, 1),
            rev32,
            synth::ldst_unsigned(3, 0, 0, 0, 2),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(32);
        let mut interp = Interpreter::new(image, entry, None);
        interp.x[0] = cell;
        let _ = interp.run_trace(10000);
        assert_eq!(
            interp.image.memory.read_u64(cell + 8).expect("x1"),
            0x0123_4567_89AB_CDEF
        );
        assert_eq!(
            interp.image.memory.read_u64(cell).expect("rev32"),
            0x6745_2301_EFCD_AB89
        );
    }

    #[test]
    fn reserved_movwide_hw_and_extended_fixed_bits_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn run_words(words: &[u32]) -> TraceOutcome {
            let macho = MachO::parse(crate::translator::bench::synth_macho(words), "synth")
                .expect("synth macho");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            interp.run_trace(16)
        }
        // MOVZ W0, #1, LSL #32: hw=2 requires sf=1 (reserved for W).
        let w = [synth::movz(false, 1, 2, 0), synth::ret()];
        let out = run_words(&w);
        assert_eq!(out.stop_reason, TraceStop::UnsupportedInstruction);
        // ADD extended with fixed bit23 set is not an ADD/SUB form.
        let ext_bits23 = (1u32 << 31)
            | (1 << 29)
            | (0x0B << 24)
            | (1 << 23)
            | (1 << 21)
            | (4 << 16)
            | (2 << 13)
            | (31 << 5)
            | 3;
        let w = [ext_bits23, synth::ret()];
        let out = run_words(&w);
        assert_eq!(out.stop_reason, TraceStop::UnsupportedInstruction);
    }

    #[test]
    fn sabd_uabd_saba_uaba_extremes_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn w3(u: bool, opcode: u32, rm: u32, rn: u32, rd: u32) -> u32 {
            (1 << 30)
                | (u32::from(u) << 29)
                | (0b01110 << 24)
                | (1 << 21)
                | (rm << 16)
                | (opcode << 11)
                | (1 << 10)
                | (rn << 5)
                | rd
        }
        let p16 = |a: [u8; 16]| u128::from_le_bytes(a);
        let words = [
            w3(false, 0b01110, 1, 0, 2),
            w3(true, 0b01110, 1, 0, 3),
            w3(false, 0b01111, 1, 0, 4),
            w3(true, 0b01111, 1, 0, 5),
            synth::ret(),
        ];
        let macho = MachO::parse(crate::translator::bench::synth_macho(&words), "synth")
            .expect("synth macho");
        let entry = macho.entry_point();
        let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let mut interp = Interpreter::new(image, entry, None);
        interp.vec_regs[0] = p16([
            0x80, 0x7F, 0x80, 10, 0, 100, 0xFF, 1, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        interp.vec_regs[1] = p16([0x7F, 0x80, 100, 200, 0, 100, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        interp.vec_regs[4] = p16([100, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        interp.vec_regs[5] = p16([200, 10, 250, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let _ = interp.run_trace(10000);
        assert_eq!(
            interp.vec_regs[2],
            p16([255, 255, 228, 66, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        );
        assert_eq!(
            interp.vec_regs[3],
            p16([1, 1, 28, 190, 0, 0, 254, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        );
        // SABA/UABA wrap (Cycle 20.1): 100+255 -> 99; 0+255 -> 255;
        // UABA lane2: (250+28) mod 256 = 22.
        assert_eq!(
            interp.vec_regs[4],
            p16([99, 255, 228, 66, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        );
        assert_eq!(
            interp.vec_regs[5],
            p16([201, 11, 22, 190, 0, 0, 254, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        );
    }

    #[test]
    fn fmadd_fused_and_fnmsub_sign_interpreter() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        // FMADD S3,S0,S1,S2 fused distinguishing case -> 2^-24.
        // FNMSUB S4,S0,S1,S2 with S0=1.5,S1=2,S2=0.25 -> S0*S1-S2 = 2.75.
        let w = vec![
            synth::fp_dp3(0, false, false, 1, 2, 0, 3),
            synth::fp_dp3(0, true, true, 1, 2, 0, 4),
            synth::ret(),
        ];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let mut interp = Interpreter::new(image, entry, None);
        interp.vec_regs[0] = u128::from(0x3F80_0800u32);
        interp.vec_regs[1] = u128::from(0x3F80_0800u32);
        interp.vec_regs[2] = u128::from(0xBF80_1000u32);
        let _ = interp.run_trace(10000);
        assert_eq!(interp.vec_regs[3] as u32, 0x3380_0000);
        // FNMSUB second run with simple exact values.
        let w2 = vec![synth::fp_dp3(0, true, true, 1, 2, 0, 4), synth::ret()];
        let macho2 =
            MachO::parse(crate::translator::bench::synth_macho(&w2), "synth").expect("synth macho");
        let entry2 = macho2.entry_point();
        let image2 = crate::loader::load_images(&macho2, "synth", &[]).expect("load synth");
        let mut interp2 = Interpreter::new(image2, entry2, None);
        interp2.vec_regs[0] = u128::from(1.5f32.to_bits());
        interp2.vec_regs[1] = u128::from(2.0f32.to_bits());
        interp2.vec_regs[2] = u128::from(0.25f32.to_bits());
        let _ = interp2.run_trace(10000);
        assert_eq!(
            f32::from_bits(interp2.vec_regs[4] as u32),
            2.75,
            "fnmsub = s0*s1 - s2"
        );
    }

    #[test]
    fn fpcr_fpsr_moves_and_flag_events_cycle20() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn run_words(w: Vec<u32>, preset: &dyn Fn(&mut Interpreter)) -> Interpreter {
            let macho =
                MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            preset(&mut interp);
            let _ = interp.run_trace(10000);
            interp
        }
        // MSR write masking: all-ones in X0 reads back the writable masks.
        let i = run_words(
            vec![
                synth::msr_fpcr(0),
                synth::mrs_fpcr(1),
                synth::msr_fpsr(0),
                synth::mrs_fpsr(2),
                synth::ret(),
            ],
            &|it: &mut Interpreter| it.x[0] = u64::MAX,
        );
        assert_eq!(i.x[1], u64::from(crate::isa::FPCR_WRITABLE_MASK));
        assert_eq!(i.x[2], u64::from(crate::isa::FPSR_WRITABLE_MASK));
        // MSR from XZR (Rt=31) writes zero.
        let i = run_words(
            vec![
                synth::msr_fpcr(0),
                synth::msr_fpcr(31),
                synth::mrs_fpcr(1),
                synth::ret(),
            ],
            &|it: &mut Interpreter| it.x[0] = u64::MAX,
        );
        assert_eq!(i.x[1], 0);
        // FDIV d2,d0,d1 with d1=0 -> DZC.
        let i = run_words(
            vec![
                synth::fp_dp2(1, 1, 1, 0, 2),
                synth::mrs_fpsr(3),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = u128::from(1.0f64.to_bits());
            },
        );
        assert_ne!(i.x[3] & u64::from(crate::isa::FPSR_DZC), 0, "DZC set");
        // FSQRT d2,d0 with d0=-1 -> IOC.
        let i = run_words(
            vec![
                synth::fp_dp1(1, 0b000_011, 0, 2),
                synth::mrs_fpsr(3),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = u128::from((-1.0f64).to_bits());
            },
        );
        assert_ne!(i.x[3] & u64::from(crate::isa::FPSR_IOC), 0, "IOC set");
        // FRINTX signals inexact; FRINTN does not.
        let i = run_words(
            vec![
                synth::fp_dp1(1, 0b001_111, 0, 2),
                synth::mrs_fpsr(3),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = u128::from(1.5f64.to_bits());
            },
        );
        assert_ne!(i.x[3] & u64::from(crate::isa::FPSR_IXC), 0, "FRINTX IXC");
        assert_eq!(f64::from_bits(i.vec_regs[2] as u64), 2.0);
        let i = run_words(
            vec![
                synth::fp_dp1(1, 0b001_000, 0, 2),
                synth::mrs_fpsr(3),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = u128::from(1.5f64.to_bits());
            },
        );
        assert_eq!(i.x[3] & u64::from(crate::isa::FPSR_IXC), 0, "FRINTN no IXC");
        // FCMP with NaN: unordered NZCV (0,0,1,1) + IOC.
        let i = run_words(
            vec![synth::fcmp_reg(1, 1, 0), synth::mrs_fpsr(3), synth::ret()],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = u128::from(f64::NAN.to_bits());
                it.vec_regs[1] = u128::from(1.0f64.to_bits());
            },
        );
        assert!(!i.n && !i.z && i.c && i.v, "unordered flags");
        assert_ne!(i.x[3] & u64::from(crate::isa::FPSR_IOC), 0, "FCMP IOC");
        // FMUL overflow 1e308*1e308 -> OFC|IXC; 0*inf -> IOC.
        let i = run_words(
            vec![
                synth::fp_dp2(1, 0, 1, 0, 2),
                synth::mrs_fpsr(3),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = u128::from(1e308f64.to_bits());
                it.vec_regs[1] = u128::from(1e308f64.to_bits());
            },
        );
        assert_eq!(
            i.x[3] & u64::from(crate::isa::FPSR_OFC | crate::isa::FPSR_IXC),
            u64::from(crate::isa::FPSR_OFC | crate::isa::FPSR_IXC),
            "overflow flags"
        );
        let i = run_words(
            vec![
                synth::fp_dp2(1, 0, 1, 0, 2),
                synth::mrs_fpsr(3),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = 0;
                it.vec_regs[1] = u128::from(f64::INFINITY.to_bits());
            },
        );
        assert_ne!(i.x[3] & u64::from(crate::isa::FPSR_IOC), 0, "0*inf IOC");
        // Trap-enable suppression: IOE set in FPCR suppresses IOC.
        let i = run_words(
            vec![
                synth::msr_fpcr(0),
                synth::fp_dp1(1, 0b000_011, 0, 2),
                synth::mrs_fpsr(3),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                it.x[0] = 1 << 8; // IOE
                it.vec_regs[0] = u128::from((-1.0f64).to_bits());
            },
        );
        assert_eq!(
            i.x[3] & u64::from(crate::isa::FPSR_IOC),
            0,
            "IOE suppresses IOC"
        );
    }

    #[test]
    fn fp_int_pairwise_all_lanes_cycle20_1() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        #[allow(clippy::too_many_arguments)]
        fn fp3(
            q: bool,
            u: bool,
            scalar: bool,
            size: u32,
            opcode: u32,
            rm: u32,
            rn: u32,
            rd: u32,
        ) -> u32 {
            (u32::from(q) << 30)
                | (u32::from(u) << 29)
                | (if scalar { 0b11110 } else { 0b01110 } << 24)
                | (size << 22)
                | (1 << 21)
                | (rm << 16)
                | (opcode << 11)
                | (1 << 10)
                | (rn << 5)
                | rd
        }
        fn run_words(w: Vec<u32>, preset: &dyn Fn(&mut Interpreter)) -> Interpreter {
            let macho =
                MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            preset(&mut interp);
            let _ = interp.run_trace(10000);
            interp
        }
        let pack_s = |a: [f32; 4]| -> u128 {
            let mut v = 0u128;
            for (i, x) in a.iter().enumerate() {
                v |= u128::from(x.to_bits()) << (32 * i);
            }
            v
        };
        // Reviewer example FADDP.4S [1,2,3,4]+[10,20,30,40] = [3,7,30,70], Rd==Rm.
        let i = run_words(
            vec![fp3(true, true, false, 0, 0b11010, 1, 0, 1), synth::ret()],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = pack_s([1.0, 2.0, 3.0, 4.0]);
                it.vec_regs[1] = pack_s([10.0, 20.0, 30.0, 40.0]);
            },
        );
        assert_eq!(
            i.vec_regs[1],
            pack_s([3.0, 7.0, 30.0, 70.0]),
            "faddp.4s Rd==Rm"
        );
        assert_eq!(i.vec_regs[0], pack_s([1.0, 2.0, 3.0, 4.0]), "Rn unchanged");
        // FADDP.2S upper zeroed.
        let i = run_words(
            vec![fp3(false, true, false, 0, 0b11010, 1, 0, 2), synth::ret()],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = pack_s([1.0, 2.0, 99.0, 99.0]);
                it.vec_regs[1] = pack_s([10.0, 20.0, 99.0, 99.0]);
                it.vec_regs[2] = u128::MAX;
            },
        );
        assert_eq!(i.vec_regs[2] >> 64, 0, "faddp.2s upper zeroed");
        assert_eq!(f32::from_bits(i.vec_regs[2] as u32), 3.0);
        assert_eq!(f32::from_bits((i.vec_regs[2] >> 32) as u32), 30.0);
        // FMINP.4S (opcode 11110 U=1 variant1, non-numeric): Rn [1,5,2,8]->[1,2]; Rm [3,4,9,1]->[3,1].
        let i = run_words(
            vec![fp3(true, true, false, 2, 0b11110, 1, 0, 2), synth::ret()],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = pack_s([1.0, 5.0, 2.0, 8.0]);
                it.vec_regs[1] = pack_s([3.0, 4.0, 9.0, 1.0]);
            },
        );
        assert_eq!(i.vec_regs[2], pack_s([1.0, 2.0, 3.0, 1.0]), "fminp.4s");
        // Scalar FADDP S: plain add, rest zeroed.
        let i = run_words(
            vec![fp3(false, true, true, 0, 0b11010, 1, 0, 2), synth::ret()],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = pack_s([1.5, 9.0, 9.0, 9.0]);
                it.vec_regs[1] = pack_s([2.25, 9.0, 9.0, 9.0]);
                it.vec_regs[2] = u128::MAX;
            },
        );
        assert_eq!(f32::from_bits(i.vec_regs[2] as u32), 3.75, "scalar faddp");
        assert_eq!(i.vec_regs[2] >> 32, 0, "scalar zeroes rest");
        // Integer ADDP.16B Rd==Rn.
        let p16 = |a: [u8; 16]| u128::from_le_bytes(a);
        let rn = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let rm = [
            101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116,
        ];
        let expect = [
            3, 7, 11, 15, 19, 23, 27, 31, 203, 207, 211, 215, 219, 223, 227, 231,
        ];
        let i = run_words(
            vec![fp3(true, false, false, 0, 0b10111, 1, 0, 0), synth::ret()],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = p16(rn);
                it.vec_regs[1] = p16(rm);
            },
        );
        assert_eq!(i.vec_regs[0], p16(expect), "addp.16b Rd==Rn");
    }

    #[test]
    fn fmax_fmin_signed_zero_and_nan_raw_bits_cycle20_1() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn run_words(w: Vec<u32>, preset: &dyn Fn(&mut Interpreter)) -> Interpreter {
            let macho =
                MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            preset(&mut interp);
            let _ = interp.run_trace(10000);
            interp
        }
        let pz = 0.0f64.to_bits();
        let nz = (-0.0f64).to_bits();
        let one5 = 1.5f64.to_bits();
        let qnan_a = 0x7FF8_0000_0000_1111u64;
        let snan = 0x7FF0_0000_0000_1234u64;
        let snan_q = snan | 0x0008_0000_0000_0000;
        let case_d = |opcode: u32, a: u64, b: u64| -> u64 {
            let i = run_words(
                vec![synth::fp_dp2(1, opcode, 1, 0, 2), synth::ret()],
                &|it: &mut Interpreter| {
                    it.vec_regs[0] = u128::from(a);
                    it.vec_regs[1] = u128::from(b);
                },
            );
            i.vec_regs[2] as u64
        };
        assert_eq!(case_d(4, nz, pz), pz, "fmax(-0,+0)=+0");
        assert_eq!(case_d(4, pz, nz), pz, "fmax(+0,-0)=+0");
        assert_eq!(case_d(4, nz, nz), nz, "fmax(-0,-0)=-0");
        assert_eq!(case_d(5, pz, nz), nz, "fmin(+0,-0)=-0");
        assert_eq!(case_d(5, nz, pz), nz, "fmin(-0,+0)=-0");
        assert_eq!(case_d(5, pz, pz), pz, "fmin(+0,+0)=+0");
        assert_eq!(case_d(6, qnan_a, one5), one5, "fmaxnm(qnan,1.5)");
        assert_eq!(case_d(6, snan, one5), snan_q, "fmaxnm(snan,1.5) quieted");
        assert_eq!(case_d(6, one5, snan), snan_q, "fmaxnm(1.5,snan) quieted");
        assert_eq!(case_d(4, snan, one5), snan_q, "fmax(snan,1.5) quieted");
        assert_eq!(case_d(4, one5, snan), snan_q, "fmax(1.5,snan) quieted");
        // S-precision: -0 vs +0 raw bits after the f64 round-trip.
        let i = run_words(
            vec![synth::fp_dp2(0, 5, 1, 0, 2), synth::ret()],
            &|it: &mut Interpreter| {
                it.vec_regs[0] = u128::from(0x8000_0000u32);
                it.vec_regs[1] = u128::from(0u32);
            },
        );
        assert_eq!(i.vec_regs[2] as u32, 0x8000_0000, "fmin s(-0,+0)=-0");
    }

    #[test]
    fn perm_faults_interpreter_cycle21() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn run_words(
            w: Vec<u32>,
            preset: &dyn Fn(&mut Interpreter),
        ) -> (TraceOutcome, Interpreter) {
            let macho =
                MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            preset(&mut interp);
            let out = interp.run_trace(1000);
            (out, interp)
        }
        const BASE: u64 = 0x1_0000_0000;
        const ENTRY: u64 = BASE + 128;
        // Store into the RX code page faults (W denied).
        let (out, _) = run_words(
            vec![synth::ldst_unsigned(3, 0, 0, 0, 1), synth::ret()],
            &|it: &mut Interpreter| {
                it.x[0] = ENTRY;
                it.x[1] = 0xAA;
            },
        );
        assert_eq!(out.stop_reason, TraceStop::MemoryFault, "store to TEXT");
        assert!(
            out.error.unwrap().to_string().contains("100000080"),
            "fault pc is the store instruction"
        );
        // Load from the unmapped gap inside the span faults
        // (previously read as zero).
        let (out, _) = run_words(
            vec![synth::ldst_unsigned(3, 1, 0, 0, 2), synth::ret()],
            &|it: &mut Interpreter| {
                it.x[0] = BASE + 0x1_0000;
            },
        );
        assert_eq!(out.stop_reason, TraceStop::MemoryFault, "load from gap");
        // Store crossing from RW heap into the unmapped gap faults
        // with no partial write (sentinel bytes preserved).
        let heap_end = BASE + 0x101000 + 16 * 1024 * 1024;
        let (out, mut interp) = run_words(
            vec![synth::ldst_unsigned(3, 0, 0, 0, 1), synth::ret()],
            &|it: &mut Interpreter| {
                it.x[0] = heap_end - 4;
                it.x[1] = 0xFFFF_FFFF_FFFF_FFFF;
            },
        );
        assert_eq!(out.stop_reason, TraceStop::MemoryFault, "cross-page store");
        let off = (heap_end - 4 - BASE) as usize;
        assert_eq!(
            &interp.image.memory.data[off..off + 4],
            &[0u8; 4],
            "no partial write on fault"
        );
        let _ = &mut interp;
        // Fetch from RW (non-executable) heap faults at the target pc.
        let cell = std::cell::Cell::new(0u64);
        let (out, _) = run_words(
            vec![0xD61F_0000], // br x0
            &|it: &mut Interpreter| {
                let p = it.image.host_malloc(64);
                cell.set(p);
                it.x[0] = p;
            },
        );
        assert_eq!(out.stop_reason, TraceStop::MemoryFault, "NX fetch");
        assert!(
            out.error
                .unwrap()
                .to_string()
                .contains(&format!("{:x}", cell.get())),
            "fault pc is the heap target"
        );
    }

    #[test]
    fn thread_stack_guard_faults_interpreter_cycle21() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        let words = vec![synth::ldst_unsigned(3, 0, 0, 0, 1), synth::ret()]; // str x1,[x0]
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&words), "synth").expect("synth");
        let entry = macho.entry_point();
        let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let mut interp = Interpreter::new(image, entry, None);
        let out = interp.image.host_malloc(8);
        assert_eq!(interp.image.pthread_create(out, 0, entry, 0), 0);
        let h = interp.image.memory.read_u64(out).expect("handle");
        let top = interp.image.thread_info(h).expect("thread").stack_top;
        let bottom = top - (1 << 20);
        assert_eq!(
            interp.image.memory.prot_at(bottom - 1),
            0,
            "guard page below stack"
        );
        interp.x[0] = bottom - 8;
        interp.x[1] = 0xAA;
        let outcome = interp.run_trace(1000);
        assert_eq!(
            outcome.stop_reason,
            TraceStop::MemoryFault,
            "guard store faults"
        );
    }

    #[test]
    fn atomic_alignment_and_clear_on_attempt_cycle21() {
        use crate::arm64::synth;
        use crate::macho::MachO;
        fn run_words(
            w: Vec<u32>,
            preset: &dyn Fn(&mut Interpreter),
        ) -> (TraceOutcome, Interpreter) {
            let macho =
                MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth");
            let entry = macho.entry_point();
            let image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
            let mut interp = Interpreter::new(image, entry, None);
            preset(&mut interp);
            let out = interp.run_trace(1000);
            (out, interp)
        }
        let ldar_word = |rn: u32, rt: u32| -> u32 {
            (3 << 30)
                | (0x08 << 24)
                | (1 << 23)
                | (1 << 22)
                | (31 << 16)
                | (31 << 10)
                | (rn << 5)
                | rt
        };
        let ldxp_word = |rt: u32, rt2: u32, rn: u32| -> u32 {
            (3 << 30)
                | (0x08 << 24)
                | (1 << 22)
                | (1 << 21)
                | (31 << 16)
                | (rt2 << 10)
                | (rn << 5)
                | rt
        };
        let stxp_word = |rs: u32, rt: u32, rt2: u32, rn: u32| -> u32 {
            (3 << 30) | (0x08 << 24) | (1 << 21) | (rs << 16) | (rt2 << 10) | (rn << 5) | rt
        };
        // Misaligned LDXR faults.
        let (out, _) = run_words(
            vec![ldxr_word_i(3, 0, 1), synth::ret()],
            &|it: &mut Interpreter| {
                let c = it.image.host_malloc(64);
                it.x[1] = c + 4;
            },
        );
        assert_eq!(out.stop_reason, TraceStop::MemoryFault, "misaligned ldxr");
        // Misaligned LDAR and CAS fault.
        let (out, _) = run_words(
            vec![ldar_word(1, 0), synth::ret()],
            &|it: &mut Interpreter| {
                let c = it.image.host_malloc(64);
                it.x[1] = c + 4;
            },
        );
        assert_eq!(out.stop_reason, TraceStop::MemoryFault, "misaligned ldar");
        let (out, _) = run_words(
            vec![cas_word_i(3, 1, 2, 3), synth::ret()],
            &|it: &mut Interpreter| {
                let c = it.image.host_malloc(64);
                it.x[3] = c + 4;
            },
        );
        assert_eq!(out.stop_reason, TraceStop::MemoryFault, "misaligned cas");
        // Failed STXR clears the reservation (DDI0487 B2.12.1):
        // second STXR to the originally reserved address also fails.
        let (out, interp) = run_words(
            vec![
                ldxr_word_i(3, 0, 1),
                stxr_word_i(3, 2, 3, 4),
                stxr_word_i(3, 5, 3, 1),
                synth::ret(),
            ],
            &|it: &mut Interpreter| {
                let c = it.image.host_malloc(4096);
                it.x[1] = c;
                it.x[4] = c + 0x1000;
                it.x[3] = 0xBEEF;
            },
        );
        assert_ne!(
            out.stop_reason,
            TraceStop::UnsupportedInstruction,
            "sequence completes"
        );
        assert_eq!(
            interp.x[2] & 0xFFFF_FFFF,
            1,
            "first stxr fails (wrong granule)"
        );
        assert_eq!(
            interp.x[5] & 0xFFFF_FFFF,
            1,
            "second stxr fails (cleared on attempt)"
        );
        // Misaligned STXR with covering reservation faults;
        // without reservation it fails quietly with status 1.
        let (out, _) = run_words(
            vec![ldxr_word_i(3, 0, 1), stxr_word_i(3, 2, 3, 4), synth::ret()],
            &|it: &mut Interpreter| {
                let c = it.image.host_malloc(4096);
                it.x[1] = c;
                it.x[4] = c + 4;
                it.x[3] = 1;
            },
        );
        assert_eq!(
            out.stop_reason,
            TraceStop::MemoryFault,
            "misaligned stxr with pass"
        );
        let (_out, interp) = run_words(
            vec![stxr_word_i(3, 2, 3, 4), synth::ret()],
            &|it: &mut Interpreter| {
                let c = it.image.host_malloc(4096);
                it.x[4] = c + 4;
                it.x[3] = 1;
            },
        );
        // No fault at the STXR itself: status 1 was written (the
        // trailing RET-to-0 stops the trace afterwards regardless).
        assert_eq!(interp.x[2] & 0xFFFF_FFFF, 1, "status 1, no alignment fault");
        // Pair straddling the granule boundary fails (range not
        // covered), memory unchanged. (A 16-aligned pair can never
        // straddle a 128-byte granule, so range-cover failure is
        // unreachable for aligned pairs; the in-granule pair here
        // must succeed.)
        let (out, interp) = run_words(
            vec![ldxp_word(0, 6, 1), stxp_word(2, 3, 7, 1), synth::ret()],
            &|it: &mut Interpreter| {
                let c = it.image.host_malloc(4096);
                let g = c & !0x7Fu64;
                it.x[1] = g + 112;
                it.x[3] = 0xAAAA;
                it.x[7] = 0xBBBB;
            },
        );
        assert_ne!(
            out.stop_reason,
            TraceStop::UnsupportedInstruction,
            "in-granule pair sequence completes"
        );
        assert_eq!(interp.x[2] & 0xFFFF_FFFF, 0, "in-granule stxp succeeds");
        assert_eq!(
            interp
                .image
                .memory
                .read_u64(interp.x[1])
                .expect("pair slot"),
            0xAAAA,
            "stxp stored first element"
        );
    }

    #[test]
    fn interpreter_vm_allocate_abi_cycle21_1() {
        // Guest-level ABI through a real trampoline dispatch:
        // _vm_allocate(task, addr*, size VALUE, flags).
        use crate::arm64::synth;
        use crate::loader::guest_memory::{PROT_R, PROT_W, PROT_X, SIM_TASK_TOKEN};
        use crate::macho::MachO;
        let w = vec![synth::ret()];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let entry = macho.entry_point();
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let cell = image.host_malloc(16);
        image.memory.write_u64(cell, 0).expect("hint cell");
        let tramp = image.test_install_trampoline("_vm_allocate");
        let mut interp = Interpreter::new(image, entry, None);
        let run_once = |interp: &mut Interpreter, task: u64, size: u64, flags: u64, out: u64| {
            interp.pc = tramp;
            interp.x[30] = 0;
            interp.x[0] = task;
            interp.x[1] = out;
            interp.x[2] = size;
            interp.x[3] = flags;
            let _ = interp.run_trace(100);
            interp.x[0]
        };
        let rc = run_once(&mut interp, SIM_TASK_TOKEN, 0x1800, 1, cell);
        assert_eq!(rc, 0, "KERN_SUCCESS");
        let va = interp.image.memory.read_u64(cell).expect("addr out");
        assert_ne!(va, 0);
        assert_eq!(
            interp.image.memory.prot_at(va) & (PROT_R | PROT_W | PROT_X),
            PROT_R | PROT_W | PROT_X,
            "vm_allocate default protection RWX"
        );
        assert_eq!(
            run_once(&mut interp, 77, 0x1000, 1, cell),
            16,
            "KERN_INVALID_TASK"
        );
        assert_eq!(
            run_once(&mut interp, SIM_TASK_TOKEN, 0, 1, cell),
            4,
            "KERN_INVALID_ARGUMENT"
        );
        // Readable-but-not-writable out-pointer (RX code page at
        // `entry`): rejected BEFORE allocating, no leak (next good
        // allocation lands one 16KiB guest page after `va`).
        assert_eq!(
            run_once(&mut interp, SIM_TASK_TOKEN, 0x1000, 1, entry),
            1,
            "RX out-pointer -> KERN_INVALID_ADDRESS"
        );
        assert_eq!(
            run_once(&mut interp, SIM_TASK_TOKEN, 0x1000, 1, cell),
            0,
            "good alloc after rejected out-pointer"
        );
        assert_eq!(
            interp.image.memory.read_u64(cell).expect("addr out 2"),
            va + 0x4000,
            "no leaked mapping from the rejected vm_allocate"
        );
    }

    #[test]
    fn interpreter_dynamic_exec_perm_cycle21_1() {
        // Fetch follows the current bitmap X state: mprotect to RX
        // makes the mmap'd page executable; removing X faults.
        use crate::arm64::synth;
        use crate::loader::guest_memory::{PROT_R, PROT_W, PROT_X};
        use crate::macho::MachO;
        let w = vec![synth::ret()];
        let macho =
            MachO::parse(crate::translator::bench::synth_macho(&w), "synth").expect("synth macho");
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");
        let va = image
            .memory
            .guest_mmap(0, 0x1000, PROT_R | PROT_W, 0x1000, -1)
            .expect("mmap RW");
        let prog: Vec<u8> = [
            synth::movz(true, 7, 0, 0),
            synth::add_sub_imm(true, false, false, 1, false, 0, 0),
            synth::ret(),
        ]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
        image.memory.write_bytes(va, &prog).expect("write prog");
        assert_eq!(
            image.memory.mprotect_range(va, 0x1000, PROT_R | PROT_X),
            Ok(())
        );
        let mut interp = Interpreter::new(image, va, None);
        let _ = interp.run_trace(1000);
        assert_eq!(interp.x[0], 8, "dynamic RX page executed");
        assert_eq!(
            interp
                .image
                .memory
                .mprotect_range(va, 0x1000, PROT_R | PROT_W),
            Ok(())
        );
        interp.pc = va;
        interp.x[0] = 0;
        let out = interp.run_trace(1000);
        assert_eq!(
            out.stop_reason,
            TraceStop::MemoryFault,
            "fetch from non-X page faults"
        );
    }

    /// Runs one synthetic unwind scenario in the interpreter.
    /// Returns (final x0, exc ptr, marker cells in offset order
    /// [clean_ttype, clean_x19, clean_exc, seq, handler_ttype, handler_exc]).
    fn interp_unwind_run(spec: &crate::loader::unwind::synthetic::Spec) -> (u64, u64, [u64; 6]) {
        use crate::loader::unwind::synthetic::{
            F_THROW, M_CLEAN_EXC, M_CLEAN_TTYPE, M_CLEAN_X19, M_HANDLER_EXC, M_HANDLER_TTYPE,
            M_SEQ, build,
        };
        let (image, sc) = build(spec);
        let exc = sc.exc;
        let marker = sc.marker;
        let mut interp = Interpreter::new(image, F_THROW, None);
        interp.x = sc.initial.gpr;
        interp.sp = sc.initial.sp;
        let out = interp.run_trace(10000);
        // Clean end for these fixtures is `ret` to the sentinel
        // lr=0, which the interpreter reports as a fetch fault at
        // pc 0 (existing convention for main-return in run_trace).
        assert_eq!(
            out.stop_reason,
            TraceStop::MemoryFault,
            "clean ret-to-sentinel end"
        );
        let err = out.error.expect("fault error");
        assert!(
            format!("{err}").contains("memory fault at pc 0x0"),
            "fault must be the pc==0 sentinel fetch, got {err}"
        );
        let rd = |off: usize| {
            interp
                .image
                .memory
                .read_u64(marker + off as u64)
                .expect("marker cell")
        };
        (
            interp.x[0],
            exc,
            [
                rd(M_CLEAN_TTYPE),
                rd(M_CLEAN_X19),
                rd(M_CLEAN_EXC),
                rd(M_SEQ),
                rd(M_HANDLER_TTYPE),
                rd(M_HANDLER_EXC),
            ],
        )
    }

    #[test]
    fn interpreter_unwind_cleanup_then_catchall_cycle22() {
        use crate::loader::unwind::synthetic::{MARKER_RETVAL, Spec, X19_SENTINEL};
        let (x0, exc, m) = interp_unwind_run(&Spec::default());
        assert_eq!(x0, MARKER_RETVAL, "handler pad ran and returned 42");
        assert_eq!(m[0], 0, "cleanup pad saw ttype 0");
        assert_eq!(m[1], X19_SENTINEL, "x19 restored by CFI into cleanup pad");
        assert_eq!(m[2], exc, "cleanup pad saw the exception object");
        assert_eq!(m[3], 2, "cleanup ran before handler (sequence counter)");
        assert_eq!(m[4], 1, "handler saw catch-all ttype 1");
        assert_eq!(m[5], exc, "handler saw the exception object");
    }

    #[test]
    fn interpreter_unwind_native_typed_match_cycle22() {
        use crate::loader::unwind::synthetic::{HandlerAction, MARKER_RETVAL, Spec};
        let spec = Spec {
            native: true,
            handler: HandlerAction::TypedName("i"),
            ..Spec::default()
        };
        let (x0, _exc, m) = interp_unwind_run(&spec);
        assert_eq!(x0, MARKER_RETVAL);
        assert_eq!(m[4], 1, "typed handler ttype index");
        assert_eq!(m[3], 2, "cleanup before typed handler");
    }

    #[test]
    fn interpreter_unwind_typed_mismatch_returns_end_of_stack_cycle22() {
        use crate::loader::unwind::synthetic::{HandlerAction, Spec};
        let spec = Spec {
            native: true,
            handler: HandlerAction::TypedName("c"),
            ..Spec::default()
        };
        let (x0, _exc, m) = interp_unwind_run(&spec);
        assert_eq!(
            x0, 0xE05,
            "RaiseException returned URC_END_OF_STACK to thrower"
        );
        assert_eq!(m[3], 0, "no cleanup/handler pad ran when search exhausts");
        assert_eq!(m[4], 0, "handler pad never ran");
    }
}
