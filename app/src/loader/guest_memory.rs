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

/// Flat guest memory from the lowest segment address to the stack top.
/// Segments are mapped at their preferred addresses; gaps read as zero.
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
    /// `freeze_protection`, once loading is complete.
    pub(crate) protected: Vec<(u64, u64)>,
    pub(crate) protection_frozen: bool,
}

impl GuestMemory {
    pub fn stack_top(&self) -> u64 {
        self.stack_top
    }

    pub fn stack_floor(&self) -> u64 {
        self.stack_floor
    }

    /// Grow the backing store (zero-filled) to cover `end_va`.
    pub fn ensure_end(&mut self, end_va: u64) {
        if end_va > self.base
            && let Ok(need) = usize::try_from(end_va - self.base)
            && need > self.data.len()
        {
            self.data.resize(need, 0);
        }
    }

    fn offset(&self, va: u64) -> Result<usize, MemoryFault> {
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

    fn check_writable(&self, va: u64, len: usize) -> Result<(), MemoryFault> {
        if !self.protection_frozen {
            return Ok(());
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

pub const HEAP_CAPACITY: u64 = 16 * 1024 * 1024;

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
