# Cycle 21 baseline: memory layout, ownership, access paths, performance

Recorded **before** any Cycle‑21 representation change (HEAD `cde93fa`,
host: AMD Ryzen 7 7800X3D, Windows, rustc 1.98.1). This is the "before"
picture the Cycle‑21 redesign is measured against; defects found here
map to the subsystem commits that follow.

## 1. Guest virtual address layout (as loaded)

One flat span `[base, base + data.len())` backed by a single
`Vec<u8>` (`loader/guest_memory.rs`). `base` = lowest non-`__PAGEZERO`
segment `vmaddr` of the main image (Stremio: `0x100000000`).

```
[base .. image_top)      main image segments at preferred VAs
                         (gaps inside the span read as zero and are
                          currently ADDRESSABLE - no unmapped holes)
image_top                align_up(seg_end, 0x1000) + 1 MiB
[image_top .. +16 MiB)   heap (HEAP_CAPACITY): bump allocator arena
[+1 MiB island)          bind-trampoline island (ISLAND_CAPACITY)
[fw_cursor .. )          embedded frameworks, slid above the island
[stack_floor .. +256MiB) stack reserve (STACK_RESERVE_BYTES)
+1 MiB headroom          above stack_top (dyld aux data)
```

- Main thread stack: top 64 MiB of the reserve
  (`ThreadState::new(stack_top - 64MiB)`); `sp` starts at `stack_top`.
- Spawned thread stacks: 1 MiB each carved **downward** from
  `stack_top - 64MiB` (`thread_stack_alloc`), 16-byte aligned tops,
  **adjacent with no guard gap between consecutive thread stacks**
  and none below the main stack's 64 MiB region other than the next
  thread's stack.
- Segment protections at load: segments with `initprot & W == 0` are
  added to the RO `protected` list (enforced only after
  `freeze_protection()`); `initprot & X` segments recorded in
  `exec_ranges`. **Post-relocation `__DATA_CONST` mprotect is NOT
  modelled** (documented deviation at `loader.rs:891`: real
  `__DATA_CONST` has `initprot=RW`, fixups write through pre-freeze).
  There is no per-page permission state anywhere: no R/W/X bitmap,
  no unmapped state inside the span, no execute permission on data.

## 2. Ownership and pointer-lifetime invariants (current)

- `LoadedImage` (loader) solely owns `GuestMemory`. Subsystems and
  both backends borrow it; no raw guest pointers cached across calls
  **except** the engine's `GuestProcessCtx`, which caches
  `(mem_base_ptr, mem_va, mem_len)` once at construction
  (`host_base()`), and translated blocks, which receive `mem_base`
  per dispatch from that cache.
- **Stability invariant (by convention, not by construction):** the
  backing `Vec` never resizes after `load_images` returns. The only
  `ensure_end` call site is framework placement during load
  (pre-context); heap allocation is bounded by the preallocated
  16 MiB heap (`heap_end`), so execution never grows the span.
  `ensure_end` uses `Vec::resize`, which **would move the allocation**
  and stale every cached host pointer if ever called during
  execution. The island setup also resizes `data` directly during
  load (pre-context, safe today).
- Translated-code arena (`CodeArena` in `x86_64/exec_mem.rs`):
  platform `VirtualAlloc`/`mmap` region, RW while filling, flipped
  RX before execution (strict W^X), cursor only appends;
  `flush_arena` rewinds to the epilogue stub and clears cache maps
  first (dispatcher-boundary only). Arena base never moves.
- Guest writes to already-translated guest code are **not**
  invalidated (compiled blocks are keyed by guest PC with recorded
  `guest_start`/`instr_count`, but no write ever checks them) —
  self-modifying guest code would execute stale translations.

## 3. Allocation paths (current)

| Path | Where | Behaviour |
|---|---|---|
| Segment image | `load_images` direct `data[]` copies | preferred VAs, zero-fill gaps |
| Internal runtime bump | `alloc(size, align)` (`heap_next`/`heap_end`) | used by ObjC/Swift metadata, strings, trampoline support; never freed |
| Guest `malloc`/`__Znwm` | `host_malloc` → `alloc(size, 8)` | bump only; `malloc_sizes` map tracks sizes for `realloc`/`malloc_size` |
| Guest `calloc` | `host_calloc` | checked multiply (overflow → NULL), zero-fill |
| Guest `realloc` | `host_realloc` | alloc-new + copy min(old,new), leaks old block |
| Guest `free` | import shim returns 0 | **no-op**: freed space never reused (SD‑15) |
| Trampoline island | fixed 16-byte slots bumped at load | RO range recorded |
| Thread stacks | `thread_stack_alloc` | 1 MiB carve-down, no guards |
| Host-side (Rust) | `Vec`/`Box` in loader/backends | separate host allocator, never guest-addressable |

Failure mode today: heap exhaustion → `alloc` returns `None` →
guest `malloc` returns NULL (silent, correct shape, but the 16 MiB
cap is reached quickly under free-heavy workloads since nothing is
ever reused).

## 4. Native access enforcement matrix (current, pre-Cycle‑21)

| Access kind | Interpreter | Engine (DynEngine) | Legacy translator |
|---|---|---|---|
| Instruction fetch | bounds only (`read_u32` offset check) — **no X check** | `in_exec_range` (exec_ranges) at dispatch; island/ZW trampolines intercepted host-side first | unchecked (test harness) |
| Integer loads | bounds (span) via `read_bytes`; no R check inside span | inline bounds check (`emit_bounds_check`, footprint-aware, wrap-rejecting); **no R/W permission check** | unchecked |
| Integer stores | bounds + RO-list check when frozen (`check_writable` via `write_bytes`) | inline bounds only — **RO segments writable from translated code (SD‑16)** | unchecked |
| Pair loads/stores | via `load_int`/`store_int` per element | bounds check with 2×access footprint | unchecked |
| Literal loads | **unimplemented** (loud unsupported) | **unimplemented** (loud decode error) | — |
| Pre/post-index | same paths (writeback after access) | same paths | unchecked |
| Exclusive/CAS | bounds via `load_int`/`store_int`; RO via store path | bounds via `emit_bounds_check`; **no perm check** | unchecked |
| SIMD guest-mem | via load/store paths | only via ldst helpers (lane ops touch GuestState regs, not guest memory) | unchecked |
| Import handlers | `memory.read_*/write_*` (bounds; writes RO-aware when frozen) | same LoadedImage APIs | — |

Consequences: the backends **disagree** today — interpreter faults
on RO writes (post-freeze) and allows execution from any span
address; engine allows RO writes and forbids fetch outside
`exec_ranges`. Unmapped addresses *inside* the span (segment gaps,
guard-less stack overflow below `stack_floor` except the separate
SP-floor checks in dispatchers) silently read/write zeros.

## 5. Performance baseline (this machine, release build)

`bench-native` (verification PASS):
- reference interpreter: 53,359,054 guest instr/s (synthetic workload)
- native/interpreter speedup on that workload: 74.4x
- engine matrix medians (cold/warm µs): multiblock-loop 300.0/1.1,
  sequential-memory 121.6/0.4, random-memory 136.5/0.5,
  indirect-branch 218.2/0.7, call-return-loop 294.3/4.4

Stremio endpoint (`run --native --max-instructions 80000000`):
outcome `unsupported import __Unwind_RaiseException` at
`0x100b9399c`, blocks_compiled 5341, callouts 56827,
instructions_weighted 748130, fallback_count 0, wall time ~1.12 s.

Interpreter endpoint (`run11.py` GUI trace): memory-fault at
`0x100b74c68`, calls 56831, instructions_executed 1165345.

## 6. Defect inventory driving Cycle 21

1. No guest page/permission model: span gaps addressable, no NX in
   interpreter fetch, no RO enforcement in engine data accesses
   (SD‑16), no guard pages (stack/heap/island all one flat span).
2. Backing stability is conventional: `ensure_end` resize would
   stale `GuestProcessCtx.mem_base` and all block host pointers.
3. No invalidation of compiled blocks on guest writes to code.
4. Heap is bump-only: `free` is a no-op, `realloc` leaks, 16 MiB cap
   exhausts under real workloads (SD‑15); guest and internal runtime
   allocations share one bump cursor with no separation.
5. Thread stacks adjacent without guards; main-stack bottom guarded
   only by dispatcher SP-floor checks, not by memory faults.
6. Exclusive-monitor residuals from Cycle 18/18.1 (granule-straddling
   pairs, alignment faults, failed-STXR retention) documented in
   `semantic-defects.md` SD‑6 area; to be resolved against DDI0487
   in the atomics step. DMB/DSB/ISB remain nops (sound only under
   the cooperative single-host-thread model — to be stated exactly).
7. No guest `mmap`/`vm_allocate`/`mprotect` shims exist (guest calls
   would be loud unsupported imports; not reached on the Stremio
   path to the current endpoint).
