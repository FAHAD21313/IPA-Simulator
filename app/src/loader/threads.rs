//! Guest threading subsystem of the loader.
//!
//! Extracted from loader.rs in the Cycle-15 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns the process-level threading truth shared by both execution
//! backends: the guest thread registry (GuestThreadInfo,
//! handles, rotation), per-thread errno cells, dyld TLS block
//! keying by (descriptor, handle), and the mutex / condition
//! variable / join / dispatch-semaphore / Mach-semaphore state
//! machines with their blocking outcomes (BlockKey /
//! BlockOutcome). CPU snapshots stay backend-owned (engine
//! ThreadCtx, interpreter InterpCtx); backends suspend and
//! resume threads through pending_block / resume codes here.
//!
//! Scheduling is deterministic cooperative rotation (main thread
//! first, then creation order) on a single host thread, so
//! guest threads never execute simultaneously; that is what
//! keeps the Decoded::Barrier nop lowering sound.

use super::LoadedImage;
use std::collections::BTreeMap;

/// Owned state of the guest threading subsystem (Cycle 17
/// ownership pass): the registry, per-thread errno/TLS,
/// synchronisation state machines and scheduler handoff fields
/// that previously lived flat on `LoadedImage`. CPU snapshots
/// stay backend-owned; this component is the single
/// process-level threading truth the backends schedule over.
#[derive(Debug)]
pub(super) struct ThreadState {
    pub(super) errno_cells: BTreeMap<u64, u64>,
    pub(super) tlv_storage: BTreeMap<(u64, u64), u64>,
    pub(super) threads: BTreeMap<u64, GuestThreadInfo>,
    pub(super) thread_order: Vec<u64>,
    pub(super) current_thread: u64,
    pub(super) pending_block: Option<BlockKey>,
    pub(super) mutexes: BTreeMap<u64, MutexState>,
    pub(super) mutexattr_kinds: BTreeMap<u64, u32>,
    pub(super) attr_detach: BTreeMap<u64, u64>,
    pub(super) main_pthread: Option<u64>,
    pub(super) next_thread_id: u64,
    pub(super) thread_names: BTreeMap<u64, String>,
    pub(super) tlv_destructors: Vec<(u64, u64, u64, u64)>,
    pub(super) next_thread_stack_top: u64,
    pub(super) semaphores: BTreeMap<u32, i64>,
    pub(super) dispatch_semaphores: BTreeMap<u64, i64>,
    pub(super) main_blocked_on: Option<BlockKey>,
    pub(super) main_relock_mutex: Option<u64>,
    pub(super) main_timed: bool,
    pub(super) main_join_retval_out: Option<u64>,
    pub(super) resume_codes: BTreeMap<u64, u64>,
    pub(super) pending_exit: Option<u64>,
    pub(super) next_semaphore: u32,
    pub(super) tlv_fast_thunk: u64,
}

impl ThreadState {
    pub(super) fn new(next_thread_stack_top: u64) -> Self {
        ThreadState {
            errno_cells: BTreeMap::new(),
            tlv_storage: BTreeMap::new(),
            threads: BTreeMap::new(),
            thread_order: Vec::new(),
            current_thread: 0,
            pending_block: None,
            mutexes: BTreeMap::new(),
            mutexattr_kinds: BTreeMap::new(),
            attr_detach: BTreeMap::new(),
            main_pthread: None,
            next_thread_id: 2,
            thread_names: BTreeMap::new(),
            tlv_destructors: Vec::new(),
            next_thread_stack_top,
            semaphores: BTreeMap::new(),
            dispatch_semaphores: BTreeMap::new(),
            main_blocked_on: None,
            main_relock_mutex: None,
            main_timed: false,
            main_join_retval_out: None,
            resume_codes: BTreeMap::new(),
            pending_exit: None,
            next_semaphore: 1,
            tlv_fast_thunk: 0,
        }
    }
}

/// Synchronization object a guest thread can be blocked on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKey {
    Mutex(u64),
    Cond(u64),
    DispatchSemaphore(u64),
    Join(u64),
}

/// Outcome of a modelled blocking primitive call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockOutcome {
    /// Completed immediately with this modelled return code.
    Done(u64),
    /// Caller (backend) must suspend the current guest thread;
    /// `pending_block` + thread registry already updated.
    Blocked,
}

/// Typed outcome of a modelled synchronisation call (Cycle 17):
/// `Blocked` is explicit, so backends never infer suspension
/// from a magic return code. Suspension itself still rides the
/// loader `pending_block` state consumed by each backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Completed immediately with this modelled return code.
    Completed(u64),
    /// Caller (backend) must suspend the current guest thread.
    Blocked,
}

/// Per-guest-thread modelled state (shared process memory and
/// code are global; CPU snapshots live in the backends).
#[derive(Debug, Clone)]
pub struct GuestThreadInfo {
    pub start_routine: u64,
    pub arg: u64,
    pub stack_top: u64,
    pub exited: bool,
    pub exit_code: u64,
    pub blocked_on: Option<BlockKey>,
    /// Mutex to reacquire when a cond_wait wakeup fires.
    pub relock_mutex: Option<u64>,
    /// True when blocked via a timed wait (cond timedwait).
    pub timed: bool,
    pub joinable: bool,
    /// `pthread_join` retval_out slot while blocked on Join.
    pub join_retval_out: Option<u64>,
    /// Modelled mach thread id (pthread_threadid_np).
    pub thread_id: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MutexState {
    owner: Option<u64>,
    depth: u32,
    kind: u32,
}

/// Handle of the modelled main guest thread.
pub const MAIN_THREAD: u64 = 0;

impl LoadedImage {
    /// `__error()`: Darwin errno accessor; returns the address
    /// of the current guest thread's modelled errno cell
    /// (allocated once per thread, zero-initialised).
    pub fn errno_ptr(&mut self) -> u64 {
        let me = self.threading.current_thread;
        if let Some(&cell) = self.threading.errno_cells.get(&me) {
            return cell;
        }
        let cell = self.alloc(8, 8).unwrap_or(0);
        self.threading.errno_cells.insert(me, cell);
        cell
    }

    /// Set the current guest thread's errno cell (Darwin shims).
    pub fn set_errno(&mut self, code: u64) {
        let cell = self.errno_ptr();
        if cell != 0 {
            let _ = self.memory.write_u64(cell, code);
        }
    }

    /// Handle of the guest thread currently executing.
    #[allow(dead_code)] // exercised by tests; backends track their own handle
    pub fn current_thread(&self) -> u64 {
        self.threading.current_thread
    }

    /// Backend context-switch hook: identity of the guest
    /// thread whose CPU state is now loaded.
    pub fn set_current_thread(&mut self, handle: u64) {
        self.threading.current_thread = handle;
    }

    /// Allocate a fresh guest stack (1 MiB modelled, top
    /// pointer aligned to 16 bytes for AAPCS64) carved downward
    /// from below the main thread's 64 MiB reserve under
    /// `stack_top`, staying inside [stack_floor, stack_top).
    /// Cycle 21: each allocation unit includes a 4 KiB guard page
    /// BELOW the stack ([base-4096, base) permission-cleared), so
    /// stack overflow faults instead of corrupting the next
    /// region/thread stack; the main stack's bottom guard is
    /// cleared in the load-time bitmap (see loader.rs).
    pub fn thread_stack_alloc(&mut self) -> Option<u64> {
        const STACK_SIZE: u64 = 1 << 20;
        let top = self.threading.next_thread_stack_top & !0xF;
        let base = top.checked_sub(STACK_SIZE)?;
        let guard_lo = base.checked_sub(crate::loader::guest_memory::GUEST_PAGE)?;
        if guard_lo < self.memory.stack_limit() {
            return None;
        }
        self.memory.set_range_prot(
            guard_lo,
            base,
            crate::loader::guest_memory::PROT_R
                | crate::loader::guest_memory::PROT_W
                | crate::loader::guest_memory::PROT_X
                | crate::loader::guest_memory::PROT_MAPPED,
            false,
        );
        self.memory.clear_range_max(guard_lo, base);
        self.threading.next_thread_stack_top = guard_lo;
        Some(top)
    }

    /// `pthread_create(out, attr, start, arg)`: register a new
    /// guest thread (handle token + fresh stack) for backend
    /// scheduling; the start routine is NOT run here. Returns
    /// 0 on success, ENOMEM (12) / EINVAL (22) on failure.
    pub fn pthread_create(&mut self, out: u64, attr: u64, start: u64, arg: u64) -> u64 {
        if start == 0 {
            return 22;
        }
        let Some(handle) = self.token_object("pthread_t", 16) else {
            return 12;
        };
        let Some(stack_top) = self.thread_stack_alloc() else {
            return 12;
        };
        let joinable = self.threading.attr_detach.get(&attr).copied().unwrap_or(0) == 0;
        let thread_id = self.threading.next_thread_id;
        self.threading.next_thread_id += 1;
        self.threading.threads.insert(
            handle,
            GuestThreadInfo {
                start_routine: start,
                arg,
                stack_top,
                exited: false,
                exit_code: 0,
                blocked_on: None,
                relock_mutex: None,
                timed: false,
                joinable,
                join_retval_out: None,
                thread_id,
            },
        );
        self.threading.thread_order.push(handle);
        if out != 0 {
            self.memory.write_u64(out, handle).ok();
        }
        0
    }

    /// Snapshot of a spawned thread's registry entry.
    pub fn thread_info(&self, handle: u64) -> Option<GuestThreadInfo> {
        self.threading.threads.get(&handle).cloned()
    }

    /// `pthread_self()`: modelled thread handle (token object
    /// for main, the registered handle for spawned threads).
    pub fn pthread_self(&mut self) -> u64 {
        if self.threading.current_thread == MAIN_THREAD {
            if self.threading.main_pthread.is_none() {
                self.threading.main_pthread = self.token_object("pthread_t", 16);
            }
            self.threading.main_pthread.unwrap_or(0)
        } else {
            self.threading.current_thread
        }
    }

    /// `pthread_threadid_np(thread)`: modelled mach thread id
    /// (0 = current thread; main = 1, spawned assigned in
    /// creation order). Unknown handles yield 0.
    pub fn pthread_threadid_np(&mut self, thread: u64) -> u64 {
        if thread == 0 {
            if self.threading.current_thread == MAIN_THREAD {
                1
            } else {
                self.threading
                    .threads
                    .get(&self.threading.current_thread)
                    .map(|t| t.thread_id)
                    .unwrap_or(0)
            }
        } else if Some(thread) == self.threading.main_pthread {
            1
        } else {
            self.threading
                .threads
                .get(&thread)
                .map(|t| t.thread_id)
                .unwrap_or(0)
        }
    }

    /// `pthread_setname_np(thread, name)`: record the modelled
    /// thread name (16-char truncation is guest-visible only
    /// via getname, modelled alongside).
    pub fn pthread_setname_np(&mut self, thread: u64, name_ptr: u64) -> u64 {
        let handle = if thread == 0 {
            self.threading.current_thread
        } else {
            thread
        };
        if let Some(name) = self.memory.read_cstring(name_ptr) {
            self.threading.thread_names.insert(handle, name);
        }
        0
    }

    /// `pthread_getname_np(thread, buf, len)`: copy the
    /// modelled name (NUL-terminated, truncated to len-1).
    pub fn pthread_getname_np(&mut self, thread: u64, buf: u64, len: u64) -> u64 {
        let handle = if thread == 0 {
            self.threading.current_thread
        } else {
            thread
        };
        let name = self
            .threading
            .thread_names
            .get(&handle)
            .cloned()
            .unwrap_or_default();
        if buf != 0 && len > 0 {
            let bytes = name.as_bytes();
            let n = (bytes.len()).min((len - 1) as usize);
            self.memory.write_bytes(buf, &bytes[..n]).ok();
            self.memory.write_bytes(buf + n as u64, &[0]).ok();
        }
        0
    }

    /// `pthread_detach(thread)`: mark joinable=false.
    pub fn pthread_detach(&mut self, thread: u64) -> u64 {
        match self.threading.threads.get_mut(&thread) {
            Some(info) => {
                info.joinable = false;
                0
            }
            None => 22,
        }
    }

    fn rotation(&self) -> Vec<u64> {
        let mut order = vec![MAIN_THREAD];
        order.extend_from_slice(&self.threading.thread_order);
        order
    }

    fn blocked_on(&self, handle: u64) -> Option<BlockKey> {
        if handle == MAIN_THREAD {
            self.threading.main_blocked_on
        } else {
            self.threading
                .threads
                .get(&handle)
                .and_then(|t| t.blocked_on)
        }
    }

    fn set_blocked(&mut self, handle: u64, key: BlockKey, relock: Option<u64>, timed: bool) {
        if handle == MAIN_THREAD {
            self.threading.main_blocked_on = Some(key);
            self.threading.main_relock_mutex = relock;
            self.threading.main_timed = timed;
        } else if let Some(info) = self.threading.threads.get_mut(&handle) {
            info.blocked_on = Some(key);
            info.relock_mutex = relock;
            info.timed = timed;
        }
        self.threading.pending_block = Some(key);
    }

    fn clear_blocked(&mut self, handle: u64) {
        if handle == MAIN_THREAD {
            self.threading.main_blocked_on = None;
            self.threading.main_relock_mutex = None;
            self.threading.main_timed = false;
        } else if let Some(info) = self.threading.threads.get_mut(&handle) {
            info.blocked_on = None;
            info.relock_mutex = None;
            info.timed = false;
        }
    }

    /// Record guest thread termination (start-routine return
    /// or `pthread_exit`): mark exited, store the exit code,
    /// and wake any thread blocked in `pthread_join` on it
    /// (writing the exit code to joiners' retval_out slots).
    pub fn thread_exit_current(&mut self, code: u64) {
        let me = self.threading.current_thread;
        self.threading.pending_exit = Some(code);
        if me != MAIN_THREAD
            && let Some(info) = self.threading.threads.get_mut(&me)
        {
            info.exited = true;
            info.exit_code = code;
            info.blocked_on = None;
        }
        let key = BlockKey::Join(me);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                let out = if h == MAIN_THREAD {
                    self.threading.main_join_retval_out
                } else {
                    self.threading
                        .threads
                        .get(&h)
                        .and_then(|t| t.join_retval_out)
                };
                if let Some(out) = out
                    && out != 0
                {
                    self.memory.write_u64(out, code).ok();
                }
                self.clear_blocked(h);
                self.threading.resume_codes.insert(h, 0);
            }
        }
    }

    /// Backend consumes the pending-exit request set by
    /// `pthread_exit` / start-routine return handling.
    pub fn take_pending_exit(&mut self) -> Option<u64> {
        self.threading.pending_exit.take()
    }

    /// Take a pending block request recorded by a blocking
    /// modelled call (backend suspends the current thread).
    pub fn take_pending_block(&mut self) -> Option<BlockKey> {
        self.threading.pending_block.take()
    }

    /// Resume code to materialise as x0 when a previously
    /// blocked thread is switched back in (0 = acquired/woken,
    /// 110 = timed out).
    pub fn take_resume_code(&mut self, handle: u64) -> Option<u64> {
        self.threading.resume_codes.remove(&handle)
    }

    /// Deterministic next runnable thread in rotation order
    /// (main first, then creation order), searching strictly
    /// after `after` and wrapping. Returns `after` itself when
    /// it is the only runnable thread.
    pub fn thread_next_runnable(&self, after: u64) -> Option<u64> {
        let order = self.rotation();
        let start = order.iter().position(|&h| h == after).unwrap_or(0);
        for k in 1..=order.len() {
            let h = order[(start + k) % order.len()];
            if self.thread_runnable(h) {
                return Some(h);
            }
        }
        None
    }

    fn thread_runnable(&self, handle: u64) -> bool {
        if handle == MAIN_THREAD {
            self.threading.main_blocked_on.is_none()
        } else {
            self.threading
                .threads
                .get(&handle)
                .is_some_and(|t| !t.exited && t.blocked_on.is_none())
        }
    }

    /// Whether any guest thread other than `except` is runnable.
    pub fn thread_any_runnable_excluding(&self, except: u64) -> bool {
        self.rotation()
            .iter()
            .any(|&h| h != except && self.thread_runnable(h))
    }

    /// Whether the given thread is currently blocked.
    #[allow(dead_code)] // exercised by tests; scheduler uses blocked_on
    pub fn thread_is_blocked(&self, handle: u64) -> bool {
        self.blocked_on(handle).is_some()
    }

    /// Wake the lowest-rotation waiter blocked on `key`,
    /// transferring mutex ownership for Mutex keys. Returns
    /// true when a waiter was woken.
    fn wake_one(&mut self, key: BlockKey) -> bool {
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                match key {
                    BlockKey::Mutex(addr) => {
                        let st = self.threading.mutexes.entry(addr).or_insert(MutexState {
                            owner: None,
                            depth: 0,
                            kind: 0,
                        });
                        st.owner = Some(h);
                        st.depth = 1;
                        self.clear_blocked(h);
                        self.threading.resume_codes.insert(h, 0);
                        return true;
                    }
                    _ => {
                        self.clear_blocked(h);
                        self.threading.resume_codes.insert(h, 0);
                        return true;
                    }
                }
            }
        }
        false
    }

    /// `pthread_mutex_init(mutex, attr)`: register modelled
    /// mutex state (kind from mutexattr_settype, default NORMAL).
    pub fn mutex_init(&mut self, mutex: u64, attr: u64) -> u64 {
        if mutex == 0 {
            return 22;
        }
        let kind = self
            .threading
            .mutexattr_kinds
            .get(&attr)
            .copied()
            .unwrap_or(0);
        self.threading.mutexes.insert(
            mutex,
            MutexState {
                owner: None,
                depth: 0,
                kind,
            },
        );
        0
    }

    /// `pthread_mutexattr_settype(attr, kind)`: remember kind.
    pub fn mutexattr_settype(&mut self, attr: u64, kind: u32) -> u64 {
        self.threading.mutexattr_kinds.insert(attr, kind);
        0
    }

    /// `pthread_mutex_lock`: acquire, or block (backend
    /// suspends via pending_block). NORMAL relock by owner
    /// blocks (self-deadlock, detected by backend); RECURSIVE
    /// (kind 2) relocks with depth++.
    pub fn mutex_lock(&mut self, mutex: u64) -> BlockOutcome {
        let me = self.threading.current_thread;
        let st = self.threading.mutexes.entry(mutex).or_insert(MutexState {
            owner: None,
            depth: 0,
            kind: 0,
        });
        match st.owner {
            None => {
                st.owner = Some(me);
                st.depth = 1;
                BlockOutcome::Done(0)
            }
            Some(owner) if owner == me && st.kind == 2 => {
                st.depth = st.depth.saturating_add(1);
                BlockOutcome::Done(0)
            }
            _ => {
                let key = BlockKey::Mutex(mutex);
                self.set_blocked(me, key, None, false);
                BlockOutcome::Blocked
            }
        }
    }

    /// `pthread_mutex_trylock`: 0 acquired, EBUSY (16) if held.
    pub fn mutex_trylock(&mut self, mutex: u64) -> u64 {
        let me = self.threading.current_thread;
        let st = self.threading.mutexes.entry(mutex).or_insert(MutexState {
            owner: None,
            depth: 0,
            kind: 0,
        });
        match st.owner {
            None => {
                st.owner = Some(me);
                st.depth = 1;
                0
            }
            Some(owner) if owner == me && st.kind == 2 => {
                st.depth = st.depth.saturating_add(1);
                0
            }
            _ => 16,
        }
    }

    /// `pthread_mutex_unlock`: release; wakes one waiter via
    /// ownership transfer. EPERM (1) when not the owner.
    pub fn mutex_unlock(&mut self, mutex: u64) -> u64 {
        let me = self.threading.current_thread;
        let Some(st) = self.threading.mutexes.get_mut(&mutex) else {
            return 1;
        };
        if st.owner != Some(me) {
            return 1;
        }
        st.depth = st.depth.saturating_sub(1);
        if st.depth > 0 {
            return 0;
        }
        st.owner = None;
        self.wake_one(BlockKey::Mutex(mutex));
        0
    }

    /// `pthread_mutex_destroy`: drop modelled state (16=EBUSY
    /// when still locked, mirroring libpthread).
    pub fn mutex_destroy(&mut self, mutex: u64) -> u64 {
        match self.threading.mutexes.get(&mutex) {
            Some(st) if st.owner.is_some() => 16,
            _ => {
                self.threading.mutexes.remove(&mutex);
                0
            }
        }
    }

    fn mutex_release_for_cond(&mut self, mutex: u64, me: u64) -> bool {
        let Some(st) = self.threading.mutexes.get_mut(&mutex) else {
            return false;
        };
        if st.owner != Some(me) {
            return false;
        }
        st.depth = 0;
        st.owner = None;
        true
    }

    fn cond_wake_waiter(&mut self, handle: u64) -> bool {
        // Reacquire the waiter's mutex (transfer on success);
        // on contention the waiter stays blocked on the mutex.
        let relock = if handle == MAIN_THREAD {
            self.threading.main_relock_mutex
        } else {
            self.threading
                .threads
                .get(&handle)
                .and_then(|t| t.relock_mutex)
        };
        if let Some(mutex) = relock {
            let free = {
                let st = self.threading.mutexes.entry(mutex).or_insert(MutexState {
                    owner: None,
                    depth: 0,
                    kind: 0,
                });
                if st.owner.is_none() {
                    st.owner = Some(handle);
                    st.depth = 1;
                    true
                } else {
                    false
                }
            };
            if free {
                self.clear_blocked(handle);
                self.threading.resume_codes.insert(handle, 0);
                return true;
            }
            if handle == MAIN_THREAD {
                self.threading.main_blocked_on = Some(BlockKey::Mutex(mutex));
            } else if let Some(info) = self.threading.threads.get_mut(&handle) {
                info.blocked_on = Some(BlockKey::Mutex(mutex));
                info.relock_mutex = None;
            }
            return false;
        }
        self.clear_blocked(handle);
        self.threading.resume_codes.insert(handle, 0);
        true
    }

    /// `pthread_cond_wait(cond, mutex)`: release mutex (waking
    /// its waiters), block on cond; signal transfers mutex
    /// ownership back before wakeup completes.
    pub fn cond_wait(&mut self, cond: u64, mutex: u64) -> BlockOutcome {
        self.cond_wait_common(cond, mutex, false)
    }

    /// `pthread_cond_timedwait`: like cond_wait, but returns
    /// ETIMEDOUT (110) immediately when no other thread is
    /// runnable to signal (modelled finite-timeout expiry).
    pub fn cond_timedwait(&mut self, cond: u64, mutex: u64) -> BlockOutcome {
        self.cond_wait_common(cond, mutex, true)
    }

    fn cond_wait_common(&mut self, cond: u64, mutex: u64, timed: bool) -> BlockOutcome {
        let me = self.threading.current_thread;
        if !self.mutex_release_for_cond(mutex, me) {
            return BlockOutcome::Done(1); // EPERM: mutex not owned
        }
        self.wake_one(BlockKey::Mutex(mutex));
        if timed && !self.thread_any_runnable_excluding(me) {
            // Nothing can signal: reacquire and time out.
            let st = self.threading.mutexes.entry(mutex).or_insert(MutexState {
                owner: None,
                depth: 0,
                kind: 0,
            });
            if st.owner.is_none() {
                st.owner = Some(me);
                st.depth = 1;
            }
            return BlockOutcome::Done(110);
        }
        let key = BlockKey::Cond(cond);
        self.set_blocked(me, key, Some(mutex), timed);
        BlockOutcome::Blocked
    }

    /// `pthread_cond_signal`: wake the lowest-rotation waiter.
    pub fn cond_signal(&mut self, cond: u64) -> u64 {
        let key = BlockKey::Cond(cond);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                self.cond_wake_waiter(h);
                break;
            }
        }
        0
    }

    /// `pthread_cond_broadcast`: wake all cond waiters.
    pub fn cond_broadcast(&mut self, cond: u64) -> u64 {
        let key = BlockKey::Cond(cond);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                self.cond_wake_waiter(h);
            }
        }
        0
    }

    /// Expire one timed waiter (backend deadlock rescue):
    /// reacquires its mutex when free and queues ETIMEDOUT.
    /// Returns true when a waiter was expired.
    pub fn expire_timed_waiter(&mut self) -> bool {
        for h in self.rotation() {
            let timed = if h == MAIN_THREAD {
                self.threading.main_timed
            } else {
                self.threading.threads.get(&h).is_some_and(|t| t.timed)
            };
            if !timed || self.blocked_on(h).is_none() {
                continue;
            }
            // Same relock path as a signal wake, but the resume
            // code is ETIMEDOUT instead of 0.
            let relock = if h == MAIN_THREAD {
                self.threading.main_relock_mutex
            } else {
                self.threading.threads.get(&h).and_then(|t| t.relock_mutex)
            };
            if let Some(mutex) = relock {
                let st = self.threading.mutexes.entry(mutex).or_insert(MutexState {
                    owner: None,
                    depth: 0,
                    kind: 0,
                });
                if st.owner.is_none() {
                    st.owner = Some(h);
                    st.depth = 1;
                    self.clear_blocked(h);
                    self.threading.resume_codes.insert(h, 110);
                    return true;
                }
                continue;
            }
            self.clear_blocked(h);
            self.threading.resume_codes.insert(h, 110);
            return true;
        }
        false
    }

    /// `pthread_join(thread, retval_out)`: Done(0) with the
    /// exit code written when exited; Done(ESRCH=3) unknown,
    /// Done(EINVAL=22) detached; otherwise Blocked.
    pub fn pthread_join(&mut self, thread: u64, retval_out: u64) -> BlockOutcome {
        let Some(info) = self.threading.threads.get(&thread) else {
            return BlockOutcome::Done(3);
        };
        if !info.joinable {
            return BlockOutcome::Done(22);
        }
        if info.exited {
            let code = info.exit_code;
            if retval_out != 0 {
                self.memory.write_u64(retval_out, code).ok();
            }
            return BlockOutcome::Done(0);
        }
        let me = self.threading.current_thread;
        if me == MAIN_THREAD {
            self.threading.main_join_retval_out = Some(retval_out);
        } else if let Some(w) = self.threading.threads.get_mut(&me) {
            w.join_retval_out = Some(retval_out);
        }
        let key = BlockKey::Join(thread);
        self.set_blocked(me, key, None, false);
        BlockOutcome::Blocked
    }

    /// `pthread_attr_init(attr)`: zero the modelled attr opaque
    /// storage (56 bytes on Darwin) at the guest-provided pointer.
    pub fn pthread_attr_init(&mut self, attr: u64) -> u64 {
        if attr != 0 {
            self.memory.write_bytes(attr, &[0u8; 56]).ok();
        }
        0
    }

    /// `__tlv_bootstrap(descriptor)`: dyld TLS bootstrap. Allocate
    /// the TLS storage block (zeroed 64 bytes in this
    /// single-threaded model), store it in the descriptor's data
    /// field (+16), replace the thunk (+0) with the modelled fast
    /// thunk, and return the block. Repeated calls (via either the
    /// original thunk or the fast thunk) return the same block.
    pub fn tlv_bootstrap(&mut self, descriptor: u64) -> Option<u64> {
        let me = self.threading.current_thread;
        let existed = self.threading.tlv_storage.contains_key(&(descriptor, me));
        let block = self.tlv_block_for(descriptor)?;
        if me == MAIN_THREAD && !existed {
            self.memory.write_u64(descriptor + 16, block).ok()?;
        }
        if self.threading.tlv_fast_thunk != 0 {
            self.memory
                .write_u64(descriptor, self.threading.tlv_fast_thunk)
                .ok()?;
        }
        Some(block)
    }

    /// Per-thread TLS block for `descriptor`, lazily allocated
    /// (zeroed) on first access by this thread - dyld
    /// `instantiateVariable` semantics (template copy +
    /// initializer are guest-side in this model: guest std
    /// lazy-init writes block contents itself).
    pub fn tlv_block_for(&mut self, descriptor: u64) -> Option<u64> {
        let me = self.threading.current_thread;
        if let Some(&block) = self.threading.tlv_storage.get(&(descriptor, me)) {
            return Some(block);
        }
        let block = self.alloc(64, 8)?;
        self.threading.tlv_storage.insert((descriptor, me), block);
        Some(block)
    }

    /// `__tlv_atexit(dtor, arg, descriptor)`: register a TLS
    /// destructor for the current thread's block; returns 0.
    /// Destructors are invoked by the backends at thread exit
    /// (pending mechanism; registration alone is faithful for
    /// threads that never exit in the modelled run).
    pub fn tlv_atexit(&mut self, dtor: u64, arg: u64, descriptor: u64) -> u64 {
        self.threading
            .tlv_destructors
            .push((dtor, arg, descriptor, self.threading.current_thread));
        0
    }

    /// Modelled TLS fast thunk installed by `tlv_bootstrap`:
    /// returns the current thread's storage block for the
    /// descriptor, lazily allocating it on first access.
    pub fn tlv_fast_thunk(&mut self, descriptor: u64) -> u64 {
        self.tlv_block_for(descriptor).unwrap_or(0)
    }

    /// Mach `semaphore_create(task, out, policy, value)`: allocate a
    /// port id with the given initial count, store it at `out`,
    /// return KERN_SUCCESS (0).
    pub fn semaphore_create(&mut self, out: u64, value: u64) -> u64 {
        let id = self.threading.next_semaphore;
        self.threading.next_semaphore = self.threading.next_semaphore.wrapping_add(1).max(1);
        self.threading.semaphores.insert(id, value as i64);
        if out != 0 {
            self.memory.write_bytes(out, &id.to_le_bytes()).ok();
        }
        0
    }

    /// `semaphore_signal`: increment the count.
    pub fn semaphore_signal(&mut self, sem: u64) -> u64 {
        if let Some(c) = self.threading.semaphores.get_mut(&(sem as u32)) {
            *c += 1;
        }
        0
    }

    /// `semaphore_signal_all`: wake every waiter (count bump in the
    /// single-threaded model, where waits never block).
    pub fn semaphore_signal_all(&mut self, sem: u64) -> u64 {
        if let Some(c) = self.threading.semaphores.get_mut(&(sem as u32)) {
            *c += 1024;
        }
        0
    }

    /// `semaphore_wait`: decrement when positive; in the
    /// single-threaded model a zero count returns success without
    /// blocking (no other guest thread exists to signal, the same
    /// documented deviation as the pthread mutex no-ops).
    pub fn semaphore_wait(&mut self, sem: u64) -> u64 {
        if let Some(c) = self.threading.semaphores.get_mut(&(sem as u32))
            && *c > 0
        {
            *c -= 1;
        }
        0
    }

    /// `dispatch_semaphore_create(value)`: GCD semaphore with
    /// the given initial count (may be negative).
    pub fn dispatch_semaphore_create(&mut self, value: i64) -> u64 {
        let Some(object) = self.token_object("dispatch_semaphore", 32) else {
            return 0;
        };
        self.threading.dispatch_semaphores.insert(object, value);
        object
    }

    /// `dispatch_semaphore_signal`: hand the token to a blocked
    /// waiter when one exists (count unchanged, returns 1);
    /// otherwise increment the count (returns 0), per GCD.
    pub fn dispatch_semaphore_signal(&mut self, sem: u64) -> u64 {
        let key = BlockKey::DispatchSemaphore(sem);
        for h in self.rotation() {
            if self.blocked_on(h) == Some(key) {
                self.clear_blocked(h);
                self.threading.resume_codes.insert(h, 0);
                return 1;
            }
        }
        if let Some(c) = self.threading.dispatch_semaphores.get_mut(&sem) {
            *c += 1;
        }
        0
    }

    /// `dispatch_semaphore_wait(sem, timeout)`: decrement and
    /// return 0 when positive. Timeout 0 (DISPATCH_TIME_NOW) or
    /// a finite timeout with no other runnable thread returns
    /// 1 (timed out) immediately; otherwise blocks (backend
    /// suspends via pending_block). DISPATCH_TIME_FOREVER is
    /// u64::MAX.
    pub fn dispatch_semaphore_wait2(&mut self, sem: u64, timeout: u64) -> BlockOutcome {
        let me = self.threading.current_thread;
        let count = self.threading.dispatch_semaphores.entry(sem).or_insert(0);
        if *count > 0 {
            *count -= 1;
            return BlockOutcome::Done(0);
        }
        if timeout == 0 {
            return BlockOutcome::Done(1);
        }
        let finite = timeout != u64::MAX;
        if finite && !self.thread_any_runnable_excluding(me) {
            return BlockOutcome::Done(1);
        }
        let key = BlockKey::DispatchSemaphore(sem);
        self.set_blocked(me, key, None, finite);
        BlockOutcome::Blocked
    }

    /// `pthread_attr_setdetachstate(attr, state)`: remember the
    /// detach state for later `pthread_create` calls.
    pub fn pthread_attr_setdetachstate(&mut self, attr: u64, state: u64) -> u64 {
        self.threading.attr_detach.insert(attr, state);
        0
    }

    /// Stored detach state for an attr object (0 = joinable).
    pub fn pthread_attr_getdetachstate_value(&self, attr: u64) -> u64 {
        self.threading.attr_detach.get(&attr).copied().unwrap_or(0)
    }

    /// `semaphore_destroy`: drop the semaphore.
    pub fn semaphore_destroy(&mut self, sem: u64) -> u64 {
        self.threading.semaphores.remove(&(sem as u32));
        0
    }

    /// Whether `symbol` belongs to the shared modelled
    /// synchronisation cluster dispatched through
    /// `modelled_sync_call` by both backends.
    pub fn is_modelled_sync_symbol(symbol: &str) -> bool {
        matches!(
            symbol,
            "_pthread_attr_init"
                | "_pthread_threadid_np"
                | "_pthread_setname_np"
                | "_pthread_getname_np"
                | "_semaphore_create"
                | "_semaphore_signal"
                | "_semaphore_signal_all"
                | "_semaphore_wait"
                | "_semaphore_destroy"
                | "_dispatch_semaphore_create"
                | "_dispatch_semaphore_signal"
                | "_dispatch_semaphore_wait"
                | "_pthread_mutex_init"
                | "_pthread_cond_init"
                | "_pthread_mutexattr_init"
                | "_pthread_rwlock_init"
                | "_pthread_rwlockattr_init"
                | "_pthread_rwlock_rdlock"
                | "_pthread_rwlock_wrlock"
                | "_pthread_rwlock_unlock"
                | "_pthread_rwlock_tryrdlock"
                | "_pthread_rwlock_trywrlock"
                | "_pthread_rwlock_destroy"
                | "_pthread_rwlockattr_destroy"
                | "_pthread_rwlockattr_setkind_np"
                | "_pthread_mutex_lock"
                | "_pthread_mutex_unlock"
                | "_pthread_mutex_trylock"
                | "_pthread_mutex_destroy"
                | "_pthread_mutexattr_settype"
                | "_pthread_mutexattr_destroy"
                | "_pthread_cond_destroy"
                | "_pthread_cond_signal"
                | "_pthread_cond_broadcast"
                | "_pthread_cond_wait"
                | "_pthread_cond_timedwait"
                | "_pthread_join"
                | "_pthread_self"
                | "_pthread_equal"
                | "_pthread_detach"
        )
    }

    /// Shared modelled semantics for the synchronisation import
    /// cluster (Cycle 16, debt D1): one implementation used by
    /// both backends so dispatch cannot diverge. `args` are guest
    /// x0..x3. Returns None outside the cluster. Blocking
    /// primitives return `SyncOutcome::Blocked` explicitly;
    /// each backend performs the actual suspension from loader
    /// pending_block state (interpreter post-call check,
    /// engine scheduler).
    /// Deliberately excluded (backend-specific control flow or
    /// known divergence): _pthread_create, _pthread_exit,
    /// _pthread_attr_setdetachstate and
    /// _pthread_attr_getdetachstate (the interpreter currently
    /// no-ops these while the engine stores the value;
    /// convergence is a behavioural change for a later cycle,
    /// see module-inventory debt D1).
    pub fn modelled_sync_call(&mut self, symbol: &str, args: [u64; 4]) -> Option<SyncOutcome> {
        let (a, b, c, d) = (args[0], args[1], args[2], args[3]);
        let done = |o: BlockOutcome| match o {
            BlockOutcome::Done(code) => SyncOutcome::Completed(code),
            BlockOutcome::Blocked => SyncOutcome::Blocked,
        };
        Some(match symbol {
            "_pthread_attr_init" => SyncOutcome::Completed(self.pthread_attr_init(a)),
            "_pthread_threadid_np" => SyncOutcome::Completed(self.pthread_threadid_np(a)),
            "_pthread_setname_np" => SyncOutcome::Completed(self.pthread_setname_np(a, b)),
            "_pthread_getname_np" => SyncOutcome::Completed(self.pthread_getname_np(a, b, c)),
            "_semaphore_create" => SyncOutcome::Completed(self.semaphore_create(b, d)),
            "_semaphore_signal" => SyncOutcome::Completed(self.semaphore_signal(a)),
            "_semaphore_signal_all" => SyncOutcome::Completed(self.semaphore_signal_all(a)),
            "_semaphore_wait" => SyncOutcome::Completed(self.semaphore_wait(a)),
            "_semaphore_destroy" => SyncOutcome::Completed(self.semaphore_destroy(a)),
            "_dispatch_semaphore_create" => {
                SyncOutcome::Completed(self.dispatch_semaphore_create(a as i64))
            }
            "_dispatch_semaphore_signal" => {
                SyncOutcome::Completed(self.dispatch_semaphore_signal(a))
            }
            "_dispatch_semaphore_wait" => done(self.dispatch_semaphore_wait2(a, b)),
            "_pthread_mutex_init" => SyncOutcome::Completed(self.mutex_init(a, b)),
            "_pthread_cond_init" => {
                self.mem_set(a, 0, 64);
                SyncOutcome::Completed(0)
            }
            "_pthread_mutexattr_init" => {
                self.mem_set(a, 0, 8);
                SyncOutcome::Completed(0)
            }
            "_pthread_rwlock_init" => {
                self.mem_set(a, 0, 72);
                SyncOutcome::Completed(0)
            }
            "_pthread_rwlockattr_init" => {
                self.mem_set(a, 0, 24);
                SyncOutcome::Completed(0)
            }
            "_pthread_rwlock_rdlock"
            | "_pthread_rwlock_wrlock"
            | "_pthread_rwlock_unlock"
            | "_pthread_rwlock_tryrdlock"
            | "_pthread_rwlock_trywrlock"
            | "_pthread_rwlock_destroy"
            | "_pthread_rwlockattr_destroy"
            | "_pthread_rwlockattr_setkind_np" => SyncOutcome::Completed(0),
            "_pthread_mutex_lock" => done(self.mutex_lock(a)),
            "_pthread_mutex_unlock" => SyncOutcome::Completed(self.mutex_unlock(a)),
            "_pthread_mutex_trylock" => SyncOutcome::Completed(self.mutex_trylock(a)),
            "_pthread_mutex_destroy" => SyncOutcome::Completed(self.mutex_destroy(a)),
            "_pthread_mutexattr_settype" => {
                SyncOutcome::Completed(self.mutexattr_settype(a, b as u32))
            }
            "_pthread_mutexattr_destroy" | "_pthread_cond_destroy" => SyncOutcome::Completed(0),
            "_pthread_cond_signal" => SyncOutcome::Completed(self.cond_signal(a)),
            "_pthread_cond_broadcast" => SyncOutcome::Completed(self.cond_broadcast(a)),
            "_pthread_cond_wait" => done(self.cond_wait(a, b)),
            "_pthread_cond_timedwait" => done(self.cond_timedwait(a, b)),
            "_pthread_join" => done(self.pthread_join(a, b)),
            "_pthread_self" => SyncOutcome::Completed(self.pthread_self()),
            "_pthread_equal" => SyncOutcome::Completed(u64::from(a == b)),
            "_pthread_detach" => SyncOutcome::Completed(self.pthread_detach(a)),
            _ => return None,
        })
    }
}
