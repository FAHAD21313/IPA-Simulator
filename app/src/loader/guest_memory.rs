//! Flat guest memory model (extracted from loader.rs; see
//! `docs/architecture/overview.md` dependency boundaries).
//!
//! Ownership contract (Cycle 16): `GuestMemory` is owned solely
//! by `LoadedImage` in the parent loader module. Loader
//! subsystems (`threads`, `objc`, `swift_meta`, `uikit`,
//! `foundation`, `darwin`) and both execution backends access
//! it only through `LoadedImage` methods/fields — no raw guest
//! pointers are cached across calls, and the flat arena itself
//! never moves after load (backends take a base pointer for
//! translated-code access under the loader borrow).

#[derive(Debug)]
pub struct MemoryFault {
    pub addr: u64,
}

#[derive(Debug, Clone)]
pub struct BindInfo {
    pub symbol: String,
    pub library: String,
}

/// Guest page size for permission granularity (Cycle 21). Fixed at
/// 4 KiB independent of the host page size, matching the arm64
/// Darwin page size used by the guest images.
pub const GUEST_PAGE: u64 = 4096;
/// Permission bits in the per-page bitmap.
pub const PROT_R: u8 = 0x1;
pub const PROT_W: u8 = 0x2;
pub const PROT_X: u8 = 0x4;
/// Modelled mach_task_self() port token (Cycle 21.1): the single
/// guest task's port name returned by `_mach_task_self` and
/// validated by the vm_* shims (0 also accepted as self).
pub const SIM_TASK_TOKEN: u64 = 1024;

/// Mapping-state bit (Cycle 21.1): set iff the page is mapped.
/// A mapped PROT_NONE page (all prot bits clear) is reserved and
/// cannot be reallocated by mmap, unlike an unmapped page.
pub const PROT_MAPPED: u8 = 0x8;

/// Core unmap failure classification (mapped errno/kern by caller).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnmapErr {
    InvalidArgument,
    InvalidAddress,
}

/// Flat guest memory from the lowest segment address to the stack top.
/// Segments are mapped at their preferred addresses; gaps inside the
/// span are UNMAPPED (permission 0) since Cycle 21 - accesses there
/// fault instead of reading zeros.
#[derive(Debug)]
pub struct GuestMemory {
    pub(crate) base: u64,
    pub(crate) data: Vec<u8>,
    pub(crate) stack_top: u64,
    /// Lowest valid stack VA (first byte above heap/island/frameworks).
    /// The descending stack must never cross below this address.
    pub(crate) stack_floor: u64,
    /// Cycle 21: lowest VA thread stacks may carve down to
    /// (= stack_floor + MMAP_WINDOW_BYTES). The window below it is
    /// the guest mmap/vm_allocate VA arena (initially unmapped).
    pub(crate) stack_limit: u64,
    /// Read-only VA ranges (dyld post-load protections: __TEXT,
    /// __DATA_CONST, __LINKEDIT ). Enforced only after
    /// `freeze_protection`, once loading is complete. Kept alongside
    /// the Cycle-21 permission bitmap (the bitmap is the primary
    /// enforcement for guest accesses; this list remains as the
    /// host-side write guard's legacy input).
    pub(crate) protected: Vec<(u64, u64)>,
    pub(crate) protection_frozen: bool,
    /// Per-guest-page permission bytes over `[base, base+span)`,
    /// built once at load completion (`build_perm`); empty while
    /// loading (checks skipped). Index = (va - base) / GUEST_PAGE.
    /// Bits: PROT_R/W/X + PROT_MAPPED (Cycle 21.1 mapping state,
    /// distinct from permissions: PROT_NONE mappings stay reserved).
    pub(crate) perm: Vec<u8>,
    /// Per-page MAXIMUM protection (Mach vm_protect set_maximum
    /// semantics), parallel to `perm`.
    pub(crate) perm_max: Vec<u8>,
    /// Guest-visible page size from the device profile (mmap/vm
    /// rounding and alignment validation granularity; the bitmap
    /// itself keeps finer 4 KiB granularity).
    pub(crate) guest_page: u64,
    /// Cycle 21.1: set when host-path writes or protection changes
    /// touch executable pages; the engine dispatcher flushes the
    /// block cache when it observes this (see take_code_dirty).
    pub(crate) code_dirty: bool,
}

impl GuestMemory {
    pub fn stack_top(&self) -> u64 {
        self.stack_top
    }

    /// Lowest VA thread stacks may carve down to (window end).
    pub fn stack_limit(&self) -> u64 {
        self.stack_limit
    }

    /// Checked guest-page rounding (overflow-safe).
    fn page_round_up(len: u64, page: u64) -> Option<u64> {
        len.checked_add(page - 1).map(|v| v / page * page)
    }

    fn guest_pages_for(&self, len: u64) -> Option<u64> {
        Self::page_round_up(len, self.guest_page).map(|v| v / self.guest_page)
    }

    /// Validate [addr, addr+rounded_len) is inside the span and
    /// return the rounded end. `len` is guest-page rounded here.
    fn checked_range_end(&self, addr: u64, len: u64) -> Option<u64> {
        let rounded = Self::page_round_up(len, self.guest_page)?;
        let end = addr.checked_add(rounded)?;
        let span_end = self.base.checked_add(self.data.len() as u64)?;
        if addr < self.base || end > span_end {
            return None;
        }
        Some(end)
    }

    /// True iff every bitmap page in [addr, end) is mapped.
    fn all_mapped(&self, addr: u64, end: u64) -> bool {
        let mut va = addr;
        while va < end {
            if self.prot_at(va) & PROT_MAPPED == 0 {
                return false;
            }
            va += GUEST_PAGE;
        }
        true
    }

    /// First-fit allocation of `len` bytes from the mmap window
    /// `[stack_floor, stack_limit)`: finds a run of UNMAPPED pages
    /// (mapped PROT_NONE pages are reserved and never reused),
    /// sets mapped+prot, max=RWX, zero-fills. None = ENOMEM/no-fit.
    pub fn mmap_alloc(&mut self, len: u64, prot: u8) -> Option<u64> {
        if len == 0 || !self.perm_built() {
            return None;
        }
        let gpages = self.guest_pages_for(len)?;
        let per_guest = self.guest_page / GUEST_PAGE;
        let need = gpages.checked_mul(per_guest)?;
        let win_lo = (self.stack_floor - self.base) / GUEST_PAGE;
        let win_hi = (self.stack_limit - self.base) / GUEST_PAGE;
        let mut run_start: Option<u64> = None;
        let mut page = win_lo;
        while page < win_hi {
            let mapped = self.perm.get(page as usize).copied().unwrap_or(0) & PROT_MAPPED != 0;
            if mapped {
                run_start = None;
            } else {
                let aligned = (page - win_lo).is_multiple_of(per_guest);
                if aligned && run_start.is_none() {
                    // Start of a candidate run (Cycle 21.1 fix:
                    // must not reset on later aligned pages, or
                    // runs longer than one guest page never fit).
                    run_start = Some(page);
                }
                if let Some(start) = run_start
                    && page + 1 - start >= need
                {
                    let va = self.base + start * GUEST_PAGE;
                    let end = va + need * GUEST_PAGE;
                    self.set_range_prot(va, end, PROT_R | PROT_W | PROT_X, false);
                    self.set_range_prot(va, end, prot & 7, true);
                    self.set_range_max(va, end, PROT_R | PROT_W | PROT_X);
                    self.zero_range(va, need * GUEST_PAGE);
                    return Some(va);
                }
            }
            page += 1;
        }
        None
    }

    fn zero_range(&mut self, va: u64, len: u64) {
        if let Some(off) = va.checked_sub(self.base) {
            let off = off as usize;
            let end = off + len as usize;
            if end <= self.data.len()
                && let Some(slice) = self.data.get_mut(off..end)
            {
                slice.fill(0);
            }
        }
    }

    fn unmap_core(&mut self, addr: u64, len: u64) -> Result<(), UnmapErr> {
        if !addr.is_multiple_of(self.guest_page) {
            return Err(UnmapErr::InvalidArgument);
        }
        let end = self
            .checked_range_end(addr, len)
            .ok_or(UnmapErr::InvalidAddress)?;
        if !self.all_mapped(addr, end) {
            return Err(UnmapErr::InvalidAddress);
        }
        self.set_range_prot(addr, end, PROT_R | PROT_W | PROT_X | PROT_MAPPED, false);
        self.clear_range_max(addr, end);
        Ok(())
    }

    pub(crate) fn clear_range_max(&mut self, start: u64, end: u64) {
        if !self.perm_built() || end <= start {
            return;
        }
        let page_start = start / GUEST_PAGE * GUEST_PAGE;
        let page_end = end.div_ceil(GUEST_PAGE) * GUEST_PAGE;
        let Some(first_off) = page_start.checked_sub(self.base) else {
            return;
        };
        let mut va = self.base + (first_off / GUEST_PAGE) * GUEST_PAGE;
        while va < page_end {
            let idx = ((va - self.base) / GUEST_PAGE) as usize;
            if idx >= self.perm_max.len() {
                break;
            }
            self.perm_max[idx] = 0;
            match va.checked_add(GUEST_PAGE) {
                Some(next) => va = next,
                None => break,
            }
        }
    }

    /// POSIX `munmap` core → errno on failure (EINVAL=22 for
    /// misaligned/zero-length, ENOMEM=12 for unmapped ranges).
    pub fn munmap_range(&mut self, addr: u64, len: u64) -> Result<(), u32> {
        if len == 0 {
            return Err(22);
        }
        self.unmap_core(addr, len).map_err(|e| match e {
            UnmapErr::InvalidArgument => 22,
            UnmapErr::InvalidAddress => 12,
        })
    }

    /// Mach `vm_deallocate` core → kern_return_t (0 ok,
    /// 1 = KERN_INVALID_ADDRESS, 4 = KERN_INVALID_ARGUMENT).
    /// Zero size succeeds (XNU vm_sanitize SIZE_ZERO_SUCCEEDS).
    pub fn vm_deallocate_range(&mut self, addr: u64, len: u64) -> Result<(), u32> {
        if len == 0 {
            return Ok(());
        }
        self.unmap_core(addr, len).map_err(|e| match e {
            UnmapErr::InvalidArgument => 4,
            UnmapErr::InvalidAddress => 1,
        })
    }

    /// POSIX `mprotect` core → errno (EINVAL=22 misaligned/zero/
    /// bad prot, ENOMEM=12 unmapped range, EACCES=13 protection
    /// exceeds a page's maximum). Validates the whole range
    /// before mutating. Maximum protections ARE enforced (Cycle
    /// 21.1 review): Darwin's `kern_mprotect` enters
    /// `vm_map_protect` with set_maximum=FALSE, whose first pass
    /// (XNU vm_map.c) rejects any new_prot that is not a subset of
    /// every entry's max_protection with KERN_PROTECTION_FAILURE;
    /// the BSD layer maps that to EACCES. (The BSD syscall source
    /// is not in the local corpus; the Mach-layer semantics are
    /// corpus-verified, the errno follows kern_mprotect's
    /// documented mapping.) Mapped state is required - mprotect
    /// cannot create mappings.
    pub fn mprotect_range(&mut self, addr: u64, len: u64, prot: u8) -> Result<(), u32> {
        if len == 0
            || !addr.is_multiple_of(self.guest_page)
            || prot & !(PROT_R | PROT_W | PROT_X) != 0
        {
            return Err(22);
        }
        let end = self.checked_range_end(addr, len).ok_or(12u32)?;
        if !self.all_mapped(addr, end) {
            return Err(12);
        }
        let mut va = addr;
        while va < end {
            if prot & !self.max_prot_at(va) != 0 {
                return Err(13); // EACCES (KERN_PROTECTION_FAILURE)
            }
            va += GUEST_PAGE;
        }
        self.set_range_prot(addr, end, PROT_R | PROT_W | PROT_X, false);
        self.set_range_prot(addr, end, prot & 7, true);
        Ok(())
    }

    /// Mach `vm_protect` core → kern_return_t (0 ok,
    /// 1 = KERN_INVALID_ADDRESS, 2 = KERN_PROTECTION_FAILURE,
    /// 4 = KERN_INVALID_ARGUMENT). Zero size succeeds.
    /// XNU first-pass semantics (vm_map_protect): in BOTH modes the
    /// requested protection must be a subset of every page's
    /// CURRENT maximum (the set_max exec-bit exemption applies
    /// only to code-signing-exempt maps; this user task is
    /// CS-enforced, so no exemption) - i.e. vm_protect can lower
    /// a maximum but never raise it. `set_maximum` additionally
    /// stores the new max vector, clamping current protections
    /// to it (protection = new_prot & old_prot, XNU second pass).
    pub fn vm_protect_range(
        &mut self,
        addr: u64,
        len: u64,
        set_maximum: bool,
        prot: u8,
    ) -> Result<(), u32> {
        if len == 0 {
            return Ok(());
        }
        if !addr.is_multiple_of(self.guest_page) || prot & !(PROT_R | PROT_W | PROT_X) != 0 {
            return Err(4);
        }
        let end = self.checked_range_end(addr, len).ok_or(1u32)?;
        if !self.all_mapped(addr, end) {
            return Err(1);
        }
        // XNU first pass (both modes): prot must fit the CURRENT
        // maximum of every page, checked before any mutation.
        {
            let mut va = addr;
            while va < end {
                if prot & !self.max_prot_at(va) != 0 {
                    return Err(2);
                }
                va += GUEST_PAGE;
            }
        }
        if !set_maximum {
            self.set_range_prot(addr, end, PROT_R | PROT_W | PROT_X, false);
            self.set_range_prot(addr, end, prot, true);
        } else {
            self.set_range_max(addr, end, prot);
            let mut va = addr;
            while va < end {
                let cur = self.prot_at(va) & (PROT_R | PROT_W | PROT_X);
                let clamped = cur & prot;
                if clamped != cur {
                    self.set_range_prot(va, va + GUEST_PAGE, PROT_R | PROT_W | PROT_X, false);
                    self.set_range_prot(va, va + GUEST_PAGE, clamped, true);
                }
                va += GUEST_PAGE;
            }
        }
        Ok(())
    }

    /// Guest `mmap(addr, len, prot, flags, fd, offset)` shim core.
    /// Returns the mapped VA or an errno (EINVAL=22, ENOMEM=12,
    /// ENODEV=19 for file-backed requests). Length and hint are
    /// rounded to the guest page size; the window is
    /// `[stack_floor, stack_limit)` only.
    ///
    /// Recorded limitations (Cycle 21.1 review; see SD-24):
    /// - Window confinement: MAP_FIXED/hints outside the 64 MiB
    ///   window fail ENOMEM (real Darwin maps anywhere);
    ///   unhinted allocations first-fit inside the window only.
    /// - MAP_SHARED vs MAP_PRIVATE: both accepted for anonymous
    ///   mappings, but no shared/COW semantics are modelled
    ///   (fresh zero-fill only; file-backed stays ENODEV).
    /// - MAP_HASSEMAPHORE / MAP_SYNC / MAP_NORESERVE are accepted
    ///   as known bits but are no-ops (no semaphore, sync or
    ///   reservation semantics).
    /// - `offset` is ignored (anonymous only); `fd` is ignored
    ///   when MAP_ANON is set, ENODEV otherwise.
    /// - Unknown flag bits (e.g. MAP_32BIT) are EINVAL.
    /// - A non-FIXED hint at an occupied address falls back to
    ///   first-fit anywhere (address not guaranteed near hint).
    pub fn guest_mmap(
        &mut self,
        addr: u64,
        len: u64,
        prot: u8,
        flags: u64,
        fd: i64,
    ) -> Result<u64, u32> {
        const MAP_SHARED: u64 = 0x0001;
        const MAP_PRIVATE: u64 = 0x0002;
        const MAP_FIXED: u64 = 0x0010;
        const MAP_HASSEMAPHORE: u64 = 0x0200;
        const MAP_SYNC: u64 = 0x0800;
        const MAP_ANON: u64 = 0x1000;
        const MAP_NORESERVE: u64 = 0x4000;
        const KNOWN: u64 = MAP_SHARED
            | MAP_PRIVATE
            | MAP_FIXED
            | MAP_HASSEMAPHORE
            | MAP_SYNC
            | MAP_ANON
            | MAP_NORESERVE;
        if len == 0 || prot & !(PROT_R | PROT_W | PROT_X) != 0 {
            return Err(22);
        }
        if flags & !KNOWN != 0 || (flags & MAP_SHARED != 0 && flags & MAP_PRIVATE != 0) {
            return Err(22);
        }
        if fd != -1 && flags & MAP_ANON == 0 {
            return Err(19); // file-backed mappings unsupported
        }
        let span = Self::page_round_up(len, self.guest_page).ok_or(12u32)?;
        if addr != 0 {
            let hint = addr - addr % self.guest_page;
            let end = hint.checked_add(span).ok_or(12u32)?;
            if hint < self.stack_floor || end > self.stack_limit {
                return Err(12);
            }
            let fixed = flags & MAP_FIXED != 0;
            let free = self.range_unmapped(hint, end);
            if !free && !fixed {
                // Hint occupied: fall back to first-fit anywhere.
                return self.mmap_alloc(len, prot).ok_or(12);
            }
            if fixed {
                // Replace: clear mapping state + prot + max first.
                self.set_range_prot(hint, end, PROT_R | PROT_W | PROT_X | PROT_MAPPED, false);
                self.clear_range_max(hint, end);
            }
            self.set_range_prot(hint, end, prot, true);
            self.set_range_max(hint, end, PROT_R | PROT_W | PROT_X);
            self.zero_range(hint, span);
            return Ok(hint);
        }
        self.mmap_alloc(len, prot).ok_or(12)
    }

    fn range_unmapped(&self, start: u64, end: u64) -> bool {
        let mut va = start;
        while va < end {
            if self.prot_at(va) & PROT_MAPPED != 0 {
                return false;
            }
            va += GUEST_PAGE;
        }
        true
    }

    /// Guest `vm_allocate(task, addr*, size, flags)` core.
    /// `hint` is the *address input value. Without
    /// VM_FLAGS_ANYWHERE the allocation is fixed at the hint
    /// (page-rounded down); with it, first-fit anywhere in the
    /// window. Default protection RWX, max RWX (XNU default for
    /// vm_allocate entries). Returns (address, rounded_size) or a
    /// kern_return_t (1/3/4).
    pub fn guest_vm_allocate(
        &mut self,
        hint: u64,
        size: u64,
        flags: u64,
    ) -> Result<(u64, u64), u32> {
        const VMF_ANYWHERE: u64 = 0x0001;
        const VMF_OVERWRITE: u64 = 0x4000;
        // VM_FLAGS_USER_ALLOCATE mask (mach/vm_statistics.h).
        const USER_ALLOCATE: u64 = 0x0001
            | 0x0002
            | 0x0004
            | 0x0008
            | 0x0010
            | 0x0080
            | 0x1000
            | 0x4000
            | 0x0007_0000
            | 0xFF00_0000;
        if size == 0 {
            return Err(4);
        }
        if flags & !USER_ALLOCATE != 0 {
            return Err(4);
        }
        let span = Self::page_round_up(size, self.guest_page).ok_or(4u32)?;
        if flags & VMF_ANYWHERE == 0 && hint != 0 {
            let at = hint - hint % self.guest_page;
            let end = at.checked_add(span).ok_or(1u32)?;
            if at < self.stack_floor || end > self.stack_limit {
                return Err(1);
            }
            if !self.range_unmapped(at, end) {
                if flags & VMF_OVERWRITE == 0 {
                    return Err(3);
                }
                self.set_range_prot(at, end, PROT_R | PROT_W | PROT_X | PROT_MAPPED, false);
                self.clear_range_max(at, end);
            }
            self.set_range_prot(at, end, PROT_R | PROT_W | PROT_X, true);
            self.set_range_max(at, end, PROT_R | PROT_W | PROT_X);
            self.zero_range(at, span);
            return Ok((at, span));
        }
        match self.mmap_alloc(size, PROT_R | PROT_W | PROT_X) {
            Some(va) => Ok((va, span)),
            None => Err(3),
        }
    }

    pub fn stack_floor(&self) -> u64 {
        self.stack_floor
    }

    /// Grow the backing store (zero-filled) to cover `end_va`.
    /// Load-phase only: once protections are frozen (execution
    /// phase), growth beyond the preallocated span panics loudly
    /// instead of reallocating - the engine caches `host_base()`
    /// for the process lifetime, and a Vec reallocation would
    /// stale every translated block's mem_base (Cycle 21
    /// structural stability contract; `load_images` shrinks the
    /// Vec to exact capacity before freezing so no in-span
    /// `resize` can move it either).
    pub fn ensure_end(&mut self, end_va: u64) {
        if end_va > self.base
            && let Ok(need) = usize::try_from(end_va - self.base)
            && need > self.data.len()
        {
            assert!(
                !self.protection_frozen,
                "guest memory growth after load freeze (end_va {end_va:#x} beyond span {:#x}): \
                 execution-phase growth would stale cached host pointers",
                self.base + self.data.len() as u64
            );
            self.data.resize(need, 0);
        }
    }

    fn offset(&self, va: u64) -> Result<usize, MemoryFault> {
        // Cycle 21: once the bitmap is built, reads require PROT_R
        // on the touched page (gaps/guards fault). Before build
        // (loader phase) only the span bound applies.
        if self.perm_built() && self.prot_at(va) & PROT_R == 0 {
            return Err(MemoryFault { addr: va });
        }
        let off = va.checked_sub(self.base).ok_or(MemoryFault { addr: va })? as usize;
        if off >= self.data.len() {
            return Err(MemoryFault { addr: va });
        }
        Ok(off)
    }

    /// Host base pointer, guest VA of byte 0, and total span length.
    /// The pointer is stable as long as the backing Vec is not resized;
    /// after `load_images` the span never grows (heap/island/framework
    /// regions are pre-allocated inside it), which the native engine
    /// relies on. Callers must not hold the pointer across any resize.
    pub fn host_base(&self) -> (*const u8, u64, usize) {
        (self.data.as_ptr(), self.base, self.data.len())
    }

    pub fn read_u32(&self, va: u64) -> Result<u32, MemoryFault> {
        // Cycle 21.1: complete-footprint read check (cross-page
        // reads fault if any touched page lacks R).
        self.check_range(va, 4, PROT_R)?;
        let off = self.offset(va)?;
        let b = self
            .data
            .get(off..off + 4)
            .ok_or(MemoryFault { addr: va })?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Instruction-fetch read (Cycle 21.1): requires PROT_X on the
    /// touched page(s), NOT PROT_R. Fetching executable-only pages
    /// works; data reads of the same bytes still require R via
    /// `read_u32`. Used by both backends' fetch paths so the fetch
    /// gate is the current bitmap X state, never a load-time list.
    pub fn read_u32_exec(&self, va: u64) -> Result<u32, MemoryFault> {
        self.check_range(va, 4, PROT_X)?;
        let off = va.checked_sub(self.base).ok_or(MemoryFault { addr: va })? as usize;
        let b = self
            .data
            .get(off..off + 4)
            .ok_or(MemoryFault { addr: va })?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_u64(&self, va: u64) -> Result<u64, MemoryFault> {
        self.check_range(va, 8, PROT_R)?;
        let off = self.offset(va)?;
        let b = self
            .data
            .get(off..off + 8)
            .ok_or(MemoryFault { addr: va })?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn read_bytes(&self, va: u64, len: usize) -> Result<Vec<u8>, MemoryFault> {
        self.check_range(va, len as u64, PROT_R)?;
        let off = self.offset(va)?;
        let end = off.checked_add(len).ok_or(MemoryFault { addr: va })?;
        self.data
            .get(off..end)
            .map(<[u8]>::to_vec)
            .ok_or(MemoryFault { addr: va })
    }

    pub fn read_cstring(&self, va: u64) -> Option<String> {
        // Page-aware scan (Cycle 21.1): stops (None) at the first
        // inaccessible page instead of reading across it; the
        // 4096-byte cap from the original helper is preserved.
        let limit = va.checked_add(4096)?;
        let mut out: Vec<u8> = Vec::new();
        let mut cur = va;
        while cur < limit {
            if self.perm_built() && self.prot_at(cur) & PROT_R == 0 {
                return None;
            }
            let page_end = cur
                .checked_add(GUEST_PAGE - cur % GUEST_PAGE)
                .unwrap_or(limit);
            let scan_end = page_end.min(limit);
            let off = self.offset(cur).ok()?;
            let n = (scan_end - cur) as usize;
            let slice = self.data.get(off..off + n)?;
            match slice.iter().position(|&b| b == 0) {
                Some(end) => {
                    out.extend_from_slice(&slice[..end]);
                    return String::from_utf8(out).ok();
                }
                None => out.extend_from_slice(slice),
            }
            cur = scan_end;
        }
        None
    }

    /// Mark a VA range read-only (segment protection at load).
    pub fn protect_range(&mut self, start: u64, end: u64) {
        if end > start {
            self.protected.push((start, end));
        }
    }

    /// Enable protection enforcement (called once loading is done,
    /// mirroring dyld's post-relocation mprotect step).
    pub fn freeze_protection(&mut self) {
        self.protection_frozen = true;
    }

    /// Allocate the per-page permission bitmap over the final span
    /// (all zero = unmapped). Called once at load completion, before
    /// `freeze_protection`; region setup follows via `set_range_prot`.
    pub fn build_perm(&mut self) {
        let pages = (self.data.len() as u64).div_ceil(GUEST_PAGE) as usize;
        self.perm = vec![0u8; pages];
        self.perm_max = vec![0u8; pages];
    }

    /// Take (clear) the host-code-dirty flag for the dispatcher.
    pub fn take_code_dirty(&mut self) -> bool {
        let d = self.code_dirty;
        self.code_dirty = false;
        d
    }

    /// Set per-page MAXIMUM protection bits over the page-rounded
    /// range (Mach-O maxprot / vm_protect set_maximum storage).
    pub fn set_range_max(&mut self, start: u64, end: u64, bits: u8) {
        if !self.perm_built() || end <= start {
            return;
        }
        let page_start = start / GUEST_PAGE * GUEST_PAGE;
        let page_end = end.div_ceil(GUEST_PAGE) * GUEST_PAGE;
        let Some(first_off) = page_start.checked_sub(self.base) else {
            return;
        };
        let mut va = self.base + (first_off / GUEST_PAGE) * GUEST_PAGE;
        while va < page_end {
            let idx = ((va - self.base) / GUEST_PAGE) as usize;
            if idx >= self.perm_max.len() {
                break;
            }
            self.perm_max[idx] = bits & (PROT_R | PROT_W | PROT_X);
            match va.checked_add(GUEST_PAGE) {
                Some(next) => va = next,
                None => break,
            }
        }
    }

    pub fn max_prot_at(&self, va: u64) -> u8 {
        let Some(off) = va.checked_sub(self.base) else {
            return 0;
        };
        self.perm_max
            .get((off / GUEST_PAGE) as usize)
            .copied()
            .unwrap_or(0)
    }

    pub fn perm_built(&self) -> bool {
        !self.perm.is_empty()
    }

    /// Permission byte for the guest page containing `va`
    /// (0 = unmapped, also for addresses outside the span/bitmap).
    pub fn prot_at(&self, va: u64) -> u8 {
        let Some(off) = va.checked_sub(self.base) else {
            return 0;
        };
        let idx = (off / GUEST_PAGE) as usize;
        self.perm.get(idx).copied().unwrap_or(0)
    }

    /// Set (add_bits=true) or clear (add_bits=false) permission bits
    /// over the page-rounded range [start, end). No-op before
    /// `build_perm` or for ranges outside the span.
    pub fn set_range_prot(&mut self, start: u64, end: u64, bits: u8, set_bits: bool) {
        if !self.perm_built() || end <= start {
            return;
        }
        let page_start = start / GUEST_PAGE * GUEST_PAGE;
        let page_end = end.div_ceil(GUEST_PAGE) * GUEST_PAGE;
        let first = page_start.checked_sub(self.base);
        let Some(first_off) = first else { return };
        let mut va = self.base + (first_off / GUEST_PAGE) * GUEST_PAGE;
        while va < page_end {
            let idx = ((va - self.base) / GUEST_PAGE) as usize;
            if idx >= self.perm.len() {
                break;
            }
            if set_bits {
                // Any page gaining permission bits becomes mapped.
                self.perm[idx] |= bits | PROT_MAPPED;
            } else {
                if bits & PROT_X != 0 && self.perm[idx] & PROT_X != 0 {
                    self.code_dirty = true;
                }
                self.perm[idx] &= !bits;
            }
            match va.checked_add(GUEST_PAGE) {
                Some(next) => va = next,
                None => break,
            }
        }
    }

    /// Validate that every guest page touched by `[va, va+len)` has
    /// all `need` permission bits. Overflow-safe: an access whose
    /// end wraps, starts below the span base, or leaves the bitmap
    /// faults. The fault address is the first inaccessible page
    /// start (or `va` itself when below base / overflowing).
    pub fn check_range(&self, va: u64, len: u64, need: u8) -> Result<(), MemoryFault> {
        if len == 0 || !self.perm_built() {
            return Ok(());
        }
        let end = va.checked_add(len).ok_or(MemoryFault { addr: va })?;
        let first_off = va.checked_sub(self.base).ok_or(MemoryFault { addr: va })?;
        let last_off = end - 1 - self.base;
        let first_page = first_off / GUEST_PAGE;
        let last_page = last_off / GUEST_PAGE;
        let mut page = first_page;
        loop {
            let idx = page as usize;
            let bits = self.perm.get(idx).copied().unwrap_or(0);
            if bits & need != need {
                let page_va = self.base + page * GUEST_PAGE;
                return Err(MemoryFault {
                    addr: va.max(page_va),
                });
            }
            if page == last_page {
                return Ok(());
            }
            page += 1;
        }
    }

    fn check_writable(&self, va: u64, len: usize) -> Result<(), MemoryFault> {
        if !self.protection_frozen {
            return Ok(());
        }
        // Cycle 21 primary enforcement: full-footprint W check
        // against the bitmap (rejects RO segments, unmapped gaps
        // and guard pages, including partial-page crossings).
        if self.perm_built() {
            return self.check_range(va, len as u64, PROT_W);
        }
        // The guest stack lives in its own disjoint range
        // [stack_floor, stack_top) above all images; writes inside it
        // are always allowed. There is no exemption into image ranges:
        // crossing the floor is caught by sp checks in the backends.
        if va >= self.stack_floor && va < self.stack_top {
            return Ok(());
        }
        let end = va.checked_add(len as u64).ok_or(MemoryFault { addr: va })?;
        for &(start, range_end) in &self.protected {
            if va < range_end && end > start {
                return Err(MemoryFault {
                    addr: va.max(start),
                });
            }
        }
        Ok(())
    }

    pub fn write_bytes(&mut self, va: u64, bytes: &[u8]) -> Result<(), MemoryFault> {
        self.check_writable(va, bytes.len())?;
        let off = self.offset(va)?;
        let end = off
            .checked_add(bytes.len())
            .ok_or(MemoryFault { addr: va })?;
        let dst = self
            .data
            .get_mut(off..end)
            .ok_or(MemoryFault { addr: va })?;
        dst.copy_from_slice(bytes);
        self.note_host_code_write(va, bytes.len());
        Ok(())
    }

    pub fn write_u64(&mut self, va: u64, v: u64) -> Result<(), MemoryFault> {
        self.check_writable(va, 8)?;
        let off = self.offset(va)?;
        let b = self
            .data
            .get_mut(off..off + 8)
            .ok_or(MemoryFault { addr: va })?;
        b.copy_from_slice(&v.to_le_bytes());
        self.note_host_code_write(va, 8);
        Ok(())
    }

    /// Host-path writes (import handlers) into executable pages
    /// invalidate compiled blocks exactly like translated stores
    /// (Cycle 21.1): flag for the dispatcher to flush.
    fn note_host_code_write(&mut self, va: u64, len: usize) {
        if !self.protection_frozen || !self.perm_built() || len == 0 {
            return;
        }
        let end = va.saturating_add(len as u64);
        let mut cur = va;
        while cur < end {
            if self.prot_at(cur) & PROT_X != 0 {
                self.code_dirty = true;
                return;
            }
            cur = match cur.checked_add(GUEST_PAGE) {
                Some(n) => n,
                None => break,
            };
        }
    }
}

/// Total heap VA window inside the span. Cycle 21 splits it into
/// an internal-runtime bump region (lower part, never freed,
/// never guest-visible as malloc storage) and the guest malloc
/// arena (upper part, free-list allocator in `loader/guest_heap.rs`).
pub const HEAP_CAPACITY: u64 = 16 * 1024 * 1024;
/// Internal runtime bump-allocator share of the heap window.
pub const INTERNAL_HEAP_BYTES: u64 = 4 * 1024 * 1024;

/// Reserved VA span for the bind-trampoline island (above the heap,
/// below any embedded framework images).
pub const ISLAND_CAPACITY: u64 = 1024 * 1024;

/// Reserved VA span for the guest stack, placed above every loaded
/// image (see `load_images` layout). Backed by the flat guest allocation;
/// untouched pages cost no physical memory until the stack descends.
pub const STACK_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

/// Extra mapped span above the initial stack pointer. dyld places
/// aux/scratch data above the initial sp, and some guest initializer
/// code writes just above sp before allocating its frame; the flat
/// span accommodates that without reaching host-unmapped memory.
pub const STACK_HEADROOM_BYTES: u64 = 1024 * 1024;

/// Guest VA window for `mmap`/`vm_allocate` (Cycle 21), carved from
/// the bottom of the stack reserve: `[stack_floor, stack_floor +
/// MMAP_WINDOW_BYTES)`. Pages start unmapped (prot 0); thread
/// stacks carve downward only above `stack_limit` (= window end).
pub const MMAP_WINDOW_BYTES: u64 = 64 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> GuestMemory {
        let mut m = GuestMemory {
            base: 0x1_0000,
            data: vec![0u8; 0x3_0000],
            stack_top: 0x4_0000,
            stack_floor: 0x3_0000,
            stack_limit: 0x3_8000,
            perm_max: Vec::new(),
            guest_page: 4096,
            code_dirty: false,
            protected: Vec::new(),
            protection_frozen: false,
            perm: Vec::new(),
        };
        m.build_perm();
        // Page 0x10000: RX (max RX); page 0x11000: RW (max RW);
        // page 0x12000: unmapped.
        m.set_range_prot(0x1_0000, 0x1_1000, PROT_R | PROT_X, true);
        m.set_range_max(0x1_0000, 0x1_1000, PROT_R | PROT_X);
        m.set_range_prot(0x1_1000, 0x1_2000, PROT_R | PROT_W, true);
        m.set_range_max(0x1_1000, 0x1_2000, PROT_R | PROT_W);
        m.freeze_protection();
        m
    }

    #[test]
    fn perm_bitmap_range_checks() {
        let m = mem();
        assert!(m.check_range(0x1_0000, 4, PROT_R).is_ok());
        assert!(m.check_range(0x1_0000, 4, PROT_X).is_ok());
        assert!(
            m.check_range(0x1_0000, 4, PROT_W).is_err(),
            "RX page not writable"
        );
        assert!(m.check_range(0x1_2000, 4, PROT_R).is_err(), "unmapped page");
        assert!(
            m.check_range(0x1_1FFC, 4, PROT_R).is_ok(),
            "last word of RW page"
        );
        assert!(
            m.check_range(0x1_1FFC, 8, PROT_R).is_err(),
            "cross into unmapped"
        );
        assert!(
            m.check_range(0x1_1FFC, 8, PROT_W).is_err(),
            "cross into unmapped (W)"
        );
        assert!(
            m.check_range(0xFFFF_FFFF_FFFF_FFFC, 8, PROT_R).is_err(),
            "overflow"
        );
        assert!(m.check_range(0x0_FFF0, 4, PROT_R).is_err(), "below base");
        assert!(
            m.check_range(0x1_2000, 0, PROT_R).is_ok(),
            "zero-length always ok"
        );
        // Fault address is the first inaccessible page start.
        let e = m.check_range(0x1_1FFC, 8, PROT_R).unwrap_err();
        assert_eq!(e.addr, 0x1_2000);
    }

    #[test]
    fn perm_enforced_on_read_write_paths() {
        let mut m = mem();
        // Write to RX page faults; write to RW page works.
        assert!(m.write_bytes(0x1_0000, &[1, 2, 3, 4]).is_err());
        assert!(m.write_bytes(0x1_1000, &[1, 2, 3, 4]).is_ok());
        assert_eq!(m.read_bytes(0x1_1000, 4).unwrap(), vec![1, 2, 3, 4]);
        // Read from unmapped page faults (offset() R check).
        assert!(m.read_bytes(0x1_2000, 4).is_err());
        assert!(m.read_u32(0x1_2000).is_err());
        // Cross-page write is all-or-nothing: bytes in the RW page
        // before the boundary stay untouched on fault.
        let sentinel = [0xAAu8; 4];
        m.write_bytes(0x1_1FFC, &sentinel).unwrap();
        assert!(m.write_bytes(0x1_1FFC, &[0x11u8; 8]).is_err());
        assert_eq!(m.read_bytes(0x1_1FFC, 4).unwrap(), sentinel.to_vec());
    }

    #[test]
    fn backing_pointer_stable_and_growth_after_freeze_panics() {
        let mut m = mem();
        let before = m.host_base().0;
        m.ensure_end(0x1_0000 + 0x2_0000); // within span: no-op
        assert_eq!(m.host_base().0, before, "host pointer unchanged");
    }

    #[test]
    #[should_panic(expected = "guest memory growth after load freeze")]
    fn backing_growth_after_freeze_is_loud() {
        let mut m = mem();
        m.ensure_end(0x1_0000 + 0x9_0000);
    }

    #[test]
    fn mmap_window_alloc_munmap_mprotect() {
        let mut m = mem();
        // Window is [0x30000, 0x38000) in this fixture; guest_page
        // is 4096 here (the loader overrides it with the profile
        // value, but the unit fixture keeps the bitmap page).
        let p1 = m
            .guest_mmap(0, 0x2000, PROT_R | PROT_W, 0x1000, -1)
            .expect("mmap1");
        assert_eq!(p1, 0x3_0000);
        assert_eq!(m.prot_at(p1), PROT_R | PROT_W | PROT_MAPPED);
        assert_eq!(m.max_prot_at(p1), PROT_R | PROT_W | PROT_X);
        assert!(m.write_bytes(p1, &[0xAB; 16]).is_ok());
        let p2 = m
            .guest_mmap(0, 0x2000, PROT_R | PROT_W, 0x1000, -1)
            .expect("mmap2");
        assert_eq!(p2, 0x3_2000);
        // munmap frees (mapped state cleared); first-fit reuses
        // the hole, zero-filled.
        assert_eq!(m.munmap_range(p1, 0x2000), Ok(()));
        assert_eq!(m.prot_at(p1), 0, "munmap clears mapped state too");
        let p3 = m
            .guest_mmap(0, 0x1000, PROT_R | PROT_W, 0x1000, -1)
            .expect("mmap3");
        assert_eq!(p3, p1, "first-fit reuses freed hole");
        assert_eq!(
            m.read_bytes(p3, 16).unwrap(),
            vec![0u8; 16],
            "fresh pages zeroed"
        );
        // A PROT_NONE mapping stays RESERVED (mapped bit set,
        // prot bits clear): the next allocation must skip it.
        let pn = m
            .guest_mmap(0, 0x1000, 0, 0x1000, -1)
            .expect("mmap prot-none");
        assert_eq!(pn, 0x3_1000);
        assert_eq!(m.prot_at(pn), PROT_MAPPED, "PROT_NONE mapping is mapped");
        assert!(m.read_bytes(pn, 1).is_err(), "PROT_NONE reads fault");
        let p4 = m
            .guest_mmap(0, 0x1000, PROT_R | PROT_W, 0x1000, -1)
            .expect("mmap4");
        assert_eq!(p4, 0x3_4000, "PROT_NONE reservation skipped, not reused");
        assert_eq!(m.munmap_range(pn, 0x1000), Ok(()));
        // mprotect RW -> RX: writes fault, reads work; back to RW.
        assert_eq!(m.mprotect_range(p3, 0x1000, PROT_R | PROT_X), Ok(()));
        assert!(m.write_bytes(p3, &[1]).is_err());
        assert!(m.read_bytes(p3, 1).is_ok());
        assert_eq!(m.mprotect_range(p3, 0x1000, PROT_R | PROT_W), Ok(()));
        assert!(m.write_bytes(p3, &[1]).is_ok());
        // mprotect cannot create mappings in unmapped holes.
        assert_eq!(m.mprotect_range(0x3_7000, 0x1000, PROT_R), Err(12));
        // Misaligned / zero-length / bad-prot requests fail POSIX-side.
        assert_eq!(m.munmap_range(p3 + 1, 0x1000), Err(22));
        assert_eq!(m.munmap_range(p3, 0), Err(22));
        assert_eq!(m.mprotect_range(p3, 0, PROT_R), Err(22));
        assert_eq!(m.mprotect_range(p3, 0x1000, 0x8), Err(22));
        assert_eq!(m.guest_mmap(0, 0, PROT_R, 0x1000, -1), Err(22));
        assert_eq!(
            m.guest_mmap(0, 0x1000, PROT_R, 0x2, 3),
            Err(19),
            "file-backed unsupported"
        );
        assert_eq!(
            m.guest_mmap(0x1_0000, 0x1000, PROT_R, 0x1000, -1),
            Err(12),
            "outside window"
        );
        assert_eq!(
            m.guest_mmap(0, 0x1000, PROT_R, 0x8000, -1),
            Err(22),
            "unknown flag bit"
        );
        assert_eq!(
            m.guest_mmap(0, 0x1000, PROT_R, 0x1000 | 0x1 | 0x2, -1),
            Err(22),
            "MAP_SHARED|MAP_PRIVATE both set"
        );
        // Overflow arguments are defined guest errors, never panics.
        assert_eq!(m.guest_mmap(0, u64::MAX, PROT_R, 0x1000, -1), Err(12));
        assert_eq!(m.munmap_range(p3, u64::MAX), Err(12));
        assert_eq!(m.mprotect_range(p3, u64::MAX, PROT_R), Err(12));
        // Hint at occupied address without MAP_FIXED falls back to
        // first-fit; with MAP_FIXED it replaces.
        let pf = m
            .guest_mmap(p2, 0x1000, PROT_R, 0x1000, -1)
            .expect("hint fallback");
        assert_eq!(pf, 0x3_1000);
        assert_eq!(
            m.guest_mmap(p2, 0x1000, PROT_R, 0x1000 | 0x10, -1),
            Ok(p2),
            "MAP_FIXED replaces"
        );
        assert_eq!(m.prot_at(p2) & (PROT_R | PROT_W | PROT_X), PROT_R);
        // vm_allocate core: size is a VALUE; rounded size reported.
        let (va, rounded) = m
            .guest_vm_allocate(0, 0x1800, 1)
            .expect("vm_allocate anywhere");
        assert_eq!(va, 0x3_5000);
        assert_eq!(rounded, 0x2000);
        assert_eq!(
            m.prot_at(va) & (PROT_R | PROT_W | PROT_X),
            PROT_R | PROT_W | PROT_X
        );
        assert_eq!(
            m.guest_vm_allocate(0, 0, 1),
            Err(4),
            "size 0 -> KERN_INVALID_ARGUMENT"
        );
        assert_eq!(
            m.guest_vm_allocate(0, 0x1000_0000, 1),
            Err(3),
            "window exhausted -> KERN_NO_SPACE"
        );
        assert_eq!(
            m.guest_vm_allocate(0, u64::MAX, 1),
            Err(4),
            "size overflow -> KERN_INVALID_ARGUMENT"
        );
        // Fixed vm_allocate at an occupied address -> NO_SPACE,
        // with OVERWRITE it replaces.
        assert_eq!(m.guest_vm_allocate(p2, 0x1000, 0), Err(3));
        assert_eq!(
            m.guest_vm_allocate(p2, 0x1000, 0x4000),
            Ok((p2, 0x1000)),
            "OVERWRITE replaces"
        );
        // vm_deallocate: Mach codes (1 = KERN_INVALID_ADDRESS);
        // size 0 succeeds.
        assert_eq!(m.vm_deallocate_range(va, 0x2000), Ok(()));
        assert_eq!(
            m.vm_deallocate_range(va, 0x2000),
            Err(1),
            "double deallocate"
        );
        assert_eq!(m.vm_deallocate_range(va, 0), Ok(()), "size 0 succeeds");
        // vm_protect max semantics (XNU first pass, both modes):
        // the requested prot must fit the CURRENT maximum -
        // vm_protect can lower a maximum but never raise it.
        // p3 starts RW with max RWX (mmap modelled default).
        assert_eq!(
            m.vm_protect_range(p3, 0x1000, true, PROT_R | PROT_W),
            Ok(()),
            "set_maximum RW is a subset of RWX: lowers max to RW"
        );
        assert_eq!(
            m.vm_protect_range(p3, 0x1000, false, PROT_R | PROT_X),
            Err(2),
            "X exceeds max RW -> KERN_PROTECTION_FAILURE"
        );
        assert_eq!(
            m.prot_at(p3) & (PROT_R | PROT_W | PROT_X),
            PROT_R | PROT_W,
            "unchanged on failure"
        );
        // POSIX mprotect goes through the same vm_map_protect
        // first pass (set_maximum=FALSE): EACCES, no mutation.
        assert_eq!(
            m.mprotect_range(p3, 0x1000, PROT_R | PROT_X),
            Err(13),
            "mprotect beyond max -> EACCES"
        );
        assert_eq!(m.prot_at(p3) & (PROT_R | PROT_W | PROT_X), PROT_R | PROT_W);
        assert_eq!(
            m.vm_protect_range(p3, 0x1000, true, PROT_R | PROT_X),
            Err(2),
            "set_maximum cannot RAISE the maximum (XNU first pass)"
        );
        assert_eq!(
            m.vm_protect_range(p3, 0x1000, true, PROT_R),
            Ok(()),
            "set_maximum R lowers max to R"
        );
        assert_eq!(
            m.prot_at(p3) & (PROT_R | PROT_W | PROT_X),
            PROT_R,
            "set_maximum clamps current (new & old)"
        );
        assert_eq!(
            m.vm_protect_range(p3, 0x1000, false, PROT_R | PROT_X),
            Err(2),
            "max is now R only"
        );
        assert_eq!(m.mprotect_range(p3, 0x1000, PROT_R | PROT_W), Err(13));
        assert_eq!(m.vm_protect_range(p3, 0x1000, false, PROT_R), Ok(()));
        assert_eq!(
            m.vm_protect_range(p3, 0, false, PROT_R),
            Ok(()),
            "size 0 succeeds"
        );
        assert_eq!(
            m.vm_protect_range(0x3_7000, 0x1000, false, PROT_R),
            Err(1),
            "unmapped -> KERN_INVALID_ADDRESS"
        );
        assert_eq!(
            m.vm_protect_range(p3, 0x1000, false, 0x8),
            Err(4),
            "bad prot -> KERN_INVALID_ARGUMENT"
        );
        assert_eq!(
            m.vm_protect_range(p3 + 1, 0x1000, false, PROT_R),
            Err(4),
            "misaligned"
        );
    }

    #[test]
    fn mmap_alloc_guest_page_alignment() {
        // 16 KiB guest-visible pages over the 4 KiB bitmap: mmap
        // results are guest-page aligned, lengths round to guest
        // pages, and munmap/mprotect alignment uses the guest page.
        let mut m = mem();
        m.guest_page = 16384;
        let p1 = m
            .guest_mmap(0, 0x1000, PROT_R | PROT_W, 0x1000, -1)
            .expect("16k mmap1");
        assert_eq!(p1, 0x3_0000);
        assert_eq!(
            m.prot_at(p1 + 0x3000) & PROT_MAPPED,
            PROT_MAPPED,
            "whole guest page mapped"
        );
        let p2 = m
            .guest_mmap(0, 0x4000, PROT_R | PROT_W, 0x1000, -1)
            .expect("16k mmap2");
        assert_eq!(p2, 0x3_4000, "next guest page after the first");
        assert_eq!(
            m.guest_mmap(0, 0x4000, PROT_R, 0x1000, -1),
            Err(12),
            "window exhausted"
        );
        assert_eq!(
            m.munmap_range(p1 + 0x1000, 0x1000),
            Err(22),
            "not guest-page aligned"
        );
        assert_eq!(m.munmap_range(p1, 0x4000), Ok(()));
        // The freed guest page is reusable (p2 still holds the
        // second guest page, so only 16 KiB fits).
        let p3 = m
            .guest_mmap(0, 0x4000, PROT_R, 0x1000, -1)
            .expect("16k mmap3");
        assert_eq!(p3, 0x3_0000);
    }

    #[test]
    fn footprint_read_helpers_cross_pages() {
        let mut m = mem();
        // Pages: 0x10000 RX, 0x11000 RW, 0x12000 unmapped.
        m.write_bytes(0x1_0FF8, &[0u8; 8]).unwrap_err(); // RX page: host write faults too
        m.write_bytes(0x1_1FF0, &[0x11u8; 16]).unwrap();
        // Cross-page read RX->RW (both R) succeeds.
        assert!(m.read_u64(0x1_0FFC).is_ok());
        assert!(m.read_u32(0x1_0FFE).is_ok());
        // Cross-page read RW->unmapped faults on every helper.
        assert!(m.read_u64(0x1_1FFC).is_err());
        assert!(m.read_u32(0x1_1FFE).is_err());
        assert!(m.read_bytes(0x1_1FF0, 32).is_err());
        // Failed cross-page write leaves the RW side untouched.
        let before = m.read_bytes(0x1_1FF0, 16).unwrap();
        assert!(m.write_bytes(0x1_1FF0, &[0x22u8; 32]).is_err());
        assert_eq!(m.read_bytes(0x1_1FF0, 16).unwrap(), before);
    }

    #[test]
    fn cstring_helpers_stop_at_inaccessible_page() {
        let mut m = mem();
        m.write_bytes(0x1_1000, b"hello\0ignored").unwrap();
        assert_eq!(m.read_cstring(0x1_1000).as_deref(), Some("hello"));
        // Unterminated string running into the unmapped guard page
        // returns None instead of reading across it.
        m.write_bytes(0x1_1FF0, &[b'A'; 16]).unwrap();
        assert_eq!(m.read_cstring(0x1_1FF0), None);
        // Empty string on the RX page (first byte 0) is Some("").
        assert_eq!(m.read_cstring(0x1_0000).as_deref(), Some(""));
        // Unmapped start is None.
        assert_eq!(m.read_cstring(0x1_2000), None);
    }

    #[test]
    fn mprotect_enforces_existing_max_cycle21_2() {
        // XNU vm_map_protect first pass: POSIX mprotect (and
        // vm_protect) may not exceed a page's existing maximum.
        // Fixture: 0x10000 RX/max-RX, 0x11000 RW/max-RW.
        let mut m = mem();
        assert_eq!(
            m.mprotect_range(0x1_1000, 0x1000, PROT_R | PROT_X),
            Err(13),
            "EACCES beyond max RW"
        );
        assert_eq!(
            m.prot_at(0x1_1000) & (PROT_R | PROT_W | PROT_X),
            PROT_R | PROT_W,
            "unchanged on EACCES"
        );
        assert_eq!(m.mprotect_range(0x1_1000, 0x1000, PROT_X), Err(13));
        assert_eq!(
            m.mprotect_range(0x1_1000, 0x1000, PROT_R),
            Ok(()),
            "subset of max RW"
        );
        assert_eq!(
            m.mprotect_range(0x1_0000, 0x1000, PROT_R | PROT_W),
            Err(13),
            "W beyond max RX"
        );
        assert_eq!(m.prot_at(0x1_0000) & PROT_X, PROT_X, "RX page unchanged");
        assert_eq!(m.mprotect_range(0x1_0000, 0x1000, PROT_R), Ok(()));
        // vm_protect set_maximum cannot raise max either (XNU).
        let mut m = mem();
        assert_eq!(
            m.vm_protect_range(0x1_1000, 0x1000, true, PROT_R | PROT_W | PROT_X),
            Err(2),
            "raise max RW->RWX rejected"
        );
        assert_eq!(m.max_prot_at(0x1_1000), PROT_R | PROT_W, "max unchanged");
        assert_eq!(
            m.vm_protect_range(0x1_1000, 0x1000, true, PROT_R),
            Ok(()),
            "lower max RW->R"
        );
        assert_eq!(m.max_prot_at(0x1_1000), PROT_R);
        assert_eq!(
            m.prot_at(0x1_1000) & (PROT_R | PROT_W | PROT_X),
            PROT_R,
            "current clamped to R"
        );
    }
}
