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
    pub(crate) perm: Vec<u8>,
}

impl GuestMemory {
    pub fn stack_top(&self) -> u64 {
        self.stack_top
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
        let off = self.offset(va)?;
        let b = self
            .data
            .get(off..off + 4)
            .ok_or(MemoryFault { addr: va })?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_u64(&self, va: u64) -> Result<u64, MemoryFault> {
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
        let off = self.offset(va)?;
        let end = off.checked_add(len).ok_or(MemoryFault { addr: va })?;
        self.data
            .get(off..end)
            .map(<[u8]>::to_vec)
            .ok_or(MemoryFault { addr: va })
    }

    pub fn read_cstring(&self, va: u64) -> Option<String> {
        let off = self.offset(va).ok()?;
        let rest = self.data.get(off..)?;
        let slice = &rest[..rest.len().min(4096)];
        let end = slice.iter().position(|&b| b == 0)?;
        String::from_utf8(slice[..end].to_vec()).ok()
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
                self.perm[idx] |= bits;
            } else {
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
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> GuestMemory {
        let mut m = GuestMemory {
            base: 0x1_0000,
            data: vec![0u8; 0x3_0000],
            stack_top: 0x4_0000,
            stack_floor: 0x3_0000,
            protected: Vec::new(),
            protection_frozen: false,
            perm: Vec::new(),
        };
        m.build_perm();
        // Page 0x10000: RX; page 0x11000: RW; page 0x12000: unmapped.
        m.set_range_prot(0x1_0000, 0x1_1000, PROT_R | PROT_X, true);
        m.set_range_prot(0x1_1000, 0x1_2000, PROT_R | PROT_W, true);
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
}
