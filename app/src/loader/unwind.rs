//! DWARF `.eh_frame` unwinding and the Itanium two-phase
//! raise/resume protocol (Cycle 22).
//!
//! Modelled on the ARM DDI0487 ABI and the LLVM libunwind/libc++abi
//! algorithms (pinned local corpus): `_Unwind_RaiseException` runs
//! a search phase (personality routines consulted per frame; the
//! first handler frame's SP is recorded in the exception object's
//! `private_2`), then a cleanup phase that installs landing-pad
//! contexts frame by frame; landing pads either resume the unwind
//! via `_Unwind_Resume` or handle the exception. Personality
//! routines in the guest images resolve (through GOT slots) to the
//! imported `__gxx_personality_v0` / `__objc_personality_v0`, which
//! are implemented host-side below (LSDA scan); guest-defined
//! personalities are passed through (documented limitation).
//! Frame walking executes the DWARF CFI program (CIE initial +
//! FDE instructions) with a stack-machine expression evaluator.

use std::collections::HashMap;

use super::LoadedImage;

/// `_Unwind_Reason_Code` values (Itanium ABI).
pub const URC_NO_REASON: u32 = 0;
pub const URC_FATAL_PHASE2_ERROR: u32 = 2;
pub const URC_FATAL_PHASE1_ERROR: u32 = 3;
pub const URC_END_OF_STACK: u32 = 5;

/// Exception class word offset in `_Unwind_Exception`.
const EXC_CLASS: u64 = 0;
const EXC_PRIVATE_1: u64 = 16;
const EXC_PRIVATE_2: u64 = 24;
/// libc++abi native C++ exception class ("CLNGC++\0").
const C_PlusPlus_CLASS: u64 = 0x434C_4E47_432B_2B00;
const VENDOR_LANGUAGE_MASK: u64 = 0xFFFF_FFFF_FFFF_FF00;

/// Architectural registers for unwinding (DWARF numbering:
/// 0-28 = x0-x28, 29 = fp, 30 = lr, 31 = sp, 32 = pc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnwindRegs {
    pub gpr: [u64; 31],
    pub sp: u64,
    pub pc: u64,
}

impl UnwindRegs {
    pub fn get(&self, reg: u32) -> u64 {
        match reg {
            0..=30 => self.gpr[reg as usize],
            31 => self.sp,
            32 => self.pc,
            _ => 0,
        }
    }
    pub fn set(&mut self, reg: u32, v: u64) {
        match reg {
            0..=30 => self.gpr[reg as usize] = v,
            31 => self.sp = v,
            32 => self.pc = v,
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnwindOutcome {
    /// Landing pad installed in `regs` (pc/x0/x1 set); resume guest.
    Installed,
    /// Stack exhausted with no handler: return this reason code
    /// to the guest caller of `_Unwind_RaiseException`.
    EndOfStack(u32),
    /// Fatal unwind error: backend abort path (guest _abort ≡ 134).
    FatalAbort,
}

#[derive(Debug, Clone, PartialEq)]
enum Rule {
    Undefined,
    SameValue,
    Offset(i64),
    ValOffset(i64),
    Register(u32),
    Expr((usize, usize)),
    ValExpr((usize, usize)),
}

#[derive(Clone)]
struct FrameState {
    cfa_reg: u32,
    cfa_offset: i64,
    cfa_expr: Option<(usize, usize)>,
    saved: HashMap<u32, Rule>,
    ra_signed: bool,
}

impl Default for FrameState {
    fn default() -> Self {
        FrameState {
            cfa_reg: 31,
            cfa_offset: 0,
            cfa_expr: None,
            saved: HashMap::new(),
            ra_signed: false,
        }
    }
}

#[derive(Debug)]
struct CieInfo {
    code_align: u64,
    data_align: i64,
    ret_reg: u32,
    pers: Option<(u64, bool)>, // (value, indirect)
    lsda_enc: Option<u8>,
    fde_enc: u8,
    init_off: usize,
    init_end: usize,
}

#[derive(Debug)]
struct FdeInfo {
    init: u64,
    range: u64,
    cie: usize,
    lsda: Option<(u64, bool)>,
    instr_off: usize,
    instr_end: usize,
}

#[derive(Debug)]
struct EhImage {
    blob: Vec<u8>,
    blob_va: u64,
    text_base: u64,
    data_base: u64,
    cies: Vec<CieInfo>,
    fdes: Vec<FdeInfo>,
}

#[derive(Debug, Default)]
pub(crate) struct EhIndex {
    images: Vec<EhImage>,
    /// (init_loc, image_idx, fde_idx) sorted by init_loc.
    sorted: Vec<(u64, usize, usize)>,
}

fn read_uleb(b: &[u8], mut p: usize) -> Option<(u64, usize)> {
    let mut r: u64 = 0;
    let mut sh = 0u32;
    loop {
        let x = *b.get(p)?;
        p += 1;
        r |= u64::from(x & 0x7F) << sh;
        sh += 7;
        if x & 0x80 == 0 {
            return Some((r, p));
        }
        if sh > 63 {
            return None;
        }
    }
}

fn read_sleb(b: &[u8], mut p: usize) -> Option<(i64, usize)> {
    let mut r: i64 = 0;
    let mut sh = 0u32;
    loop {
        let x = *b.get(p)?;
        p += 1;
        r |= i64::from(x & 0x7F) << sh;
        sh += 7;
        if x & 0x80 == 0 {
            if sh < 64 && x & 0x40 != 0 {
                r |= -1i64 << sh;
            }
            return Some((r, p));
        }
        if sh > 63 {
            return None;
        }
    }
}

/// Read a DW_EH_PE encoded pointer at blob offset `p`.
/// Returns (value, indirect, next). `func_base` resolves funcrel.
fn read_encoded(
    blob: &[u8],
    p: usize,
    enc: u8,
    blob_va: u64,
    text_base: u64,
    data_base: u64,
    func_base: u64,
) -> Option<(u64, bool, usize)> {
    let app = enc & 0x70;
    let fmt = enc & 0x0F;
    let field_va = blob_va + p as u64;
    let (raw, next): (i128, usize) = match fmt {
        0x00 => {
            let v = i64::from_le_bytes(blob.get(p..p + 8)?.try_into().ok()?);
            (i128::from(v), p + 8)
        }
        0x01 => {
            let (v, n) = read_uleb(blob, p)?;
            (v as i128, n)
        }
        0x02 => (
            i128::from(u16::from_le_bytes(blob.get(p..p + 2)?.try_into().ok()?)),
            p + 2,
        ),
        0x03 => (
            i128::from(u32::from_le_bytes(blob.get(p..p + 4)?.try_into().ok()?)),
            p + 4,
        ),
        0x04 => (
            i128::from(
                u64::from_le_bytes(blob.get(p..p + 8)?.try_into().ok()?) as u128 as u64 as i64
                    as i128,
            ),
            p + 8,
        ),
        0x09 => {
            let (v, n) = read_sleb(blob, p)?;
            (i128::from(v), n)
        }
        0x0A => (
            i128::from(i16::from_le_bytes(blob.get(p..p + 2)?.try_into().ok()?)),
            p + 2,
        ),
        0x0B => (
            i128::from(i32::from_le_bytes(blob.get(p..p + 4)?.try_into().ok()?)),
            p + 4,
        ),
        0x0C => (
            i128::from(i64::from_le_bytes(blob.get(p..p + 8)?.try_into().ok()?)),
            p + 8,
        ),
        _ => return None,
    };
    let base: i128 = match app {
        0x10 => i128::from(field_va),
        0x20 => i128::from(text_base),
        0x30 => i128::from(data_base),
        0x40 => i128::from(func_base),
        0x50 => return None, // aligned: unsupported here
        _ => 0,
    };
    let signed = fmt == 0x09 || fmt == 0x0A || fmt == 0x0B || fmt == 0x0C || fmt == 0x00;
    let _ = signed;
    Some(((base + raw) as u64, app & 0x80 != 0, next))
}

impl EhIndex {
    pub(crate) fn add_image(&mut self, blob: Vec<u8>, blob_va: u64, image_base: u64) {
        let img_idx = self.images.len();
        let mut img = EhImage {
            blob,
            blob_va,
            text_base: image_base,
            data_base: image_base,
            cies: Vec::new(),
            fdes: Vec::new(),
        };
        let mut cie_offsets: HashMap<usize, usize> = HashMap::new();
        let mut p = 0usize;
        while p + 8 <= img.blob.len() {
            let Some(len_u32) = img.blob.get(p..p + 4) else {
                break;
            };
            let length = u32::from_le_bytes(len_u32.try_into().unwrap()) as usize;
            if length == 0 || length == 0xFFFF_FFFF {
                break;
            }
            let entry_end = p + 4 + length;
            if entry_end > img.blob.len() {
                break;
            }
            let cie_id = i32::from_le_bytes(img.blob[p + 4..p + 8].try_into().unwrap());
            let body = p + 8;
            if cie_id == 0 {
                // CIE
                let mut q = body + 1; // version
                let aug_start = q;
                while q < entry_end && img.blob[q] != 0 {
                    q += 1;
                }
                let aug = String::from_utf8_lossy(&img.blob[aug_start..q]).into_owned();
                q += 1;
                let Some((code_align, nq)) = read_uleb(&img.blob, q) else {
                    break;
                };
                q = nq;
                let Some((data_align, nq)) = read_sleb(&img.blob, q) else {
                    break;
                };
                q = nq;
                let Some((ret_reg, nq)) = read_uleb(&img.blob, q) else {
                    break;
                };
                q = nq;
                let mut cie = CieInfo {
                    code_align: code_align.max(1),
                    data_align,
                    ret_reg: ret_reg as u32,
                    pers: None,
                    lsda_enc: None,
                    fde_enc: 0x1B,
                    init_off: q,
                    init_end: entry_end,
                };
                if aug.starts_with('z') {
                    let Some((auglen, nq)) = read_uleb(&img.blob, q) else {
                        break;
                    };
                    q = nq;
                    let aug_end = q + auglen as usize;
                    if aug.contains('P') {
                        let enc = img.blob[q];
                        q += 1;
                        if let Some((v, ind, nq2)) =
                            read_encoded(&img.blob, q, enc, blob_va, image_base, image_base, 0)
                        {
                            cie.pers = Some((v, ind));
                            q = nq2;
                        }
                    }
                    if aug.contains('L') {
                        cie.lsda_enc = Some(img.blob[q]);
                        q += 1;
                    }
                    if aug.contains('R') {
                        cie.fde_enc = img.blob[q];
                        q += 1;
                    }
                    cie.init_off = aug_end;
                }
                cie_offsets.insert(p, img.cies.len());
                img.cies.push(cie);
            } else {
                let cie_blob_off = (p + 4).checked_sub(cie_id as usize);
                let cie_idx = cie_blob_off.and_then(|o| cie_offsets.get(&o).copied());
                if let Some(cie_idx) = cie_idx {
                    let (fde_enc, lsda_enc) = {
                        let c = &img.cies[cie_idx];
                        (c.fde_enc, c.lsda_enc)
                    };
                    let mut q = body;
                    let init_enc =
                        read_encoded(&img.blob, q, fde_enc, blob_va, image_base, image_base, 0);
                    let parsed = init_enc.and_then(|(init_loc, _, nq)| {
                        q = nq;
                        // address_range: same format, no application.
                        let fmt = fde_enc & 0x0F;
                        let raw = match fmt {
                            0x00 => u64::from_le_bytes(img.blob.get(q..q + 8)?.try_into().ok()?),
                            0x02 => u64::from(u16::from_le_bytes(
                                img.blob.get(q..q + 2)?.try_into().ok()?,
                            )),
                            0x03 => u64::from(u32::from_le_bytes(
                                img.blob.get(q..q + 4)?.try_into().ok()?,
                            )),
                            0x04 => u64::from_le_bytes(img.blob.get(q..q + 8)?.try_into().ok()?),
                            0x0B => u64::from(u32::from_le_bytes(
                                img.blob.get(q..q + 4)?.try_into().ok()?,
                            )) as u64,
                            _ => return None,
                        };
                        q += match fmt {
                            0x00 | 0x04 => 8,
                            0x02 => 2,
                            _ => 4,
                        };
                        Some((init_loc, raw))
                    });
                    if let Some((init_loc, range)) = parsed {
                        let mut lsda = None;
                        let cie_is_z = img.cies[cie_idx].init_off > 0 && lsda_enc.is_some();
                        if cie_is_z {
                            if let Some((auglen, nq)) = read_uleb(&img.blob, q) {
                                q = nq;
                                let aug_start = q;
                                if let Some(enc) = lsda_enc {
                                    if let Some((v, ind, nq2)) = read_encoded(
                                        &img.blob, q, enc, blob_va, image_base, image_base,
                                        init_loc,
                                    ) {
                                        lsda = Some((v, ind));
                                        q = nq2;
                                    }
                                }
                                q = aug_start + auglen as usize;
                            }
                        }
                        let fde_idx = img.fdes.len();
                        img.fdes.push(FdeInfo {
                            init: init_loc,
                            range,
                            cie: cie_idx,
                            lsda,
                            instr_off: q,
                            instr_end: entry_end,
                        });
                        self.sorted.push((init_loc, img_idx, fde_idx));
                    }
                }
            }
            p = entry_end;
        }
        self.images.push(img);
        self.sorted.sort_by_key(|&(init, _, _)| init);
    }

    fn find_fde(&self, pc: u64) -> Option<(usize, usize)> {
        // Largest init <= pc with pc in [init, init+range).
        let target = pc.checked_sub(1)?;
        let mut lo = 0usize;
        let mut hi = self.sorted.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.sorted[mid].0 <= target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut i = lo;
        while i > 0 {
            i -= 1;
            let (init, img_idx, fde_idx) = self.sorted[i];
            let fde = &self.images[img_idx].fdes[fde_idx];
            if target < init + fde.range {
                return Some((img_idx, fde_idx));
            }
            // FDEs are non-overlapping per image; a gap to the
            // previous candidate means no covering FDE (earlier
            // ones end even lower). Stop at the first non-cover
            // in descending order only if ranges cannot overlap
            // across images (they cannot: images are disjoint).
            if fde.range > 0 && target >= init {
                // init <= target but target >= init+range: gap.
                return None;
            }
        }
        None
    }
}

struct EvalCtx<'a> {
    img: &'a LoadedImage,
    eh_img: &'a EhImage,
}

impl<'a> EvalCtx<'a> {
    fn raw_u64(&self, va: u64) -> Option<u64> {
        let off = va.checked_sub(self.img.memory.base)? as usize;
        let b = self.img.memory.data.get(off..off + 8)?;
        Some(u64::from_le_bytes(b.try_into().ok()?))
    }
    fn raw_bytes(&self, va: u64, len: usize) -> Option<Vec<u8>> {
        let off = va.checked_sub(self.img.memory.base)? as usize;
        self.img.memory.data.get(off..off + len).map(<[u8]>::to_vec)
    }

    fn eval_expression(
        &self,
        range: (usize, usize),
        regs: &UnwindRegs,
        cfa: u64,
        initial: u64,
    ) -> Result<u64, ()> {
        let blob = &self.eh_img.blob;
        let mut p = range.0;
        let end = range.1.min(blob.len());
        let mut stack: Vec<u64> = Vec::with_capacity(16);
        let mut push = |stack: &mut Vec<u64>, v: u64| -> Result<(), ()> {
            if stack.len() >= 64 {
                return Err(());
            }
            stack.push(v);
            Ok(())
        };
        while p < end {
            let op = blob[p];
            p += 1;
            match op {
                0x03 => {
                    // DW_OP_addr: 8-byte constant (arm64 ptr size)
                    let v = u64::from_le_bytes(
                        blob.get(p..p + 8).ok_or(())?.try_into().map_err(|_| ())?,
                    );
                    p += 8;
                    push(&mut stack, v)?;
                }
                0x06 | 0x18 => {
                    let a = stack.pop().ok_or(())?;
                    push(&mut stack, self.raw_u64(a).ok_or(())?)?;
                }
                0x08 => {
                    let v = u64::from(*blob.get(p).ok_or(())?);
                    p += 1;
                    push(&mut stack, v)?;
                }
                0x09 => {
                    let v = (*blob.get(p).ok_or(())? as i8) as i64 as u64;
                    p += 1;
                    push(&mut stack, v)?;
                }
                0x0A => {
                    let v = u64::from(u16::from_le_bytes(
                        blob.get(p..p + 2).ok_or(())?.try_into().map_err(|_| ())?,
                    ));
                    p += 2;
                    push(&mut stack, v)?;
                }
                0x0B => {
                    let v = i16::from_le_bytes(
                        blob.get(p..p + 2).ok_or(())?.try_into().map_err(|_| ())?,
                    ) as i64 as u64;
                    p += 2;
                    push(&mut stack, v)?;
                }
                0x0C => {
                    let v = u64::from(u32::from_le_bytes(
                        blob.get(p..p + 4).ok_or(())?.try_into().map_err(|_| ())?,
                    ));
                    p += 4;
                    push(&mut stack, v)?;
                }
                0x0D => {
                    let v = i32::from_le_bytes(
                        blob.get(p..p + 4).ok_or(())?.try_into().map_err(|_| ())?,
                    ) as i64 as u64;
                    p += 4;
                    push(&mut stack, v)?;
                }
                0x0E => {
                    let v = u64::from_le_bytes(
                        blob.get(p..p + 8).ok_or(())?.try_into().map_err(|_| ())?,
                    );
                    p += 8;
                    push(&mut stack, v)?;
                }
                0x0F => {
                    let v = i64::from_le_bytes(
                        blob.get(p..p + 8).ok_or(())?.try_into().map_err(|_| ())?,
                    ) as u64;
                    p += 8;
                    push(&mut stack, v)?;
                }
                0x10 => {
                    let (v, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    push(&mut stack, v)?;
                }
                0x11 => {
                    let (v, n) = read_sleb(blob, p).ok_or(())?;
                    p = n;
                    push(&mut stack, v as u64)?;
                }
                0x12 => {
                    let v = *stack.last().ok_or(())?;
                    push(&mut stack, v)?;
                }
                0x13 => {
                    stack.pop().ok_or(())?;
                }
                0x14 => {
                    let n = stack.len();
                    if n < 2 {
                        return Err(());
                    }
                    let v = stack[n - 2];
                    push(&mut stack, v)?;
                }
                0x15 => {
                    let idx = *blob.get(p).ok_or(())? as usize;
                    p += 1;
                    let n = stack.len();
                    if idx >= n {
                        return Err(());
                    }
                    let v = stack[n - 1 - idx];
                    push(&mut stack, v)?;
                }
                0x16 => {
                    let n = stack.len();
                    if n < 2 {
                        return Err(());
                    }
                    stack.swap(n - 1, n - 2);
                }
                0x17 => {
                    let n = stack.len();
                    if n < 3 {
                        return Err(());
                    }
                    let v = stack[n - 3];
                    stack[n - 3] = stack[n - 2];
                    stack[n - 2] = stack[n - 1];
                    stack[n - 1] = v;
                }
                0x19 => {
                    let a = stack.pop().ok_or(())? as i64;
                    push(&mut stack, a.unsigned_abs())?;
                }
                0x1A..=0x27 => {
                    let b = stack.pop().ok_or(())?;
                    let a = stack.pop().ok_or(())?;
                    let r = match op {
                        0x1A => a & b,
                        0x1B => {
                            if b == 0 {
                                return Err(());
                            }
                            a / b
                        }
                        0x1C => a.wrapping_sub(b),
                        0x1D => {
                            if b == 0 {
                                return Err(());
                            }
                            a % b
                        }
                        0x1E => a.wrapping_mul(b),
                        0x1F => (a as i64).wrapping_neg() as u64,
                        0x20 => !a,
                        0x21 => a | b,
                        0x22 => a.wrapping_add(b),
                        0x23 => unreachable!(), // handled below (has operand)
                        0x24 => a << (b & 63),
                        0x25 => a >> (b & 63),
                        0x26 => ((a as i64) >> (b & 63)) as u64,
                        _ => a ^ b,
                    };
                    push(&mut stack, r)?;
                }
                0x23 => {
                    let (v, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let a = stack.pop().ok_or(())?;
                    push(&mut stack, a.wrapping_add(v))?;
                }
                0x28 => {
                    let off = i16::from_le_bytes(
                        blob.get(p..p + 2).ok_or(())?.try_into().map_err(|_| ())?,
                    ) as i64;
                    p += 2;
                    let a = stack.pop().ok_or(())?;
                    if a != 0 {
                        p = (p as i64 + off) as usize;
                    }
                }
                0x29..=0x2E => {
                    let b = stack.pop().ok_or(())?;
                    let a = stack.pop().ok_or(())?;
                    let r = match op {
                        0x29 => a == b,
                        0x2A => a >= b,
                        0x2B => a > b,
                        0x2C => a <= b,
                        0x2D => a < b,
                        _ => a != b,
                    };
                    push(&mut stack, u64::from(r))?;
                }
                0x2F => {
                    let off = i16::from_le_bytes(
                        blob.get(p..p + 2).ok_or(())?.try_into().map_err(|_| ())?,
                    ) as i64;
                    p += 2;
                    p = (p as i64 + off) as usize;
                }
                0x30..=0x4F => push(&mut stack, u64::from(op - 0x30))?,
                0x50..=0x6F => {
                    let reg = u32::from(op - 0x50);
                    push(&mut stack, regs.get(reg))?;
                }
                0x70..=0x8F => {
                    let reg = u32::from(op - 0x70);
                    let (v, n) = read_sleb(blob, p).ok_or(())?;
                    p = n;
                    push(&mut stack, regs.get(reg).wrapping_add(v as u64))?;
                }
                0x90 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    push(&mut stack, regs.get(reg as u32))?;
                }
                0x91 => return Err(()), // DW_OP_fbreg: libunwind aborts too
                0x92 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (v, n2) = read_sleb(blob, p).ok_or(())?;
                    p = n2;
                    push(&mut stack, regs.get(reg as u32).wrapping_add(v as u64))?;
                }
                0x94 | 0x95 => {
                    let sz = *blob.get(p).ok_or(())?;
                    p += 1;
                    let a = stack.pop().ok_or(())?;
                    let v = match sz {
                        1 => u64::from(self.raw_bytes(a, 1).ok_or(())?[0]),
                        2 => u64::from(u16::from_le_bytes(
                            self.raw_bytes(a, 2).ok_or(())?.try_into().map_err(|_| ())?,
                        )),
                        4 => u64::from(u32::from_le_bytes(
                            self.raw_bytes(a, 4).ok_or(())?.try_into().map_err(|_| ())?,
                        )),
                        8 => self.raw_u64(a).ok_or(())?,
                        _ => return Err(()),
                    };
                    push(&mut stack, v)?;
                }
                0x96 => {}                      // DW_OP_nop
                0x9C => push(&mut stack, cfa)?, // DW_OP_call_frame_cfa
                0x9F => {}                      // DW_OP_stack_value: value already on stack
                _ => return Err(()),
            }
        }
        stack.pop().ok_or(())
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum PersKind {
    None,
    Gxx,
    Objc,
    Guest(u64),
}

enum ScanResult {
    Continue,
    StopSearch,
    Install { landing: u64, ttype: i64 },
}

impl LoadedImage {
    fn eh_ctx(&self, img_idx: usize) -> EvalCtx<'_> {
        EvalCtx {
            img: self,
            eh_img: &self.eh.images[img_idx],
        }
    }

    fn raw_read_u64(&self, va: u64) -> Option<u64> {
        let off = va.checked_sub(self.memory.base)? as usize;
        let b = self.memory.data.get(off..off + 8)?;
        Some(u64::from_le_bytes(b.try_into().ok()?))
    }

    fn resolve_pers(&self, img_idx: usize, fde: &FdeInfo) -> PersKind {
        let Some((value, indirect)) = self.eh.images[img_idx].cies[fde.cie].pers else {
            return PersKind::None;
        };
        let addr = if indirect {
            match self.raw_read_u64(value) {
                Some(a) => a,
                None => return PersKind::None,
            }
        } else {
            value
        };
        if addr == 0 {
            return PersKind::None;
        }
        match self.trampoline_info(addr) {
            Some((sym, _)) if sym == "___gxx_personality_v0" => PersKind::Gxx,
            Some((sym, _)) if sym == "___objc_personality_v0" => PersKind::Objc,
            _ => PersKind::Guest(addr),
        }
    }
}

impl<'a> EvalCtx<'a> {
    fn eval_cfa(&self, st: &FrameState, regs: &UnwindRegs) -> Result<u64, ()> {
        if st.cfa_reg != 0 {
            return Ok(regs.get(st.cfa_reg).wrapping_add(st.cfa_offset as u64));
        }
        if let Some(range) = st.cfa_expr {
            return self.eval_expression(range, regs, 0, 0);
        }
        Err(())
    }

    fn restore_value(&self, reg: u32, rule: &Rule, cfa: u64, regs: &UnwindRegs) -> Result<u64, ()> {
        match rule {
            Rule::Undefined => Ok(0),
            Rule::SameValue => Ok(regs.get(reg)),
            Rule::Offset(off) => self.raw_u64(cfa.wrapping_add(*off as u64)).ok_or(()),
            Rule::ValOffset(off) => Ok(cfa.wrapping_add(*off as u64)),
            Rule::Register(r) => Ok(regs.get(*r)),
            Rule::Expr(range) => {
                let addr = self.eval_expression(*range, regs, cfa, cfa)?;
                self.raw_u64(addr).ok_or(())
            }
            Rule::ValExpr(range) => self.eval_expression(*range, regs, cfa, cfa),
        }
    }

    /// Execute CFI instructions `blob[off..end]` starting from
    /// `state`, stopping at the row containing `target` (when
    /// `stop_at_target` is true). `cie_initial` is the snapshot to
    /// restore DW_CFA_restore targets from.
    #[allow(clippy::too_many_arguments)]
    fn exec_cfi(
        &self,
        cie: &CieInfo,
        off: usize,
        end: usize,
        target: u64,
        stop_at_target: bool,
        state: &mut FrameState,
        cie_initial: &FrameState,
        loc: &mut u64,
        stack: &mut Vec<FrameState>,
    ) -> Result<(), ()> {
        let blob = &self.eh_img.blob;
        let mut p = off;
        while p < end {
            let op = *blob.get(p).ok_or(())?;
            p += 1;
            let hi = op & 0xC0;
            if hi == 0x40 {
                // DW_CFA_advance_loc_delta
                let nl = loc.wrapping_add(u64::from(op & 0x3F).wrapping_mul(cie.code_align));
                if stop_at_target && nl > target {
                    return Ok(());
                }
                *loc = nl;
                continue;
            }
            if hi == 0x80 {
                // DW_CFA_offset
                let reg = u32::from(op & 0x3F);
                let (v, n) = read_uleb(blob, p).ok_or(())?;
                p = n;
                let offv = (v as i64).wrapping_mul(cie.data_align);
                state.saved.insert(reg, Rule::Offset(offv));
                continue;
            }
            if hi == 0xC0 {
                // DW_CFA_restore
                let reg = u32::from(op & 0x3F);
                match cie_initial.saved.get(&reg) {
                    Some(r) => {
                        state.saved.insert(reg, r.clone());
                    }
                    None => {
                        state.saved.insert(reg, Rule::Undefined);
                    }
                }
                continue;
            }
            match op {
                0x00 => {}
                0x01 => {
                    // DW_CFA_set_loc: 8-byte address (eh_frame absptr)
                    let v = u64::from_le_bytes(
                        blob.get(p..p + 8).ok_or(())?.try_into().map_err(|_| ())?,
                    );
                    p += 8;
                    if stop_at_target && v > target {
                        return Ok(());
                    }
                    *loc = v;
                }
                0x02 => {
                    let d = u64::from(*blob.get(p).ok_or(())?);
                    p += 1;
                    let nl = loc.wrapping_add(d.wrapping_mul(cie.code_align));
                    if stop_at_target && nl > target {
                        return Ok(());
                    }
                    *loc = nl;
                }
                0x03 => {
                    let d = u64::from(u16::from_le_bytes(
                        blob.get(p..p + 2).ok_or(())?.try_into().map_err(|_| ())?,
                    ));
                    p += 2;
                    let nl = loc.wrapping_add(d.wrapping_mul(cie.code_align));
                    if stop_at_target && nl > target {
                        return Ok(());
                    }
                    *loc = nl;
                }
                0x04 => {
                    let d = u64::from(u32::from_le_bytes(
                        blob.get(p..p + 4).ok_or(())?.try_into().map_err(|_| ())?,
                    ));
                    p += 4;
                    let nl = loc.wrapping_add(d.wrapping_mul(cie.code_align));
                    if stop_at_target && nl > target {
                        return Ok(());
                    }
                    *loc = nl;
                }
                0x05 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (v, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.saved.insert(
                        reg as u32,
                        Rule::Offset((v as i64).wrapping_mul(cie.data_align)),
                    );
                }
                0x06 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    match cie_initial.saved.get(&(reg as u32)) {
                        Some(r) => {
                            state.saved.insert(reg as u32, r.clone());
                        }
                        None => {
                            state.saved.insert(reg as u32, Rule::Undefined);
                        }
                    }
                }
                0x07 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.saved.insert(reg as u32, Rule::Undefined);
                }
                0x08 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.saved.insert(reg as u32, Rule::SameValue);
                }
                0x09 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (reg2, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.saved.insert(reg as u32, Rule::Register(reg2 as u32));
                }
                0x0A => stack.push(state.clone()),
                0x0B => {
                    *state = stack.pop().ok_or(())?;
                }
                0x0C => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (off, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.cfa_reg = reg as u32;
                    state.cfa_offset = off as i64;
                }
                0x0D => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.cfa_reg = reg as u32;
                }
                0x0E => {
                    let (off, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.cfa_offset = off as i64;
                }
                0x0F => {
                    state.cfa_reg = 0;
                    let (len, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.cfa_expr = Some((p, p + len as usize));
                    p += len as usize;
                }
                0x10 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (len, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state
                        .saved
                        .insert(reg as u32, Rule::Expr((p, p + len as usize)));
                    p += len as usize;
                }
                0x11 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (v, n) = read_sleb(blob, p).ok_or(())?;
                    p = n;
                    state
                        .saved
                        .insert(reg as u32, Rule::Offset(v.wrapping_mul(cie.data_align)));
                }
                0x12 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (v, n) = read_sleb(blob, p).ok_or(())?;
                    p = n;
                    state.cfa_reg = reg as u32;
                    state.cfa_offset = v.wrapping_mul(cie.data_align);
                }
                0x13 => {
                    let (v, n) = read_sleb(blob, p).ok_or(())?;
                    p = n;
                    state.cfa_offset = v.wrapping_mul(cie.data_align);
                }
                0x14 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (v, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state.saved.insert(
                        reg as u32,
                        Rule::ValOffset((v as i64).wrapping_mul(cie.data_align)),
                    );
                }
                0x15 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (v, n) = read_sleb(blob, p).ok_or(())?;
                    p = n;
                    state
                        .saved
                        .insert(reg as u32, Rule::ValOffset(v.wrapping_mul(cie.data_align)));
                }
                0x16 => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (len, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    state
                        .saved
                        .insert(reg as u32, Rule::ValExpr((p, p + len as usize)));
                    p += len as usize;
                }
                0x2D => {
                    // DW_CFA_AARCH64_negate_ra_state
                    state.ra_signed = !state.ra_signed;
                }
                0x2E => {
                    let (_, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                }
                0x2F => {
                    let (reg, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let (v, n) = read_uleb(blob, p).ok_or(())?;
                    p = n;
                    let off = (v as i64).wrapping_mul(cie.data_align);
                    state
                        .saved
                        .insert(reg as u32, Rule::Offset(off.wrapping_neg()));
                }
                _ => return Err(()),
            }
        }
        Ok(())
    }

    /// Step from `regs` (pc = return address into the caller frame
    /// described by `fde`) to the caller-of-frame register state.
    fn step_frame(&self, regs: &UnwindRegs, fde: &FdeInfo) -> Result<UnwindRegs, ()> {
        let cie = &self.eh_img.cies[fde.cie];
        let mut state = FrameState::default();
        let mut stack: Vec<FrameState> = Vec::new();
        let mut loc: u64 = fde.init;
        // CIE initial instructions (full).
        let empty_initial = FrameState::default();
        self.exec_cfi(
            cie,
            cie.init_off,
            cie.init_end,
            u64::MAX,
            false,
            &mut state,
            &empty_initial,
            &mut loc,
            &mut stack,
        )?;
        let cie_initial = state.clone();
        stack.clear();
        loc = fde.init;
        // FDE instructions up to the row containing pc-1.
        let target = regs.pc.wrapping_sub(1);
        self.exec_cfi(
            cie,
            fde.instr_off,
            fde.instr_end,
            target,
            true,
            &mut state,
            &cie_initial,
            &mut loc,
            &mut stack,
        )?;
        let cfa = self.eval_cfa(&state, regs)?;
        let mut next = *regs;
        for a in 0..=28u32 {
            if let Some(rule) = state.saved.get(&a) {
                next.gpr[a as usize] = self.restore_value(a, rule, cfa, regs)?;
            }
        }
        if let Some(rule) = state.saved.get(&29) {
            next.gpr[29] = self.restore_value(29, rule, cfa, regs)?;
        }
        if let Some(rule) = state.saved.get(&30) {
            if state.ra_signed {
                // PAC-signed RA cannot be authenticated in this
                // model (no PAC keys/impcementation); fail loudly
                // rather than jumping to a signed value.
                return Err(());
            }
            next.gpr[30] = self.restore_value(30, rule, cfa, regs)?;
        }
        next.sp = cfa;
        next.pc = next.get(cie.ret_reg);
        Ok(next)
    }
}

struct LsdaScan {
    landing_pad: Option<u64>,
    ttype: i64,
    has_cleanup: bool,
    catch_stop: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum PersMode {
    Search,
    Cleanup,
    CleanupHandler,
}

impl LoadedImage {
    fn lsda_byte(&self, va: u64) -> Option<u8> {
        let off = va.checked_sub(self.memory.base)? as usize;
        self.memory.data.get(off).copied()
    }

    fn lsda_read_enc(
        &self,
        va: u64,
        enc: u8,
        text_base: u64,
        data_base: u64,
        func_base: u64,
    ) -> Option<(u64, u64)> {
        let app = enc & 0x70;
        let fmt = enc & 0x0F;
        let off = va.checked_sub(self.memory.base)? as usize;
        let bytes = &self.memory.data;
        let (raw, len): (i128, usize) = match fmt {
            0x00 => (
                i128::from(i64::from_le_bytes(
                    bytes.get(off..off + 8)?.try_into().ok()?,
                )),
                8,
            ),
            0x01 => {
                let (v, n) = read_uleb(bytes.get(off..off + 16)?, 0)?;
                (i128::from(v), n)
            }
            0x02 => (
                i128::from(u16::from_le_bytes(
                    bytes.get(off..off + 2)?.try_into().ok()?,
                )),
                2,
            ),
            0x03 => (
                i128::from(u32::from_le_bytes(
                    bytes.get(off..off + 4)?.try_into().ok()?,
                )),
                4,
            ),
            0x04 => (
                i128::from(
                    u64::from_le_bytes(bytes.get(off..off + 8)?.try_into().ok()?) as u128 as u64
                        as i64 as i128,
                ),
                8,
            ),
            0x09 => {
                let (v, n) = read_sleb(bytes.get(off..off + 16)?, 0)?;
                (i128::from(v), n)
            }
            0x0A => (
                i128::from(i16::from_le_bytes(
                    bytes.get(off..off + 2)?.try_into().ok()?,
                )),
                2,
            ),
            0x0B => (
                i128::from(i32::from_le_bytes(
                    bytes.get(off..off + 4)?.try_into().ok()?,
                )),
                4,
            ),
            0x0C => (
                i128::from(i64::from_le_bytes(
                    bytes.get(off..off + 8)?.try_into().ok()?,
                )),
                8,
            ),
            _ => return None,
        };
        let base: i128 = match app {
            0x10 => i128::from(va),
            0x20 => i128::from(text_base),
            0x30 => i128::from(data_base),
            0x40 => i128::from(func_base),
            _ => 0,
        };
        Some(((base + raw) as u64, va + len as u64))
    }
}

impl LoadedImage {
    fn lsda_bytes(&self, va: u64, len: usize) -> Option<Vec<u8>> {
        let off = va.checked_sub(self.memory.base)? as usize;
        self.memory.data.get(off..off + len).map(<[u8]>::to_vec)
    }

    fn lsda_uleb(&self, va: u64) -> Option<(u64, u64)> {
        let b = self.lsda_bytes(va, 16)?;
        let (v, n) = read_uleb(&b, 0)?;
        Some((v, va + n as u64))
    }

    fn lsda_sleb(&self, va: u64) -> Option<(i64, u64)> {
        let b = self.lsda_bytes(va, 16)?;
        let (v, n) = read_sleb(&b, 0)?;
        Some((v, va + n as u64))
    }

    /// Scan an LSDA for the action applicable to `ip` (return
    /// address in the frame). Mirrors libc++abi `scan_eh_tab`
    /// foreign-exception behaviour (see module docs): typed C++
    /// catches are not matched (documented limitation), catch-all
    /// (null typeinfo entry) and exception-spec entries stop the
    /// search, cleanup (ttypeIndex 0) actions are reported.
    fn scan_lsda(&self, img_idx: usize, fde: &FdeInfo, regs: &UnwindRegs) -> LsdaScan {
        let eh_img = &self.eh.images[img_idx];
        let Some((lsda_raw, lsda_indirect)) = fde.lsda else {
            return LsdaScan::default();
        };
        let lsda_va = if lsda_indirect {
            match self.raw_read_u64(lsda_raw) {
                Some(v) => v,
                None => return LsdaScan::default(),
            }
        } else {
            lsda_raw
        };
        if lsda_va == 0 {
            return LsdaScan::default();
        }
        let text_base = eh_img.text_base;
        let data_base = eh_img.data_base;
        let func_start = fde.init;
        let ip_off = regs.pc.wrapping_sub(1).wrapping_sub(func_start);
        let Some(lp_enc) = self.lsda_byte(lsda_va) else {
            return LsdaScan::default();
        };
        let mut p = lsda_va + 1;
        let lp_start = if lp_enc == 0xFF {
            func_start
        } else {
            match self.lsda_read_enc(p, lp_enc, text_base, data_base, func_start) {
                Some((v, np)) => {
                    p = np;
                    v
                }
                None => return LsdaScan::default(),
            }
        };
        let Some(ttype_enc) = self.lsda_byte(p) else {
            return LsdaScan::default();
        };
        p += 1;
        let class_info: Option<u64> = if ttype_enc != 0xFF {
            match self.lsda_uleb(p) {
                Some((off, np)) => {
                    p = np;
                    Some(p.wrapping_add(off))
                }
                None => return LsdaScan::default(),
            }
        } else {
            None
        };
        let Some(cs_enc) = self.lsda_byte(p) else {
            return LsdaScan::default();
        };
        p += 1;
        let Some((cs_len, np)) = self.lsda_uleb(p) else {
            return LsdaScan::default();
        };
        p = np;
        let table_start = p;
        let action_table = table_start + cs_len;
        let mut cur = table_start;
        let table_end = table_start + cs_len;
        while cur < table_end {
            let Some((start_dec, np)) =
                self.lsda_read_enc(cur, cs_enc, text_base, data_base, func_start)
            else {
                return LsdaScan::default();
            };
            cur = np;
            // Length is never pcrel-applied (it is a size).
            let Some((len_raw, np)) = self.lsda_read_enc(cur, cs_enc & 0x0F, 0, 0, func_start)
            else {
                return LsdaScan::default();
            };
            cur = np;
            let Some((pad_dec, np)) =
                self.lsda_read_enc(cur, cs_enc, text_base, data_base, func_start)
            else {
                return LsdaScan::default();
            };
            cur = np;
            let Some((act_entry, np)) = self.lsda_uleb(cur) else {
                return LsdaScan::default();
            };
            cur = np;
            let start_off = if cs_enc & 0x70 == 0 {
                start_dec
            } else {
                start_dec.wrapping_sub(func_start)
            };
            if start_off <= ip_off && ip_off < start_off.wrapping_add(len_raw) {
                let landing_pad = if cs_enc & 0x70 == 0 {
                    if pad_dec == 0 {
                        return LsdaScan::default();
                    }
                    lp_start.wrapping_add(pad_dec)
                } else {
                    pad_dec
                };
                if landing_pad == 0 {
                    return LsdaScan::default();
                }
                let mut out = LsdaScan {
                    landing_pad: Some(landing_pad),
                    ttype: 0,
                    has_cleanup: false,
                    catch_stop: false,
                };
                if act_entry == 0 {
                    out.has_cleanup = true;
                    return out;
                }
                let mut apos = action_table + (act_entry - 1);
                loop {
                    let Some((ttype, after_ttype)) = self.lsda_sleb(apos) else {
                        return LsdaScan::default();
                    };
                    if ttype > 0 {
                        if let Some(ci) = class_info {
                            let entry_size = match ttype_enc & 0x0F {
                                0x02 | 0x0A => 2u64,
                                0x03 | 0x0B => 4,
                                _ => 8,
                            };
                            let entry_va = ci.wrapping_sub((ttype as u64).wrapping_mul(entry_size));
                            let is_catch_all = match self.lsda_read_enc(
                                entry_va, ttype_enc, text_base, data_base, func_start,
                            ) {
                                Some((v, _)) => v == 0,
                                None => false,
                            };
                            if is_catch_all {
                                out.catch_stop = true;
                                out.ttype = ttype;
                                return out;
                            }
                        }
                        // Typed catch: never matches a foreign
                        // exception; native matching is a documented
                        // limitation. Keep scanning.
                    } else if ttype < 0 {
                        // Exception specification catches foreign.
                        out.catch_stop = true;
                        out.ttype = ttype;
                        return out;
                    } else {
                        out.has_cleanup = true;
                    }
                    let Some((next_off, _)) = self.lsda_sleb(after_ttype) else {
                        return LsdaScan::default();
                    };
                    if next_off == 0 {
                        return out;
                    }
                    apos = after_ttype.wrapping_add(next_off as u64);
                }
            }
            if ip_off < start_off {
                // Callsites are ordered; no entry covers this ip.
                return LsdaScan::default();
            }
        }
        LsdaScan::default()
    }

    fn personality(
        &self,
        img_idx: usize,
        fde: &FdeInfo,
        regs: &UnwindRegs,
        mode: PersMode,
    ) -> ScanResult {
        let scan = self.scan_lsda(img_idx, fde, regs);
        let Some(landing) = scan.landing_pad else {
            return ScanResult::Continue;
        };
        match mode {
            PersMode::Search => {
                if scan.catch_stop {
                    ScanResult::StopSearch
                } else {
                    ScanResult::Continue
                }
            }
            PersMode::Cleanup | PersMode::CleanupHandler => {
                if scan.catch_stop {
                    ScanResult::Install {
                        landing,
                        ttype: scan.ttype,
                    }
                } else if scan.has_cleanup {
                    ScanResult::Install { landing, ttype: 0 }
                } else {
                    ScanResult::Continue
                }
            }
        }
    }

    fn step_and_continue(
        &self,
        regs: &mut UnwindRegs,
        img_idx: usize,
        fde_idx: usize,
    ) -> Result<(), ()> {
        let ctx = self.eh_ctx(img_idx);
        let fde = &ctx.eh_img.fdes[fde_idx];
        let next = ctx.step_frame(regs, fde)?;
        *regs = next;
        Ok(())
    }

    /// Phase 1 search: walk frames calling personalities with
    /// SEARCH actions. On handler found, returns its SP.
    fn unwind_phase1(&self, initial: &UnwindRegs) -> Result<u64, UnwindOutcome> {
        let mut regs = *initial;
        loop {
            if regs.pc == 0 {
                return Err(UnwindOutcome::EndOfStack(URC_END_OF_STACK));
            }
            let Some((img_idx, fde_idx)) = self.eh.find_fde(regs.pc) else {
                return Err(UnwindOutcome::EndOfStack(URC_END_OF_STACK));
            };
            let pers = {
                let fde = &self.eh.images[img_idx].fdes[fde_idx];
                self.resolve_pers(img_idx, fde)
            };
            match pers {
                PersKind::None => {}
                PersKind::Guest(_) => {
                    // Guest-defined personalities are not called in
                    // this model (documented limitation): treat the
                    // frame as transparent for the search.
                }
                PersKind::Gxx | PersKind::Objc => {
                    let stop = {
                        let fde = &self.eh.images[img_idx].fdes[fde_idx];
                        matches!(
                            self.personality(img_idx, fde, &regs, PersMode::Search),
                            ScanResult::StopSearch
                        )
                    };
                    if stop {
                        return Ok(regs.sp);
                    }
                }
            }
            self.step_and_continue(&mut regs, img_idx, fde_idx)
                .map_err(|_| UnwindOutcome::FatalAbort)?;
        }
    }

    /// Phase 2: walk from `regs`, installing cleanup/handler
    /// landing pads. Frame identity for the handler frame is
    /// matched by SP (`handler_sp` recorded in phase 1).
    fn unwind_phase2(&self, regs: &mut UnwindRegs, exc: u64, handler_sp: u64) -> UnwindOutcome {
        loop {
            if regs.pc == 0 {
                return UnwindOutcome::EndOfStack(URC_END_OF_STACK);
            }
            let Some((img_idx, fde_idx)) = self.eh.find_fde(regs.pc) else {
                return UnwindOutcome::EndOfStack(URC_END_OF_STACK);
            };
            let pers = {
                let fde = &self.eh.images[img_idx].fdes[fde_idx];
                self.resolve_pers(img_idx, fde)
            };
            if matches!(pers, PersKind::Gxx | PersKind::Objc) {
                let mode = if handler_sp != 0 && regs.sp == handler_sp {
                    PersMode::CleanupHandler
                } else {
                    PersMode::Cleanup
                };
                let installed = {
                    let fde = &self.eh.images[img_idx].fdes[fde_idx];
                    match self.personality(img_idx, fde, &regs, mode) {
                        ScanResult::Install { landing, ttype } => {
                            regs.pc = landing;
                            regs.gpr[0] = exc;
                            regs.gpr[1] = ttype as u64;
                            true
                        }
                        _ => false,
                    }
                };
                if installed {
                    return UnwindOutcome::Installed;
                }
            }
            if self.step_and_continue(regs, img_idx, fde_idx).is_err() {
                return UnwindOutcome::FatalAbort;
            }
        }
    }

    /// `_Unwind_RaiseException` core (see module docs).
    /// `regs.pc` must hold the return address into the throwing
    /// frame (x30 at import entry); `exc` is the exception
    /// object pointer (x0 at entry).
    pub fn unwind_raise(&mut self, regs: &mut UnwindRegs, exc: u64) -> UnwindOutcome {
        // libunwind: private_1 = 0 (non-forced), private_2 = 0.
        let _ = self.memory.write_u64(exc + EXC_PRIVATE_1, 0);
        let _ = self.memory.write_u64(exc + EXC_PRIVATE_2, 0);
        let initial = *regs;
        let handler_sp = match self.unwind_phase1(&initial) {
            Ok(sp) => sp,
            Err(o) => return o,
        };
        let _ = self.memory.write_u64(exc + EXC_PRIVATE_2, handler_sp);
        *regs = initial;
        self.unwind_phase2(regs, exc, handler_sp)
    }

    /// `_Unwind_Resume` core: continue phase 2 from the landing
    /// pad's frame (`regs.pc` = return address into it).
    pub fn unwind_resume(&mut self, regs: &mut UnwindRegs, exc: u64) -> UnwindOutcome {
        let private1 = self.raw_read_u64(exc + EXC_PRIVATE_1).unwrap_or(0);
        if private1 != 0 {
            // Forced unwind (_Unwind_ForcedUnwind): unsupported.
            return UnwindOutcome::FatalAbort;
        }
        let handler_sp = self.raw_read_u64(exc + EXC_PRIVATE_2).unwrap_or(0);
        match self.unwind_phase2(regs, exc, handler_sp) {
            UnwindOutcome::EndOfStack(_) => UnwindOutcome::FatalAbort,
            other => other,
        }
    }
}

impl Default for LsdaScan {
    fn default() -> Self {
        LsdaScan {
            landing_pad: None,
            ttype: 0,
            has_cleanup: false,
            catch_stop: false,
        }
    }
}

impl EhIndex {
    /// Parse one image's `__eh_frame` section (read from guest
    /// memory at its runtime VA) into the merged index.
    pub(crate) fn add_image_from_macho(
        &mut self,
        image: &LoadedImage,
        macho: &crate::macho::MachO,
        slide: u64,
    ) {
        for seg in &macho.segments {
            for sect in &seg.sections {
                if sect.name == "__eh_frame" && sect.size > 0 {
                    let runtime_va = sect.addr.wrapping_add(slide);
                    let Some(off) = runtime_va.checked_sub(image.memory.base) else {
                        return;
                    };
                    let off = off as usize;
                    let Some(bytes) = image
                        .memory
                        .data
                        .get(off..off + sect.size as usize)
                        .map(<[u8]>::to_vec)
                    else {
                        return;
                    };
                    self.add_image(bytes, runtime_va, macho.image_base.wrapping_add(slide));
                    return;
                }
            }
        }
    }
}
