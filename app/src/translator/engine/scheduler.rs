//! Cooperative guest-thread scheduling for the dynamic engine.
//!
//! Extracted from engine.rs in the Cycle-15 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns engine context snapshots (ThreadCtx storage in the
//! parent module: GuestState + callback stack + UI launch
//! state), fresh-thread start at the loader-registered start
//! routine, deterministic rotation via the loader registry,
//! and deadlock signalling. Quantum expiry arrives through
//! the dispatcher budget gate (EXIT_BUDGET); blocking switches
//! ride the loader pending_block / resume-code handoff. The
//! interpreter mirror is cpu::scheduler.

use super::{
    DynEngine, EngineOutcome, GUEST_CALLBACK_SENTINEL, GuestState, THREAD_EXIT_MARKER,
    THREAD_SLICE_INSTRS, ThreadCtx,
};

impl DynEngine {
    /// Save the live CPU/callback context into the current
    /// thread's slot (swap semantics with load below).
    fn save_ctx(&mut self, state: &GuestState) {
        // Exclusive-monitor policy (Cycle 18): a guest-thread
        // switch clears reservations (implementation-defined
        // spurious-failure allowance in DDI0487; also covers
        // cross-thread interfering stores deterministically
        // under cooperative scheduling).
        let mut saved = state.clone();
        saved.excl_reservation = 0;
        let ctx = ThreadCtx {
            state: saved,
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
        state.excl_reservation = 0;
        // Cycle 21: refresh bitmap pointer (fresh states start at 0;
        // saved states already carry it, harmless to rewrite).
        state.perm_base = self.ctx.image.memory.perm.as_ptr() as u64;
        state.perm_pages = self.ctx.image.memory.perm.len() as u64;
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
    pub(super) fn switch_to_next(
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
}
