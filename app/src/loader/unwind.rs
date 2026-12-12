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
//!
//! Supported exactly (Cycle 22, regression-tested synthetically):
//! `.eh_frame` parsing for CIE `z` augmentations (P/L/R) under
//! abs/uleb/sdata2-4-8/udata2-4-8/pcrel/textrel/datarel/funcrel
//! encodings (aligned 0x50 unsupported); both CIE_pointer
//! conventions (Mach-O positive backward distance and DWARF
//! signed); the CFI opcodes in `exec_cfi` and DWARF-error subset
//! in `eval_expression` (DW_OP_fbreg unsupported); LSDA header +
//! callsite/action tables with uleb/encoded callsites; cleanup
//! actions (ttypeIndex 0), catch-all (null typeinfo), foreign
//! exception-spec stop, and NATIVE typed catches matched by
//! exact typeinfo identity or typeinfo-name equality only.
//!
//! Unsupported (documented, SD-25): guest-defined personalities
//! (frames transparent - e.g. the guest Rust personality, which
//! is why the Stremio panic still exhausts the search);
//! derived-to-base `can_catch` and pointer adjustments; native
//! exception-spec type lists; indirect LSDA type-table entries
//! are not dereferenced; forced unwinding
//! (`_Unwind_ForcedUnwind`, private_1 != 0 -> FatalAbort);
//! PAC-signed RA (`DW_CFA_AARCH64_negate_ra_state` -> fatal);
//! `_Unwind_Resume_or_Rethrow` is dispatched as `_Unwind_Resume`;
//! unsupported CFI opcodes abort the unwind (FatalAbort) rather
//! than guessing.

use std::collections::HashMap;

use super::LoadedImage;

/// `_Unwind_Reason_Code` values (Itanium ABI).
#[allow(dead_code)]
pub const URC_NO_REASON: u32 = 0;
#[allow(dead_code)]
pub const URC_FATAL_PHASE2_ERROR: u32 = 2;
#[allow(dead_code)]
pub const URC_FATAL_PHASE1_ERROR: u32 = 3;
pub const URC_END_OF_STACK: u32 = 5;

/// Exception class word offset in `_Unwind_Exception`.
const EXC_CLASS: u64 = 0;
const EXC_PRIVATE_1: u64 = 16;
const EXC_PRIVATE_2: u64 = 24;
/// libc++abi native C++ exception class ("CLNGC++\0").
const CPP_CLASS: u64 = 0x434C_4E47_432B_2B00;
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
            (u64::from_le_bytes(blob.get(p..p + 8)?.try_into().ok()?) as i64) as i128,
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
    // Indirect bit is 0x80 in the encoding byte itself; `app`
    // above masks it out (0x70), so test `enc` directly.
    // (Cycle 22 regression fix: personalities/LSDA pointers with
    // DW_EH_PE_indirect were returned un-dereferenced.)
    Some(((base + raw) as u64, enc & 0x80 != 0, next))
}

impl EhIndex {
    pub(crate) fn add_image(&mut self, blob: Vec<u8>, blob_va: u64, image_base: u64) {
        let img_idx = self.images.len();
        let mut img = EhImage {
            blob,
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
                    }
                    cie.init_off = aug_end;
                }
                cie_offsets.insert(p, img.cies.len());
                img.cies.push(cie);
            } else {
                // CIE_pointer conventions differ by producer: Mach-O
                // .eh_frame stores the positive backward distance
                // (field - cie, verified against the shipped guest
                // binary), DWARF signed form stores (cie - field).
                // Accept whichever resolves to a known CIE.
                let field = p as i64 + 4;
                let cand_a: Option<usize> = (field - i64::from(cie_id)).try_into().ok();
                let cand_b: Option<usize> = (field + i64::from(cie_id)).try_into().ok();
                let cie_idx = cand_a
                    .and_then(|o| cie_offsets.get(&o).copied())
                    .or_else(|| cand_b.and_then(|o| cie_offsets.get(&o).copied()));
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
                            )),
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
                        if cie_is_z && let Some((auglen, nq)) = read_uleb(&img.blob, q) {
                            q = nq;
                            let aug_start = q;
                            // Only decode an LSDA pointer when the
                            // augmentation actually contains one
                            // (auglen > 0); otherwise q points at the
                            // CFI instructions and decoding there
                            // invents a garbage LSDA.
                            if auglen > 0
                                && let Some(enc) = lsda_enc
                                && let Some((v, ind, _nq2)) = read_encoded(
                                    &img.blob, q, enc, blob_va, image_base, image_base, init_loc,
                                )
                            {
                                lsda = Some((v, ind));
                            }
                            q = aug_start + auglen as usize;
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
        _initial: u64,
    ) -> Result<u64, ()> {
        let blob = &self.eh_img.blob;
        let mut p = range.0;
        let end = range.1.min(blob.len());
        let mut stack: Vec<u64> = Vec::with_capacity(16);
        let push = |stack: &mut Vec<u64>, v: u64| -> Result<(), ()> {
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
                0x1A..=0x22 | 0x24..=0x27 => {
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

#[derive(Default)]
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
                (u64::from_le_bytes(bytes.get(off..off + 8)?.try_into().ok()?) as i64) as i128,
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
    /// address in the frame). Mirrors libc++abi `scan_eh_tab`:
    /// catch-all (null typeinfo entry) matches everything;
    /// exception-spec entries stop foreign exceptions; typed
    /// catches match NATIVE exceptions only via exact typeinfo
    /// identity or typeinfo-name equality (`native_type_matches`;
    /// derived-to-base `can_catch` semantics are NOT modelled -
    /// documented limitation), and never match foreign
    /// exceptions; cleanup (ttypeIndex 0) actions are reported.
    fn scan_lsda(
        &self,
        img_idx: usize,
        fde: &FdeInfo,
        regs: &UnwindRegs,
        native: bool,
        exc: u64,
    ) -> LsdaScan {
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
                        let catch_val: Option<u64> = class_info.and_then(|ci| {
                            let entry_size = match ttype_enc & 0x0F {
                                0x02 | 0x0A => 2u64,
                                0x03 | 0x0B => 4,
                                _ => 8,
                            };
                            let entry_va = ci.wrapping_sub((ttype as u64).wrapping_mul(entry_size));
                            self.lsda_read_enc(
                                entry_va, ttype_enc, text_base, data_base, func_start,
                            )
                            .map(|(v, _)| v)
                        });
                        if catch_val == Some(0) {
                            // catch (...) matches everything.
                            out.catch_stop = true;
                            out.ttype = ttype;
                            return out;
                        }
                        if native
                            && exc != 0
                            && catch_val.is_some_and(|cp| self.native_type_matches(exc, cp))
                        {
                            out.catch_stop = true;
                            out.ttype = ttype;
                            return out;
                        }
                        // Typed catch vs foreign exception (or
                        // non-matching native type): never matches.
                        // Keep scanning.
                    } else if ttype < 0 {
                        // Exception specification catches foreign
                        // exceptions; for native C++ exceptions the
                        // spec list match is not modelled (documented
                        // limitation) - keep scanning.
                        if !native {
                            out.catch_stop = true;
                            out.ttype = ttype;
                            return out;
                        }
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

    /// Exact native typed-catch test (Cycle 22): the thrown
    /// exception's `exceptionType` (LP64 `__cxa_exception` layout,
    /// cxa_exception.h: `_Unwind_Exception` header at +96,
    /// `exceptionType` at +16, i.e. `exc - 80`) matches the LSDA
    /// catch typeinfo by object identity, or by `std::type_info`
    /// name-string equality (name pointer at typeinfo+8).
    /// Derived-to-base `can_catch`, pointer adjustments and
    /// polymorphic matching are NOT modelled (documented
    /// limitation - see module docs).
    fn native_type_matches(&self, exc: u64, catch_type: u64) -> bool {
        if catch_type == 0 {
            return false;
        }
        let Some(thrown) = exc.checked_sub(80).and_then(|p| self.raw_read_u64(p)) else {
            return false;
        };
        if thrown == 0 {
            return false;
        }
        if thrown == catch_type {
            return true;
        }
        let name_of = |ti: u64| -> Option<String> {
            self.raw_read_u64(ti.wrapping_add(8))
                .filter(|&p| p != 0)
                .and_then(|p| self.memory.read_cstring(p))
        };
        match (name_of(thrown), name_of(catch_type)) {
            (Some(a), Some(b)) => !a.is_empty() && a == b,
            _ => false,
        }
    }

    fn personality(
        &self,
        img_idx: usize,
        fde: &FdeInfo,
        regs: &UnwindRegs,
        mode: PersMode,
        native: bool,
        exc: u64,
    ) -> ScanResult {
        let scan = self.scan_lsda(img_idx, fde, regs, native, exc);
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
    fn unwind_phase1(
        &self,
        initial: &UnwindRegs,
        native: bool,
        exc: u64,
    ) -> Result<u64, UnwindOutcome> {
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
                            self.personality(img_idx, fde, &regs, PersMode::Search, native, exc),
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
    fn unwind_phase2(
        &self,
        regs: &mut UnwindRegs,
        exc: u64,
        handler_sp: u64,
        native: bool,
    ) -> UnwindOutcome {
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
                    match self.personality(img_idx, fde, regs, mode, native, exc) {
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
    fn exc_is_native(&self, exc: u64) -> bool {
        let class = self.raw_read_u64(exc + EXC_CLASS).unwrap_or(0);
        class & VENDOR_LANGUAGE_MASK == CPP_CLASS & VENDOR_LANGUAGE_MASK
    }

    pub fn unwind_raise(&mut self, regs: &mut UnwindRegs, exc: u64) -> UnwindOutcome {
        // libunwind: private_1 = 0 (non-forced), private_2 = 0.
        let _ = self.memory.write_u64(exc + EXC_PRIVATE_1, 0);
        let _ = self.memory.write_u64(exc + EXC_PRIVATE_2, 0);
        let native = self.exc_is_native(exc);
        let initial = *regs;
        let handler_sp = match self.unwind_phase1(&initial, native, exc) {
            Ok(sp) => sp,
            Err(o) => return o,
        };
        let _ = self.memory.write_u64(exc + EXC_PRIVATE_2, handler_sp);
        *regs = initial;
        self.unwind_phase2(regs, exc, handler_sp, native)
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
        let native = self.exc_is_native(exc);
        match self.unwind_phase2(regs, exc, handler_sp, native) {
            UnwindOutcome::EndOfStack(_) => UnwindOutcome::FatalAbort,
            other => other,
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

/// Synthetic `.eh_frame`/LSDA fixture builder for Cycle-22
/// regression tests (independent of any shipped binary).
///
/// Layout (guest BASE = 0x1_0000_0000 from `synth_macho`):
/// - F_THROW   (BASE+0x1000): `b raise_tramp`; +8: `movz x0,#0xE05; ret`
///   (the URC_END_OF_STACK observation path). No LSDA.
/// - F_CLEAN   (BASE+0x1100): cleanup-only LSDA covering [0,0x20),
///   landing pad at +0x40 recording x1/x19/x0 + sequence counter,
///   then `bl resume_tramp`.
/// - F_HANDLER (BASE+0x1200): LSDA covering [0,0x30), landing pad
///   at +0x60 recording x1/x0/sequence, `movz x0,#42; ret`.
///
/// Frames are fp-based: CFA = x29+16, saved x29 at CFA-16,
/// saved x30 at CFA-8 (thrower also saves x19 at CFA-24).
/// Encodings mirror real arm64 Mach-O: CIE aug `zPLR` with
/// pers_enc 0x9B (indirect pcrel sdata4 via a GOT slot),
/// lsda_enc/fde_enc 0x1B (pcrel sdata4); LSDA header uses
/// lp-omit/absptr type table and uleb128 callsites.
#[cfg(test)]
pub(crate) mod synthetic {
    use super::*;
    use crate::arm64::synth;
    use crate::loader::guest_memory::{PROT_R, PROT_W, PROT_X};
    use crate::macho::MachO;
    use crate::translator::bench::synth_macho;

    pub const BASE: u64 = 0x1_0000_0000;
    pub const F_THROW: u64 = BASE + 0x1000;
    pub const F_CLEAN: u64 = BASE + 0x1100;
    pub const F_HANDLER: u64 = BASE + 0x1200;
    pub const CLEAN_PAD: u64 = F_CLEAN + 0x40;
    pub const HANDLER_PAD: u64 = F_HANDLER + 0x60;
    pub const BLOB_VA: u64 = BASE + 0x800;
    pub const X19_SENTINEL: u64 = 0x5E17_0000_0001;
    /// "MOZ\0RUST" exception class (foreign, as in the guest panic shim).
    pub const FOREIGN_CLASS: u64 = 0x5453_5552_005A_4F4D;
    pub const MARKER_RETVAL: u64 = 42;
    // Marker block offsets (host_malloc'd 64-byte cell, x28 presets it).
    pub const M_CLEAN_TTYPE: usize = 0;
    pub const M_CLEAN_X19: usize = 8;
    pub const M_CLEAN_EXC: usize = 16;
    pub const M_SEQ: usize = 24;
    pub const M_HANDLER_TTYPE: usize = 32;
    pub const M_HANDLER_EXC: usize = 40;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum HandlerAction {
        CatchAll,
        TypedName(&'static str),
        TypedSameObject,
        ExcSpec,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Pers {
        Gxx,
        Guest,
        None,
    }

    pub struct Spec {
        pub native: bool,
        pub handler: HandlerAction,
        pub personality: Pers,
        pub thrower_x19_expr: bool,
    }

    impl Default for Spec {
        fn default() -> Self {
            Spec {
                native: false,
                handler: HandlerAction::CatchAll,
                personality: Pers::Gxx,
                thrower_x19_expr: false,
            }
        }
    }

    pub struct Scenario {
        pub exc: u64,
        pub marker: u64,
        pub initial: UnwindRegs,
    }

    fn uleb(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    fn uleb_len(mut v: u64) -> usize {
        let mut n = 1;
        while v >= 0x80 {
            v >>= 7;
            n += 1;
        }
        n
    }
    fn sleb_bytes(v: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut x = v;
        loop {
            let mut b = (x & 0x7F) as u8;
            x >>= 7;
            let done = (x == 0 && b & 0x40 == 0) || (x == -1 && b & 0x40 != 0);
            if !done {
                b |= 0x80;
            }
            out.push(b);
            if done {
                break;
            }
        }
        out
    }

    fn make_typeinfo(image: &mut LoadedImage, name: &str) -> u64 {
        let ti = image.host_malloc(16);
        let name_cell = image.host_malloc(name.len() as u64 + 1);
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        image
            .memory
            .write_bytes(name_cell, &bytes)
            .expect("ti name");
        image.memory.write_u64(ti, 0).expect("ti vtable dummy");
        image
            .memory
            .write_u64(ti + 8, name_cell)
            .expect("ti name ptr");
        ti
    }

    fn lsda_cleanup() -> Vec<u8> {
        // lpEnc omit, ttypeEnc omit, csEnc uleb128, csLen=4,
        // callsite {start 0, len 0x20, pad 0x40, action 0 (cleanup)}.
        vec![0xFF, 0xFF, 0x01, 0x04, 0x00, 0x20, 0x40, 0x00]
    }

    fn lsda_handler(action: HandlerAction, catch_ti: u64) -> Vec<u8> {
        // lpEnc omit (0xFF), ttypeEnc absptr (0x04), ttypeOff uleb,
        // csEnc uleb128 (0x01), csLen uleb, callsite {0, 0x30, 0x60, 1},
        // one action record, one 8-byte type-table entry (index 1).
        let mut action_rec: Vec<u8> = Vec::new();
        match action {
            HandlerAction::CatchAll
            | HandlerAction::TypedName(_)
            | HandlerAction::TypedSameObject => {
                action_rec.extend(sleb_bytes(1));
            }
            HandlerAction::ExcSpec => action_rec.extend(sleb_bytes(-1)),
        }
        action_rec.extend(sleb_bytes(0));
        let callsite: Vec<u8> = vec![0x00, 0x30, 0x60, 0x01];
        let cs_len = callsite.len();
        let off_len = 1usize;
        let total = 2 + off_len + 1 + uleb_len(cs_len as u64) + cs_len + action_rec.len() + 8;
        let class_info_off = 2 + off_len;
        let ttype_off = (total - class_info_off) as u64;
        assert_eq!(uleb_len(ttype_off), off_len, "fixture layout assumption");
        let mut b: Vec<u8> = vec![0xFF, 0x04];
        uleb(&mut b, ttype_off);
        b.push(0x01);
        uleb(&mut b, cs_len as u64);
        b.extend_from_slice(&callsite);
        b.extend_from_slice(&action_rec);
        let entry_val = match action {
            HandlerAction::CatchAll | HandlerAction::ExcSpec => 0,
            _ => catch_ti,
        };
        b.extend_from_slice(&entry_val.to_le_bytes());
        debug_assert_eq!(b.len(), total);
        b
    }

    fn cfi_bytes(save_x19_expr: bool) -> Vec<u8> {
        // def_cfa_offset 16; offset x29,2; offset x30,1; [x19]; advance 32.
        let mut c: Vec<u8> = vec![0x0E, 16, 0x80 | 29, 2, 0x80 | 30, 1];
        if save_x19_expr {
            // DW_CFA_expression x19: DW_OP_call_frame_cfa; lit24; minus
            c.extend_from_slice(&[0x10, 19, 3, 0x9C, 0x30 + 24, 0x1C]);
        } else {
            c.extend_from_slice(&[0x80 | 19, 3]);
        }
        c.extend_from_slice(&[0x02, 32]);
        c
    }

    fn build_blob(
        got_va: u64,
        pers: Pers,
        thrower_x19_expr: bool,
        clean_lsda: u64,
        handler_lsda: u64,
    ) -> Vec<u8> {
        let mut blob: Vec<u8> = Vec::new();
        // ---- CIE at offset 0 ----
        let mut payload: Vec<u8> = Vec::new();
        payload.extend_from_slice(&0i32.to_le_bytes()); // CIE id
        payload.push(1); // version
        let aug: &[u8] = match pers {
            Pers::None => b"zLR\0",
            _ => b"zPLR\0",
        };
        payload.extend_from_slice(aug);
        uleb(&mut payload, 1); // code_align
        payload.extend(sleb_bytes(-8)); // data_align
        uleb(&mut payload, 30); // return register x30
        uleb(
            &mut payload,
            match pers {
                Pers::None => 2,
                _ => 7,
            },
        ); // auglen
        if pers != Pers::None {
            payload.push(0x9B); // pers_enc: indirect|pcrel|sdata4
            let field_off = 4 + payload.len() as u64; // +4 length field
            let raw = got_va as i64 - (BLOB_VA + field_off) as i64;
            payload.extend_from_slice(&(raw as i32).to_le_bytes());
        }
        payload.push(0x1B); // lsda_enc: pcrel|sdata4
        payload.push(0x1B); // fde_enc: pcrel|sdata4
        blob.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        blob.extend_from_slice(&payload);

        // ---- FDEs ----
        fn fde(blob: &mut Vec<u8>, func_va: u64, size: u32, lsda_va: Option<u64>, cfi: &[u8]) {
            let entry_off = blob.len() as u64;
            let mut body: Vec<u8> = Vec::new();
            // Mach-O convention: CIE_pointer is the positive
            // backward distance from this field to the CIE at 0.
            let cie_ptr: i32 = (entry_off + 4) as i32;
            body.extend_from_slice(&cie_ptr.to_le_bytes());
            let init_field_off = entry_off + 4 + body.len() as u64;
            let raw_init = func_va as i64 - (BLOB_VA + init_field_off) as i64;
            body.extend_from_slice(&(raw_init as i32).to_le_bytes());
            body.extend_from_slice(&size.to_le_bytes());
            if let Some(lva) = lsda_va {
                uleb(&mut body, 4); // augmentation length
                let field_off = entry_off + 4 + body.len() as u64;
                let raw = lva as i64 - (BLOB_VA + field_off) as i64;
                body.extend_from_slice(&(raw as i32).to_le_bytes());
            } else {
                uleb(&mut body, 0);
            }
            body.extend_from_slice(cfi);
            blob.extend_from_slice(&(body.len() as u32).to_le_bytes());
            blob.extend_from_slice(&body);
        }
        fde(&mut blob, F_THROW, 0x20, None, &cfi_bytes(thrower_x19_expr));
        fde(
            &mut blob,
            F_CLEAN,
            0x80,
            Some(clean_lsda),
            &cfi_bytes(false),
        );
        fde(
            &mut blob,
            F_HANDLER,
            0x80,
            Some(handler_lsda),
            &cfi_bytes(false),
        );
        blob
    }

    fn branch_to(pc: u64, target: u64, link: bool) -> u32 {
        synth::branch(link, ((target as i64 - pc as i64) / 4) as i32)
    }

    fn write_words(image: &mut LoadedImage, va: u64, words: &[u32]) {
        let off = (va - image.memory.base) as usize;
        for (i, w) in words.iter().enumerate() {
            image.memory.data[off + i * 4..off + i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
    }

    pub fn build(spec: &Spec) -> (LoadedImage, Scenario) {
        let macho = MachO::parse(synth_macho(&[synth::ret()]), "synth").expect("synth macho");
        let mut image = crate::loader::load_images(&macho, "synth", &[]).expect("load synth");

        let tramp_raise = image.test_install_trampoline("__Unwind_RaiseException");
        let tramp_resume = image.test_install_trampoline("__Unwind_Resume");
        let tramp_pers = match spec.personality {
            Pers::Gxx => image.test_install_trampoline("___gxx_personality_v0"),
            Pers::Guest => image.test_install_trampoline("__test_guest_personality"),
            Pers::None => 0,
        };
        let marker = image.host_malloc(64);
        let got = image.host_malloc(8);
        image.memory.write_u64(got, tramp_pers).expect("got");

        // Exception object (LP64 __cxa_exception: header exc = base+96).
        let exc_base = image.host_malloc(256);
        let exc = exc_base + 96;
        let class = if spec.native {
            CPP_CLASS
        } else {
            FOREIGN_CLASS
        };
        image.memory.write_u64(exc, class).expect("exc class");
        let thrown_ti = if spec.native {
            let ti = make_typeinfo(&mut image, "i");
            image.memory.write_u64(exc - 80, ti).expect("exceptionType");
            ti
        } else {
            0
        };
        let catch_ti = match spec.handler {
            HandlerAction::TypedName(name) => make_typeinfo(&mut image, name),
            HandlerAction::TypedSameObject => thrown_ti,
            _ => 0,
        };

        let clean_lsda = image.host_malloc(64);
        image
            .memory
            .write_bytes(clean_lsda, &lsda_cleanup())
            .expect("clean lsda");
        let handler_lsda = image.host_malloc(64);
        image
            .memory
            .write_bytes(handler_lsda, &lsda_handler(spec.handler, catch_ti))
            .expect("handler lsda");

        let blob = build_blob(
            got,
            spec.personality,
            spec.thrower_x19_expr,
            clean_lsda,
            handler_lsda,
        );
        image.eh.add_image(blob, BLOB_VA, BASE);

        // Executable pages for the three fixture functions.
        image
            .memory
            .set_range_prot(F_THROW, BASE + 0x2000, PROT_R | PROT_X | PROT_W, true);
        image
            .memory
            .set_range_max(F_THROW, BASE + 0x2000, PROT_R | PROT_X);

        // Guest code.
        write_words(
            &mut image,
            F_THROW,
            &[
                branch_to(F_THROW, tramp_raise, false),
                0xD503_201F,                    // nop
                synth::movz(true, 0xE05, 0, 0), // URC_END_OF_STACK observation
                synth::movz(true, 0, 0, 30),    // lr = 0 so the ret below ends the run
                synth::ret(),
            ],
        );
        write_words(
            &mut image,
            CLEAN_PAD,
            &[
                synth::ldst_unsigned(3, 0, 0, 28, 1),  // str x1,[x28]
                synth::ldst_unsigned(3, 0, 1, 28, 19), // str x19,[x28,#8]
                synth::ldst_unsigned(3, 0, 2, 28, 0),  // str x0,[x28,#16]
                synth::ldst_unsigned(3, 1, 3, 28, 6),  // ldr x6,[x28,#24]
                synth::add_sub_imm(true, false, false, 1, false, 6, 6),
                synth::ldst_unsigned(3, 0, 3, 28, 6), // str x6,[x28,#24]
                branch_to(CLEAN_PAD + 24, tramp_resume, true),
                synth::ret(),
            ],
        );
        write_words(
            &mut image,
            HANDLER_PAD,
            &[
                synth::ldst_unsigned(3, 0, 4, 28, 1), // str x1,[x28,#32]
                synth::ldst_unsigned(3, 0, 5, 28, 0), // str x0,[x28,#40]
                synth::ldst_unsigned(3, 1, 3, 28, 6),
                synth::add_sub_imm(true, false, false, 1, false, 6, 6),
                synth::ldst_unsigned(3, 0, 3, 28, 6),
                synth::movz(true, MARKER_RETVAL as u16, 0, 0),
                // At pad install x30 holds the return address INTO
                // the handler; zero it so the ret ends the run.
                synth::movz(true, 0, 0, 30),
                synth::ret(),
            ],
        );

        // Stack frames (fp-based) preset in guest memory.
        let fp_t = image.memory.stack_top() - 0x1000;
        let fp_c = fp_t + 16;
        let fp_h = fp_t + 32;
        let w = |image: &mut LoadedImage, va: u64, v: u64| {
            image.memory.write_u64(va, v).expect("preset stack");
        };
        w(&mut image, fp_t - 8, X19_SENTINEL);
        w(&mut image, fp_t, fp_c);
        w(&mut image, fp_t + 8, F_CLEAN + 0x10);
        w(&mut image, fp_c, fp_h);
        w(&mut image, fp_c + 8, F_HANDLER + 0x18);
        w(&mut image, fp_h, 0);
        w(&mut image, fp_h + 8, 0);

        let mut gpr = [0u64; 31];
        gpr[0] = exc;
        gpr[19] = 0xBAD;
        gpr[28] = marker;
        gpr[29] = fp_t;
        gpr[30] = F_THROW + 8;
        let initial = UnwindRegs {
            gpr,
            sp: fp_t,
            pc: F_THROW + 8,
        };
        (
            image,
            Scenario {
                exc,
                marker,
                initial,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::synthetic::{
        CLEAN_PAD, F_CLEAN, F_THROW, HANDLER_PAD, HandlerAction, Pers, Spec, X19_SENTINEL, build,
    };
    use super::{URC_END_OF_STACK, UnwindOutcome, UnwindRegs};

    #[test]
    fn cie_pointer_signed_parse_regression() {
        // Regression: FDE->CIE resolution must work under the
        // Mach-O positive-backward-distance CIE_pointer convention
        // (fixture) - and the parser also accepts the DWARF signed
        // form. All three fixture FDEs must index. (The checkpoint
        // parser's actual real-binary failure was elsewhere:
        // DW_EH_PE_indirect was never decoded, so personalities
        // resolved to Guest and every frame stayed transparent -
        // see real_stremio_eh_frame_indexes_thousands_of_fdes.)
        let (image, _sc) = build(&Spec::default());
        assert_eq!(image.eh.images[0].fdes.len(), 3, "all FDEs parsed");
        assert_eq!(image.eh.images[0].cies.len(), 1);
        assert!(image.eh.find_fde(F_THROW + 4).is_some());
        assert!(image.eh.find_fde(F_CLEAN + 0x2).is_some());
        assert!(image.eh.find_fde(HANDLER_PAD).is_some());
        assert!(image.eh.find_fde(super::synthetic::BASE + 0x9000).is_none());
    }

    #[test]
    fn raise_installs_cleanup_then_resume_installs_catchall() {
        let (mut image, sc) = build(&Spec::default());
        let fp_t = sc.initial.sp;
        let mut regs: UnwindRegs = sc.initial;
        let out = image.unwind_raise(&mut regs, sc.exc);
        assert_eq!(out, UnwindOutcome::Installed);
        // Cleanup phase installs the clean frame's pad first.
        assert_eq!(regs.pc, CLEAN_PAD);
        assert_eq!(regs.gpr[0], sc.exc, "x0 = exception object");
        assert_eq!(regs.gpr[1], 0, "x1 = ttype 0 for cleanup");
        assert_eq!(regs.gpr[19], X19_SENTINEL, "x19 restored by thrower CFI");
        assert_eq!(regs.gpr[28], sc.marker);
        assert_eq!(regs.sp, fp_t + 16);
        assert_eq!(regs.gpr[29], fp_t + 16);
        assert_eq!(regs.gpr[30], F_CLEAN + 0x10);
        // Phase 1 recorded the handler frame SP in private_2.
        assert_eq!(
            image.memory.read_u64(sc.exc + 24).expect("private_2"),
            fp_t + 32,
            "handler SP recorded by search phase"
        );
        // Landing pad ran (simulated) and calls _Unwind_Resume:
        // PC = return into the pad after the bl at CLEAN_PAD+24.
        regs.pc = CLEAN_PAD + 28;
        let out2 = image.unwind_resume(&mut regs, sc.exc);
        assert_eq!(out2, UnwindOutcome::Installed);
        assert_eq!(regs.pc, HANDLER_PAD);
        assert_eq!(regs.gpr[0], sc.exc);
        assert_eq!(regs.gpr[1], 1, "x1 = catch-all ttype index");
        assert_eq!(regs.sp, fp_t + 32);
    }

    #[test]
    fn native_typed_catch_matches_by_name_and_identity() {
        for handler in [
            HandlerAction::TypedName("i"),
            HandlerAction::TypedSameObject,
        ] {
            let spec = Spec {
                native: true,
                handler,
                ..Spec::default()
            };
            let (mut image, sc) = build(&spec);
            let mut regs = sc.initial;
            assert_eq!(
                image.unwind_raise(&mut regs, sc.exc),
                UnwindOutcome::Installed,
                "cleanup installs first for {handler:?}"
            );
            assert_eq!(regs.pc, CLEAN_PAD);
            regs.pc = CLEAN_PAD + 28;
            assert_eq!(
                image.unwind_resume(&mut regs, sc.exc),
                UnwindOutcome::Installed
            );
            assert_eq!(
                regs.pc, HANDLER_PAD,
                "typed handler reached for {handler:?}"
            );
            assert_eq!(regs.gpr[1], 1, "ttype index of the typed catch");
        }
    }

    #[test]
    fn typed_mismatch_and_foreign_typed_end_of_stack() {
        // Native thrown "i" vs catch "c": no match, search exhausts.
        let spec = Spec {
            native: true,
            handler: HandlerAction::TypedName("c"),
            ..Spec::default()
        };
        let (mut image, sc) = build(&spec);
        let mut regs = sc.initial;
        assert_eq!(
            image.unwind_raise(&mut regs, sc.exc),
            UnwindOutcome::EndOfStack(URC_END_OF_STACK)
        );
        assert_eq!(regs, sc.initial, "regs untouched when phase 1 exhausts");
        assert_eq!(
            image.memory.read_u64(sc.exc + 24).unwrap(),
            0,
            "private_2 unset"
        );
        // Foreign exception: typed catches never match, even with
        // the same type name present in the LSDA.
        let spec = Spec {
            native: false,
            handler: HandlerAction::TypedName("i"),
            ..Spec::default()
        };
        let (mut image, sc) = build(&spec);
        let mut regs = sc.initial;
        assert_eq!(
            image.unwind_raise(&mut regs, sc.exc),
            UnwindOutcome::EndOfStack(URC_END_OF_STACK)
        );
    }

    #[test]
    fn exc_spec_stops_foreign_search() {
        let spec = Spec {
            handler: HandlerAction::ExcSpec,
            ..Spec::default()
        };
        let (mut image, sc) = build(&spec);
        let mut regs = sc.initial;
        assert_eq!(
            image.unwind_raise(&mut regs, sc.exc),
            UnwindOutcome::Installed
        );
        assert_eq!(regs.pc, CLEAN_PAD, "cleanup still runs first");
        regs.pc = CLEAN_PAD + 28;
        assert_eq!(
            image.unwind_resume(&mut regs, sc.exc),
            UnwindOutcome::Installed
        );
        assert_eq!(regs.pc, HANDLER_PAD);
        assert_eq!(regs.gpr[1], (-1i64) as u64, "exception-spec ttype index -1");
    }

    #[test]
    fn guest_and_missing_personality_are_transparent() {
        // Documented limitations pinned: guest-defined personalities
        // are not called (frame transparent even with a catch-all
        // LSDA), and frames without a personality are transparent.
        for personality in [Pers::Guest, Pers::None] {
            let spec = Spec {
                personality,
                ..Spec::default()
            };
            let (mut image, sc) = build(&spec);
            let mut regs = sc.initial;
            assert_eq!(
                image.unwind_raise(&mut regs, sc.exc),
                UnwindOutcome::EndOfStack(URC_END_OF_STACK),
                "personality {personality:?} must stay transparent"
            );
        }
    }

    #[test]
    fn forced_unwind_resume_is_fatal() {
        let (mut image, sc) = build(&Spec::default());
        let mut regs = sc.initial;
        assert_eq!(
            image.unwind_raise(&mut regs, sc.exc),
            UnwindOutcome::Installed
        );
        image
            .memory
            .write_u64(sc.exc + 16, 1)
            .expect("set private_1");
        regs.pc = CLEAN_PAD + 28;
        assert_eq!(
            image.unwind_resume(&mut regs, sc.exc),
            UnwindOutcome::FatalAbort
        );
    }

    #[test]
    fn cfi_expression_rule_restores_register() {
        // Thrower saves x19 via DW_CFA_expression
        // (DW_OP_call_frame_cfa; lit24; minus) instead of offset.
        let spec = Spec {
            thrower_x19_expr: true,
            ..Spec::default()
        };
        let (mut image, sc) = build(&spec);
        let mut regs = sc.initial;
        assert_eq!(
            image.unwind_raise(&mut regs, sc.exc),
            UnwindOutcome::Installed
        );
        assert_eq!(regs.pc, CLEAN_PAD);
        assert_eq!(
            regs.gpr[19], X19_SENTINEL,
            "x19 restored via CFI expression"
        );
    }

    #[test]
    fn real_stremio_eh_frame_indexes_thousands_of_fdes() {
        // Real-binary regression (sample IPA via Git-LFS; skips
        // explicitly when LFS objects are not pulled — NEW-01):
        // the parser + signed CIE-pointer + indirect-pers fixes must
        // index the shipped __eh_frame (9105 FDEs / 208 CIEs in the
        // main binary at last count) - not silently drop them.
        use crate::macho::MachO;
        let ipa = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../samples/Stremio-2.1.4-29-plain.ipa");
        // NEW-01: the sample is a Git-LFS pointer in checkouts
        // without `git lfs pull`; skip explicitly (not silently)
        // instead of failing every such contributor's test run.
        let pkg = match crate::package::load_package(ipa.to_str().expect("ipa path utf8")) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "skipping real_stremio_eh_frame test: sample IPA unavailable ({e}); \
                     run `git lfs pull` to enable"
                );
                return;
            }
        };
        let macho = MachO::parse(pkg.executable_bytes.clone(), &pkg.executable)
            .expect("parse sample macho");
        let (seg, sect) = macho
            .segments
            .iter()
            .flat_map(|s| s.sections.iter().map(move |sec| (s, sec)))
            .find(|(_, sec)| sec.name == "__eh_frame" && sec.size > 0)
            .expect("__eh_frame section present");
        let file_off = (seg.fileoff + (sect.addr - seg.vmaddr)) as usize;
        let bytes = macho
            .data
            .get(file_off..file_off + sect.size as usize)
            .expect("__eh_frame bytes in file")
            .to_vec();
        let mut idx = super::EhIndex::default();
        idx.add_image(bytes, sect.addr, macho.image_base);
        let img = &idx.images[0];
        assert!(
            img.fdes.len() > 1000,
            "real __eh_frame must index thousands of FDEs, got {}",
            img.fdes.len()
        );
        assert!(
            img.cies.len() > 100,
            "real CIE count, got {}",
            img.cies.len()
        );
        assert!(
            img.cies.iter().any(|c| c.pers.is_some_and(|(_v, ind)| ind)),
            "real CIEs use indirect personality pointers (0x9B)"
        );
    }

    #[test]
    fn raise_with_unknown_pc_is_end_of_stack() {
        let (mut image, sc) = build(&Spec::default());
        let mut regs = sc.initial;
        regs.pc = 0xDEAD_0000;
        assert_eq!(
            image.unwind_raise(&mut regs, sc.exc),
            UnwindOutcome::EndOfStack(URC_END_OF_STACK)
        );
    }
}
