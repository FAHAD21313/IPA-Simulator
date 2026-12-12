//! Custom x86-64 machine-code encoder (owned implementation, no crates).
//!
//! Scope: the subset of general-purpose encoding the baseline translator
//! needs — REX prefixes, ModRM/SIB, immediate/displacement forms, relative
//! branches with label fixups, integer ALU, moves, shifts, `movzx`/`movsx`,
//! `setcc`/`cmovcc`, stack ops. SSE/AVX forms are added with the SIMD
//! lowering milestone. All encodings are validated by byte-exact unit tests
//! and by executing generated code (`translator` tests).
//!
//! The encoder is a library-style API: parts the baseline lowering does not
//! emit yet (some condition codes, `lea`, `cmovcc`, indexed addressing) are
//! intentional completeness for later milestones and are kept warning-free
//! explicitly rather than deleted.
#![allow(dead_code)]

pub mod exec_mem;

use std::collections::HashMap;

/// General-purpose register (low byte addressable for 8-bit forms).
/// The full model is intentional API completeness; the baseline lowering
/// currently names only the registers it allocates.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Reg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl Reg {
    pub fn idx(self) -> u32 {
        self as u32
    }
    pub fn extended(self) -> bool {
        self.idx() >= 8
    }
}

/// Operand width in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpSize {
    B = 1,
    W = 2,
    D = 4,
    Q = 8,
}

impl OpSize {
    pub fn bytes(self) -> usize {
        self as usize
    }
}

/// Condition codes (x86 encoding values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Cc {
    O = 0x0,
    No = 0x1,
    B = 0x2,
    Ae = 0x3,
    E = 0x4,
    Ne = 0x5,
    Be = 0x6,
    A = 0x7,
    S = 0x8,
    Ns = 0x9,
    P = 0xA,
    Np = 0xB,
    L = 0xC,
    Ge = 0xD,
    Le = 0xE,
    G = 0xF,
}

impl Cc {
    pub fn idx(self) -> u8 {
        self as u8
    }
}

/// ALU operations (group-1 encoding order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AluOp {
    Add = 0,
    Or = 1,
    Adc = 2,
    Sbb = 3,
    And = 4,
    Sub = 5,
    Xor = 6,
    Cmp = 7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftOp {
    Rol = 0,
    Ror = 1,
    Shl = 4,
    Shr = 5,
    Sar = 7,
}

/// Memory operand: `[base + index*scale + disp]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mem {
    pub base: Reg,
    pub index: Option<Reg>,
    pub scale: u32,
    pub disp: i32,
}

impl Mem {
    pub fn new(base: Reg, disp: i32) -> Self {
        Mem {
            base,
            index: None,
            scale: 1,
            disp,
        }
    }
    pub fn indexed(base: Reg, index: Reg, scale: u32, disp: i32) -> Self {
        assert!(matches!(scale, 1 | 2 | 4 | 8), "scale must be 1, 2, 4 or 8");
        Mem {
            base,
            index: Some(index),
            scale,
            disp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Reg(Reg),
    Mem(Mem),
    Imm(i64),
}

struct RmInfo {
    bytes: Vec<u8>,
    rex_r: bool,
    rex_x: bool,
    rex_b: bool,
}

/// Encode ModRM(+SIB+disp) for `rm` with register/extension field `reg_field`.
fn rm_info(reg_field: u32, rm: &Operand) -> RmInfo {
    let mut bytes = Vec::new();
    let (rex_r, rex_x, rex_b);
    match rm {
        Operand::Reg(r) => {
            bytes.push(0xC0 | (((reg_field & 7) as u8) << 3) | (r.idx() & 7) as u8);
            rex_r = reg_field >= 8;
            rex_x = false;
            rex_b = r.extended();
        }
        Operand::Mem(m) => {
            rex_r = reg_field >= 8;
            rex_x = m.index.is_some_and(|i| i.extended());
            rex_b = m.base.extended();
            let base_low = m.base.idx() & 7;
            let needs_sib = m.index.is_some() || base_low == 4; // rsp/r12
            let (mod_bits, disp_bytes): (u8, Vec<u8>) = if m.disp == 0 && base_low != 5 {
                (0, Vec::new())
            } else if m.disp >= i8::MIN as i32 && m.disp <= i8::MAX as i32 {
                (1, vec![m.disp as u8])
            } else {
                (2, m.disp.to_le_bytes().to_vec())
            };
            let rm_field: u8 = if needs_sib { 4 } else { base_low as u8 };
            bytes.push((mod_bits << 6) | (((reg_field & 7) as u8) << 3) | rm_field);
            if needs_sib {
                let scale_bits = match m.scale {
                    1 => 0,
                    2 => 1,
                    4 => 2,
                    _ => 3,
                };
                let index_field: u8 = m.index.map_or(4, |i| (i.idx() & 7) as u8);
                bytes.push((scale_bits << 6) | (index_field << 3) | (base_low as u8));
            }
            bytes.extend_from_slice(&disp_bytes);
        }
        Operand::Imm(_) => unreachable!("immediate has no ModRM encoding"),
    }
    RmInfo {
        bytes,
        rex_r,
        rex_x,
        rex_b,
    }
}

/// A code buffer with 32-bit-relative label fixups (forward and backward).
#[derive(Debug, Default)]
pub struct CodeBuffer {
    bytes: Vec<u8>,
    labels: HashMap<u32, usize>,
    fixups: Vec<(usize, u32)>, // (offset of disp32 field, label id)
}

impl CodeBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn emit_u8(&mut self, b: u8) {
        self.bytes.push(b);
    }

    pub fn emit(&mut self, bs: &[u8]) {
        self.bytes.extend_from_slice(bs);
    }

    pub fn mark_label(&mut self, id: u32) {
        let pos = self.len();
        self.labels.insert(id, pos);
    }

    fn emit_rel32_label(&mut self, prefix: &[u8], id: u32) {
        self.emit(prefix);
        let disp_pos = self.len();
        self.emit(&[0, 0, 0, 0]);
        self.fixups.push((disp_pos, id));
    }

    pub fn jmp_label(&mut self, id: u32) {
        self.emit_rel32_label(&[0xE9], id);
    }

    pub fn jcc_label(&mut self, cc: Cc, id: u32) {
        self.emit_rel32_label(&[0x0F, 0x80 | cc.idx()], id);
    }

    pub fn call_label(&mut self, id: u32) {
        self.emit_rel32_label(&[0xE8], id);
    }

    /// Resolve all label fixups. Fails on an undefined label.
    pub fn resolve(&mut self) -> Result<(), String> {
        for (disp_pos, id) in &self.fixups {
            let target = self
                .labels
                .get(id)
                .ok_or_else(|| format!("undefined label {id}"))?;
            let rel = *target as i64 - (*disp_pos as i64 + 4);
            let rel32 = i32::try_from(rel).map_err(|_| format!("label {id} out of rel32 range"))?;
            self.bytes[*disp_pos..*disp_pos + 4].copy_from_slice(&rel32.to_le_bytes());
        }
        Ok(())
    }

    fn emit_rex(&mut self, w: bool, size: OpSize, r: bool, x: bool, b: bool, force: bool) {
        if size == OpSize::W {
            self.emit_u8(0x66);
        }
        let rex = 0x40 | u8::from(w) << 3 | u8::from(r) << 2 | u8::from(x) << 1 | u8::from(b);
        // Emit whenever any bit is set. A bare REX is also required to
        // address SPL/BPL/SIL/DIL (regs 4..7) in 8-bit forms: without
        // it those encodings mean the legacy high-byte registers
        // AH/CH/DH/BH (Cycle 20.1: setcc sil encoded as setcc dh).
        if rex != 0x40 || force {
            self.emit_u8(rex);
        }
    }

    /// Emit `prefix` (legacy prefixes already applied by caller via size),
    /// REX derived from `info`, then opcode bytes, then ModRM bytes.
    fn emit_rm(&mut self, opcode: &[u8], reg_field: u32, rm: Operand, size: OpSize) {
        let info = rm_info(reg_field, &rm);
        let w = size == OpSize::Q;
        let force_rex = size == OpSize::B
            && ((reg_field < 8 && (4..=7).contains(&reg_field))
                || matches!(rm, Operand::Reg(r) if (4..=7).contains(&r.idx())));
        self.emit_rex(w, size, info.rex_r, info.rex_x, info.rex_b, force_rex);
        self.emit(opcode);
        self.emit(&info.bytes);
    }

    fn opcode_for(&self, base: u8, size: OpSize) -> u8 {
        // base is the 64/32-bit opcode; the 8-bit form is base-1.
        if size == OpSize::B { base - 1 } else { base }
    }

    /// `mov r/m, r` (store direction) for register/memory destinations.
    pub fn mov_to(&mut self, dst: Operand, src: Reg, size: OpSize) {
        let opcode = self.opcode_for(0x89, size);
        self.emit_rm(&[opcode], src.idx(), dst, size);
    }

    /// `mov r, r/m` (load direction).
    pub fn mov_from(&mut self, dst: Reg, src: Operand, size: OpSize) {
        let opcode = self.opcode_for(0x8B, size);
        self.emit_rm(&[opcode], dst.idx(), src, size);
    }

    /// `mov reg, r/m` sized load (32-bit destination zero-extends).
    pub fn mov_reg(&mut self, dst: Reg, src: Operand, size: OpSize) {
        self.mov_from(dst, src, size);
    }

    pub fn mov_imm(&mut self, dst: Reg, imm: i64, size: OpSize) {
        match size {
            OpSize::Q => {
                let rex = 0x48 | u8::from(dst.extended());
                self.emit_u8(rex);
                self.emit_u8(0xB8 + (dst.idx() & 7) as u8);
                self.emit(&imm.to_le_bytes());
            }
            OpSize::D => {
                if dst.extended() {
                    self.emit_u8(0x41);
                }
                self.emit_u8(0xB8 + (dst.idx() & 7) as u8);
                self.emit(&(imm as i32).to_le_bytes());
            }
            OpSize::W => {
                self.emit_u8(0x66);
                if dst.extended() {
                    self.emit_u8(0x41);
                }
                self.emit_u8(0xB8 + (dst.idx() & 7) as u8);
                self.emit(&(imm as i16).to_le_bytes());
            }
            OpSize::B => {
                if dst.extended() {
                    self.emit_u8(0x41);
                }
                self.emit_u8(0xB0 + (dst.idx() & 7) as u8);
                self.emit_u8(imm as u8);
            }
        }
    }

    /// ALU with register/memory destination and register source (`op dst, src`).
    pub fn alu_reg(&mut self, op: AluOp, dst: Operand, src: Reg, size: OpSize) {
        let opcode = self.opcode_for(0x01 + (op as u8) * 8, size);
        self.emit_rm(&[opcode], src.idx(), dst, size);
    }

    /// ALU with register destination and immediate source (`op dst, imm`),
    /// using the group-1 imm8 form when the value fits in i8.
    pub fn alu_imm(&mut self, op: AluOp, dst: Reg, imm: i64, size: OpSize) {
        if imm >= i8::MIN as i64 && imm <= i8::MAX as i64 && size != OpSize::B {
            let opcode = self.opcode_for(0x83, size);
            self.emit_rm(&[opcode], op as u32, Operand::Reg(dst), size);
            self.emit_u8(imm as u8);
        } else if size == OpSize::B {
            self.emit_rm(&[0x80], op as u32, Operand::Reg(dst), size);
            self.emit_u8(imm as u8);
        } else {
            let opcode = self.opcode_for(0x81, size);
            self.emit_rm(&[opcode], op as u32, Operand::Reg(dst), size);
            match size {
                OpSize::W => self.emit(&(imm as i16).to_le_bytes()),
                _ => self.emit(&(imm as i32).to_le_bytes()),
            }
        }
    }

    /// `test r/m, r`.
    pub fn test_reg(&mut self, a: Operand, b: Reg, size: OpSize) {
        let opcode = self.opcode_for(0x85, size);
        self.emit_rm(&[opcode], b.idx(), a, size);
    }

    /// `test reg, imm` (group-3 /0).
    pub fn test_imm(&mut self, dst: Reg, imm: i64, size: OpSize) {
        let opcode = self.opcode_for(0xF7, size);
        self.emit_rm(&[opcode], 0, Operand::Reg(dst), size);
        match size {
            OpSize::B => self.emit_u8(imm as u8),
            OpSize::W => self.emit(&(imm as i16).to_le_bytes()),
            _ => self.emit(&(imm as i32).to_le_bytes()),
        }
    }

    /// `shift reg, imm8` (count masked by hardware to 5/6 bits).
    pub fn shift_imm(&mut self, op: ShiftOp, dst: Reg, count: u8, size: OpSize) {
        if count == 1 && size == OpSize::Q {
            // D1 form is equally valid; keep a single encoding path (C1).
        }
        let opcode = self.opcode_for(0xC1, size);
        self.emit_rm(&[opcode], op as u32, Operand::Reg(dst), size);
        self.emit_u8(count);
    }

    /// `movzx dst64, src` where src width is 8 or 16 bits.
    pub fn movzx(&mut self, dst: Reg, src: Operand, src_size: OpSize) {
        let opcode: u8 = match src_size {
            OpSize::B => 0xB6,
            OpSize::W => 0xB7,
            _ => unreachable!("movzx source must be byte or word"),
        };
        self.emit_rm(&[0x0F, opcode], dst.idx(), src, OpSize::Q);
    }

    /// `movsx dst64, src` where src width is 8 or 16 bits.
    pub fn movsx(&mut self, dst: Reg, src: Operand, src_size: OpSize) {
        let opcode: u8 = match src_size {
            OpSize::B => 0xBE,
            OpSize::W => 0xBF,
            _ => unreachable!("movsx source must be byte or word"),
        };
        self.emit_rm(&[0x0F, opcode], dst.idx(), src, OpSize::Q);
    }

    /// `imul dst, src` (two-operand Low multiply).
    pub fn imul_reg(&mut self, dst: Reg, src: Reg, size: OpSize) {
        self.emit_rm(&[0x0F, 0xAF], dst.idx(), Operand::Reg(src), size);
    }

    /// `movsxd dst64, src32` (sign-extend 32-bit source to 64-bit dst).
    pub fn movsxd(&mut self, dst: Reg, src: Operand) {
        self.emit_rm(&[0x63], dst.idx(), src, OpSize::Q);
    }

    /// `lea dst, mem`.
    pub fn lea(&mut self, dst: Reg, mem: Mem) {
        self.emit_rm(&[0x8D], dst.idx(), Operand::Mem(mem), OpSize::Q);
    }

    /// `setcc r/m8` (low byte of register).
    pub fn setcc(&mut self, cc: Cc, dst: Reg) {
        self.emit_rm(&[0x0F, 0x90 | cc.idx()], 0, Operand::Reg(dst), OpSize::B);
    }

    /// `cmovcc dst, src` (64-bit).
    pub fn cmovcc(&mut self, cc: Cc, dst: Reg, src: Reg) {
        self.emit_rm(
            &[0x0F, 0x40 | cc.idx()],
            dst.idx(),
            Operand::Reg(src),
            OpSize::Q,
        );
    }

    /// Shift by CL (`op reg, cl`). Count is implicit in RCX.
    pub fn shift_cl(&mut self, op: ShiftOp, dst: Reg, size: OpSize) {
        let opcode = self.opcode_for(0xD3, size);
        self.emit_rm(&[opcode], op as u32, Operand::Reg(dst), size);
    }

    /// `mul r/m` unsigned full multiply: RDX:RAX = RAX * src (width-sized).
    pub fn mul_reg(&mut self, src: Reg, size: OpSize) {
        let opcode = self.opcode_for(0xF7, size);
        self.emit_rm(&[opcode], 4, Operand::Reg(src), size);
    }

    /// `imul r/m` signed full multiply: RDX:RAX = RAX * src.
    pub fn imul_full_reg(&mut self, src: Reg, size: OpSize) {
        let opcode = self.opcode_for(0xF7, size);
        self.emit_rm(&[opcode], 5, Operand::Reg(src), size);
    }

    /// `div r/m` unsigned divide of RDX:RAX by src -> RAX quotient.
    pub fn div_reg(&mut self, src: Reg, size: OpSize) {
        let opcode = self.opcode_for(0xF7, size);
        self.emit_rm(&[opcode], 6, Operand::Reg(src), size);
    }

    /// `idiv r/m` signed divide of RDX:RAX by src -> RAX quotient.
    pub fn idiv_reg(&mut self, src: Reg, size: OpSize) {
        let opcode = self.opcode_for(0xF7, size);
        self.emit_rm(&[opcode], 7, Operand::Reg(src), size);
    }

    /// `cqo` (64-bit) / `cdq` (32-bit): sign-extend RAX/EAX into RDX/EDX.
    pub fn cqo(&mut self, size: OpSize) {
        if size == OpSize::Q {
            self.emit_u8(0x48);
        }
        self.emit_u8(0x99);
    }

    /// `neg r/m` (group-3 /3).
    pub fn neg_reg(&mut self, dst: Reg, size: OpSize) {
        let opcode = self.opcode_for(0xF7, size);
        self.emit_rm(&[opcode], 3, Operand::Reg(dst), size);
    }

    // ---- SSE scalar / packed helpers (prefix, opcode, reg, rm) ----
    fn emit_sse(&mut self, prefix: u8, opcode: u8, reg_field: u32, rm: Operand, w: bool) {
        let info = rm_info(reg_field, &rm);
        if prefix != 0 {
            self.emit_u8(prefix);
        }
        self.emit_rex(w, OpSize::D, info.rex_r, info.rex_x, info.rex_b, false);
        self.emit(&[0x0F, opcode]);
        self.emit(&info.bytes);
    }

    /// Scalar move load into XMM reg (index via `dst.idx()`).
    pub fn movss_load(&mut self, dst: Reg, src: Operand) {
        self.emit_sse(0xF3, 0x10, dst.idx(), src, false);
    }
    pub fn movsd_load(&mut self, dst: Reg, src: Operand) {
        self.emit_sse(0xF2, 0x10, dst.idx(), src, false);
    }
    pub fn movups_load(&mut self, dst: Reg, src: Operand) {
        self.emit_sse(0x00, 0x10, dst.idx(), src, false);
    }
    pub fn movss_store(&mut self, dst: Operand, src: Reg) {
        self.emit_sse(0xF3, 0x11, src.idx(), dst, false);
    }
    pub fn movsd_store(&mut self, dst: Operand, src: Reg) {
        self.emit_sse(0xF2, 0x11, src.idx(), dst, false);
    }
    pub fn movups_store(&mut self, dst: Operand, src: Reg) {
        self.emit_sse(0x00, 0x11, src.idx(), dst, false);
    }
    /// Scalar FP arithmetic: `op dst, src` (dst is XMM reg, src XMM/mem).
    pub fn fp_arith(&mut self, prefix: u8, opcode: u8, dst: Reg, src: Operand) {
        self.emit_sse(prefix, opcode, dst.idx(), src, false);
    }
    pub fn popcnt_reg(&mut self, dst: Reg, src: Reg) {
        self.emit_sse(0xF3, 0xB8, dst.idx(), Operand::Reg(src), true);
    }
    pub fn lzcnt_reg(&mut self, dst: Reg, src: Reg) {
        self.emit_sse(0xF3, 0xBD, dst.idx(), Operand::Reg(src), true);
    }
    /// `lzcnt dst, src` at the given operand width (REX.W iff `sf`).
    pub fn lzcnt_reg_sized(&mut self, dst: Reg, src: Reg, sf: bool) {
        self.emit_sse(0xF3, 0xBD, dst.idx(), Operand::Reg(src), sf);
    }
    pub fn andps(&mut self, dst: Reg, src: Operand) {
        self.emit_sse(0x00, 0x54, dst.idx(), src, false);
    }
    pub fn andpd(&mut self, dst: Reg, src: Operand) {
        self.emit_sse(0x66, 0x54, dst.idx(), src, false);
    }
    pub fn pxor(&mut self, dst: Reg, src: Reg) {
        self.emit_sse(0x66, 0xEF, src.idx(), Operand::Reg(dst), false);
    }
    pub fn xorps(&mut self, dst: Reg, src: Operand) {
        self.emit_sse(0x00, 0x57, dst.idx(), src, false);
    }
    /// `ucomiss/comisd xmm, xmm/mem` (prefix 0 = SS, 0x66 = SD).
    pub fn comiss(&mut self, a: Reg, b: Operand, is_double: bool) {
        self.emit_sse(if is_double { 0x66 } else { 0x00 }, 0x2F, a.idx(), b, false);
    }
    pub fn ucomiss(&mut self, a: Reg, b: Operand, is_double: bool) {
        self.emit_sse(if is_double { 0x66 } else { 0x00 }, 0x2E, a.idx(), b, false);
    }
    /// `cvtss2sd/cvtsd2ss dst_xmm, src_xmm`.
    pub fn cvtss2sd(&mut self, dst: Reg, src: Reg) {
        self.emit_sse(0xF3, 0x5A, dst.idx(), Operand::Reg(src), false);
    }
    pub fn cvtsd2ss(&mut self, dst: Reg, src: Reg) {
        self.emit_sse(0xF2, 0x5A, dst.idx(), Operand::Reg(src), false);
    }
    /// `VFMADD213SS/SD dest, src2(VEX.vvvv), src3`:
    /// dest = dest * src2 + src3, scalar low lane, single rounding.
    /// Encoding (Intel SDM): VEX.LIG.66.0F38.W{0=SS,1=SD} A9 /r
    /// with 3-byte VEX (m-mmmm=00010), L=0, pp=01.
    /// Callers must gate on host FMA detection (is_x86_feature_detected).
    pub fn vfma213_scalar(&mut self, dest: Reg, src2: Reg, src3: Reg, is_d: bool) {
        let w: u8 = if is_d { 1 } else { 0 };
        let r_bit: u8 = if dest.extended() { 0 } else { 1 };
        let b_bit: u8 = if src3.extended() { 0 } else { 1 };
        let byte2 = (r_bit << 7) | (1 << 6) | (b_bit << 5) | 0x02;
        let vvvv = (!src2.idx()) & 0xF;
        let byte3 = (w << 7) | (((vvvv & 0xF) as u8) << 3) | 0x01;
        let modrm: u8 = 0xC0 | (((dest.idx() & 7) as u8) << 3) | ((src3.idx() & 7) as u8);
        self.emit(&[0xC4, byte2, byte3, 0xA9, modrm]);
    }
    /// `ldmxcsr m32` (`0F AE /2`): load MXCSR from a 32-bit memory slot.
    pub fn ldmxcsr(&mut self, src: Operand) {
        self.emit_rm(&[0x0F, 0xAE], 2, src, OpSize::D);
    }
    /// `stmxcsr m32` (`0F AE /3`): store MXCSR to a 32-bit memory slot.
    pub fn stmxcsr(&mut self, dst: Operand) {
        self.emit_rm(&[0x0F, 0xAE], 3, dst, OpSize::D);
    }
    /// `cvtsi2ss/cvtsi2sd dst_xmm, src_gpr/mem` (`w` for 64-bit source).
    pub fn cvtsi2ss(&mut self, dst: Reg, src: Operand, w: bool) {
        self.emit_sse(0xF3, 0x2A, dst.idx(), src, w);
    }
    pub fn cvtsi2sd(&mut self, dst: Reg, src: Operand, w: bool) {
        self.emit_sse(0xF2, 0x2A, dst.idx(), src, w);
    }
    /// `cvttss2si/cvttsd2si dst_gpr, src_xmm` (truncate).
    pub fn cvttss2si(&mut self, dst: Reg, src: Operand, w: bool) {
        self.emit_sse(0xF3, 0x2C, dst.idx(), src, w);
    }
    pub fn cvttsd2si(&mut self, dst: Reg, src: Operand, w: bool) {
        self.emit_sse(0xF2, 0x2C, dst.idx(), src, w);
    }
    /// `cvtss2si/cvtsd2si dst_gpr, src_xmm` (round nearest-even).
    pub fn cvtss2si(&mut self, dst: Reg, src: Operand, w: bool) {
        self.emit_sse(0xF3, 0x2D, dst.idx(), src, w);
    }
    pub fn cvtsd2si(&mut self, dst: Reg, src: Operand, w: bool) {
        self.emit_sse(0xF2, 0x2D, dst.idx(), src, w);
    }
    /// `roundss/roundsd dst, src, imm8` (imm: 0=N 1=down 2=up 3=trunc).
    pub fn roundss(&mut self, dst: Reg, src: Operand, imm8: u8) {
        let info = rm_info(dst.idx(), &src);
        self.emit_u8(0x66);
        self.emit_rex(false, OpSize::D, info.rex_r, info.rex_x, info.rex_b, false);
        self.emit(&[0x0F, 0x3A, 0x0A]);
        self.emit(&info.bytes);
        self.emit_u8(imm8);
    }
    pub fn roundsd(&mut self, dst: Reg, src: Operand, imm8: u8) {
        let info = rm_info(dst.idx(), &src);
        self.emit_u8(0x66);
        self.emit_rex(false, OpSize::D, info.rex_r, info.rex_x, info.rex_b, false);
        self.emit(&[0x0F, 0x3A, 0x0B]);
        self.emit(&info.bytes);
        self.emit_u8(imm8);
    }
    /// `movq xmm, gpr` / `movq gpr, xmm` (64-bit) and `movd` (32-bit, w=false).
    pub fn movq_xmm_gpr(&mut self, dst: Reg, src: Reg, w: bool) {
        self.emit_sse(0x66, 0x6E, dst.idx(), Operand::Reg(src), w);
    }
    pub fn movq_gpr_xmm(&mut self, dst: Reg, src: Reg, w: bool) {
        self.emit_sse(0x66, 0x7E, src.idx(), Operand::Reg(dst), w);
    }

    pub fn push_reg(&mut self, r: Reg) {
        if r.extended() {
            self.emit_u8(0x41);
        }
        self.emit_u8(0x50 + (r.idx() & 7) as u8);
    }

    pub fn pop_reg(&mut self, r: Reg) {
        if r.extended() {
            self.emit_u8(0x41);
        }
        self.emit_u8(0x58 + (r.idx() & 7) as u8);
    }

    pub fn pushfq(&mut self) {
        self.emit_u8(0x9C);
    }

    pub fn popfq(&mut self) {
        self.emit_u8(0x9D);
    }

    pub fn ret(&mut self) {
        self.emit_u8(0xC3);
    }

    pub fn nop(&mut self) {
        self.emit_u8(0x90);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(buf: &CodeBuffer) -> String {
        buf.as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn mov_imm64_rax() {
        let mut c = CodeBuffer::new();
        c.mov_imm(Reg::Rax, 0x1122_3344_5566_7788, OpSize::Q);
        assert_eq!(hex(&c), "48 b8 88 77 66 55 44 33 22 11");
    }

    #[test]
    fn mov_load_store_mem_disp8() {
        let mut c = CodeBuffer::new();
        c.mov_from(Reg::Rax, Operand::Mem(Mem::new(Reg::Rbx, 8)), OpSize::Q);
        assert_eq!(hex(&c), "48 8b 43 08");
        let mut c = CodeBuffer::new();
        c.mov_to(Operand::Mem(Mem::new(Reg::Rbx, 8)), Reg::Rax, OpSize::Q);
        assert_eq!(hex(&c), "48 89 43 08");
    }

    #[test]
    fn mov_reg_reg_and_extended() {
        let mut c = CodeBuffer::new();
        c.mov_reg(Reg::Rbx, Operand::Reg(Reg::Rdi), OpSize::Q);
        assert_eq!(hex(&c), "48 8b df");
        let mut c = CodeBuffer::new();
        c.mov_reg(Reg::R10, Operand::Reg(Reg::R12), OpSize::Q);
        assert_eq!(hex(&c), "4d 8b d4");
    }

    #[test]
    fn push_pop_extended() {
        let mut c = CodeBuffer::new();
        c.push_reg(Reg::R12);
        c.pop_reg(Reg::R13);
        assert_eq!(hex(&c), "41 54 41 5d");
    }

    #[test]
    fn alu_forms() {
        let mut c = CodeBuffer::new();
        c.alu_reg(AluOp::Add, Operand::Reg(Reg::Rax), Reg::Rcx, OpSize::Q);
        assert_eq!(hex(&c), "48 01 c8");
        let mut c = CodeBuffer::new();
        c.alu_reg(AluOp::Sub, Operand::Reg(Reg::Rax), Reg::R13, OpSize::Q);
        assert_eq!(hex(&c), "4c 29 e8");
        let mut c = CodeBuffer::new();
        c.alu_imm(AluOp::Cmp, Reg::Rax, 1, OpSize::Q);
        assert_eq!(hex(&c), "48 83 f8 01");
    }

    #[test]
    fn movzx_and_shifts() {
        let mut c = CodeBuffer::new();
        c.movzx(Reg::Rax, Operand::Reg(Reg::Rax), OpSize::B);
        assert_eq!(hex(&c), "48 0f b6 c0");
        let mut c = CodeBuffer::new();
        c.shift_imm(ShiftOp::Shr, Reg::Rcx, 2, OpSize::D);
        assert_eq!(hex(&c), "c1 e9 02");
    }

    #[test]
    fn label_fixups_forward_and_backward() {
        // jmp +2 (over two nops) then label:
        //   E9 02 00 00 00 90 90
        let mut c = CodeBuffer::new();
        c.jmp_label(7);
        c.nop();
        c.nop();
        c.mark_label(7);
        c.resolve().unwrap();
        assert_eq!(hex(&c), "e9 02 00 00 00 90 90");
        // backward: label at 0, two nops, jcc back: disp = 0 - (2+6) = -8
        let mut c = CodeBuffer::new();
        c.mark_label(3);
        c.nop();
        c.nop();
        c.jcc_label(Cc::Ne, 3);
        c.resolve().unwrap();
        assert_eq!(hex(&c), "90 90 0f 85 f8 ff ff ff");
    }

    #[test]
    fn roundss_sd_canonical_bytes() {
        // Assembler-canonical: 66 0F 3A 0A/0B (roundss/roundsd), not F3/F2.
        let mut c = CodeBuffer::new();
        c.roundsd(Reg::Rax, Operand::Reg(Reg::Rax), 2);
        assert_eq!(hex(&c), "66 0f 3a 0b c0 02");
        let mut c = CodeBuffer::new();
        c.roundss(Reg::Rax, Operand::Reg(Reg::Rax), 3);
        assert_eq!(hex(&c), "66 0f 3a 0a c0 03");
    }

    #[test]
    fn mxcsr_load_store_canonical_bytes() {
        // ldmxcsr [rsp+160]: 0F AE 94 24 A0 00 00 00 (mod=10, /2, SIB, disp32)
        let mut c = CodeBuffer::new();
        c.ldmxcsr(Operand::Mem(Mem::new(Reg::Rsp, 160)));
        assert_eq!(hex(&c), "0f ae 94 24 a0 00 00 00");
        // stmxcsr [rsp+164]: /3 -> modrm 0x9C
        let mut c = CodeBuffer::new();
        c.stmxcsr(Operand::Mem(Mem::new(Reg::Rsp, 164)));
        assert_eq!(hex(&c), "0f ae 9c 24 a4 00 00 00");
    }

    #[test]
    fn setcc_low_byte_rex_canonical_bytes() {
        // Cycle 20.1: 8-bit forms on SPL/BPL/SIL/DIL require a
        // bare REX; without it sil encodes as legacy dh.
        let mut c = CodeBuffer::new();
        c.setcc(Cc::E, Reg::Rsi);
        assert_eq!(hex(&c), "40 0f 94 c6");
        let mut c = CodeBuffer::new();
        c.setcc(Cc::Ne, Reg::Rdi);
        assert_eq!(hex(&c), "40 0f 95 c7");
        // Extended regs already carried REX.B: unchanged.
        let mut c = CodeBuffer::new();
        c.setcc(Cc::E, Reg::R10);
        assert_eq!(hex(&c), "41 0f 94 c2");
    }

    #[test]
    fn sib_encoding_rsp_base() {
        // mov rax, [rsp] -> 48 8b 04 24 (SIB with no index)
        let mut c = CodeBuffer::new();
        c.mov_from(Reg::Rax, Operand::Mem(Mem::new(Reg::Rsp, 0)), OpSize::Q);
        assert_eq!(hex(&c), "48 8b 04 24");
    }
}
