# Semantic defect & deviation register (recorded Cycle 17)

Known modelling deviations and defects in the clean-room Darwin
compatibility layer, recorded separately from structural refactoring
(directive §24: explicit implemented/verified/experimental/planned/
unsupported distinctions). None of these were introduced or changed by
Cycles 15–17 refactoring; each entry states current behaviour, the
correct/documented semantics, risk, and the fix direction. Fixing any
of them is a *behavioural* change requiring its own cycle + endpoint
re-validation — do not fold into structural commits.

## SD-1: pthread read-write locks are no-ops

- **Where:** `modelled_sync_call` (`loader/threads.rs`): the
  `_pthread_rwlock_*` group (rdlock/wrlock/unlock/tryrdlock/
  trywrlock/destroy/attr_destroy/setkind_np) returns
  `Completed(0)` unconditionally; `_pthread_rwlock_init` /
  `_pthread_rwlockattr_init` only zero guest storage.
- **Correct semantics:** reader/writer mutual exclusion with
  writer-preference-free blocking (Darwin `pthread_rwlock`).
- **Risk:** guest code relying on rwlock exclusion can observe
  data races (in the cooperative model: lost wakeups / wrong
  ordering) instead of blocking.
- **Fix direction:** model rwlock state in `ThreadState`
  (readers count + writer owner), block via the existing
  `BlockKey`/pending-block machinery; add loader-level tests.

## SD-2: timed waits expire immediately when nothing else can run

- **Where:** `cond_wait_common(timed=true)` returns ETIMEDOUT (110)
  immediately when no other thread is runnable; the deadlock-rescue
  path `expire_timed_waiter` does the same when no thread is runnable.
  `dispatch_semaphore_wait2` returns Done(1) (timed out) immediately
  for finite timeouts when no other thread is runnable; timeout 0
  (DISPATCH_TIME_NOW) is correctly immediate.
- **Correct semantics:** the wait should park until the deadline
  (virtual clock) or a signal, whichever first.
- **Risk:** busy-loop/spin divergence in guests using timed waits as
  timers; also a suspect contributor to async Ready/Pending
  divergence on the tokio init path (Cycle-14 endpoint investigation,
  parked with the refactoring cycles).
- **Fix direction:** park timed waiters against the virtual media
  clock; wake on deadline computed from modelled time, not on
  "no runnable thread" heuristics.

## SD-3: TLS limitations

- **Where:** `loader/threads.rs` (`tlv_bootstrap`, `tlv_block_for`,
  `tlv_atexit`).
- **Deviations:**
  1. TLS destructors registered via `__tlv_atexit` are **recorded but
     never invoked** at thread exit (pending mechanism; faithful only
     for threads that never exit during a run).
  2. Per-thread TLS blocks are a fixed zeroed 64-byte allocation;
     dyld template copy + initializer are assumed guest-side (correct
     for Rust std lazy-init, which writes contents itself; wrong for
     C++ thread_local with initializers/destructors).
- **Risk:** guest `thread_local` C++ objects with nontrivial
  initialization/destruction misbehave silently.
- **Fix direction:** invoke registered destructors at thread exit
  through the backend callback sentinel; size blocks from the dyld
  descriptor template when available.

## SD-4: pthread attribute detach-state divergence between backends

- **Where:** interpreter `run_trace` arms vs engine `handle_import`.
- **Behaviour:** `_pthread_attr_setdetachstate` — interpreter returns
  `Some(0)` and discards the value; engine calls
  `pthread_attr_setdetachstate` which stores it. `_pthread_attr_getdetachstate`
  — interpreter always writes 0 (joinable default); engine writes the
  stored value via `pthread_attr_getdetachstate_value`.
- **Correct semantics:** store on set, return stored state on get
  (engine behaviour). The interpreter arm is the defective one.
- **Risk:** detached-state-sensitive guest code diverges between
  backends (parity hazard).
- **Fix direction (behavioural cycle):** route both symbols through
  the loader helpers in the interpreter too (one-line arm changes),
  then re-validate endpoint parity.

## SD-5: Mach semaphore waits never block

- **Where:** `semaphore_wait` (`loader/threads.rs`): a zero count
  returns success (0) without blocking; documented historical
  single-threaded deviation. `semaphore_signal_all` bumps the count
  by 1024 instead of waking waiters.
- **Risk:** guest code using Mach semaphores for cross-thread
  synchronisation can spin or proceed without the signal.
- **Fix direction:** block on `BlockKey` like dispatch semaphores
  (registry now supports it).

## SD-6: memory barriers lower to nop (cooperative-only soundness)

- **Where:** `Decoded::Barrier` (DMB/DSB/ISB) in `translator.rs`.
- **Status:** sound **only** because guest threads execute
  cooperatively on one host thread (Cycle 14+ scheduler). Must be
  revisited before any true-parallel guest execution (directive §16);
  retained as an explicit limitation, not a silent assumption.

## SD-7: `__Unwind_RaiseException` unmodelled

- **Where:** both backends (excluded from the implemented-symbol
  table; native fails loudly at pc `0x100b9399c`, interpreter faults
  attempting it). This is the current execution endpoint (guest tokio
  panic path). Modelling unwind is a major subsystem (exception
  frames, personality routines, landing pads) — tracked as the
  post-refactoring roadmap item, not a defect to paper over.
