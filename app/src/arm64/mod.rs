//! Structured ARM64 decoder (semantic slice for the baseline translator).
//!
//! This module owns *identification and operand decoding* only: it maps a
//! raw instruction word to a typed [`Decoded`] value with validated fields.
//! Execution semantics live in `translator.rs` (native) and `cpu.rs`
//! (reference interpreter). The decoder is table-free and field-based: each
//! family extracts its fields explicitly, so invalid/reserved encodings are
//! rejected at decode time rather than falling through execution checks.
//!
//! Slice scope (baseline JIT milestone): MOV wide, ADR/ADRP, ADD/SUB
//! immediate and shifted-register, logical immediate, conditional select,
//! unconditional/conditional/test/compare branches, RET/BR/BLR recognition,
//! GPR load/store unsigned-immediate and unscaled, hints. Families outside
//! the slice decode to [`DecodeError::Unsupported`] (loud) until their
//! lowering milestone; FP/SIMD load/store encodings are decoded and flagged
//! so the translator can reject them precisely.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovKind {
    Movn,
    Movz,
    Movk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftKind {
    /// ADD/SUB shifted register (`sub` selects).
    AddSub { sub: bool, set_flags: bool },
    /// Logical shifted register: opc 0=AND 1=ORR 2=EOR 3=ANDS.
    Logical { opc: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CselKind {
    Sel,
    Inc,
    Inv,
    Neg,
}

/// Load/store operation derived from (size, opc), mirroring the reference
/// interpreter's `scalar_io` semantics (`cpu.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MulKind {
    /// MADD / MSUB (32- or 64-bit).
    Madd { sub: bool },
    /// SMADDL / SMSUBL (64-bit, sign-extended 32-bit operands).
    Smaddl { sub: bool },
    /// UMADDL / UMSUBL (64-bit, zero-extended 32-bit operands).
    Umaddl { sub: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LdStKind {
    Store,
    LoadZeroExtend,
    /// Sign-extend from the access size to a full 64-bit destination.
    LoadSignExtend64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decoded {
    MovWide {
        sf: bool,
        kind: MovKind,
        hw: u32,
        imm16: u16,
        rd: u8,
    },
    AddSubImm {
        sf: bool,
        sub: bool,
        set_flags: bool,
        /// Already-shifted immediate value (imm12, or imm12<<12 when sh=1).
        imm: u64,
        rn: u8,
        rd: u8,
    },
    LogicalImm {
        sf: bool,
        opc: u32,
        imm: u64,
        rn: u8,
        rd: u8,
    },
    ShiftedReg {
        sf: bool,
        kind: ShiftKind,
        /// 0=LSL 1=LSR 2=ASR 3=ROR (ROR only valid for logical).
        shift_type: u32,
        imm6: u32,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    /// Recognised; translator slice rejects it loudly until extended-reg
    /// lowering lands.
    AddSubExtended {
        sf: bool,
        sub: bool,
        set_flags: bool,
        rm: u8,
        option: u32,
        imm3: u32,
        rn: u8,
        rd: u8,
    },
    Csel {
        sf: bool,
        kind: CselKind,
        rm: u8,
        cond: u32,
        rn: u8,
        rd: u8,
    },
    Multiply {
        sf: bool,
        kind: MulKind,
        rm: u8,
        ra: u8,
        rn: u8,
        rd: u8,
    },
    Adr {
        adrp: bool,
        /// Byte offset: for ADR the signed byte immediate; for ADRP the
        /// signed page offset (already shifted left by 12).
        imm: i64,
        rd: u8,
    },
    Branch {
        link: bool,
        imm_words: i32,
    },
    BranchCond {
        cond: u32,
        imm_words: i32,
    },
    CompareBranch {
        sf: bool,
        nonzero: bool,
        imm_words: i32,
        rt: u8,
    },
    TestBranch {
        nonzero: bool,
        bit: u32,
        imm_words: i32,
        rt: u8,
    },
    BranchReg {
        link: bool,
        is_ret: bool,
        rn: u8,
    },
    LoadStoreUnsigned {
        size_log2: u32,
        kind: LdStKind,
        /// Byte offset (imm12 already scaled by access size).
        offset: u64,
        rn: u8,
        rt: u8,
        fp: bool,
    },
    LoadStoreUnscaled {
        size_log2: u32,
        kind: LdStKind,
        imm9: i64,
        /// 0 = unscaled offset (only form the slice lowers).
        mode: u32,
        rn: u8,
        rt: u8,
        fp: bool,
    },
    Hint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Encoding is not in the decoder slice.
    Unsupported { word: u32 },
    /// Encoding matches a family pattern but reserved fields are invalid.
    Reserved { word: u32, why: &'static str },
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Unsupported { word } => {
                write!(f, "unsupported instruction encoding 0x{word:08x}")
            }
            DecodeError::Reserved { word, why } => {
                write!(f, "reserved instruction encoding 0x{word:08x}: {why}")
            }
        }
    }
}

fn ldst_kind(size_log2: u32, opc: u32, word: u32) -> Result<LdStKind, DecodeError> {
    match (size_log2, opc) {
        (_, 0) => Ok(LdStKind::Store),
        (_, 1) => Ok(LdStKind::LoadZeroExtend),
        (0, 2) | (0, 3) | (1, 2) | (1, 3) | (2, 2) => Ok(LdStKind::LoadSignExtend64),
        _ => Err(DecodeError::Reserved {
            word,
            why: "invalid load/store size/opc combination",
        }),
    }
}

/// Decode one A64 instruction word into the semantic slice representation.
pub fn decode(word: u32) -> Result<Decoded, DecodeError> {
    let sf = word >> 31 == 1;
    let rd = (word & 0x1F) as u8;
    let rn = ((word >> 5) & 0x1F) as u8;

    // MOV wide immediate: sf opc(2) 100101 hw imm16 Rd
    if (word >> 23) & 0x3F == 0b100101 {
        let opc = (word >> 29) & 0x3;
        let hw = (word >> 21) & 0x3;
        if opc == 1 {
            return Err(DecodeError::Reserved {
                word,
                why: "MOV wide opc=01 is reserved",
            });
        }
        if !sf && hw > 1 {
            return Err(DecodeError::Reserved {
                word,
                why: "MOV wide hw>1 requires sf=1",
            });
        }
        return Ok(Decoded::MovWide {
            sf,
            kind: match opc {
                0 => MovKind::Movn,
                2 => MovKind::Movz,
                _ => MovKind::Movk,
            },
            hw,
            imm16: ((word >> 5) & 0xFFFF) as u16,
            rd,
        });
    }

    // ADR/ADRP: op immlo(2) 10000 immhi(19) Rd
    if (word >> 24) & 0x1F == 0b10000 {
        let adrp = word >> 31 == 1;
        let immlo = (word >> 29) & 0x3;
        let immhi = (word >> 5) & 0x7FFFF;
        let imm21 = (immhi << 2) | immlo;
        let imm = crate::isa::sign_extend(u64::from(imm21), 21);
        return Ok(Decoded::Adr {
            adrp,
            imm: if adrp { imm << 12 } else { imm },
            rd,
        });
    }

    // ADD/SUB immediate: sf op S 100010 sh imm12 Rn Rd
    if (word >> 23) & 0x3F == 0b100010 {
        let sh = (word >> 22) & 0x3;
        if sh > 1 {
            return Err(DecodeError::Reserved {
                word,
                why: "ADD/SUB immediate shift field > 1",
            });
        }
        let imm12 = ((word >> 10) & 0xFFF) as u64;
        return Ok(Decoded::AddSubImm {
            sf,
            sub: word >> 30 & 1 == 1,
            set_flags: word >> 29 & 1 == 1,
            imm: imm12 << (sh * 12),
            rn,
            rd,
        });
    }

    // Logical immediate: sf opc(2) 100100 N immr imms Rn Rd
    if (word >> 23) & 0x3F == 0b100100 {
        let opc = (word >> 29) & 0x3;
        let n = word >> 22 & 1;
        let immr = (word >> 16) & 0x3F;
        let imms = (word >> 10) & 0x3F;
        let imm = crate::isa::decode_bit_masks(n == 1, immr, imms, if sf { 64 } else { 32 })
            .ok_or(DecodeError::Reserved {
                word,
                why: "invalid logical immediate bitmask",
            })?;
        return Ok(Decoded::LogicalImm {
            sf,
            opc,
            imm,
            rn,
            rd,
        });
    }

    // ADD/SUB shifted register: sf op S 01011 shift 0 Rm imm6 Rn Rd
    // ADD/SUB extended register: sf op S 01011 opt=1 Rm option imm3 Rn Rd
    if (word >> 24) & 0x1F == 0b01011 {
        let sub = word >> 30 & 1 == 1;
        let set_flags = word >> 29 & 1 == 1;
        let rm = ((word >> 16) & 0x1F) as u8;
        if word >> 21 & 1 == 1 {
            return Ok(Decoded::AddSubExtended {
                sf,
                sub,
                set_flags,
                rm,
                option: (word >> 13) & 0x7,
                imm3: (word >> 10) & 0x7,
                rn,
                rd,
            });
        }
        let shift_type = (word >> 22) & 0x3;
        let imm6 = (word >> 10) & 0x3F;
        if !sf && imm6 >= 32 {
            return Err(DecodeError::Reserved {
                word,
                why: "shift amount >= 32 requires sf=1",
            });
        }
        return Ok(Decoded::ShiftedReg {
            sf,
            kind: ShiftKind::AddSub { sub, set_flags },
            shift_type,
            imm6,
            rm,
            rn,
            rd,
        });
    }

    // Logical shifted register: sf opc(2) 01010 shift N Rm imm6 Rn Rd
    if (word >> 24) & 0x1F == 0b01010 && word >> 21 & 1 == 0 {
        let shift_type = (word >> 22) & 0x3;
        let imm6 = (word >> 10) & 0x3F;
        if !sf && imm6 >= 32 {
            return Err(DecodeError::Reserved {
                word,
                why: "shift amount >= 32 requires sf=1",
            });
        }
        return Ok(Decoded::ShiftedReg {
            sf,
            kind: ShiftKind::Logical {
                opc: (word >> 29) & 0x3,
            },
            shift_type,
            imm6,
            rm: ((word >> 16) & 0x1F) as u8,
            rn,
            rd,
        });
    }

    // Multiply-add family: sf 00 11011 xxx Rm o0 Ra Rn Rd
    // (bits 28:21 = 0xD8 MADD, 0xD9 SMADDL, 0xDD UMADDL; 0xDA/0xDE are
    // SMULH/UMULH, left unsupported in this slice).
    if matches!((word >> 21) & 0xFF, 0xD8 | 0xD9 | 0xDD) {
        if word >> 29 & 0x3 != 0 {
            return Err(DecodeError::Reserved {
                word,
                why: "multiply bits30:29 must be zero",
            });
        }
        let grp = (word >> 21) & 0xFF;
        if grp != 0xD8 && !sf {
            return Err(DecodeError::Reserved {
                word,
                why: "long multiply requires sf=1",
            });
        }
        let sub = word >> 15 & 1 == 1;
        return Ok(Decoded::Multiply {
            sf,
            kind: match grp {
                0xD8 => MulKind::Madd { sub },
                0xD9 => MulKind::Smaddl { sub },
                _ => MulKind::Umaddl { sub },
            },
            rm: ((word >> 16) & 0x1F) as u8,
            ra: ((word >> 10) & 0x1F) as u8,
            rn,
            rd,
        });
    }

    // Conditional select: sf op 0 11010100 Rm cond 0 op2 Rn Rd
    if (word >> 21) & 0xFF == 0xD4 && word >> 29 & 1 == 0 {
        if word >> 11 & 1 == 1 {
            return Err(DecodeError::Reserved {
                word,
                why: "conditional select bit11 must be 0",
            });
        }
        let op = word >> 30 & 1;
        let op2 = word >> 10 & 1;
        return Ok(Decoded::Csel {
            sf,
            kind: match (op, op2) {
                (0, 0) => CselKind::Sel,
                (0, 1) => CselKind::Inc,
                (1, 0) => CselKind::Inv,
                _ => CselKind::Neg,
            },
            rm: ((word >> 16) & 0x1F) as u8,
            cond: (word >> 12) & 0xF,
            rn,
            rd,
        });
    }

    // Unconditional branch immediate: op(31) 00101 imm26
    if (word >> 26) & 0x1F == 0b00101 {
        return Ok(Decoded::Branch {
            link: word >> 31 == 1,
            imm_words: crate::isa::sign_extend(u64::from(word & 0x3FF_FFFF), 26) as i32,
        });
    }

    // Branch conditional: 01010100 imm19 0 cond
    if word & 0xFF00_0010 == 0x5400_0000 {
        return Ok(Decoded::BranchCond {
            cond: word & 0xF,
            imm_words: crate::isa::sign_extend(u64::from((word >> 5) & 0x7FFFF), 19) as i32,
        });
    }

    // Compare branch: sf 011010 op imm19 Rt
    if (word >> 25) & 0x3F == 0b011010 {
        return Ok(Decoded::CompareBranch {
            sf,
            nonzero: word >> 24 & 1 == 1,
            imm_words: crate::isa::sign_extend(u64::from((word >> 5) & 0x7FFFF), 19) as i32,
            rt: rd,
        });
    }

    // Test branch: b5 011011 op b40 imm14 Rt
    if (word >> 25) & 0x3F == 0b011011 {
        return Ok(Decoded::TestBranch {
            nonzero: word >> 24 & 1 == 1,
            bit: (((word >> 31) & 1) << 5) | ((word >> 19) & 0x1F),
            imm_words: crate::isa::sign_extend(u64::from((word >> 5) & 0x3FFF), 14) as i32,
            rt: rd,
        });
    }

    // BR / BLR / RET
    match word & 0xFFFF_FC1F {
        0xD61F_0000 => {
            return Ok(Decoded::BranchReg {
                link: false,
                is_ret: false,
                rn,
            });
        }
        0xD63F_0000 => {
            return Ok(Decoded::BranchReg {
                link: true,
                is_ret: false,
                rn,
            });
        }
        0xD65F_0000 => {
            return Ok(Decoded::BranchReg {
                link: false,
                is_ret: true,
                rn,
            });
        }
        _ => {}
    }

    // Hint space (NOP/YIELD/WFE/…): decoded, lowered as nop in the slice
    // (single-threaded model has no wait/blocking semantics to honour).
    if word & 0xFFFF_F01F == 0xD503_201F {
        return Ok(Decoded::Hint);
    }

    // Load/store unsigned immediate: size 111 V 01 opc imm12 Rn Rt
    if word & 0x3B00_0000 == 0x3900_0000 {
        let size_log2 = word >> 30;
        let opc = (word >> 22) & 0x3;
        let fp = word >> 26 & 1 == 1;
        let imm12 = ((word >> 10) & 0xFFF) as u64;
        return Ok(Decoded::LoadStoreUnsigned {
            size_log2,
            kind: ldst_kind(size_log2, opc, word)?,
            offset: imm12 << size_log2,
            rn,
            rt: rd,
            fp,
        });
    }

    // Load/store unscaled immediate: size 111 V 00 opc 0 imm9 mode Rn Rt
    if word & 0x3B20_0000 == 0x3800_0000 && word >> 21 & 1 == 0 {
        let size_log2 = word >> 30;
        let opc = (word >> 22) & 0x3;
        return Ok(Decoded::LoadStoreUnscaled {
            size_log2,
            kind: ldst_kind(size_log2, opc, word)?,
            imm9: crate::isa::sign_extend(u64::from((word >> 12) & 0x1FF), 9),
            mode: (word >> 10) & 0x3,
            rn,
            rt: rd,
            fp: word >> 26 & 1 == 1,
        });
    }

    Err(DecodeError::Unsupported { word })
}

/// Instruction encoders used by tests and the benchmark harness to build
/// guest code words from fields (single source of truth for slice encodings
/// exercised end-to-end). Not guest code shipped in the product path.
#[allow(dead_code)] // individual helpers are used by different tests/benches
pub(crate) mod synth {
    pub fn movz(sf: bool, imm16: u16, hw: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | (0b10 << 29)
            | (0b100101 << 23)
            | (hw << 21)
            | (u32::from(imm16) << 5)
            | rd
    }
    pub fn movk(sf: bool, imm16: u16, hw: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | (0b11 << 29)
            | (0b100101 << 23)
            | (hw << 21)
            | (u32::from(imm16) << 5)
            | rd
    }
    pub fn movn(sf: bool, imm16: u16, hw: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31) | (0b100101 << 23) | (hw << 21) | (u32::from(imm16) << 5) | rd
    }
    pub fn add_sub_imm(
        sf: bool,
        sub: bool,
        set_flags: bool,
        imm12: u32,
        sh: bool,
        rn: u32,
        rd: u32,
    ) -> u32 {
        (u32::from(sf) << 31)
            | (u32::from(sub) << 30)
            | (u32::from(set_flags) << 29)
            | (0b100010 << 23)
            | (u32::from(sh) << 22)
            | ((imm12 & 0xFFF) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn add_shifted(sf: bool, sub: bool, set_flags: bool, rm: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | (u32::from(sub) << 30)
            | (u32::from(set_flags) << 29)
            | (0b01011 << 24)
            | ((rm & 0x1F) << 16)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn cbnz(sf: bool, imm_words: i32, rt: u32) -> u32 {
        (u32::from(sf) << 31)
            | (0b011010 << 25)
            | (1 << 24)
            | (((imm_words as u32) & 0x7FFFF) << 5)
            | (rt & 0x1F)
    }
    pub fn cbz(sf: bool, imm_words: i32, rt: u32) -> u32 {
        (u32::from(sf) << 31)
            | (0b011010 << 25)
            | (((imm_words as u32) & 0x7FFFF) << 5)
            | (rt & 0x1F)
    }
    pub fn b_cond(cond: u32, imm_words: i32) -> u32 {
        0x5400_0000 | (((imm_words as u32) & 0x7FFFF) << 5) | (cond & 0xF)
    }
    /// grp: 0xD8 madd, 0xD9 smaddl, 0xDD umaddl. o0: sub flag.
    pub fn multiply(grp: u32, sf: bool, sub: bool, rm: u32, ra: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | ((grp & 0xFF) << 21)
            | ((rm & 0x1F) << 16)
            | (u32::from(sub) << 15)
            | ((ra & 0x1F) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn csel(sf: bool, op: u32, op2: u32, rm: u32, cond: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | ((op & 1) << 30)
            | (0xD4 << 21)
            | ((rm & 0x1F) << 16)
            | ((cond & 0xF) << 12)
            | ((op2 & 1) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn branch(link: bool, imm_words: i32) -> u32 {
        (u32::from(link) << 31) | (0b00101 << 26) | ((imm_words as u32) & 0x3FF_FFFF)
    }
    pub fn adrp(rd: u32, imm21: u32) -> u32 {
        (1 << 31)
            | (((imm21 >> 2) & 0x7FFFF) << 5)
            | ((imm21 & 3) << 29)
            | (0b10000 << 24)
            | (rd & 0x1F)
    }
    /// `mov rd, rm` = ORR rd, XZR, rm (shifted register, LSL 0).
    pub fn mov_reg(rd: u32, rm: u32) -> u32 {
        (1 << 31) | (0b01 << 29) | (0b01010 << 24) | ((rm & 0x1F) << 16) | (31 << 5) | (rd & 0x1F)
    }
    pub fn logical_imm_raw(
        sf: bool,
        opc: u32,
        n: bool,
        immr: u32,
        imms: u32,
        rn: u32,
        rd: u32,
    ) -> u32 {
        (u32::from(sf) << 31)
            | ((opc & 3) << 29)
            | (0b100100 << 23)
            | (u32::from(n) << 22)
            | ((immr & 0x3F) << 16)
            | ((imms & 0x3F) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn ret() -> u32 {
        0xD65F_03C0
    }
    /// Unsigned-offset load/store: size_log2 in 0..=3, opc 0=store 1=load.
    pub fn ldst_unsigned(size_log2: u32, opc: u32, imm12: u32, rn: u32, rt: u32) -> u32 {
        (size_log2 << 30)
            | (0b111 << 27)
            | (0b01 << 24)
            | ((opc & 3) << 22)
            | ((imm12 & 0xFFF) << 10)
            | ((rn & 0x1F) << 5)
            | (rt & 0x1F)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movz_known_encoding() {
        assert_eq!(synth::movz(true, 1, 0, 0), 0xD280_0020);
        assert_eq!(
            decode(0xD280_0020).unwrap(),
            Decoded::MovWide {
                sf: true,
                kind: MovKind::Movz,
                hw: 0,
                imm16: 1,
                rd: 0,
            }
        );
    }

    #[test]
    fn reserved_movwide_hw_rejected_for_32bit() {
        let w = synth::movz(false, 1, 2, 0);
        assert!(matches!(decode(w), Err(DecodeError::Reserved { .. })));
    }

    #[test]
    fn ret_decodes() {
        assert_eq!(
            decode(synth::ret()).unwrap(),
            Decoded::BranchReg {
                link: false,
                is_ret: true,
                rn: 30,
            }
        );
    }

    #[test]
    fn unknown_word_is_unsupported() {
        assert_eq!(
            decode(0xFFFF_FFFF),
            Err(DecodeError::Unsupported { word: 0xFFFF_FFFF })
        );
    }
}
