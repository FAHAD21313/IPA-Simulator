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

- **Where:** `Decoded::Barrier` (DMB/DSB/ISB) in `translator.rs`
  (interpreter mirrors with raw-word nops in `cpu.rs`).
- **Status (precise model statement, Cycle 21):** all guest threads
  execute cooperatively on a single host thread with deterministic
  quantum rotation (Cycle 14+). There is exactly one observer of
  guest memory at any instant, execution order equals program order
  across slices, and no guest access can be observed reordered
  relative to a barrier by another guest thread — the other threads
  are frozen while the current slice runs. DMB/DSB/ISB as nops are
  therefore sound for the current execution model, including the
  acquire/release flavours of exclusives/LDAR/STLR/CAS (whose
  ordering effects are likewise unobservable with a single active
  observer). **Required before any true-parallel guest execution:**
  real barrier semantics (fences ordering guest accesses across
  host threads), a global exclusives monitor shared across cores
  (DDI0487 B2.12.2), and re-audit of every `nop` barrier hint and
  the CLREX/monitor clearing points. Retained as an explicit
  limitation, not a silent assumption.

## SD-7: `__Unwind_RaiseException` unmodelled

- **Where:** both backends (excluded from the implemented-symbol
  table; native fails loudly at pc `0x100b9399c`, interpreter faults
  attempting it). This is the current execution endpoint (guest tokio
  panic path). Modelling unwind is a major subsystem (exception
  frames, personality routines, landing pads) — tracked as the
  post-refactoring roadmap item, not a defect to paper over.

## Recorded by the Cycle-18 independent review (not fixed in Cycle 18)

The following were confirmed by source review at `cfc5537` and are
recorded here for subsequent targeted cycles, per instructions. No
behaviour was changed for any of them in Cycle 18.

## SD-8: ETIMEDOUT value and `strerror_r` table use Linux numbering

- **Where:** `loader/threads.rs` (`cond_wait_common` returns
  `BlockOutcome::Done(110)`; `expire_timed_waiter` queues resume
  code 110); `loader.rs::strerror_r` table.
- **Defect:** Darwin `ETIMEDOUT` is **60**, not Linux 110. The
  `strerror_r` table likewise mixes Linux numbering/texts (e.g.
  errnum 11 documented as "Resource temporarily unavailable" —
  Linux EAGAIN; Darwin 11 is EDEADLK, Darwin EAGAIN is 35) and has
  no Darwin ETIMEDOUT (60) entry.
- **Risk:** guest code comparing against `ETIMEDOUT` (60) sees a
  wrong code; `strerror` text mismatches for several errnos.
- **Fix direction:** switch timed-wait outcomes to 60 and rebuild the
  table from Darwin `sys/syscall.h` errno values + texts; audit
  other returned errno constants for Linux/Darwin mixing.

## SD-9: pthread detach-state constants use Linux values

- **Where:** `loader/threads.rs::pthread_create` derives
  `joinable = attr_detach.get(attr).unwrap_or(0) == 0`;
  `pthread_attr_setdetachstate` stores the raw guest value.
- **Defect:** Darwin `PTHREAD_CREATE_JOINABLE` is **1** and
  `PTHREAD_CREATE_DETACHED` is **2** (Linux: 0/1). A Darwin guest
  passing JOINABLE (1) through a modelled attr is misread as
  detached; the modelled default (absent attr) conflates the two
  conventions.
- **Fix direction:** store/interpret values in Darwin constants
  (joinable iff == 1, detached iff == 2, invalid otherwise ->
  EINVAL from setdetachstate), together with SD-4/SD-10.

## SD-10: `pthread_attr_getdetachstate` writes u64 instead of int

- **Where:** interpreter arm writes `write_u64(regs[1], 0)`;
  engine arm writes `write_u64(b, value)`.
- **Defect:** Darwin signature is `int pthread_attr_getdetachstate(
  const pthread_attr_t *, int *)` — a 4-byte write. Writing 8 bytes
  corrupts the adjacent guest field.
- **Fix direction:** write 4 bytes (u32) in both backends as part of
  the SD-4/SD-9 behavioural fix.

## SD-11: guest sleep suspends the entire host execution thread

- **Where:** `loader/darwin.rs::guest_sleep_ns` calls host
  `std::thread::sleep`.
- **Defect:** `_nanosleep`/`usleep`-style guest sleeps block the
  single host thread running both backends, freezing all guest
  threads and the host window pump instead of descheduling only
  the sleeping guest thread.
- **Fix direction:** model sleep as a timed block on the virtual
  clock (wake at deadline via the scheduler), never host-sleep.

## SD-12: once-initialization marked complete before callbacks finish

- **Where:** engine `_pthread_once` (translator/engine.rs) sets
  `__state = 1` and records `once_done` before jumping to the init
  routine; engine `_dispatch_once_f` writes the `~0` token before
  the jump (comment admits "mark the token before the jump");
  interpreter `_pthread_once` likewise writes `__state = 1` before
  jumping (its `dispatch_once_f` correctly completes via
  `FrameCompletion::DispatchOnceToken` after the callback).
- **Defect:** a re-entrant once-call from inside the init routine
  (or a second thread racing initialization) observes "done"
  prematurely. Correct semantics: state stays "in progress" until
  the init routine returns, then becomes done.
- **Fix direction:** two-phase state (in-progress while callback
  runs; done at completion frame), mirroring the interpreter's
  dispatch_once completion path, in both backends.

## SD-13: HFA struct returns assumed to be sret (CGRect/UIEdgeInsets)

- **Where:** modelled `objc_msg_send` returns for `frame`/`bounds`
  (and similar geometry selectors) write through the x8 sret
  pointer.
- **Defect:** per AAPCS64, homogeneous floating-point aggregates
  (HFA) of up to 4 members — including `CGRect` (4 doubles) and
  `UIEdgeInsets` (4 doubles) — are returned in FP registers
  v0–v3, **not** via sret. Only non-HFA composites use x8.
  Guests reading v0–v3 see zeros; guests expecting sret writes for
  HFA types read uninitialized stack.
- **Fix direction:** classify modelled return types; deliver HFA
  results in v0..v3 (and scalar FP in v0), reserve sret for
  non-HFA composites. Audit all frame/bounds/insets accessors.

## SD-14: fixed 64-byte TLS blocks; process-global pending Swift metadata

- **Where:** `loader/threads.rs::tlv_block_for` allocates a fixed
  64-byte zeroed block per (descriptor, thread) regardless of the
  dyld template size; `SwiftState.pending_access`
  (`loader/swift_meta.rs`) is a single process-global queue.
- **Defect:** TLS variables larger than 64 bytes overflow into
  adjacent modelled allocations. Pending metadata-access
  completions are not keyed by guest thread, so concurrent
  threads can consume each other's completions.
- **Fix direction:** size TLS blocks from the descriptor template
  (`__thread_data` size); key pending metadata completions by
  thread handle.

## SD-15: guest heap is fixed-size and `free` is a no-op (RESOLVED in Cycle 21)

- **Was:** bump-only allocation, frees leaked, 16 MiB shared heap.
- **Now:** reusable free-list guest allocator (`loader/guest_heap.rs`)
  over a dedicated 12 MiB arena sub-region (internal runtime objects
  keep the separate 4 MiB bump region - separation is structural):
  first-fit with splitting and two-sided coalescing, header-tracked
  sizes, 16-byte alignment, overflow-checked calloc, realloc
  shrink-in-place/grow-by-move with failure preservation. Capacity
  policy is explicit: fixed arena, exhaustion returns NULL (no span
  growth - growth would stale cached host pointers; see
  `docs/architecture/memory-baseline.md`).
- **Residual:** exact Darwin malloc size-class/address-reuse
  patterns are not reproduced (and not guaranteed by Darwin either);
  foreign/double frees are ignored rather than diagnosed.
- **Capacity policy (Cycle 21.1, explicit):** SD-15 is resolved for
  reuse, NOT for general growth. All guest-visible capacities are
  fixed at load and documented here so exhaustion is never a
  surprise: guest malloc arena 12 MiB (upper part of the 16 MiB
  heap window), internal runtime bump 4 MiB (lower part; exhaustion
  surfaces as NULL from `host_malloc` / `None` to internal callers),
  guest mmap/vm VA window 64 MiB (`[stack_floor, stack_limit)`),
  stack reserve 256 MiB (main stack 64 MiB region + thread stacks
  carved above `stack_limit`). The backing span is one
  capacity-exact Vec; there is no backing-allocator redesign in
  Cycle 21.1 and post-freeze growth remains a loud panic by
  construction (see `memory-baseline.md`). Exhaustion policy by
  API: guest `malloc`/`calloc`/`realloc` -> NULL; `mmap` -> ENOMEM;
  `vm_allocate` -> KERN_NO_SPACE; internal runtime allocations ->
  NULL/`None`.

## SD-16: native memory-protection enforcement is unvalidated (RESOLVED in Cycle 21)

- **Was:** interpreter enforced RO ranges post-freeze; translated
  native accesses were bounds-checked only, so RO writes silently
  succeeded in the engine.
- **Now:** one per-page permission bitmap (4 KiB guest pages,
  R/W/X) built at load (segment initprot, DATA_CONST read-only
  post-relocation, heap/stack RW, island RX, gaps unmapped) and
  enforced equivalently in both backends: interpreter fetch (X),
  loads (R), stores (W) over full footprints; engine inline
  bitmap checks in every ld/st/pair/exclusive lowering (CAS needs
  R|W), fetch gated by the CURRENT bitmap X state since Cycle 21.1
  (previously the load-time `exec_ranges` list; that list remains
  only as a no-bitmap fallback, plus `dladdr` reporting). Bitmap
  bytes also carry a mapped-state bit (PROT_NONE mappings stay
  reserved) and a parallel max-protection vector is consulted by
  Mach `vm_protect` (Cycle 21.1). Fault-injection tests per
  backend cover RO store, unmapped-gap load, cross-page partial
  write suppression, and NX fetch with exact fault PCs.
- **Residual:** legacy translator mode remains unchecked by
  design (documented test-harness contract, `mem_len` gate);
  literal loads are unimplemented (loud) in both backends.
  Self-modifying code: translated stores dirty-check BOTH touched
  pages and host-path writes/X-removal flush via `code_dirty`
  (Cycle 21.1), but a store followed by a forward intra-block
  branch to already-translated instructions in the SAME block
  still executes the stale translation until block exit (bounded
  by one block; documented at the label-0 check in
  `translator.rs`).

## SD-24: Darwin mmap/vm_allocate modelled-window limitations (documented Cycle 21.1 review)

- **Window confinement:** guest `mmap`/`vm_allocate` operate only
  inside the 64 MiB VA window `[stack_floor, stack_limit)`.
  MAP_FIXED or hints outside it fail ENOMEM/KERN_INVALID_ADDRESS
  (real Darwin maps anywhere in the task address space);
  unhinted allocations first-fit inside the window.
- **Flags:** MAP_SHARED/MAP_PRIVATE both accepted for anonymous
  mappings with no shared/COW distinction (fresh zero-fill);
  MAP_HASSEMAPHORE/MAP_SYNC/MAP_NORESERVE accepted but no-ops;
  unknown bits (MAP_32BIT etc.) are EINVAL. `offset` ignored;
  `fd` ignored under MAP_ANON, otherwise file-backed is loud
  ENODEV (no file-backed mappings at all yet).
- **Hints:** rounded down to the guest page (16 KiB); a non-FIXED
  hint at an occupied address falls back to first-fit anywhere
  (no near-hint placement guarantee).
- **vm_allocate defaults:** fresh entries get modelled RWX
  current+max. `vm_protect` follows XNU `vm_map_protect` first-pass
  semantics for CS-enforced user maps (prot must fit the current
  maximum in both modes; set_maximum can lower but never raise a
  maximum) - the code-signing-exempt exec-bit adjustment XNU
  applies to exempt/internal maps is not modelled. POSIX
  `mprotect` enforces the same subset rule and returns EACCES on
  violation (BSD `kern_mprotect` source is not in the local
  corpus; the Mach-layer rule is corpus-verified in
  `vm_map_protect`, the errno follows kern_mprotect's mapping).
- **Out-pointers:** `vm_allocate`'s `addr*` is validated readable
  AND writable before any allocation (failed writeback rolls the
  allocation back), so a bad out-pointer never leaks a mapping.

## SD-25: unwinder mechanism scope (Cycle 22 validated; limitations enumerated)

Supported (all regression-tested with synthetic fixtures in both
backends, plus a real-binary index test):
- `.eh_frame` parsing: CIE `z` augmentations (P/L/R), CIE_pointer
  in both Mach-O (positive backward distance) and DWARF signed
  forms, DW_EH_PE abs/uleb/udata/sdata 2/4/8 + pcrel/textrel/
  datarel/funcrel applications. Aligned (0x50) encoding
  unsupported.
- CFI execution: the opcode subset in `exec_cfi` (advance/set_loc,
  offset/extended/sleb forms, restore/restore_extended, undefined/
  same_value/register, remember/restore_state, def_cfa*,
  expression/val_expression for rules, val_offset forms,
  AARCH64_negate_ra_state tracked) and the DWARF-expression subset
  in `eval_expression` (constants, deref sizes 1/2/4/8, stack ops,
  arithmetic/comparisons/branches, register/breg/regx, CFA).
  DW_OP_fbreg and any unimplemented CFI opcode fail the step
  loudly (FatalAbort path), never guess.
- Two-phase protocol: search phase records the handler frame SP
  in `private_2`; cleanup phase installs cleanup/handler landing
  pads frame-by-frame (handler identified by SP); `_Unwind_Resume`
  continues phase 2. LSDA: header (lp omit/encoded), callsite
  table (uleb and encoded forms), action chains; cleanup actions
  (ttypeIndex 0), catch-all (null typeinfo entry), foreign
  exception-spec stop.
- Personalities: host Gxx/Objc LSDA scan. Foreign exceptions
  (non-`CLNGC++` class, incl. Rust) match catch-all/exc-spec/
  cleanup only. Native (`CLNGC++`) typed catches match by exact
  typeinfo identity or `std::type_info` name equality (thrown
  type read from the LP64 `__cxa_exception` layout at `exc-80`).

Unsupported (each behaving as stated, not silently approximated):
- Guest-defined personalities (incl. the guest Rust personality):
  frame transparent in both phases. This is why the Stremio tokio
  panic search exhausts (`_URC_END_OF_STACK`; guest aborts itself)
  instead of reaching the Rust handler.
- Derived-to-base `can_catch`, pointer-to-member/pointer
  adjustments, and native exception-spec type lists: no match.
- Indirect LSDA type-table entries are not dereferenced (catch /
  catch-all values are read as stored; fixtures use direct forms).
- Forced unwinding (`_Unwind_ForcedUnwind`, `private_1 != 0`):
  FatalAbort. `_Unwind_Resume_or_Rethrow` dispatches as Resume
  (no distinct rethrow-only path).
- PAC-signed return addresses (`DW_CFA_AARCH64_negate_ra_state`
  with a rule for x30): step fails loudly (FatalAbort); no PAC
  authentication is modelled.
- Unwind attempts whose initial PC has no covering FDE return
  END_OF_STACK; CFI/expression errors mid-walk abort (134).

## SD-26: Cycle-23 residual limitations (conformance fixes with documented scope)

- **Printf field caps (LIBC-02):** guest width/precision are
  clamped (1 MiB field cap, 4096 float precision) so hostile
  format strings cannot force unbounded host allocation. Outputs
  beyond the caps are truncated padding - a deliberate,
  documented deviation reachable only with absurd fields.
- **By-element unsupported sub-forms:** FP16 by-element,
  dot-product by-element, scalar long/D integer forms, and the
  FCVT fixed-point shift-immediate group decode but stop
  explicitly (translator Unsupported / interpreter unsupported
  stop); they are never executed as another instruction.
- **Half-precision scalar FCVT (G18):** translator/engine reject
  `fcvt s,h` as explicitly unsupported (ISA-09 coverage); the
  interpreter half conversions are correct after ISA-07.
- **Legacy execute contract (JIT-01):** `TranslatedBlock::execute`
  is `unsafe` (unchecked generated-code execution); deliberate
  misuse in subprocess probes still crashes by contract. The
  dynamic engine path is unaffected (bounds-checked lowering).

## Exclusive-monitor policy (Cycle 18 implementation, audited in 18.1)

The implemented monitor (both backends) is a documented
implementation-defined choice within DDI0487's allowances:

- **Matching:** one reservation per guest thread, keyed by
  128-byte granule base (`addr & !127`); access size is not part
  of the match (any size inside the granule matches), mirroring
  granule-based hardware monitors.
- **Local vs global:** reservations are per-guest-thread slots,
  but **every guest-thread switch clears all reservations**
  (engine `save_ctx`/`load_ctx`, interpreter scheduler). On a
  single-PE interpretation this is the conservative permitted
  behaviour (monitors may be cleared by the OS/context switch);
  it also deterministically covers cross-thread interfering
  stores, since an interfering store by another thread can only
  happen after a switch. Spurious STXR failure after a switch is
  therefore expected by design; guest retry loops re-execute
  LDXR and progress whenever LDXR..STXR land in one slice.
- **After failed STXR (corrected Cycle 21):** the local monitor
  transitions Exclusive -> Open on ANY store-exclusive attempt
  while reserved (DDI0487 B2.12.1: "A Store-Exclusive instruction
  to any address in the marked block clears the marking"; the
  Cycle 18/18.1 retention was spec-wrong and is fixed in both
  backends with a distinguishing test: second STXR to the
  originally reserved address fails after a first failed attempt).
- **CLREX:** clears only the executing thread's reservation;
  all 16 CRm immediates decode (mask `0xFFFFF0FF`, default
  imm=15 -> `0xD5033F5F`).
- **CAS/CASP interaction:** LSE atomics do not clear or test the
  reservation (spec permits CAS reads to clear monitors;
  retaining is permitted since CAS is not a store-exclusive).
- **Alignment (Cycle 21, DDI0487 C6.2 STXR/LDXR/CAS "Aborts and
  alignment"):** load-exclusive/CAS/LDAR/STLR require natural
  alignment (pair: footprint alignment) - misaligned accesses
  fault in both backends (strict-alignment model for atomic
  accesses; normal loads/stores remain unaligned-tolerant).
  Store-exclusive faults on misalignment only when the monitors
  pass (reservation covers the whole footprint); otherwise it
  fails with status 1 (the implementation-defined latitude,
  chosen here) and clears the reservation.
- **Granule straddling (Cycle 21):** a 128-byte granule is a
  multiple of every legal pair footprint (<=16), so naturally
  aligned pairs can never straddle it; the monitors-pass range
  check (footprint fully inside the reserved granule) is
  implemented defensively in both backends.
- **Context switch (DDI0487 B2.12.4):** exception return clears
  the local monitor; our switch-clears-all policy matches that
  model for the cooperative scheduler.
- **Forward progress (DDI0487 B2.12.5):** within one guest thread
  slice, LDXR/STXR loops whose intervening code has no competing
  stores make progress (single active observer, reservation only
  cleared by the thread's own attempts/CLREX); across threads the
  quantum rotation guarantees at least the running thread
  progresses. No livelock arises from switch-clearing alone
  because a full LDXR..STXR attempt inside one slice is never
  spuriously cleared.

## SD-17: `CCRandomGenerateBytes` uses a deterministic non-cryptographic PRNG

- **Where:** `loader.rs::cc_random_generate_bytes` advances a
  fixed-seed LCG (`random_state` seeded `0x853C_49E6_748F_EA9B`).
- **Defect:** output is fully deterministic across runs and is not
  cryptographically suitable; guest code using it for keys/nonces
  gets predictable bytes (and identical streams after every restart).
- **Fix direction:** seed from host OS entropy (platform crypto
  APIs via the platform boundary) while keeping test reproducibility
  behind an explicit test-only seed.

## SD-18: ADDS/SUBS immediate reads Rn=31 as ZR when setting flags (RESOLVED in Cycle 19)

- **Where:** translator `Decoded::AddSubImm` lowering
  (`load_guest_c(..., rn, !set_flags)` — translator.rs) and
  interpreter ADD/SUB immediate (`reg_zr(rn)` when `setflags` —
  cpu.rs).
- **Defect:** per DDI0487 ADD/SUB immediate pseudocode, Rn=31
  denotes **SP in all forms**, including flag-setting
  ADDS/SUBS/CMP/CMN. Both backends currently read XZR there when
  `set_flags` is true, so `cmp sp, #imm`-style sequences compute
  flags from 0 instead of SP. (Rd=31 handling is correct in both:
  SP for non-flag-setting, ZR/discarded for flag-setting.)
- **Fix direction:** subsequent integer-instruction correctness
  pass: load Rn SP-aware unconditionally in both backends; add
  CMP-SP regression tests (flags + result) per backend.

## SD-19: FPCR rounding/flush/NaN controls only partially enforced (Cycle 20)

- **Where:** interpreter scalar/vector FP ops (cpu.rs, Rust f64 ops
  are round-to-nearest only); translator DN handling (both backends).
- **Defect:** FPCR is stored per-thread (Cycle 20) and the translator
  programs MXCSR from it (RMode -> RC with ARM->x86 bit permutation,
  FZ -> FTZ, FZ|FIZ|AH -> DAZ, AH forces RN + flush per the DDI0487
  alternate-handling model), so directed rounding and flush-to-zero
  DO take effect under the translator. The interpreter ignores
  RMode (always RN), FZ/FIZ (denormals preserved) and DN (NaN
  payloads propagate). DN (default-NaN substitution) is unimplemented
  in BOTH backends: NaN results keep payloads/signs from host
  arithmetic instead of the default NaN `0x7FC00000`/`0x7FF8000000000000`.
  Additionally (Cycle 20.1): FPCR.AH=1 alternate handling is mapped
  only for rounding/flush in the translator MXCSR sync; FMAX/FMIN
  NaN selection and signed-zero rules always follow AH=0 semantics
  in both backends (under AH=1, FMAX/FMIN would also return the
  numerical operand and ignore DN for zero-sign cases). The MXCSR
  mapping is therefore not a full FPCR-equivalence claim.
- **Fix direction:** interpreter: wrap scalar add/sub/mul/div/sqrt/
  fma with software directed-rounding helpers when RMode != RN
  (conversions already have explicit rmode forms); DN: post-op
  NaN-result check per backend when FPCR.DN=1 (careful: FABS/FNEG
  and FMAX/FMIN under AH are exempt per DDI0487 C5.2.8).

## SD-20: FP exception traps unimplemented; translator ignores trap-enable suppression

- **Where:** translator MXCSR sync (`emit_mxcsr_set_from_fpcr`,
  translator/state.rs); interpreter `fp_raise` (cpu.rs).
- **Defect:** FPCR trap-enable bits (IDE/IXE/UFE/OFE/DZE/IOE) are
  stored but never trap in either backend. The translator syncs
  MXCSR with all exception masks set (0x1F80 base), so hardware
  cumulative flags capture into FPSR even when the matching ARM
  trap enable is 1 (spec: trapped events do not update the
  cumulative bit). The interpreter suppresses the cumulative-bit
  update when the enable is set (correct flag rule) but still
  raises no trap. A guest enabling FP traps observes neither a
  trap nor (translator) suppression.
- **Fix direction:** add a synchronous FP-trap exit kind to engine
  and interpreter when an event coincides with its enable bit;
  translator: clear MXCSR flag bits for trapped classes at merge
  time (mask per FPCR enables) once traps exist.

## SD-21: interpreter FPSR accumulation is a subset (Cycle 20)

- **Where:** interpreter FP blocks (cpu.rs `fp_flags_binary`,
  DP1/DP2/DP3/FCMP/FCCMP arms).
- **Defect:** the interpreter sets only IOC (invalid from non-NaN
  inputs, FSQRT<0, NaN compares), DZC (finite/0 division), OFC|IXC
  (overflow to infinity from finite inputs) and IXC for FRINTX.
  It does not set IDC/UFC (input-denormal/underflow detection),
  conversion-op flags (FCVT saturation/inexact), or any vector-op
  flags. The translator captures the full MXCSR exception set
  (including UFC/IDC) at block entry, block exit, MSR-FPCR and
  MRS-FPSR merge points, but likewise has no QC source (SD-22).
- **Fix direction:** interpreter: denormal input checks (cheap:
  exponent-zero tests in `get_f` consumers) and conversion flag
  rules in the FpConv block; vector ops: per-lane event ORs.

## SD-22: FPSR.QC never set by saturating Advanced SIMD ops

- **Where:** interpreter three-same saturating arms and translator
  saturating arms (SQADD/UQADD/SQSUB/UQSUB/SQXTN/UQXTN/SQXTUN/
  SQABS/SQNEG and scalar forms) in cpu.rs / simd.rs. (SABA/UABA
  were listed here in Cycle 20 in error: they accumulate with
  wrapping arithmetic and never saturate — corrected in Cycle 20.1,
  which also fixed both backends' accumulation from saturating to
  wrapping.)
- **Defect:** DDI0487 requires QC=1 in FPSR once any Advanced SIMD
  saturating operation saturates since QC was last written 0. Bit 27
  is guest-writable via MSR FPSR (mask includes it) but no op sets
  it: MXCSR has no QC equivalent for the translator to capture, and
  the interpreter's saturating arms don't OR it in. Guest-visible
  only through MRS FPSR after saturating ops.
- **Fix direction:** interpreter: OR FPSR.QC in each saturating arm
  when the clamp engages. Translator: per-arm saturation detection
  (compare-based, as in the SQXTN clamp arms) OR-ing QC into
  state.fpsr directly.

## SD-23: translator software-fallback FMA is not universally correctly rounded

- **Where:** `emit_fused_scalar` software paths (translator/fp.rs),
  used only when the host lacks FMA
  (`std::is_x86_feature_detected!("fma")` false); the hardware
  VFMADD213 path is exact under every rounding mode.
- **Defect (Cycle 20.1 audit):** neither software path is
  universally correctly rounded. (a) f64 Dekker path: guarded to
  multiplicands with |op| in [1e-150, 1e150] or zero and addend
  |c| <= 1e300, all finite (inside those bounds splitter/product/
  two-sum cannot overflow and no multiplicand is denormal — the
  original 1e300 bound admitted splitter overflow above 2^996 and
  product overflow to inf/NaN). Outside the bounds the unfused
  fallback can double-round (signed inf on product overflow is
  still correct). Residual in-bounds caveat: the a_lo*b_lo error
  term (~2^-54 of the product) can underflow toward denormal
  range, so in catastrophic-cancellation cases whose exact result
  is tiny/denormal the fallback-free path may still differ by
  ulps. (b) f32 path (exact f64 pipeline): single-rounding-
  equivalent under round-to-nearest only; under directed rounding
  modes (guest FPCR.RMode != RN, applied via MXCSR) the
  intermediate f64 rounding can leak into the f32 result -
  possible f32 double-rounding. (c) The Dekker error-free
  transformations themselves assume round-to-nearest; under
  directed MXCSR rounding modes they are not valid even inside
  the bounds. Hosts with FMA3 (all currently tested hosts) never
  take these paths.
- **Fix direction:** route the fallback through a
  correctly-rounded software fma (big-integer) implementation, or
  extend the Dekker path with scaling + directed-rounding-aware
  correction terms.

