//! Guest malloc arena (Cycle 21, SD-15): a reusable free-list
//! allocator over the dedicated guest-heap sub-region of the span.
//!
//! Layout: the arena is `[arena_start, arena_end)` inside the
//! 16 MiB heap window (the lower 4 MiB is the internal runtime
//! bump region - see `INTERNAL_HEAP_BYTES`). The first 16 bytes
//! hold the free-list head (next-free header VA). Every block has
//! a 16-byte header: word0 = total size (multiple of 16) with
//! bit0 = allocated flag; word1 = magic for allocated blocks or
//! next-free header VA for free blocks. Payloads are 16-byte
//! aligned (Darwin arm64 malloc alignment). Allocation is
//! first-fit with splitting; frees coalesce with both physical
//! neighbours. Capacity is FIXED (the arena): exhaustion returns
//! NULL - the guest-visible malloc failure contract - rather
//! than growing the span (which would stale host pointers).
//!
//! Separation of concerns: internal runtime objects (ObjC/Swift
//! metadata, fabricated strings) come from the bump allocator
//! (`LoadedImage::alloc`) in the internal sub-region and are
//! never freed through here; `guest_free` of a non-arena or
//! invalid-header pointer is ignored rather than corrupting the
//! arena (guest double-free/foreign-free is UB, but the arena
//! must survive it). Address reuse patterns are deliberately not
//! guaranteed beyond non-overlap and alignment.

use super::LoadedImage;

const MAGIC_ALLOC: u64 = 0x4748_414C_4C4F_4331;
const HEADER_BYTES: u64 = 16;
const MIN_BLOCK: u64 = 32;
const ALLOC_BIT: u64 = 1;

fn align16(x: u64) -> u64 {
    x.div_ceil(16) * 16
}

/// Checked 16-byte alignment for guest sizes (Cycle 23 MEM-05):
/// guest-controlled sizes near u64::MAX must fail as NULL, never
/// wrap to a small allocation or panic the host.
fn align16_checked(x: u64) -> Option<u64> {
    x.checked_add(15).map(|v| v & !15)
}

impl LoadedImage {
    fn arena_word(&self, va: u64) -> u64 {
        self.memory.read_u64(va).unwrap_or(0)
    }

    fn arena_write(&mut self, va: u64, v: u64) {
        let _ = self.memory.write_u64(va, v);
    }

    /// Lazily initialise the arena: one free block spanning the
    /// whole arena behind the 16-byte list-head cell.
    fn arena_ensure(&mut self) {
        if self.arena_ready {
            return;
        }
        self.arena_ready = true;
        let first = self.arena_start + HEADER_BYTES;
        let size = self.arena_end - first;
        // Uniform list layout: every link (head cell included)
        // stores its successor at +8.
        self.arena_write(self.arena_start + 8, first);
        self.arena_write(first, size & !ALLOC_BIT);
        self.arena_write(first + 8, 0);
    }

    /// Insert the (already header-written) free block at `hdr`
    /// into the free list and coalesce with both physical
    /// neighbours. `hdr`'s word0 must hold its total size with
    /// ALLOC_BIT clear before calling.
    fn arena_release(&mut self, mut hdr: u64) {
        // Merge with the next physical block when free.
        let size = self.arena_word(hdr) & !ALLOC_BIT;
        let next = hdr + size;
        if next < self.arena_end {
            let nword = self.arena_word(next);
            if nword & ALLOC_BIT == 0 && nword & !ALLOC_BIT > 0 {
                // Unlink `next` from the free list.
                let mut link = self.arena_start;
                loop {
                    let nxt = self.arena_word(link + 8);
                    if nxt == 0 {
                        break;
                    }
                    if nxt == next {
                        self.arena_write(link + 8, self.arena_word(next + 8));
                        break;
                    }
                    link = nxt;
                }
                let merged = size + (nword & !ALLOC_BIT);
                self.arena_write(hdr, merged & !ALLOC_BIT);
            }
        }
        // Merge with the previous physical block when free:
        // scan physical blocks from the arena start.
        let mut prev: Option<u64> = None;
        let mut cur = self.arena_start + HEADER_BYTES;
        while cur < hdr {
            let csize = self.arena_word(cur) & !ALLOC_BIT;
            if csize == 0 {
                break;
            }
            if cur + csize == hdr {
                prev = Some(cur);
                break;
            }
            cur += csize;
        }
        if let Some(prev) = prev.filter(|&p| self.arena_word(p) & ALLOC_BIT == 0) {
            // Unlink prev from the free list, absorb hdr into it.
            let mut link = self.arena_start;
            loop {
                let nxt = self.arena_word(link + 8);
                if nxt == 0 {
                    break;
                }
                if nxt == prev {
                    self.arena_write(link + 8, self.arena_word(prev + 8));
                    break;
                }
                link = nxt;
            }
            let merged = (self.arena_word(prev) & !ALLOC_BIT) + (self.arena_word(hdr) & !ALLOC_BIT);
            self.arena_write(prev, merged & !ALLOC_BIT);
            hdr = prev;
        }
        // Push at list head.
        let head = self.arena_word(self.arena_start + 8);
        self.arena_write(hdr + 8, head);
        self.arena_write(self.arena_start + 8, hdr);
    }

    /// Guest `malloc`: first-fit free-list allocation.
    /// Returns 0 (NULL) on arena exhaustion.
    pub fn guest_malloc(&mut self, size: u64) -> u64 {
        self.arena_ensure();
        let Some(need) = size
            .max(16)
            .checked_add(HEADER_BYTES)
            .and_then(align16_checked)
        else {
            return 0; // size overflow -> NULL (never wrap/panic)
        };
        let mut link = self.arena_start;
        loop {
            let cur = self.arena_word(link + 8);
            if cur == 0 {
                return 0;
            }
            let total = self.arena_word(cur) & !ALLOC_BIT;
            if total >= need {
                let nxt = self.arena_word(cur + 8);
                let remainder = total - need;
                if remainder >= MIN_BLOCK {
                    // Split: remainder becomes a free block.
                    let rem = cur + need;
                    self.arena_write(rem, remainder & !ALLOC_BIT);
                    self.arena_write(rem + 8, nxt);
                    self.arena_write(link + 8, rem);
                    self.arena_write(cur, need | ALLOC_BIT);
                } else {
                    self.arena_write(link + 8, nxt);
                    self.arena_write(cur, total | ALLOC_BIT);
                }
                self.arena_write(cur + 8, MAGIC_ALLOC);
                return cur + HEADER_BYTES;
            }
            link = cur;
        }
    }

    /// Guest `free`: release an arena block (foreign/invalid/
    /// double frees are ignored - see module docs).
    pub fn guest_free(&mut self, ptr: u64) {
        if ptr == 0 {
            return;
        }
        self.arena_ensure();
        if ptr < self.arena_start + HEADER_BYTES || ptr >= self.arena_end {
            return;
        }
        let hdr = ptr - HEADER_BYTES;
        let w0 = self.arena_word(hdr);
        if w0 & ALLOC_BIT == 0 {
            return; // double free
        }
        if self.arena_word(hdr + 8) != MAGIC_ALLOC {
            return; // foreign/corrupt header
        }
        self.arena_write(hdr, w0 & !ALLOC_BIT);
        self.arena_release(hdr);
    }

    /// Usable payload capacity of an arena block at `ptr`
    /// (header already validated by the caller), else None.
    fn arena_capacity(&self, ptr: u64) -> Option<u64> {
        if ptr < self.arena_start + HEADER_BYTES || ptr >= self.arena_end {
            return None;
        }
        let hdr = ptr - HEADER_BYTES;
        let w0 = self.arena_word(hdr);
        if w0 & ALLOC_BIT == 0 || self.arena_word(hdr + 8) != MAGIC_ALLOC {
            return None;
        }
        Some((w0 & !ALLOC_BIT) - HEADER_BYTES)
    }

    /// Guest `malloc_size` for arena pointers; None = not ours.
    pub(crate) fn guest_malloc_size(&self, ptr: u64) -> Option<u64> {
        self.arena_capacity(ptr)
    }

    /// Guest `calloc`: overflow-checked, zero-initialised.
    pub fn guest_calloc(&mut self, nmemb: u64, size: u64) -> u64 {
        let Some(total) = nmemb.checked_mul(size) else {
            return 0;
        };
        let ptr = self.guest_malloc(total);
        if ptr != 0 && total > 0 {
            let _ = self.memory.write_bytes(ptr, &vec![0u8; total as usize]);
        }
        ptr
    }

    /// Guest `realloc`: shrink in place (splitting the tail),
    /// grow by move (original preserved on failure). Size 0 frees
    /// and returns NULL (documented policy choice).
    pub fn guest_realloc(&mut self, ptr: u64, new_size: u64) -> u64 {
        if ptr == 0 {
            return self.guest_malloc(new_size);
        }
        if new_size == 0 {
            self.guest_free(ptr);
            return 0;
        }
        self.arena_ensure();
        let Some(cap) = self.arena_capacity(ptr) else {
            // Foreign/internal pointer: allocate fresh and copy
            // what the internal size table knows (leaks the old
            // internal block - the bump region never reuses).
            let new_ptr = self.guest_malloc(new_size);
            if new_ptr == 0 {
                return 0;
            }
            let old = self.malloc_sizes.get(&ptr).copied().unwrap_or(0);
            let copy = old.min(new_size) as usize;
            if copy > 0
                && let Ok(bytes) = self.memory.read_bytes(ptr, copy)
            {
                let _ = self.memory.write_bytes(new_ptr, &bytes);
            }
            return new_ptr;
        };
        let hdr = ptr - HEADER_BYTES;
        let total = self.arena_word(hdr) & !ALLOC_BIT;
        let Some(need) = new_size
            .max(16)
            .checked_add(HEADER_BYTES)
            .and_then(align16_checked)
        else {
            return 0; // overflow: original block untouched
        };
        if need <= total {
            let remainder = total - need;
            if remainder >= MIN_BLOCK {
                self.arena_write(hdr, need | ALLOC_BIT);
                let rem = hdr + need;
                self.arena_write(rem, remainder & !ALLOC_BIT);
                self.arena_write(rem + 8, 0);
                self.arena_release(rem);
            }
            return ptr;
        }
        let new_ptr = self.guest_malloc(new_size);
        if new_ptr == 0 {
            return 0;
        }
        let copy = cap.min(new_size) as usize;
        if copy > 0
            && let Ok(bytes) = self.memory.read_bytes(ptr, copy)
        {
            let _ = self.memory.write_bytes(new_ptr, &bytes);
        }
        self.guest_free(ptr);
        new_ptr
    }
}

#[cfg(test)]
mod tests {
    use super::super::{guest_memory::HEAP_CAPACITY, load_images};
    use crate::macho::MachO;
    use std::collections::BTreeMap;

    fn image() -> super::super::LoadedImage {
        let macho = MachO::parse(
            crate::translator::bench::synth_macho(&[0xD65F03C0]),
            "synth",
        )
        .expect("synth macho");
        load_images(&macho, "synth", &[]).expect("load synth")
    }

    /// MEM-05: guest-controlled huge sizes must return NULL
    /// (original block preserved on realloc failure), never wrap
    /// to a small allocation or panic the host in debug builds.
    #[test]
    fn guest_heap_size_overflow_returns_null() {
        let mut img = image();
        assert_eq!(img.guest_malloc(u64::MAX - 8), 0, "malloc overflow -> NULL");
        assert_eq!(img.guest_malloc(u64::MAX - 15), 0);
        assert_eq!(img.guest_malloc(u64::MAX), 0);
        let p = img.guest_malloc(32);
        assert_ne!(p, 0);
        fill(&mut img, p, 32, 0xCD);
        assert_eq!(
            img.guest_realloc(p, u64::MAX - 8),
            0,
            "realloc overflow -> NULL"
        );
        assert!(check(&img, p, 32, 0xCD), "original block untouched");
        assert!(
            img.guest_malloc_size(p).is_some(),
            "original still allocated"
        );
        img.guest_free(p);
        assert_eq!(
            img.guest_calloc(1 << 32, 1 << 32),
            0,
            "calloc product overflow"
        );
        assert_eq!(
            img.guest_calloc(1, u64::MAX - 8),
            0,
            "calloc huge -> NULL via malloc"
        );
    }

    fn fill(img: &mut super::super::LoadedImage, ptr: u64, size: u64, byte: u8) {
        let _ = img.memory.write_bytes(ptr, &vec![byte; size as usize]);
    }

    fn check(img: &super::super::LoadedImage, ptr: u64, size: u64, byte: u8) -> bool {
        match img.memory.read_bytes(ptr, size as usize) {
            Ok(b) => b.iter().all(|&x| x == byte),
            Err(_) => false,
        }
    }

    #[test]
    fn guest_heap_basic_ops() {
        let mut img = image();
        let p = img.guest_malloc(100);
        assert_ne!(p, 0);
        assert_eq!(p % 16, 0, "16-byte alignment");
        fill(&mut img, p, 100, 0xAB);
        assert!(check(&img, p, 100, 0xAB));
        assert!(img.guest_malloc_size(p).unwrap() >= 100);
        // calloc zeroes and overflow-checks.
        let c = img.guest_calloc(10, 10);
        assert_ne!(c, 0);
        assert!(check(&img, c, 100, 0));
        assert_eq!(img.guest_calloc(u64::MAX, 2), 0, "calloc overflow -> NULL");
        // realloc grow preserves, shrink keeps prefix.
        let q = img.guest_realloc(p, 500);
        assert_ne!(q, 0);
        assert!(check(&img, q, 100, 0xAB));
        let r = img.guest_realloc(q, 50);
        assert_eq!(r, q, "shrink in place");
        assert!(check(&img, r, 50, 0xAB));
        // realloc(NULL) = malloc; realloc(p,0) frees -> NULL.
        let s = img.guest_realloc(0, 32);
        assert_ne!(s, 0);
        assert_eq!(img.guest_realloc(s, 0), 0);
        // double free / foreign free are tolerated.
        img.guest_free(r);
        img.guest_free(r);
        img.guest_free(0x1000_0000);
        img.guest_free(0);
    }

    #[test]
    fn guest_heap_stress_deterministic() {
        let mut img = image();
        let mut live: BTreeMap<u64, (u64, u8)> = BTreeMap::new();
        let mut rng: u64 = 0x853C_49E6_748F_EA9B;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for iter in 0..4000u64 {
            let op = next() % 100;
            if live.is_empty() || op < 45 {
                let size = match next() % 20 {
                    0 => 200_000 + next() % 100_000,
                    _ => next() % 4096,
                };
                let p = img.guest_malloc(size);
                if p != 0 {
                    assert_eq!(p % 16, 0);
                    assert!(!live.contains_key(&p), "duplicate live ptr");
                    let byte = (iter % 250) as u8 + 1;
                    fill(&mut img, p, size, byte);
                    live.insert(p, (size, byte));
                }
            } else if op < 75 {
                // realloc a random live block
                let keys: Vec<u64> = live.keys().copied().collect();
                let p = keys[(next() as usize) % keys.len()];
                let (old_size, byte) = live[&p];
                let new_size = next() % 8192;
                let q = img.guest_realloc(p, new_size);
                if new_size == 0 {
                    assert_eq!(q, 0);
                    live.remove(&p);
                } else if q != 0 {
                    assert!(
                        check(&img, q, old_size.min(new_size), byte),
                        "realloc preserves"
                    );
                    if q != p {
                        live.remove(&p);
                    }
                    fill(&mut img, q, new_size, byte);
                    live.insert(q, (new_size, byte));
                } else {
                    assert!(check(&img, p, old_size, byte), "failed realloc preserves");
                }
            } else {
                let keys: Vec<u64> = live.keys().copied().collect();
                let p = keys[(next() as usize) % keys.len()];
                img.guest_free(p);
                live.remove(&p);
            }
            if iter % 256 == 0 {
                // No overlaps among live blocks; contents intact.
                let mut ranges: Vec<(u64, u64)> =
                    live.iter().map(|(&p, &(s, _))| (p, p + s)).collect();
                ranges.sort();
                for w in ranges.windows(2) {
                    assert!(w[0].1 <= w[1].0, "overlapping live blocks");
                }
                for (&p, &(s, b)) in &live {
                    assert!(check(&img, p, s, b), "live block corrupted");
                }
            }
        }
        // Free everything: the arena must coalesce back to one
        // block big enough for a near-capacity allocation.
        for &p in live.keys().collect::<Vec<_>>().iter() {
            img.guest_free(*p);
        }
        let big = img.guest_malloc(HEAP_CAPACITY - 4 * 1024 * 1024 - 4096);
        assert_ne!(big, 0, "arena coalesces after freeing all");
        img.guest_free(big);
        // Exhaustion returns NULL, then a freed block is reusable.
        let mut held = Vec::new();
        loop {
            let p = img.guest_malloc(64 * 1024);
            if p == 0 {
                break;
            }
            held.push(p);
        }
        assert!(!held.is_empty());
        let first = held[0];
        img.guest_free(first);
        assert_ne!(img.guest_malloc(64 * 1024), 0, "freed space reusable");
    }

    #[test]
    fn guest_heap_coalesce_unlink_regression() {
        // Regression (found via Stremio endpoint): free-list
        // traversals must read successor pointers at +8 for block
        // links (word0 is the SIZE). Wrong-offset walks truncated
        // the list and coalescing left dead blocks linked,
        // handing out overlapping allocations.
        let mut img = image();
        let p1 = img.guest_malloc(64);
        let p2 = img.guest_malloc(64);
        let p3 = img.guest_malloc(64);
        assert!(p1 != 0 && p2 != 0 && p3 != 0);
        fill(&mut img, p3, 64, 0x77);
        img.guest_free(p2);
        img.guest_free(p1); // must merge with the free p2 block
        // The merged block (p1..p3) is reused for a 120-byte request.
        let p4 = img.guest_malloc(120);
        assert_eq!(p4, p1, "merged block reused at head");
        fill(&mut img, p4, 120, 0x42);
        assert!(check(&img, p3, 64, 0x77), "neighbour block untouched");
        // Freeing p3 then p4 coalesces the whole span back.
        img.guest_free(p3);
        img.guest_free(p4);
        let big = img.guest_malloc(128 * 1024);
        assert_ne!(big, 0, "full coalescing after freeing neighbours");
        img.guest_free(big);
    }
}
