//! Cooperative guest-thread scheduling for the reference
//! interpreter.
//!
//! Extracted from `cpu.rs` in the Cycle-15 architectural
//! refactoring (behaviour-preserving move; see
//! `docs/decisions/ADR-0007-module-decomposition.md`).
//!
//! Owns interpreter context snapshots (`InterpCtx` storage in
//! the parent module), fresh-thread start (`start_routine` with
//! `x0 = arg` and a `FrameCompletion::ThreadExit` sentinel
//! frame), deterministic rotation via the loader registry, and
//! deadlock signalling. The quantum itself is enforced in
//! `run_trace` (executed-instruction delta); blocking switches
//! ride the loader's `pending_block` / resume-code handoff.
//! The engine mirror is `translator::engine::scheduler`.

use super::{AppError, FrameCompletion, HostCallFrame, InterpCtx, Interpreter};

impl Interpreter {
    /// Save the live CPU context into the current thread's slot.
    fn save_ctx(&mut self) {
        let ctx = InterpCtx {
            x: self.x,
            vec_regs: self.vec_regs,
            sp: self.sp,
            pc: self.pc,
            n: self.n,
            z: self.z,
            c: self.c,
            v: self.v,
            host_frames: std::mem::take(&mut self.host_frames),
            // Switch clears exclusive reservations (Cycle-18
            // monitor policy; mirrors engine save_ctx).
            excl_reservation: None,
            // FP state is per-thread (Cycle 20): snapshot it.
            fpcr: self.fpcr,
            fpsr: self.fpsr,
        };
        self.thread_ctxs.insert(self.current_handle, ctx);
    }

    /// Load a thread context (fresh spawned threads start at
    /// their start routine with a ThreadExit sentinel frame).
    fn load_ctx(&mut self, handle: u64) {
        self.current_handle = handle;
        self.image.set_current_thread(handle);
        if let Some(ctx) = self.thread_ctxs.remove(&handle) {
            self.x = ctx.x;
            self.vec_regs = ctx.vec_regs;
            self.sp = ctx.sp;
            self.pc = ctx.pc;
            self.n = ctx.n;
            self.z = ctx.z;
            self.c = ctx.c;
            self.v = ctx.v;
            self.host_frames = ctx.host_frames;
            self.excl_reservation = ctx.excl_reservation;
            self.fpcr = ctx.fpcr;
            self.fpsr = ctx.fpsr;
        } else {
            let info = self.image.thread_info(handle);
            self.x = [0; 31];
            self.vec_regs = [0; 32];
            self.n = false;
            self.z = false;
            self.c = false;
            self.v = false;
            self.fpcr = 0;
            self.fpsr = 0;
            self.sp = info.as_ref().map(|t| t.stack_top).unwrap_or(0);
            self.pc = info.as_ref().map(|t| t.start_routine).unwrap_or(0);
            self.x[0] = info.map(|t| t.arg).unwrap_or(0);
            self.x[30] = 0;
            self.host_frames = vec![HostCallFrame {
                saved_x: [0; 31],
                saved_sp: 0,
                saved_n: false,
                saved_z: false,
                saved_c: false,
                saved_v: false,
                saved_pc: 0,
                sentinel: 0,
                completion: FrameCompletion::ThreadExit,
            }];
        }
        self.excl_reservation = None;
        if let Some(code) = self.image.take_resume_code(handle) {
            self.x[0] = code;
        }
    }

    /// Switch to the next runnable thread (deterministic
    /// rotation). Expires one timed waiter on deadlock path.
    pub(super) fn switch_to_next(&mut self, save_current: bool) -> Result<u64, AppError> {
        let cur = self.current_handle;
        if save_current {
            self.save_ctx();
        }
        if let Some(next) = self.image.thread_next_runnable(cur) {
            self.load_ctx(next);
            return Ok(self.pc);
        }
        if self.image.expire_timed_waiter()
            && let Some(next) = self.image.thread_next_runnable(cur)
        {
            self.load_ctx(next);
            return Ok(self.pc);
        }
        Err(AppError::execution(format!(
            "guest deadlock: no runnable thread (current {cur:#x} blocked/exited)"
        )))
    }
}
