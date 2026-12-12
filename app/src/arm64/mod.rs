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
    /// Logical shifted register: opc 0=AND 1=ORR 2=EOR 3=ANDS;
    /// `inv` is the N bit (BIC/ORN/EON/BICS invert the shifted Rm).
    Logical { opc: u32, inv: bool },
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
    /// ADC/ADCS/SBC/SBCS (add/subtract with carry): result is
    /// Rn + Rm + C (ADC) or Rn - Rm - (1-C) (SBC), C = PSTATE.C.
    AddSubCarry {
        sf: bool,
        sub: bool,
        set_flags: bool,
        rm: u8,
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
        /// Access size in bytes (FP 128-bit forms use 16 with size_log2=0).
        access: u32,
    },
    /// Load/store exclusive (LDXR/STXR/LDAXR/STLXR/LDXP/STXP and
    /// acquire/release forms) and the CAS family (CASB/CASH/CAS and
    /// CASP pair forms), classified per DDI0487 at decode (Cycle 18):
    /// CAS = o2=1,o1=1,Rt2=11111 (loaded value written to Rs,
    /// zero-extended; Rt holds the desired value and is NOT
    /// written); CASP = o2=0,o1=1,Rt2=11111 with bit31=0 and even
    /// Rs/Rt; pair exclusives = o2=0,o1=1,Rt2!=11111 with element
    /// size 4 (size=10) or 8 (size=11); singles = o1=0,o2=0.
    Exclusive {
        /// Bytes transferred per register (1/2/4/8).
        access: u32,
        load: bool,
        pair: bool,
        cas: bool,
        cas_pair: bool,
        /// LDAR/STLR acquire/release forms (o2=1, o1=0, Rs=Rt2=11111):
        /// plain load/store with no reservation or status register.
        acq_rel: bool,
        /// Status register (exclusive store) / expected-value
        /// register (CAS).
        rs: u8,
        rn: u8,
        rt: u8,
        rt2: u8,
    },
    LoadPair {
        fp: bool,
        load: bool,
        /// Operand access size in bytes (LDPSW: 4, sign-extended to 64).
        access: u32,
        ldpsw: bool,
        /// 1 = post-index, 3 = pre-index, 2 = signed offset.
        mode: u32,
        /// Signed byte offset (imm7 already scaled).
        offset: i64,
        rn: u8,
        rt: u8,
        rt2: u8,
    },
    Bitfield {
        sf: bool,
        opc: u32,
        immr: u32,
        imms: u32,
        rn: u8,
        rd: u8,
    },
    Extr {
        sf: bool,
        rm: u8,
        imms: u32,
        rn: u8,
        rd: u8,
    },
    Ccmp {
        sf: bool,
        is_add: bool,
        imm_form: bool,
        rm_or_imm5: u32,
        cond: u32,
        nzcv_imm: u32,
        rn: u8,
    },
    Dp2Source {
        sf: bool,
        opcode: u32,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    /// Data-processing 1-source (RBIT/REV/CLZ/CLS): opcodes
    /// 0=RBIT 1=REV16 2=REV32 3=REV64 4=CLZ 5=CLS.
    Dp1Source {
        sf: bool,
        opcode: u32,
        rn: u8,
        rd: u8,
    },
    MulHigh {
        signed: bool,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    LoadStoreRegOffset {
        kind: LdStKind,
        access: u32,
        rm: u8,
        option: u32,
        shift: u32,
        rn: u8,
        rt: u8,
        fp: bool,
    },
    LoadStoreUnscaled {
        size_log2: u32,
        kind: LdStKind,
        access: u32,
        imm9: i64,
        /// 0 = unscaled offset (only form the slice lowers).
        mode: u32,
        rn: u8,
        rt: u8,
        fp: bool,
    },
    Hint,
    /// DMB/DSB/ISB barrier (CRn=0011 hint space). Lowered as nop
    /// ONLY under the current single-threaded execution model,
    /// where no other guest thread can observe reordering; a
    /// future concurrent guest execution model must give these
    /// real barrier semantics (ARM DDI0487) instead.
    Barrier,
    /// CLREX: clear the executing PE's exclusive monitor
    /// (DDI0487). Guest threads each carry a modelled reservation
    /// (see semantic-defects SD-6 note / Cycle-18 design).
    Clrex,
    /// MRS/MSR to FPCR or FPSR (Cycle 20): the only system-register
    /// moves modelled (encodings S3_3_C4_C4_0 / S3_3_C4_C4_1 in the
    /// op0=11 space, DDI0487 D23.3). `write` = MSR (register ->
    /// system register); `fpsr` selects FPSR over FPCR. All other
    /// system-register moves remain loud decode errors.
    FpSysReg {
        write: bool,
        fpsr: bool,
        rt: u8,
    },
    FpMovImm {
        ftype: u32,
        imm8: u32,
        rd: u8,
    },
    FpDp3 {
        ftype: u32,
        neg: bool,
        sub: bool,
        rm: u8,
        ra: u8,
        rn: u8,
        rd: u8,
    },
    FpDp2 {
        ftype: u32,
        opcode: u32,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    FpDp1 {
        ftype: u32,
        grp: u32,
        rn: u8,
        rd: u8,
    },
    FpCompare {
        ftype: u32,
        rm: u8,
        rn: u8,
        ccmp: bool,
        cond: u32,
        nzcv_imm: u32,
        zero: bool,
    },
    FpConv {
        sf: bool,
        ftype: u32,
        rmode: u32,
        opcode: u32,
        rn: u8,
        rd: u8,
    },
    SimdCopy {
        kind: CopyKind,
        q: bool,
        imm5: u32,
        imm4: u32,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    SimdModImm {
        q: bool,
        op: u32,
        cmode: u32,
        imm8: u32,
        bit29: u32,
        bit11: u32,
        rd: u8,
    },
    /// Advanced SIMD shift by immediate (vector/scalar):
    /// immh bits22:19, immb bits18:16, opcode bits15:11,
    /// bit10 = 1. Element size/shift derive from immh:immb.
    SimdShiftImm {
        q: bool,
        u: bool,
        scalar: bool,
        immh: u32,
        immb: u32,
        opcode: u32,
        rn: u8,
        rd: u8,
    },
    /// Advanced SIMD by indexed element (vector/scalar): raw
    /// fields size bits23:22, L bit21, M bit20, Rm-low bits19:16,
    /// opcode bits15:12, H bit11. Index/Rm-high-bit derivation is
    /// family-specific (integer vs FP, element size) and lives in
    /// the lowering helpers.
    SimdByElem {
        q: bool,
        u: bool,
        scalar: bool,
        size: u32,
        l: u32,
        m: u32,
        rm_lo: u32,
        opcode: u32,
        h: u32,
        rn: u8,
        rd: u8,
    },
    SimdLogical {
        q: bool,
        u: u32,
        b2321: u32,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    SimdThreeSame {
        q: bool,
        u: bool,
        scalar: bool,
        size: u32,
        opcode: u32,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    /// ZIP1/ZIP2/UZP1/UZP2/TRN1/TRN2 permute: kind = opcode&7
    /// (3=UZP, 5=TRN, 7=ZIP), second = opcode>>3 (1 forms use
    /// odd/high-half elements). Encoding U=0, bit21=0, bit10=0.
    SimdPermute {
        q: bool,
        scalar: bool,
        size: u32,
        kind: u32,
        second: bool,
        rm: u8,
        rn: u8,
        rd: u8,
    },
    SimdMisc {
        q: bool,
        u: bool,
        scalar: bool,
        size: u32,
        op6: u32,
        bit20: u32,
        rn: u8,
        rd: u8,
    },
    SimdCmpZero {
        q: bool,
        u: bool,
        scalar: bool,
        size: u32,
        op_bit: u32,
        rn: u8,
        rd: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    DupElem,
    DupGen,
    InsGen,
    Smov,
    Umov,
    InsElem,
    Ext,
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

/// FP scalar transfer access size in bytes by (size, opc), mirroring the
/// reference interpreter's `scalar_io_fp` table.
fn fp_access(size_log2: u32, opc: u32) -> u32 {
    match (size_log2, opc) {
        (0, 0) | (0, 1) => 1,
        (0, _) => 16,
        (1, _) => 2,
        (2, _) => 4,
        _ => 8,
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

    // Bitfield moves: sf opc(2) 100110 N immr imms Rn Rd
    if word & 0x1F80_0000 == 0x1300_0000 {
        let opc = (word >> 29) & 0x3;
        let n = word >> 22 & 1;
        let immr = (word >> 16) & 0x3F;
        let imms = (word >> 10) & 0x3F;
        if n != u32::from(sf) || opc == 3 {
            return Err(DecodeError::Reserved {
                word,
                why: "bitfield N/opc mismatch",
            });
        }
        if !sf && (immr >> 5 == 1 || imms >> 5 == 1) {
            return Err(DecodeError::Reserved {
                word,
                why: "32-bit bitfield immr/imms must be < 32",
            });
        }
        return Ok(Decoded::Bitfield {
            sf,
            opc,
            immr,
            imms,
            rn,
            rd,
        });
    }

    // EXTR: sf 00 100111 N 0 Rm imms Rn Rd
    if word & 0x1FA0_0000 == 0x1380_0000 {
        if (word >> 22) & 1 != u32::from(sf) {
            return Err(DecodeError::Reserved {
                word,
                why: "EXTR N must equal sf",
            });
        }
        let imms = (word >> 10) & 0x3F;
        if !sf && imms >> 5 == 1 {
            return Err(DecodeError::Reserved {
                word,
                why: "32-bit EXTR imms must be < 32",
            });
        }
        return Ok(Decoded::Extr {
            sf,
            rm: ((word >> 16) & 0x1F) as u8,
            imms,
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

    // ADC/SBC (with carry): sf op S 11010000 Rm 000000 Rn Rd.
    // Bits[15:10] must be zero (reserved otherwise).
    if (word >> 21) & 0xFF == 0xD0 {
        if (word >> 10) & 0x3F != 0 {
            return Err(DecodeError::Reserved {
                word,
                why: "ADC/SBC imm6 field must be zero",
            });
        }
        return Ok(Decoded::AddSubCarry {
            sf,
            sub: word >> 30 & 1 == 1,
            set_flags: word >> 29 & 1 == 1,
            rm: ((word >> 16) & 0x1F) as u8,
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
            if word >> 22 & 0x3 != 0 {
                return Err(DecodeError::Reserved {
                    word,
                    why: "ADD/SUB extended fixed bits[23:22] must be 00",
                });
            }
            if (word >> 10) & 0x7 > 4 {
                return Err(DecodeError::Reserved {
                    word,
                    why: "ADD/SUB extended imm3 > 4",
                });
            }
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
        if shift_type == 3 {
            // ROR is not a valid shift for ADD/SUB shifted register.
            return Err(DecodeError::Reserved {
                word,
                why: "ROR shift in ADD/SUB shifted register",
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
    if (word >> 24) & 0x1F == 0b01010 {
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
                inv: word >> 21 & 1 == 1,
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
    if matches!((word >> 21) & 0xFF, 0xD8..=0xDE) {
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
        if grp == 0xDA || grp == 0xDE {
            let ra = (word >> 10) & 0x1F;
            if !sf || ra != 31 {
                return Err(DecodeError::Reserved {
                    word,
                    why: "SMULH/UMULH require sf=1 and Ra=XZR",
                });
            }
            return Ok(Decoded::MulHigh {
                signed: grp == 0xDA,
                rm: ((word >> 16) & 0x1F) as u8,
                rn,
                rd,
            });
        }
        if grp != 0xD8 && grp != 0xD9 && grp != 0xDD {
            return Err(DecodeError::Reserved {
                word,
                why: "reserved multiply group",
            });
        }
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

    // Conditional compare: sf op S=1 11010010 Rm/imm5 cond o3 Rn nzcv
    // (o2=bit10 must be 0 in both register and immediate forms).
    if (word >> 21) & 0xFF == 0xD2 && word >> 29 & 1 == 1 {
        if word >> 10 & 1 == 1 {
            return Err(DecodeError::Reserved {
                word,
                why: "conditional compare o2 bit must be 0",
            });
        }
        return Ok(Decoded::Ccmp {
            sf,
            is_add: word >> 30 & 1 == 0,
            imm_form: word >> 11 & 1 == 1,
            rm_or_imm5: (word >> 16) & 0x1F,
            cond: (word >> 12) & 0xF,
            nzcv_imm: word & 0xF,
            rn,
        });
    }

    // Data-processing 1-source: sf 1 0 11010110 Rm(=0) opcode Rn Rd
    // (RBIT/REV/CLZ/CLS). Checked before the 2-source form (bit 30 set).
    if word & 0x7FE0_0000 == 0x5AC0_0000 {
        let opcode = (word >> 10) & 0x3F;
        if (word >> 16) & 0x1F != 0 || !(0..=5).contains(&opcode) || (opcode == 3 && !sf) {
            return Err(DecodeError::Reserved {
                word,
                why: "invalid DP1-source encoding",
            });
        }
        return Ok(Decoded::Dp1Source { sf, opcode, rn, rd });
    }

    // Data-processing 2-source: sf 0 0 11010110 Rm opcode Rn Rd
    if word & 0x7FE0_0000 == 0x1AC0_0000 {
        return Ok(Decoded::Dp2Source {
            sf,
            opcode: (word >> 10) & 0x3F,
            rm: ((word >> 16) & 0x1F) as u8,
            rn,
            rd,
        });
    }

    // FMOV scalar immediate (checked before the FP DP block).
    if word >> 29 & 0x7 == 0
        && word >> 28 & 1 == 1
        && word >> 25 & 0x7 == 0x7
        && word >> 24 & 1 == 0
        && word >> 21 & 1 == 1
        && word >> 10 & 0x7 == 0b100
        && word >> 5 & 0x1F == 0
    {
        let ftype = (word >> 22) & 0x3;
        if ftype == 2 {
            return Err(DecodeError::Reserved {
                word,
                why: "FMOV immediate ftype=10 is reserved",
            });
        }
        return Ok(Decoded::FpMovImm {
            ftype,
            imm8: (word >> 13) & 0xFF,
            rd,
        });
    }

    // FP data-processing 1-source conversions / FMOV general:
    // bits28=1, bits30-29=00, bits27-25=111, bit24=0, bit21=1, bits15-10=0.
    if word >> 28 & 1 == 1
        && word >> 29 & 0x3 == 0
        && word >> 25 & 0x7 == 0x7
        && word >> 24 & 1 == 0
        && word >> 21 & 1 == 1
        && word >> 10 & 0x3F == 0
    {
        let ftype = (word >> 22) & 0x3;
        let opcode = (word >> 16) & 0x7;
        if ftype == 2 || (ftype == 3 && opcode != 6 && opcode != 7) {
            return Err(DecodeError::Reserved {
                word,
                why: "unsupported FP conversion shape (half/fixed-point handled in translator)",
            });
        }
        return Ok(Decoded::FpConv {
            sf,
            ftype,
            rmode: (word >> 19) & 0x3,
            opcode,
            rn,
            rd,
        });
    }

    // FP data-processing (DP1/DP2/DP3 + compares):
    // bit31=0, bits30-29=00, bit28=1, bits27-25=111.
    if word >> 31 == 0 && word >> 29 & 0x3 == 0 && word >> 28 & 1 == 1 && word >> 25 & 0x7 == 0x7 {
        let ftype = (word >> 22) & 0x3;
        if ftype == 2 {
            return Err(DecodeError::Reserved {
                word,
                why: "FP ftype=10 is reserved",
            });
        }
        if word >> 24 & 1 == 1 {
            // DP3 fused multiply-add.
            return Ok(Decoded::FpDp3 {
                ftype,
                neg: word >> 21 & 1 == 1,
                sub: word >> 15 & 1 == 1,
                rm: ((word >> 16) & 0x1F) as u8,
                ra: ((word >> 10) & 0x1F) as u8,
                rn,
                rd,
            });
        }
        let cmp_form = (word >> 10) & 0x3;
        if cmp_form == 0b01 && word >> 21 & 1 == 1 {
            // FCCMP
            if word >> 4 & 1 == 1 {
                return Err(DecodeError::Reserved {
                    word,
                    why: "FCCMP bit4 must be zero",
                });
            }
            return Ok(Decoded::FpCompare {
                ftype,
                rm: ((word >> 16) & 0x1F) as u8,
                rn,
                ccmp: true,
                cond: (word >> 12) & 0xF,
                nzcv_imm: word & 0xF,
                zero: false,
            });
        }
        if (word >> 10) & 0xF == 0b1000 && word >> 21 & 1 == 1 {
            // FCMP (reg or zero)
            if word >> 3 & 0x3 != 0 {
                return Err(DecodeError::Reserved {
                    word,
                    why: "FCMP opc bits4:3 must be zero",
                });
            }
            let op = (word >> 14) & 0x3;
            if op > 1 {
                return Err(DecodeError::Reserved {
                    word,
                    why: "FCMP op form not supported",
                });
            }
            return Ok(Decoded::FpCompare {
                ftype,
                rm: ((word >> 16) & 0x1F) as u8,
                rn,
                ccmp: false,
                cond: 0,
                nzcv_imm: 0,
                zero: op == 1,
            });
        }
        if word >> 10 & 0x3 == 0b10 && word >> 21 & 1 == 1 {
            return Ok(Decoded::FpDp2 {
                ftype,
                opcode: (word >> 12) & 0xF,
                rm: ((word >> 16) & 0x1F) as u8,
                rn,
                rd,
            });
        }
        if word >> 10 & 0x1F == 0b10000 && word >> 21 & 1 == 1 {
            return Ok(Decoded::FpDp1 {
                ftype,
                grp: (word >> 15) & 0x3F,
                rn,
                rd,
            });
        }
        return Err(DecodeError::Reserved {
            word,
            why: "FP data-processing form not recognized",
        });
    }

    // Advanced SIMD modified immediate (MOVI/MVNI/ORR/BIC/FMOV vector):
    // 0 Q op 01111 00000 (bits28:19 = 0111100000) abc cmode o2 1 defgh.
    // Cycle 23 ISA-01: the previous guard (bits28:24 only) also
    // captured shift-by-immediate (bits28:23 = 011110) and
    // by-indexed-element (bit10 = 0) encodings, executing them as
    // MOVI/MVNI. The full template requires bits23:19 = 00000 and
    // bit10 = 1.
    if word >> 31 == 0 && (word >> 19) & 0x3FF == 0b0111100000 && word >> 10 & 1 == 1 {
        let cmode = (word >> 12) & 0xF;
        if cmode == 0b1111 && (word >> 19) & 0x3F != 0b100000 {
            return Err(DecodeError::Reserved {
                word,
                why: "FMOV vector immediate bits24:19 must be 100000",
            });
        }
        return Ok(Decoded::SimdModImm {
            q: word >> 30 & 1 == 1,
            op: (word >> 29) & 1,
            cmode,
            imm8: (((word >> 16) & 0x7) << 5) | ((word >> 5) & 0x1F),
            bit29: (word >> 29) & 1,
            bit11: (word >> 11) & 1,
            rd,
        });
    }

    // Advanced SIMD shift by immediate (vector/scalar):
    // 0 Q U 011110 immh immb opcode(15:11) 1 Rn Rd, immh != 0000.
    // Scalar forms have bits31:30 = 01 and bit28 = 1.
    {
        let scalar = word >> 28 & 1 == 1;
        if word >> 31 == 0
            && (word >> 23) & 0x3F == 0b011110
            && word >> 10 & 1 == 1
            && (word >> 19) & 0xF != 0
            && (!scalar || word >> 30 & 1 == 1)
        {
            return Ok(Decoded::SimdShiftImm {
                q: word >> 30 & 1 == 1,
                u: word >> 29 & 1 == 1,
                scalar,
                immh: (word >> 19) & 0xF,
                immb: (word >> 16) & 0x7,
                opcode: (word >> 11) & 0x1F,
                rn,
                rd,
            });
        }
    }

    // Advanced SIMD by indexed element (vector/scalar):
    // 0 Q U 01111 size L M Rm-lo opcode(15:12) H 0 Rn Rd.
    // Scalar forms have bits31:30 = 01 and bit28 = 1.
    {
        let scalar = word >> 28 & 1 == 1;
        if word >> 31 == 0
            && (word >> 24) & 0x1F == 0x0F
            && word >> 10 & 1 == 0
            && (!scalar || word >> 30 & 1 == 1)
        {
            return Ok(Decoded::SimdByElem {
                q: word >> 30 & 1 == 1,
                u: word >> 29 & 1 == 1,
                scalar,
                size: (word >> 22) & 0x3,
                l: (word >> 21) & 1,
                m: (word >> 20) & 1,
                rm_lo: (word >> 16) & 0xF,
                opcode: (word >> 12) & 0xF,
                h: (word >> 11) & 1,
                rn,
                rd,
            });
        }
    }

    // ZIP/UZP/TRN permute: U=0, bits28:24=01110, bit21=0,
    // opcode bits15:11 = 00011/00101/00111/01011/01101/01111,
    // bit10=0. Must precede the SIMD-copy block below, whose
    // size=00 EXT template otherwise captures these encodings.
    // Scalar forms are only defined at size=3 (.D/.2S pair).
    {
        let pop = (word >> 11) & 0x1F;
        let pscalar = word >> 28 & 1 == 1;
        let psize = (word >> 22) & 0x3;
        if word >> 31 == 0
            && word >> 24 & 0x1F == 0x0E
            && word >> 29 & 1 == 0
            && word >> 21 & 1 == 0
            && word >> 10 & 1 == 0
            && matches!(pop, 3 | 5 | 7 | 11 | 13 | 15)
            && (!pscalar || psize == 3)
        {
            return Ok(Decoded::SimdPermute {
                q: word >> 30 & 1 == 1,
                scalar: pscalar,
                size: psize,
                kind: pop & 7,
                second: pop >> 3 & 1 == 1,
                rm: ((word >> 16) & 0x1F) as u8,
                rn,
                rd,
            });
        }
    }

    // Advanced SIMD copy (DUP/INS/UMOV/SMOV/EXT):
    // 0 Q U 01110 size=00 Rm(EXT) / imm5 ... bit21=0 template.
    if word >> 31 == 0
        && word >> 24 & 0x1F == 0x0E
        && word >> 25 & 0x7 == 0x7
        && word >> 23 & 0x3 == 0
        && word >> 15 & 1 == 0
        && word >> 21 & 1 == 0
    {
        let u = (word >> 29) & 1;
        let rm = ((word >> 16) & 0x1F) as u8;
        if word >> 10 & 1 == 0 {
            // EXT
            if u != 1 {
                return Err(DecodeError::Reserved {
                    word,
                    why: "EXT requires U=1",
                });
            }
            return Ok(Decoded::SimdCopy {
                kind: CopyKind::Ext,
                q: word >> 30 & 1 == 1,
                imm5: 0,
                imm4: (word >> 11) & 0xF,
                rm,
                rn,
                rd,
            });
        }
        let imm5 = (word >> 16) & 0x1F;
        let imm4 = (word >> 11) & 0xF;
        if imm5 == 0 {
            return Err(DecodeError::Reserved {
                word,
                why: "SIMD copy imm5 must be nonzero",
            });
        }
        let kind = match (u, imm4) {
            (0, 0) => CopyKind::DupElem,
            (0, 1) => CopyKind::DupGen,
            (0, 3) => CopyKind::InsGen,
            (0, 5) => CopyKind::Smov,
            (0, 7) => CopyKind::Umov,
            (1, _) => CopyKind::InsElem,
            _ => {
                return Err(DecodeError::Reserved {
                    word,
                    why: "SIMD copy imm4 form not recognized",
                });
            }
        };
        // Cycle 23 ISA-06: INS (element) has no Rm field - its
        // source vector is the Rn field (bits9:5) and imm5 encodes
        // dest esize/index. (EXT/DUP instead read Rm from
        // bits20:16, which is imm5's field here.)
        let rm = if kind == CopyKind::InsElem { rn } else { rm };
        return Ok(Decoded::SimdCopy {
            kind,
            q: word >> 30 & 1 == 1,
            imm5,
            imm4,
            rm,
            rn,
            rd,
        });
    }

    // Advanced SIMD vector logical: 0 Q U 01110 ... bits15-10 = 000111.
    if word >> 31 == 0 && word >> 24 & 0x1F == 0x0E && word >> 10 & 0x3F == 7 {
        return Ok(Decoded::SimdLogical {
            q: word >> 30 & 1 == 1,
            u: (word >> 29) & 1,
            b2321: (word >> 21) & 0x7,
            rm: ((word >> 16) & 0x1F) as u8,
            rn,
            rd,
        });
    }

    // Advanced SIMD three-same (integer/FP) + compare-with-zero forms.
    if word >> 31 == 0 && word >> 25 & 0x7 == 0x7 && word >> 24 & 1 == 0 {
        // Compare-with-zero forms take precedence over misc decoding:
        // bits21-17=10000, bits16-13=0100, bit11=1, bit10=0 modulus
        // the three-same template fields (see interpreter zero-form).
        if (word >> 17) & 0x1F == 0b10000
            && (word >> 13) & 0xF == 0b0100
            && word >> 11 & 1 == 1
            && word >> 10 & 1 == 0
        {
            return Ok(Decoded::SimdCmpZero {
                q: word >> 30 & 1 == 1,
                u: word >> 29 & 1 == 1,
                scalar: word >> 28 & 1 == 1,
                size: (word >> 22) & 0x3,
                op_bit: (word >> 12) & 1,
                rn,
                rd,
            });
        }
        if word >> 21 & 1 == 1 && word >> 10 & 1 == 1 {
            return Ok(Decoded::SimdThreeSame {
                q: word >> 30 & 1 == 1,
                u: word >> 29 & 1 == 1,
                scalar: word >> 28 & 1 == 1,
                size: (word >> 22) & 0x3,
                opcode: (word >> 11) & 0x1F,
                rm: ((word >> 16) & 0x1F) as u8,
                rn,
                rd,
            });
        }
        if word >> 10 & 0x3 == 0b10 {
            return Ok(Decoded::SimdMisc {
                q: word >> 30 & 1 == 1,
                u: word >> 29 & 1 == 1,
                scalar: word >> 21 & 1 == 0,
                size: (word >> 22) & 0x3,
                op6: (word >> 12) & 0x3F,
                bit20: (word >> 20) & 1,
                rn,
                rd,
            });
        }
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

    // CLREX: CRm immediate in bits[11:8] (default imm=15 ->
    // 0xD5033F5F). Mask the imm field out; checked before the
    // barrier space below, whose mask it also matches.
    if word & 0xFFFF_F0FF == 0xD503_305F {
        return Ok(Decoded::Clrex);
    }

    // Barrier space (DMB/DSB/ISB, CRn=0011): decoded distinctly
    // from Hint; lowered as nop only under the current
    // single-threaded model (see Decoded::Barrier).
    if word & 0xFFFF_F01F == 0xD503_301F {
        return Ok(Decoded::Barrier);
    }

    // MRS/MSR (register) to FPCR/FPSR only (Cycle 20). Template
    // (DDI0487 D23.3): bits31:22 = 1101010100, L = bit21 (1=MRS),
    // op0 bits20:19, op1 bits18:16, CRn bits15:12, CRm bits11:8,
    // op2 bits7:5, Rt bits4:0. FPCR = S3_3_C4_C4_0, FPSR =
    // S3_3_C4_C4_1. Checked after Hint/CLREX/Barrier, which share
    // the bits31:22 prefix. Other system-register moves fall
    // through to the generic loud decode error.
    if word & 0xFFC0_0000 == 0xD500_0000
        && (word >> 19) & 0x3 == 0b11
        && (word >> 16) & 0x7 == 0b011
        && (word >> 12) & 0xF == 0b0100
        && (word >> 8) & 0xF == 0b0100
        && (word >> 5) & 0x7 <= 1
    {
        return Ok(Decoded::FpSysReg {
            write: (word >> 21) & 1 == 0,
            fpsr: (word >> 5) & 0x7 == 1,
            rt: rd,
        });
    }

    // Load/store pair (GPR): opc 101 V=0 mode L imm7 Rt2 Rn Rt
    if word & 0x3E00_0000 == 0x2800_0000 {
        let opc = (word >> 30) & 0x3;
        let mode = (word >> 23) & 0x3;
        if mode == 0 {
            return Err(DecodeError::Reserved {
                word,
                why: "load/store pair mode 00 is not a pair form",
            });
        }
        let (access, ldpsw) = match opc {
            0 => (4, false),
            2 => (8, false),
            3 => (4, true), // LDPSW (load only)
            _ => {
                return Err(DecodeError::Reserved {
                    word,
                    why: "load/store pair opc=01 is reserved",
                });
            }
        };
        if ldpsw && (word >> 22) & 1 == 0 {
            return Err(DecodeError::Reserved {
                word,
                why: "LDPSW requires load",
            });
        }
        let imm7 = crate::isa::sign_extend(u64::from((word >> 15) & 0x7F), 7);
        return Ok(Decoded::LoadPair {
            fp: false,
            load: word >> 22 & 1 == 1,
            access,
            ldpsw,
            mode,
            offset: imm7 * access as i64,
            rn,
            rt: rd,
            rt2: ((word >> 10) & 0x1F) as u8,
        });
    }

    // Load/store pair (FP): bits27-25=101, V=1, bit25=0 template.
    if word >> 27 & 0x7 == 0b101 && word >> 26 & 1 == 1 && word >> 25 & 1 == 0 {
        let opc = (word >> 30) & 0x3;
        let mode = (word >> 23) & 0x3;
        if mode == 0 {
            return Err(DecodeError::Reserved {
                word,
                why: "FP load/store pair mode 00 is reserved",
            });
        }
        let access = match opc {
            0 => 4,
            1 => 8,
            2 => 16,
            _ => {
                return Err(DecodeError::Reserved {
                    word,
                    why: "FP load/store pair opc=11 is reserved",
                });
            }
        };
        let imm7 = crate::isa::sign_extend(u64::from((word >> 15) & 0x7F), 7);
        return Ok(Decoded::LoadPair {
            fp: true,
            load: word >> 22 & 1 == 1,
            access,
            ldpsw: false,
            mode,
            offset: imm7 * access as i64,
            rn,
            rt: rd,
            rt2: ((word >> 10) & 0x1F) as u8,
        });
    }

    // Load/store exclusive & CAS family: size 001000 o2 L o1 Rs o0 Rt2 Rn Rt
    // Classification per DDI0487 (Cycle 18):
    // - o1=1,o2=1: CAS family (CASB/CASH/CAS by size); Rt2 must be 11111.
    // - o1=1,o2=0,Rt2=11111: CASP (bit31=0 i.e. size_log2<2; Rs/Rt even).
    // - o1=1,o2=0,Rt2!=11111: LDXP/STXP pair; size 10 = 32-bit elements,
    //   size 11 = 64-bit elements; size 00/01 reserved.
    // - o1=0,o2=0: LDXR/STXR single. o1=0,o2=1: reserved.
    if word >> 24 & 0x3F == 0x08 {
        let size_log2 = word >> 30;
        let o2 = word >> 23 & 1 == 1;
        let load = word >> 22 & 1 == 1;
        let o1 = word >> 21 & 1 == 1;
        let rs = ((word >> 16) & 0x1F) as u8;
        let rt2 = ((word >> 10) & 0x1F) as u8;
        let reserved = |why: &'static str| DecodeError::Reserved { word, why };
        let (access, pair, cas, cas_pair, acq_rel) = if o1 && o2 {
            if rt2 != 31 {
                return Err(reserved("CAS encoding with Rt2 != 11111"));
            }
            (1 << size_log2, false, true, false, false)
        } else if o1 && size_log2 >= 2 {
            // LDXP/STXP pair (size is bits[31:30] = 10/11 here).
            // Rt2 may legally be 31 (XZR as second register) --
            // size bits, not Rt2, distinguish pairs from CASP.
            let access = match size_log2 {
                2 => 4,
                3 => 8,
                _ => unreachable!("size_log2 >= 2 is 2 or 3"),
            };
            (access, true, false, false, false)
        } else if o1 && rt2 == 31 {
            // CASP (bit31=0 here): Rs/Rt must be even.
            if rs % 2 == 1 || rd % 2 == 1 {
                return Err(reserved("CASP with odd Rs/Rt register"));
            }
            (4 << size_log2, false, false, true, false)
        } else if o1 {
            // size<2 with Rt2!=11111: neither CASP nor a legal pair.
            return Err(reserved("exclusive pair encoding with size<2"));
        } else if o2 {
            // LDAR/STLR family: Rs and Rt2 fields are fixed 11111.
            if rs != 31 || rt2 != 31 {
                return Err(reserved("LDAR/STLR encoding with Rs/Rt2 != 11111"));
            }
            (1 << size_log2, false, false, false, true)
        } else {
            (1 << size_log2, false, false, false, false)
        };
        return Ok(Decoded::Exclusive {
            access,
            load,
            pair,
            cas,
            cas_pair,
            acq_rel,
            rs,
            rn,
            rt: rd,
            rt2,
        });
    }

    // Load/store unsigned immediate: size 111 V 01 opc imm12 Rn Rt
    if word & 0x3B00_0000 == 0x3900_0000 {
        let size_log2 = word >> 30;
        let opc = (word >> 22) & 0x3;
        let fp = word >> 26 & 1 == 1;
        let imm12 = ((word >> 10) & 0xFFF) as u64;
        if fp {
            // FP scalar transfers: access size by (size, opc) incl. 128-bit
            // forms at size=00 opc=1x; opc lsb selects load.
            let access = fp_access(size_log2, opc);
            return Ok(Decoded::LoadStoreUnsigned {
                size_log2,
                kind: if opc & 1 == 1 {
                    LdStKind::LoadZeroExtend
                } else {
                    LdStKind::Store
                },
                offset: imm12 * access as u64,
                rn,
                rt: rd,
                fp,
                access,
            });
        }
        return Ok(Decoded::LoadStoreUnsigned {
            size_log2,
            kind: ldst_kind(size_log2, opc, word)?,
            offset: imm12 << size_log2,
            rn,
            rt: rd,
            fp,
            access: 1 << size_log2,
        });
    }

    // Load/store register offset: size 111 V 00 opc 1 Rm option S Rn Rt
    if (word & 0x3F00_0000 == 0x3800_0000 || word & 0x3F00_0000 == 0x3C00_0000)
        && word >> 21 & 1 == 1
    {
        let size_log2 = word >> 30;
        let opc = (word >> 22) & 0x3;
        let fp = word >> 26 & 1 == 1;
        let (kind, access) = if fp {
            let access = fp_access(size_log2, opc);
            let kind = if opc & 1 == 1 {
                LdStKind::LoadZeroExtend
            } else {
                LdStKind::Store
            };
            (kind, access)
        } else {
            (ldst_kind(size_log2, opc, word)?, 1u32 << size_log2)
        };
        return Ok(Decoded::LoadStoreRegOffset {
            kind,
            access,
            rm: ((word >> 16) & 0x1F) as u8,
            option: (word >> 13) & 0x7,
            shift: if word >> 12 & 1 == 1 {
                access.trailing_zeros()
            } else {
                0
            },
            rn,
            rt: rd,
            fp,
        });
    }

    // Load/store unscaled immediate: size 111 V 00 opc 0 imm9 mode Rn Rt
    if word & 0x3B20_0000 == 0x3800_0000 && word >> 21 & 1 == 0 {
        let size_log2 = word >> 30;
        let opc = (word >> 22) & 0x3;
        let fp = word >> 26 & 1 == 1;
        let (kind, access) = if fp {
            let access = fp_access(size_log2, opc);
            let kind = if opc & 1 == 1 {
                LdStKind::LoadZeroExtend
            } else {
                LdStKind::Store
            };
            (kind, access)
        } else {
            (ldst_kind(size_log2, opc, word)?, 1u32 << size_log2)
        };
        return Ok(Decoded::LoadStoreUnscaled {
            size_log2,
            kind,
            access,
            imm9: crate::isa::sign_extend(u64::from((word >> 12) & 0x1FF), 9),
            mode: (word >> 10) & 0x3,
            rn,
            rt: rd,
            fp,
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
    pub fn stp_pair(load: bool, mode: u32, imm7: i32, rt2: u32, rn: u32, rt: u32) -> u32 {
        (2 << 30)
            | (0b101 << 27)
            | (mode << 23)
            | (u32::from(load) << 22)
            | (((imm7 as u32) & 0x7F) << 15)
            | ((rt2 & 0x1F) << 10)
            | ((rn & 0x1F) << 5)
            | (rt & 0x1F)
    }
    pub fn bitfield(sf: bool, opc: u32, immr: u32, imms: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | ((opc & 3) << 29)
            | (0b100110 << 23)
            | (u32::from(sf) << 22)
            | ((immr & 0x3F) << 16)
            | ((imms & 0x3F) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn dp1source(sf: bool, opcode: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | 0x5AC0_0000
            | ((opcode & 0x3F) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn dp2source(sf: bool, opcode: u32, rm: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | 0x1AC0_0000
            | ((rm & 0x1F) << 16)
            | ((opcode & 0x3F) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn mulhigh(signed: bool, rm: u32, rn: u32, rd: u32) -> u32 {
        let grp = if signed { 0xDA } else { 0xDE };
        (1 << 31)
            | (grp << 21)
            | ((rm & 0x1F) << 16)
            | (31 << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn ldst_reg_offset(
        size_log2: u32,
        opc: u32,
        rm: u32,
        option: u32,
        shift: bool,
        rn: u32,
        rt: u32,
    ) -> u32 {
        (size_log2 << 30)
            | (0b111 << 27)
            | ((opc & 3) << 22)
            | (1 << 21)
            | ((rm & 0x1F) << 16)
            | ((option & 7) << 13)
            | (u32::from(shift) << 12)
            | ((rn & 0x1F) << 5)
            | (rt & 0x1F)
    }
    pub fn ccmp_reg(sf: bool, is_add: bool, rm: u32, cond: u32, rn: u32, nzcv: u32) -> u32 {
        (u32::from(sf) << 31)
            | (u32::from(!is_add) << 30)
            | (1 << 29)
            | (0xD2 << 21)
            | ((rm & 0x1F) << 16)
            | ((cond & 0xF) << 12)
            | ((rn & 0x1F) << 5)
            | (nzcv & 0xF)
    }
    /// FP DP2: ftype 0=S 1=D; opcode: 0 mul 1 div 2 add 3 sub 4 max 5 min 6 maxnm 7 minnm 8 fnmul
    pub fn fp_dp2(ftype: u32, opcode: u32, rm: u32, rn: u32, rd: u32) -> u32 {
        (0b00011110 << 24)
            | (ftype << 22)
            | (1 << 21)
            | ((rm & 0x1F) << 16)
            | ((opcode & 0xF) << 12)
            | (0b10 << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    /// FP DP3: neg = o1 (bit21), sub = o2 (bit15).
    pub fn fp_dp3(ftype: u32, neg: bool, sub: bool, rm: u32, ra: u32, rn: u32, rd: u32) -> u32 {
        (0b00011111 << 24)
            | (ftype << 22)
            | (u32::from(neg) << 21)
            | ((rm & 0x1F) << 16)
            | (u32::from(sub) << 15)
            | ((ra & 0x1F) << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    /// FP compare (reg): FCMP rn, rm.
    pub fn fcmp_reg(ftype: u32, rm: u32, rn: u32) -> u32 {
        (0b00011110 << 24)
            | (ftype << 22)
            | (1 << 21)
            | ((rm & 0x1F) << 16)
            | (0b1000 << 10)
            | ((rn & 0x1F) << 5)
    }
    /// FP DP1: grp bits20:15 (0 fmov, 1 fabs, 2 fneg, 3 fsqrt,
    /// 0b001000/111/110 frintn/i/x, 001001 frintp, 001010 frintm,
    /// 001011 frintz, 001100 frinta).
    pub fn fp_dp1(ftype: u32, grp: u32, rn: u32, rd: u32) -> u32 {
        (0b00011110 << 24)
            | (ftype << 22)
            | (1 << 21)
            | ((grp & 0x3F) << 15)
            | (0b10000 << 10)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    /// MRS Rt, FPCR (0xD53B4400|Rt).
    pub fn mrs_fpcr(rt: u32) -> u32 {
        0xD53B_4400 | (rt & 0x1F)
    }
    /// MSR FPCR, Rt (0xD51B4400|Rt).
    pub fn msr_fpcr(rt: u32) -> u32 {
        0xD51B_4400 | (rt & 0x1F)
    }
    /// MRS Rt, FPSR (0xD53B4420|Rt).
    pub fn mrs_fpsr(rt: u32) -> u32 {
        0xD53B_4420 | (rt & 0x1F)
    }
    /// MSR FPSR, Rt (0xD51B4420|Rt).
    pub fn msr_fpsr(rt: u32) -> u32 {
        0xD51B_4420 | (rt & 0x1F)
    }
    /// FP conversions: rmode 0=N 1=P 2=M 3=Z; opcode 0=fcvtN/Z.. signed, 1 unsigned,
    /// 2 scvtf, 3 ucvtf, 4 fcvta signed, 5 fcvta unsigned, 6 fmov to gp, 7 fmov from gp.
    pub fn fp_conv(sf: bool, ftype: u32, rmode: u32, opcode: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(sf) << 31)
            | (1 << 28)
            | (0b111 << 25)
            | ((ftype & 3) << 22)
            | (1 << 21)
            | ((rmode & 3) << 19)
            | ((opcode & 7) << 16)
            | ((rn & 0x1F) << 5)
            | (rd & 0x1F)
    }
    pub fn fmov_imm_s(rd: u32, imm8: u32) -> u32 {
        (0b00011110 << 24) | (1 << 21) | ((imm8 & 0xFF) << 13) | (0b100 << 10) | (rd & 0x1F)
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
    fn barrier_instructions_decode_as_hint() {
        // DMB ISHLD / DSB ISH / ISB: barrier space (CRn=0011) must
        // decode as Hint (lowered as nop in the single-threaded
        // model), not as Unsupported.
        assert_eq!(decode(0xD503_39BF).unwrap(), Decoded::Barrier); // dmb ishld
        assert_eq!(decode(0xD503_3B9F).unwrap(), Decoded::Barrier); // dsb ish
        assert_eq!(decode(0xD503_30FF).unwrap(), Decoded::Barrier); // isb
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

    #[test]
    fn exclusive_cas_classification_cycle18() {
        // Word builders mirroring the DDI0487 encoding layout:
        // size[31:30] 001000[29:24] o2[23] L[22] o1[21] Rs[20:16]
        // o0[15] Rt2[14:10] Rn[9:5] Rt[4:0].
        #[allow(clippy::too_many_arguments)] // raw encoding fields, test-only
        fn w(
            size: u32,
            o2: u32,
            l: u32,
            o1: u32,
            rs: u32,
            o0: u32,
            rt2: u32,
            rn: u32,
            rt: u32,
        ) -> u32 {
            (size << 30)
                | (0x08 << 24)
                | (o2 << 23)
                | (l << 22)
                | (o1 << 21)
                | (rs << 16)
                | (o0 << 15)
                | (rt2 << 10)
                | (rn << 5)
                | rt
        }
        let excl = |word: u32| match decode(word) {
            Ok(Decoded::Exclusive {
                access,
                load,
                pair,
                cas,
                cas_pair,
                acq_rel,
                ..
            }) => (access, load, pair, cas, cas_pair, acq_rel),
            other => panic!("expected Exclusive, got {other:?} for {word:#x}"),
        };
        // CAS family (o2=1,o1=1,Rt2=11111): CASB/CASH/CAS32/CAS64.
        assert_eq!(
            excl(w(0, 1, 0, 1, 1, 0, 31, 2, 3)),
            (1, false, false, true, false, false)
        );
        assert_eq!(
            excl(w(1, 1, 1, 1, 1, 1, 31, 2, 3)),
            (2, true, false, true, false, false)
        );
        assert_eq!(
            excl(w(2, 1, 0, 1, 1, 0, 31, 2, 3)),
            (4, false, false, true, false, false)
        );
        assert_eq!(
            excl(w(3, 1, 1, 1, 1, 1, 31, 2, 3)),
            (8, true, false, true, false, false)
        );
        // CAS with Rs=31 (XZR compare) is valid.
        assert_eq!(
            excl(w(2, 1, 0, 1, 31, 0, 31, 2, 3)),
            (4, false, false, true, false, false)
        );
        // CASP (o2=0,o1=1,Rt2=11111, bit31=0): element access 4<<sz.
        assert_eq!(
            excl(w(0, 0, 0, 1, 2, 0, 31, 5, 4)),
            (4, false, false, false, true, false)
        );
        assert_eq!(
            excl(w(1, 0, 1, 1, 2, 1, 31, 5, 4)),
            (8, true, false, false, true, false)
        );
        // LDXP/STXP pairs: size=10 -> 32-bit elements, size=11 -> 64-bit.
        assert_eq!(
            excl(w(2, 0, 1, 1, 31, 0, 2, 5, 1)),
            (4, true, true, false, false, false)
        );
        assert_eq!(
            excl(w(3, 0, 0, 1, 7, 1, 2, 5, 1)),
            (8, false, true, false, false, false)
        );
        // LDAR/STLR family (o2=1,o1=0,Rs=Rt2=11111): plain acq/rel.
        assert_eq!(
            excl(w(0, 1, 1, 0, 31, 1, 31, 20, 8)),
            (1, true, false, false, false, true)
        );
        assert_eq!(
            excl(w(1, 1, 0, 0, 31, 1, 31, 20, 8)),
            (2, false, false, false, false, true)
        );
        assert_eq!(
            excl(w(3, 1, 1, 0, 31, 1, 31, 20, 8)),
            (8, true, false, false, false, true)
        );
        // Reserved encodings.
        assert!(
            decode(w(2, 1, 0, 1, 1, 0, 5, 2, 3)).is_err(),
            "CAS Rt2!=11111"
        );
        // size>=2 with Rt2=31 is a legal LDXP/STXP pair (XZR second
        // register), not CASP: size bits distinguish the classes
        // (Cycle-18.1 correction of the earlier CASP-bit31 claim).
        assert_eq!(
            excl(w(2, 0, 1, 1, 31, 0, 31, 5, 4)),
            (4, true, true, false, false, false)
        );
        assert_eq!(
            excl(w(3, 0, 0, 1, 7, 1, 31, 5, 4)),
            (8, false, true, false, false, false)
        );
        assert!(
            decode(w(0, 0, 0, 1, 3, 0, 31, 5, 4)).is_err(),
            "CASP odd Rs"
        );
        assert!(
            decode(w(0, 0, 0, 1, 2, 0, 31, 5, 5)).is_err(),
            "CASP odd Rt"
        );
        assert!(
            decode(w(0, 0, 1, 1, 31, 0, 2, 5, 1)).is_err(),
            "LDXP size 00"
        );
        assert!(
            decode(w(1, 0, 0, 1, 7, 0, 2, 5, 1)).is_err(),
            "STXP size 01"
        );
        assert!(
            decode(w(0, 1, 1, 0, 3, 1, 31, 20, 8)).is_err(),
            "LDAR Rs!=11111"
        );
        assert!(
            decode(w(0, 1, 1, 0, 31, 1, 4, 20, 8)).is_err(),
            "LDAR Rt2!=11111"
        );
        // CLREX: CRm immediate field bits[11:8], all 16 encodings,
        // default imm=15 -> 0xD5033F5F (Cycle-18.1).
        for imm in 0..16u32 {
            assert_eq!(decode(0xD503_305F | (imm << 8)).unwrap(), Decoded::Clrex);
        }
        assert_eq!(decode(0xD503_3F5F).unwrap(), Decoded::Clrex);
    }

    #[test]
    fn addsub_reserved_encodings_cycle19() {
        // ADD/SUB extended imm3 > 4 is reserved (DDI0487).
        let ext_bad = (1u32 << 31)
            | (0x0B << 24)
            | (1 << 21)
            | (4 << 16)
            | (2 << 13)
            | (5 << 10)
            | (31 << 5)
            | 3;
        assert!(decode(ext_bad).is_err(), "extended imm3>4");
        let ext_ok = (1u32 << 31)
            | (0x0B << 24)
            | (1 << 21)
            | (4 << 16)
            | (2 << 13)
            | (4 << 10)
            | (31 << 5)
            | 3;
        assert!(decode(ext_ok).is_ok(), "extended imm3=4");
        // ADD/SUB shifted-register ROR (shift=11) is reserved.
        let ror = (1u32 << 31) | (0x0B << 24) | (3 << 22) | (4 << 16) | (1 << 5) | 3;
        assert!(decode(ror).is_err(), "ADD/SUB shifted ROR");
        let lsl = (1u32 << 31) | (0x0B << 24) | (4 << 16) | (1 << 5) | 3;
        assert!(decode(lsl).is_ok(), "ADD shifted LSL");
        // CCMP/CCMN o2 bit (bit10) must be 0 in both forms.
        let ccmp_o2 =
            (1u32 << 31) | (1 << 30) | (1 << 29) | (0xD2 << 21) | (4 << 16) | (1 << 10) | (3 << 5);
        assert!(decode(ccmp_o2).is_err(), "CCMP o2 bit set");
        // ADD/SUB extended fixed bits[23:22] must be 00.
        let ext_bits23 = ext_ok | (1 << 23);
        assert!(decode(ext_bits23).is_err(), "extended bit23 set");
        let ext_bits22 = ext_ok | (1 << 22);
        assert!(decode(ext_bits22).is_err(), "extended bit22 set");
        // MOV wide: hw>1 requires sf=1 (decoder side; interpreter
        // mirror is covered in cpu tests).
        let movz_w_hw2 = (2 << 29) | (0b100101 << 23) | (2 << 21) | (1 << 5);
        assert!(decode(movz_w_hw2).is_err(), "MOVZ W hw=2");
        let movz_x_hw2 = (1 << 31) | (2 << 29) | (0b100101 << 23) | (2 << 21) | (1 << 5);
        assert!(decode(movz_x_hw2).is_ok(), "MOVZ X hw=2");
    }

    #[test]
    fn fpcr_fpsr_system_moves_cycle20() {
        // Bases from DDI0487 D23.3 template + C5.2.8/C5.2.10
        // encodings (S3_3_C4_C4_0 = FPCR, S3_3_C4_C4_1 = FPSR).
        for rt in [0u32, 1, 17, 30, 31] {
            assert_eq!(
                decode(0xD53B_4400 | rt).unwrap(),
                Decoded::FpSysReg {
                    write: false,
                    fpsr: false,
                    rt: rt as u8
                }
            );
            assert_eq!(
                decode(0xD51B_4400 | rt).unwrap(),
                Decoded::FpSysReg {
                    write: true,
                    fpsr: false,
                    rt: rt as u8
                }
            );
            assert_eq!(
                decode(0xD53B_4420 | rt).unwrap(),
                Decoded::FpSysReg {
                    write: false,
                    fpsr: true,
                    rt: rt as u8
                }
            );
            assert_eq!(
                decode(0xD51B_4420 | rt).unwrap(),
                Decoded::FpSysReg {
                    write: true,
                    fpsr: true,
                    rt: rt as u8
                }
            );
        }
        // Synth helpers agree with the architectural bases.
        assert_eq!(synth::mrs_fpcr(3), 0xD53B_4403);
        assert_eq!(synth::msr_fpsr(31), 0xD51B_443F);
        // Other system-register moves stay loud decode errors:
        // MRS X0, TPIDR_EL0 (S3_3_C13_C0_2) and MSR CNTVCT_EL0-style
        // op2=2 in the FPCR slot must not decode as FpSysReg.
        assert!(decode(0xD53B_D040).is_err(), "TPIDR_EL0 MRS");
        assert!(decode(0xD53B_4440).is_err(), "op2=2 in FPCR slot");
        assert!(decode(0xD53B_4500).is_err(), "CRm=5 in FPCR slot");
    }

    /// Cycle 23 Phase A (ISA-08): every word the independent oracle
    /// (LLVM 18 + Arm MRS tables) calls unallocated must be rejected
    /// by `decode`. The accepted set is tracked against a derived
    /// baseline file (initially the audit TSV; the audit dataset
    /// itself is never modified). `CONFORMANCE_UPDATE_REGISTRY=1`
    /// regenerates the derived baseline + registry count after a
    /// reviewed decoder change (never set in CI).
    #[test]
    fn conformance_decode_rejects_unallocated() {
        let all = include_str!("../../tests/conformance/unallocated_all.txt");
        let conf_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/conformance");
        let derived_path = conf_dir.join("decode_accepted_current.tsv");
        let parse_tsv = |text: &str| -> std::collections::HashSet<u32> {
            text.lines()
                .filter(|l| !l.trim().is_empty() && !l.starts_with("word\t"))
                .map(|l| u32::from_str_radix(l.split('\t').next().unwrap().trim(), 16).unwrap())
                .collect()
        };
        let baseline: std::collections::HashSet<u32> = if derived_path.exists() {
            parse_tsv(&std::fs::read_to_string(&derived_path).unwrap())
        } else {
            parse_tsv(include_str!(
                "../../tests/conformance/unallocated_accepted_by_decoder.tsv"
            ))
        };
        let mut accepted: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for line in all.lines().filter(|l| !l.trim().is_empty()) {
            let w = u32::from_str_radix(line.trim(), 16).unwrap();
            if decode(w).is_ok() {
                accepted.insert(w);
            }
        }
        if std::env::var_os("CONFORMANCE_UPDATE_REGISTRY").is_some() {
            let mut words: Vec<u32> = accepted.iter().copied().collect();
            words.sort_unstable();
            let body = words
                .iter()
                .map(|w| format!("{w:08x}"))
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&derived_path, body + "\n").unwrap();
            let reg_path = conf_dir.join("expected_failures.json");
            let mut reg: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&reg_path).unwrap()).unwrap();
            reg["decode_unallocated_accepted_baseline"] = serde_json::json!(words.len());
            std::fs::write(
                &reg_path,
                serde_json::to_string_pretty(&reg).unwrap() + "\n",
            )
            .unwrap();
            eprintln!("ISA-08 derived baseline updated: {} accepted", words.len());
            return;
        }
        assert_eq!(
            accepted,
            baseline,
            "ISA-08 accepted-set drift: newly accepted={:?} newly rejected={:?} — regenerate derived baseline via CONFORMANCE_UPDATE_REGISTRY=1 after review",
            accepted.difference(&baseline).take(10).collect::<Vec<_>>(),
            baseline.difference(&accepted).take(10).collect::<Vec<_>>()
        );
    }
}
