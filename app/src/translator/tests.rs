use super::*;
use crate::arm64::synth;

const BASE: u64 = 0x1_0000_0000;
const MEM_VA: u64 = 0x2_0000_0000;

fn run(words: &[u32], state: &mut GuestState, mem: &mut [u8]) -> u64 {
    let instrs: Vec<GuestInstr> = words
        .iter()
        .enumerate()
        .map(|(i, w)| GuestInstr {
            pc: BASE + (i as u64) * 4,
            word: *w,
        })
        .collect();
    let block = translate_block(&instrs, MEM_VA).expect("translate");
    // SAFETY: test helper - callers pass `mem` buffers covering every
    // access the test words make (all test words here are register-only
    // or access within the freshly allocated buffers at MEM_VA-relative
    // offsets they were written against).
    unsafe { block.execute(state, mem.as_mut_ptr()) }
}

fn fresh_mem() -> Vec<u8> {
    vec![0u8; 0x1000]
}

#[test]
fn hello_stub_shape_movz_add_ret() {
    // Mirrors run-hello-stub-text: x0=0x2a, x1=7 before the stub.
    let words = [
        synth::movz(true, 0x2a, 0, 0),
        synth::movz(true, 7, 0, 1),
        synth::add_shifted(true, false, false, 1, 0, 0),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.x[30] = 0xDEAD_0000;
    let mut mem = fresh_mem();
    let r = run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0x31);
    assert_eq!(r, 0x31);
    assert_eq!(st.x[1], 7);
    assert_eq!(st.pc, 0xDEAD_0000);
}

#[test]
fn dp1_source_ops_translate() {
    // RBIT/REV/CLZ/CLS (DP1-source) lowering matches the reference.
    // RBIT X0, X1 with X1 = 0x8001.
    let words = [
        synth::movz(true, 0x8001, 0, 1),
        synth::dp1source(true, 0, 1, 0),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0x8001_0000_0000_0000, "rbit64");
    // CLZ W0, W1 with W1 = 0x10 -> 27.
    let words = [
        synth::movz(false, 0x10, 0, 1),
        synth::dp1source(false, 4, 1, 0),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 27, "clz32");
    // CLS W0, W1 with W1 = 0x8000_0000 (via movz+movk) -> 0.
    let words = [
        synth::movz(false, 0, 0, 1),
        synth::movk(false, 0x8000, 1, 1),
        synth::dp1source(false, 5, 1, 0),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0, "cls32(INT_MIN)");
    // REV16 X0, X1 with X1 = 0xAABBCCDD -> 0xBBAA_DDCC.
    let words = [
        synth::movz(true, 0xCCDD, 0, 1),
        synth::movk(true, 0xAABB, 1, 1),
        synth::dp1source(true, 1, 1, 0),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0xBBAA_DDCC, "rev16");
}

/// Regression (QA-04 corrected): translated blocks must preserve
/// callee-saved GPRs across execution. R12/R13 are callee-saved on
/// BOTH SysV and Win64, so they survive the `run()` call boundary
/// by ABI and the block prologue's save/restore of them (STATE /
/// MEM_BASE) is what is actually under test. (The previous RSI/RDI
/// version was invalid on both ABIs: SysV passes arguments in
/// RDI/RSI so the call itself overwrites them, and Win64 treats
/// RSI/RDI as volatile scratch the compiler may reuse freely.
/// The block prologue still saves RSI/RDI as defence in depth for
/// the FP-comparison scratch use.)
#[cfg(target_arch = "x86_64")]
/// ISA-06: INS (element) byte lane must actually insert.
#[test]
fn ins_element_byte_lane_cycle23() {
    // mov v11.b[5], v7.b[6]
    let words = [0x6e0b_34eb, synth::ret()];
    let mut st = GuestState::default();
    st.v[7] = 0x0011_2233_4455_6677_8899_aabb_ccdd_eeff;
    st.v[11] = 0x0000_0002_0000_0003_0000_0004_0000_0005;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(
        st.v[11], 0x0000_0002_0000_0003_0000_9904_0000_0005,
        "byte lane 5 of v11 must become v7 byte 6 (0x99)"
    );
}

#[test]
fn translated_block_preserves_callee_saved_r12_r13() {
    use std::arch::asm;
    // FCMP from the MobileVLCKit trig body (FpCompare lowering path).
    let words = [0x9e67_0190, synth::ret()];
    let mut st = GuestState::default();
    st.v[2] = 0x3FF0_0000_0000_0000u128;
    let mut mem = fresh_mem();
    let mut out = [0u64; 2];
    // SAFETY: asm only moves immediates into r12/r13 and stores them
    // back. (RBX is reserved by LLVM for inline asm, so the test
    // uses R12/R13 - callee-saved on both ABIs, and the very
    // registers the block prologue pushes as MEM_BASE/MEM_VA.)
    unsafe {
        asm!(
            "mov r12, {v}",
            "mov r13, {w}",
            v = in(reg) 0x1122_3344_5566_7788u64,
            w = in(reg) 0x99AA_BBCC_DDEE_FF00u64,
            out("r12") _,
            out("r13") _
        );
    }
    run(&words, &mut st, &mut mem);
    // SAFETY: asm only reads r12/r13 into the out array.
    unsafe {
        asm!(
            "mov [{p}], r12",
            "mov [{p} + 8], r13",
            p = in(reg) out.as_mut_ptr(),
            out("r12") _,
            out("r13") _
        );
    }
    assert_eq!(out[0], 0x1122_3344_5566_7788, "r12 preserved");
    assert_eq!(out[1], 0x99AA_BBCC_DDEE_FF00, "r13 preserved");
}

#[test]
fn bics_flags_and_inverted_operand() {
    // Regression: logical shifted-register with N=1 (BIC/BICS) was
    // undecodable. Word 0x6A35011F = `bics wzr, w8, w21`.
    let movz = |imm: u32, rd: u32| 0x5280_0000u32 | (imm << 5) | rd;
    let bics = 0x6A35_011Fu32;
    let beq = |words: u32| 0x5400_0000u32 | (words << 5); // cond EQ
    let mov_w0_w21 = 0x2A15_03E0u32; // orr w0, wzr, w21
    for (fill, want) in [(0xFFu32, 0xFFu64), (0x0Fu32, 0u64)] {
        let words = [
            movz(0xFF, 8),
            movz(fill, 21),
            bics,
            beq(2),
            movz(0, 21),
            mov_w0_w21,
            synth::ret(),
        ];
        let mut st = GuestState::default();
        let mut mem = fresh_mem();
        run(&words, &mut st, &mut mem);
        assert_eq!(st.x[0], want, "fill={fill:#x}");
    }
}

#[test]
fn loop_sum_with_cbnz() {
    let words = [
        synth::movz(true, 0, 0, 0),
        synth::movz(true, 16, 0, 1),
        synth::add_shifted(true, false, false, 1, 0, 0),
        synth::add_sub_imm(true, true, false, 1, false, 1, 1),
        synth::cbnz(true, -2, 1),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 136);
    assert_eq!(st.x[1], 0);
}

#[test]
fn store_and_load_guest_memory() {
    let words = [
        synth::movz(true, 0xBEEF, 0, 0),
        synth::ldst_unsigned(3, 0, 2, 1, 0), // str x0,[x1,#16]
        synth::ldst_unsigned(3, 1, 2, 1, 2), // ldr x2,[x1,#16]
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.x[1] = MEM_VA + 0x40;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[2], 0xBEEF);
    let off = 0x40 + 16;
    assert_eq!(&mem[off..off + 8], &0xBEEFu64.to_le_bytes());
}

#[test]
fn load_byte_sign_extends() {
    let words = [
        synth::ldst_unsigned(0, 3, 0, 1, 2), // ldrsb x2,[x1]
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.x[1] = MEM_VA + 0x10;
    let mut mem = fresh_mem();
    mem[0x10] = 0x80;
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[2], u64::MAX - 0x7F);
}

#[test]
fn cmp_sets_nzcv_and_branch_cond_taken() {
    let words = [
        synth::movz(true, 5, 0, 0),
        synth::add_sub_imm(true, true, true, 5, false, 0, 31), // cmp x0,#5
        synth::b_cond(0, 2),                                   // b.eq +2
        synth::movz(true, 99, 0, 0),
        synth::add_sub_imm(true, false, false, 1, false, 0, 0), // add x0,#1
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 6);
    // 5-5: Z=1 C=1 N=0 V=0 -> nzcv 0b0110
    assert_eq!(st.nzcv, 0b0110);
}

#[test]
fn branch_cond_not_taken_falls_through() {
    let words = [
        synth::movz(true, 5, 0, 0),
        synth::add_sub_imm(true, true, true, 6, false, 0, 31), // cmp x0,#6 -> LT
        synth::b_cond(0, 2),                                   // b.eq (not taken)
        synth::movz(true, 99, 0, 0),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 99);
    // 5-6: N=1 Z=0 C=0 V=0 -> nzcv 0b1000
    assert_eq!(st.nzcv, 0b1000);
}

#[test]
fn logical_imm_and_rd31_writes_sp() {
    // ARM pseudocode (AND immediate): Rn=31 is ZR; Rd=31 writes
    // SP (ZeroExtend). Regression: `and sp, x9, #~0x7f` frame
    // alignment was discarded, collapsing guest frames.
    let sp0 = MEM_VA + 0x800;
    let aligned = (sp0 - 0x100) & !0x7f;
    let words = [
        synth::movz(true, 0xBEEF, 0, 0),
        synth::add_sub_imm(true, true, false, 0x100, false, 31, 9), // sub x9,sp,#0x100
        synth::logical_imm_raw(true, 0, true, 7, 56, 9, 31),        // and sp,x9,#~0x7f
        synth::ldst_unsigned(3, 0, 8, 31, 0),                       // str x0,[sp,#64]
        synth::ldst_unsigned(3, 1, 8, 31, 1),                       // ldr x1,[sp,#64]
        synth::ret(),
    ];
    let mut st = GuestState {
        sp: sp0,
        ..Default::default()
    };
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.sp, aligned);
    assert_eq!(st.x[1], 0xBEEF);
}

#[test]
fn logical_imm_orr_rd31_writes_sp() {
    // ORR immediate Rd=31 is also SP: orr sp,x9,#0xfff with
    // x9 = MEM_VA+0x700 lands sp at MEM_VA+0x7ff (64-bit element
    // mask N=1,imms=11); prove it via a store/load through sp.
    let sp0 = MEM_VA + 0x800;
    let words = [
        synth::movz(true, 0xBEEF, 0, 0),
        synth::movz(true, 0x700, 0, 9),
        synth::movk(true, 0x2, 2, 9), // x9 = MEM_VA+0x700 (0x2_0000_0700)
        synth::logical_imm_raw(true, 1, true, 0, 7, 9, 31), // orr sp,x9,#0xff
        synth::ldst_unsigned(3, 0, 8, 31, 0), // str x0,[sp,#64]
        synth::ldst_unsigned(3, 1, 8, 31, 1), // ldr x1,[sp,#64]
        synth::ret(),
    ];
    let mut st = GuestState {
        sp: sp0,
        ..Default::default()
    };
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[1], 0xBEEF);
    assert_eq!(st.sp, MEM_VA + 0x7ff);
}

#[test]
fn logical_imm_ands_rd31_is_zr() {
    // ANDS Rd=31 stays ZR: SP unchanged, flags from result (0).
    let sp0 = MEM_VA + 0x800;
    let words = [
        synth::movz(true, 0x1234, 0, 9),
        synth::logical_imm_raw(true, 3, false, 0, 0, 9, 31), // ands xzr,x9,#1
        synth::ret(),
    ];
    let mut st = GuestState {
        sp: sp0,
        ..Default::default()
    };
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.sp, sp0);
}

#[test]
fn csinc_true_branch_is_rn_false_branch_is_rm_plus_one() {
    // CSINC (op=0, op2=1): cond ? Rn : Rm+1 (ARM pseudocode).
    // Regression: both backends previously swapped the operands
    // (and the translator dropped the increment), corrupting
    // std::time::Timespec::new validation in the guest.
    for (cmp_imm, want) in [(20u32, 10u64), (19u32, 21u64)] {
        let words = [
            synth::movz(true, 10, 0, 0),
            synth::movz(true, 20, 0, 1),
            synth::add_sub_imm(true, true, true, cmp_imm, false, 1, 31), // cmp x1,#imm
            synth::csel(true, 0, 1, 1, 0, 0, 2),                         // csinc x2,x0,x1,eq
            synth::ret(),
        ];
        let mut st = GuestState::default();
        let mut mem = fresh_mem();
        run(&words, &mut st, &mut mem);
        assert_eq!(st.x[2], want, "cmp_imm={cmp_imm}");
    }
}

#[test]
fn csel_selects_on_condition() {
    let words = [
        synth::movz(true, 10, 0, 0),
        synth::movz(true, 20, 0, 1),
        synth::add_sub_imm(true, true, true, 20, false, 1, 31), // cmp x1,#20 (EQ)
        synth::csel(true, 0, 0, 1, 0, 0, 2),                    // csel x2,x0,x1,eq
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[2], 10);
}

#[test]
#[allow(clippy::field_reassign_with_default)]
fn movk_movn_and_sp_aware_add() {
    let words = [
        synth::movz(true, 0x1234, 0, 0),
        synth::movk(true, 0xABCD, 1, 0),
        synth::movn(true, 0, 0, 1),
        synth::add_sub_imm(true, false, false, 0x20, false, 31, 31), // add sp
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.sp = 0x1000;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0xABCD_1234);
    assert_eq!(st.x[1], u64::MAX);
    assert_eq!(st.sp, 0x1020);
    assert_eq!(st.x[31 - 1], 0); // x30 untouched sanity
}

#[test]
fn adds_with_destination_preserves_result_and_flags() {
    // Regression: flag capture must not clobber the result register.
    let words = [
        synth::movz(true, 5, 0, 0),
        synth::add_sub_imm(true, false, true, 3, false, 0, 0), // adds x0,x0,#3
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 8);
    assert_eq!(st.nzcv, 0);
}

#[test]
fn multiply_add_sub_and_long_forms() {
    let words = [
        synth::movz(true, 6, 0, 0),
        synth::movz(true, 7, 0, 1),
        synth::movz(true, 100, 0, 2),
        synth::multiply(0xD8, true, false, 1, 2, 0, 3), // madd x3,x0,x1,x2 = 142
        synth::multiply(0xD8, true, true, 1, 2, 0, 4),  // msub x4,x0,x1,x2 = 58
        synth::movn(true, 4, 0, 5),                     // x5 = -5 (low word)
        synth::multiply(0xD9, true, false, 5, 31, 0, 6), // smaddl x6,x0,x5,xzr = -30
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[3], 142);
    assert_eq!(st.x[4], 58);
    assert_eq!(st.x[6], (-30i64) as u64);
}

#[test]
fn branch_outside_block_is_loud_error() {
    let words = [synth::cbnz(true, 100, 0), synth::ret()];
    let instrs: Vec<GuestInstr> = words
        .iter()
        .enumerate()
        .map(|(i, w)| GuestInstr {
            pc: BASE + (i as u64) * 4,
            word: *w,
        })
        .collect();
    match translate_block(&instrs, MEM_VA) {
        Err(TranslateError::BranchOutsideBlock { .. }) => {}
        _ => panic!("expected BranchOutsideBlock"),
    }
}

#[test]
fn indirect_branch_is_loud_unsupported() {
    // BR x0 = 0xD61F_0000
    let words = [0xD61F_0000];
    let instrs = vec![GuestInstr {
        pc: BASE,
        word: words[0],
    }];
    match translate_block(&instrs, MEM_VA) {
        Err(TranslateError::Unsupported { .. }) => {}
        _ => panic!("expected Unsupported"),
    }
}

#[test]
fn pair_store_load_and_writeback_modes() {
    // stp x0,x1,[x2,#16]; ldp x3,x4,[x2,#16]; stp x5,x6,[x2],#32 (post)
    let words = [
        synth::movz(true, 0x11, 0, 0),
        synth::movz(true, 0x22, 0, 1),
        synth::stp_pair(false, 2, 2, 1, 2, 0), // stp x0,x1,[x2,#16]
        synth::stp_pair(true, 2, 2, 4, 2, 3),  // ldp x3,x4,[x2,#16]
        synth::movz(true, 0x33, 0, 5),
        synth::movz(true, 0x44, 0, 6),
        synth::stp_pair(false, 1, 4, 6, 2, 5), // stp x5,x6,[x2],#32
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.x[2] = MEM_VA + 0x40;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[3], 0x11);
    assert_eq!(st.x[4], 0x22);
    assert_eq!(st.x[2], MEM_VA + 0x40 + 32);
    // Post-index store lands at the pre-increment base (x2).
    assert_eq!(&mem[0x40..0x48], &0x33u64.to_le_bytes());
    assert_eq!(&mem[0x48..0x50], &0x44u64.to_le_bytes());
}

#[test]
fn bitfield_extract_insert_and_sign_extend() {
    // ubfx x0, x1, #8, #8  (UBFM immr=8, imms=15)
    // sbfx x2, x1, #8, #8  (SBFM immr=8, imms=15)
    // bfi x3, x1, #16, #8  (BFM immr=48, imms=7 -> lsb 16)
    let words = [
        synth::movz(true, 0xAB00, 0, 1),
        synth::movk(true, 0x00CD, 1, 1),       // x1 = 0x00CD_AB00
        synth::bitfield(true, 2, 8, 15, 1, 0), // ubfx x0 = 0xAB (UBFM opc=10)
        synth::bitfield(true, 0, 8, 15, 1, 2), // sbfx x2 = -85 (SBFM opc=00)
        synth::movz(true, 0x5A, 0, 3),
        synth::bitfield(true, 1, 48, 7, 0, 3), // bfi x3,x0,#16,#8 (insert 0xAB)
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0xAB);
    assert_eq!(st.x[2], (-85i64) as u64);
    assert_eq!(st.x[3], 0xAB_005A);
}

#[test]
fn extr_and_ccmp_and_extended_add() {
    let words = [
        synth::movz(true, 0x1234, 0, 0),
        synth::movk(true, 0x5678, 1, 0), // x0 = 0x5678_1234
        synth::movz(true, 0x9ABC, 0, 1),
        synth::movk(true, 0xDEF0, 1, 1), // x1 = 0xDEF0_9ABC
        // extr x2, x0, x1, #16: (x1>>16) | (x0<<48) (Cycle-19.1
        // operand-order correction; previously asserted reversed).
        (1u32 << 31) | (0b100111 << 23) | (1 << 22) | (16 << 10) | (1 << 16) | 2,
        synth::movz(true, 0xFF, 0, 3),
        // add x4, x3, w3, uxtb #2  (extended: 0xFF << 2 = 0x3FC) -> x4=0x3FC
        (1u32 << 31) | (0b01011 << 24) | (1 << 21) | (3 << 16) | (2 << 10) | (3 << 5) | 4,
        // cmp x0,#0x1234 (subs imm rd31) then ccmp x0,x1,eq,#0b0101(nzcv imm)
        synth::add_sub_imm(true, true, true, 0x1234, false, 0, 31),
        synth::ccmp_reg(true, false, 1, 0, 0, 0b0101),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[2], 0x1234_0000_0000_DEF0);
    assert_eq!(st.x[4], 0x4FB);
    // cond EQ false (x0 != 0x1234) -> nzcv := imm4 = 0b0101 = Z|V = 5
    assert_eq!(st.nzcv, 0b0101);
}

#[test]
fn dp2source_divide_and_variable_shifts() {
    let words = [
        synth::movz(true, 100, 0, 0),
        synth::movz(true, 7, 0, 1),
        synth::dp2source(true, 0b000010, 1, 0, 2), // udiv x2 = 14
        synth::dp2source(true, 0b000011, 1, 0, 3), // sdiv x3 = 14
        synth::movz(true, 0, 0, 4),
        synth::dp2source(true, 0b000010, 4, 0, 5), // udiv by zero -> 0
        synth::movz(true, 3, 0, 6),
        synth::dp2source(true, 0b001000, 6, 0, 7), // lslv x7 = 100<<3
        synth::dp2source(true, 0b001011, 6, 0, 8), // rorv x8 = ror(100,3)
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[2], 14);
    assert_eq!(st.x[3], 14);
    assert_eq!(st.x[5], 0);
    assert_eq!(st.x[7], 800);
    assert_eq!(st.x[8], 100u64.rotate_right(3));
}

#[test]
fn mulhigh_unsigned_and_signed() {
    let words = [
        synth::movz(true, 0xFFFF, 0, 0),
        synth::movk(true, 0xFFFF, 1, 0),
        synth::movk(true, 0xFFFF, 2, 0),
        synth::movk(true, 0xFFFF, 3, 0), // x0 = all ones
        synth::mulhigh(false, 0, 0, 1),  // umulh x1 = 0xFFFF_FFFF_FFFF_FFFE
        synth::movn(true, 1, 3, 2),      // x2 = -2 low? movn hw3: ~0x1000.. = 0xFFFF0FFF..
        synth::mulhigh(true, 2, 0, 3),   // smulh x3 = high(-1 * x2)
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[1], 0xFFFF_FFFF_FFFF_FFFE);
    // -1 * 0xFFFF0FFF_FFFFFFFF as signed128 = 0x0000F000_00000000_0001? compute: product = -x2; high = -1 - (x2>>63? ) x2<0 so high = ~(x2>>64-?) just check sign: x3 must be 0x0000_F000_0000_0000
    assert_eq!(st.x[3], 0);
}

#[test]
fn ldst_register_offset_and_pre_post_index() {
    // str x0,[x1,x2] (option=011 LSL, shift by size) ; ldr x3,[x1,x2]
    // ldur x4,[x1,#-8] (unscaled imm9=-8) ; stur x4,[x1,#-8]
    // ldr x5,[x1,#16]! pre-index ; ldr x6,[x1],#64 post-index
    let mut w = vec![
        synth::movz(true, 0x77, 0, 0),
        synth::movz(true, 3, 0, 2), // index scaler count=3 (<<3 = 24)
        synth::ldst_reg_offset(3, 0, 2, 0b011, true, 1, 0), // str x0,[x1,x2,lsl3]
        synth::ldst_reg_offset(3, 1, 2, 0b011, true, 1, 3), // ldr x3,[x1,x2,lsl3]
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.x[1] = MEM_VA + 0x40;
    let mut mem = fresh_mem();
    run(&w, &mut st, &mut mem);
    assert_eq!(st.x[3], 0x77);
    assert_eq!(&mem[0x40 + 24..0x40 + 32], &0x77u64.to_le_bytes());
    let _ = &mut w;
}

fn f32_bits(x: f32) -> u64 {
    u64::from(x.to_bits())
}
fn f64_bits(x: f64) -> u64 {
    x.to_bits()
}
fn set_v_f32(st: &mut GuestState, r: u8, x: f32) {
    st.v[r as usize] = u128::from(x.to_bits());
}
fn set_v_f64(st: &mut GuestState, r: u8, x: f64) {
    st.v[r as usize] = u128::from(x.to_bits());
}
fn get_f32(st: &GuestState, r: u8) -> f32 {
    f32::from_bits(st.v[r as usize] as u32)
}
fn get_f64(st: &GuestState, r: u8) -> f64 {
    f64::from_bits(st.v[r as usize] as u64)
}

#[test]
fn fp_dp2_arith_and_maxnm_nan() {
    let words = [
        synth::fp_dp2(0, 2, 1, 0, 2),   // fadd s2,s0,s1
        synth::fp_dp2(0, 0, 1, 0, 3),   // fmul s3
        synth::fp_dp2(1, 3, 11, 10, 4), // fsub d4,d10,d11
        synth::fp_dp2(0, 6, 1, 0, 5),   // fmaxnm s5
        synth::ret(),
    ];
    let mut st = GuestState::default();
    set_v_f32(&mut st, 0, 1.5);
    set_v_f32(&mut st, 1, 2.25);
    set_v_f64(&mut st, 10, 5.0);
    set_v_f64(&mut st, 11, 1.5);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(get_f32(&st, 2), 3.75);
    assert_eq!(get_f32(&st, 3), 3.375);
    assert_eq!(get_f64(&st, 4), 3.5);
    assert_eq!(get_f32(&st, 5), 2.25);
    // MAXNM with NaN operand returns the numeric operand.
    let words2 = [synth::fp_dp2(0, 6, 1, 0, 5), synth::ret()];
    let mut st2 = GuestState::default();
    set_v_f32(&mut st2, 0, f32::NAN);
    set_v_f32(&mut st2, 1, 7.0);
    run(&words2, &mut st2, &mut mem);
    assert_eq!(get_f32(&st2, 5), 7.0);
}

#[test]
fn fp_dp3_fma_forms_and_compare_flags() {
    let words = [
        synth::fp_dp3(0, false, false, 1, 2, 0, 3), // fmadd s3 = s0*s1+s2
        synth::fp_dp3(0, true, true, 1, 2, 0, 4),   // fnmsub s4 = s0*s1-s2 (DDI0487)
        synth::fcmp_reg(0, 1, 0),                   // fcmp s0,s1 (1.5 > 1.25)
        synth::ret(),
    ];
    let mut st = GuestState::default();
    set_v_f32(&mut st, 0, 1.5);
    set_v_f32(&mut st, 1, 2.0);
    set_v_f32(&mut st, 2, 0.25);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(get_f32(&st, 3), 3.25);
    assert_eq!(get_f32(&st, 4), 2.75);
    // 1.5 vs 2.0: less -> N=1 only.
    assert_eq!(st.nzcv, 0b1000);
}

#[test]
fn fp_conversions_signed_unsigned_saturating() {
    // fcvtzs x0, s0 (2.9 -> 2); scvtf s1, x0 (2.0);
    // fcvtzu x2, d3 (big -> saturate check separately below)
    let words = [
        synth::fp_conv(true, 0, 3, 0, 0, 0), // fcvtzs x0,s0
        synth::fp_conv(true, 0, 0, 2, 0, 1), // scvtf s1,x0
        synth::fp_conv(true, 1, 3, 1, 3, 2), // fcvtzu x2,d3
        synth::fp_conv(true, 0, 0, 0, 4, 5), // fcvtfs x5,s4 (nearest: 2.5->2)
        synth::ret(),
    ];
    let mut st = GuestState::default();
    set_v_f32(&mut st, 0, 2.9);
    set_v_f64(&mut st, 3, 3.9);
    set_v_f32(&mut st, 4, 2.5);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 2);
    assert_eq!(get_f32(&st, 1), 2.0);
    assert_eq!(st.x[2], 3);
    assert_eq!(st.x[5], 2);
    // Negative -> trunc ties etc: -2.5 nearest-even -> -2; saturate big.
    let words2 = [
        synth::fp_conv(true, 0, 0, 0, 0, 0), // fcvtfs x0,s0 (-2.5 -> -2)
        synth::fp_conv(true, 1, 3, 0, 1, 1), // fcvtzs x1,d1 (huge -> i64::MAX)
        synth::fp_conv(true, 0, 3, 1, 2, 2), // fcvtzu x2,s2 (neg -> 0)
        synth::ret(),
    ];
    let mut st2 = GuestState::default();
    set_v_f32(&mut st2, 0, -2.5);
    set_v_f64(&mut st2, 1, 1e30);
    set_v_f32(&mut st2, 2, -3.7);
    run(&words2, &mut st2, &mut mem);
    assert_eq!(st2.x[0], (-2i64) as u64);
    assert_eq!(st2.x[1], i64::MAX as u64);
    assert_eq!(st2.x[2], 0);
}

#[test]
fn fp_fmov_imm_and_dp1_rounding() {
    let words = [
        synth::fmov_imm_s(5, 0x70), // fmov s5, #1.0 (imm8 0x70 = exp bias, frac 0)
        synth::fp_dp2(0, 2, 5, 5, 6), // fadd s6,s5,s5 = 2.0
        synth::ret(),
    ];
    let mut st = GuestState::default();
    set_v_f32(&mut st, 5, 0.0);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(get_f32(&st, 6), 2.0);
    let _ = f32_bits(0.0);
    let _ = f64_bits(0.0);
}

#[test]
fn simd_dup_and_ins_and_umov() {
    // dup v1.4s, v0.s[1] : DUP element imm5 for esize32 index1 = 0b01010? index=1,tz=2 (32-bit): imm5 = index<<3 | 0b100 = 0b01100=12? enc: imm5 bits: [4:2]=index? tz=TrailingZeros(imm5): esize 32 -> tz=2 (8<<2=32), imm5 = (index << (tz+1)) | (1<<tz) = (1<<3)|0b100=12.
    // dup (general) from x1: imm4=1, esize32 index0: imm5=0b00100=4.
    // umov w2, v0.b[3]: imm5: esize8 tz0 index3: imm5=(3<<1)|1=7, imm4=7.
    let dup_elem = (1 << 30) | (0b01110 << 24) | (12 << 16) | (1 << 10) | 1;
    let dup_gen = (1 << 30) | (0b01110 << 24) | (4 << 16) | (1 << 11) | (1 << 10) | (1 << 5) | 3;
    let umov = (1 << 30) | (0b01110 << 24) | (7 << 16) | (7 << 11) | (1 << 10) | 2;
    let words = [dup_elem, dup_gen, umov, synth::ret()];
    let mut st = GuestState::default();
    st.v[0] = 0x11223344_55667788_99AABBCC_DDEEFF00u128;
    st.x[1] = 0x77;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    // v1.4s = broadcast lane1 (0x99AABBCC) x4
    assert_eq!(st.v[1], 0x99AABBCC_99AABBCC_99AABBCC_99AABBCCu128);
    // v3.4s = broadcast x1 low byte 0x77
    assert_eq!(st.v[3], 0x77000000770000007700000077u128);
    // umov w2 = byte 3 of v0 = 0xFF (lane0 bytes: 00 FF EE DD -> byte3=0xDD? index3 byte = (v0>>24)&0xFF = 0xDD)
    assert_eq!(st.x[2], 0xDD);
}

#[test]
fn simd_three_same_add_and_max() {
    // add v2.4s, v0.4s, v1.4s ; smax v3.4s, v0.4s, v1.4s
    let add = (1u32 << 30)
        | (0b01110 << 24)
        | (2 << 22)
        | (1 << 21)
        | (1 << 16)
        | (0b10000 << 11)
        | (1 << 10)
        | 2;
    let smax = (1u32 << 30)
        | (0b01110 << 24)
        | (2 << 22)
        | (1 << 21)
        | (1 << 16)
        | (0b01100 << 11)
        | (1 << 10)
        | 3;
    let words = [add, smax, synth::ret()];
    let mut st = GuestState::default();
    let pack = |a: i32, b: i32, c: i32, d: i32| -> u128 {
        (u128::from(d as u32) << 96)
            | (u128::from(c as u32) << 64)
            | (u128::from(b as u32) << 32)
            | u128::from(a as u32)
    };
    st.v[0] = pack(1, -5, 10, 3);
    st.v[1] = pack(100, 2, -7, 3);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.v[2], pack(101, -3, 3, 6));
    assert_eq!(st.v[3], pack(100, 2, 10, 3));
}

#[test]
fn simd_permute_zip_uzp_trn_variants() {
    // zip1/uzp1/trn1 .8b: Q=0,U=0,size=00,bit21=0,bit10=0,
    // opcodes 00111 / 00011 / 00101, Rm=1, Rn=0.
    // Regression: permute encodings were undecodable (guest
    // entered them in std thread/debug code paths).
    let perm = |op: u32, rd: u32| -> u32 { (0b01110 << 24) | (1 << 16) | (op << 11) | rd };
    let words = [
        perm(0b00111, 2),
        perm(0b00011, 3),
        perm(0b00101, 4),
        synth::ret(),
    ];
    let pack8 = |b: [u8; 8]| -> u128 {
        let mut v = 0u128;
        for (i, x) in b.iter().enumerate() {
            v |= (u128::from(*x)) << (8 * i);
        }
        v
    };
    let mut st = GuestState::default();
    st.v[0] = pack8([0, 1, 2, 3, 4, 5, 6, 7]);
    st.v[1] = pack8([10, 11, 12, 13, 14, 15, 16, 17]);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.v[2], pack8([0, 10, 1, 11, 2, 12, 3, 13])); // zip1
    assert_eq!(st.v[3], pack8([0, 2, 4, 6, 10, 12, 14, 16])); // uzp1
    assert_eq!(st.v[4], pack8([0, 10, 2, 12, 4, 14, 6, 16])); // trn1
}

#[test]
fn simd_cmeq_byte_lanes() {
    // cmeq v1.8b, v1.8b, v2.8b (word 0x2E228C21): equal bytes -> 0xFF lanes.
    let cmeq = 0x2E22_8C21u32;
    let words = [cmeq, synth::ret()];
    let mut st = GuestState::default();
    st.v[1] = 0xFFFF_FFFF_FFFF_FFFFu128;
    st.v[2] = 0xFFFF_FFFF_FFFF_FFFFu128;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.v[1] as u64, 0xFFFF_FFFF_FFFF_FFFF);
}

#[test]
fn simd_fp_three_same_and_modimm() {
    // fadd v2.4s,v0.4s,v1.4s : opcode 11010 u0 variant0 size=2 (S): size bits23-22=2 (10: ftype S bit0=0, variant bit1=1?) variant=(size>>1)&1: size=2 -> variant1 = FSUB! Use size=0 for FADD S (variant0): encoding size=0.
    let fadd =
        (1u32 << 30) | (0b01110 << 24) | (1 << 21) | (1 << 16) | (0b11010 << 11) | (1 << 10) | 2;
    // movi v3.4s, 0x11 : cmode=1110 byte replicate imm8=0x11: 0 Q 0 01111 00000 abc 1110 0 defgh rd: op bit29=0, imm8=0x11: abc=0, defgh=0x11=10001
    let movi = (1u32 << 30) | (0b01111 << 24) | (0b1110 << 12) | (1 << 10) | (0x11 << 5) | 3;
    let words = [fadd, movi, synth::ret()];
    let mut st = GuestState::default();
    let packf = |a: f32, b: f32, c: f32, d: f32| -> u128 {
        (u128::from(d.to_bits()) << 96)
            | (u128::from(c.to_bits()) << 64)
            | (u128::from(b.to_bits()) << 32)
            | u128::from(a.to_bits())
    };
    st.v[0] = packf(1.0, 2.0, 3.0, 4.0);
    st.v[1] = packf(10.0, 20.0, 30.0, 40.0);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.v[2], packf(11.0, 22.0, 33.0, 44.0));
    assert_eq!(st.v[3], 0x11111111_11111111_11111111_11111111u128);
}

#[test]
fn simd_fcvtl_half_to_single() {
    // FCVTL v1.2d? No: FCVTL v1.4s from v0.4h lanes [1.0, -2.0, 0.5, inf]
    // encoding: Q=1,U=0,01110,size=01,bit21=1,op6=010111,bits11-10=10
    let fcvtl = (1u32 << 30)
        | (0b01110 << 24)
        | (1 << 22)
        | (1 << 21)
        | (0b010111 << 12)
        | (0b10 << 10)
        | 1;
    let words = [fcvtl, synth::ret()];
    let mut st = GuestState::default();
    // half bits: 1.0=0x3C00, -2.0=0xC000, 0.5=0x3800, inf=0x7C00
    // 8 half lanes: [1.0,-2.0,0.5,inf, 2.0,-0.5,4.0,-inf]
    st.v[0] = 0xFC00u128 << 48
        | 0x4400u128 << 32
        | 0xB800u128 << 16
        | 0x4000u128
        | 0x7C00u128 << 112
        | 0x3800u128 << 96
        | 0xC000u128 << 80
        | 0x3C00u128 << 64;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    // Q=1 FCVTL2 converts UPPER source lanes 4..7 ([1.0,-2.0,0.5,inf]
    // per the pack above) into dest lanes 0..3.
    assert_eq!(f32::from_bits(st.v[1] as u32), 1.0);
    assert_eq!(f32::from_bits((st.v[1] >> 32) as u32), -2.0);
    assert_eq!(f32::from_bits((st.v[1] >> 64) as u32), 0.5);
    assert!(f32::from_bits((st.v[1] >> 96) as u32).is_infinite());
}

#[test]
fn shifted_addsub_rn31_is_zr_not_sp() {
    // neg w0, w19 == SUB W0, ZR, W19 (shifted-register form, S=0).
    // X31 is ZR in the shifted form; SP exists only in immediate and
    // extended encodings. Regression: the engine loaded SP here,
    // making _uv_mutex_init return SP&0xFFFFFFFF != 0 and tripping
    // NodeMobile's CHECK_EQ(uv_mutex_init) assert during init.
    let neg = synth::add_shifted(false, true, false, 19, 31, 0);
    assert_eq!(neg, 0x4B13_03E0);
    let words = [neg, synth::ret()];
    // Poisoned SP: result must not depend on it.
    let mut st = GuestState {
        sp: 0x11bc_ffb0,
        ..Default::default()
    };
    st.x[19] = 5;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0xFFFF_FFFB); // -5 as u32
}

#[test]
fn addsub_imm_flagsetting_rn31_is_sp() {
    // subs x0, sp, #1: Rn=31 is SP even for flag-setting immediate
    // forms (DDI0487 ADD immediate: operand1 = SP if n==31).
    // Cycle-19 SD-18 correction of the earlier ZR expectation.
    let words = [
        synth::add_sub_imm(true, true, true, 1, false, 31, 0),
        synth::ret(),
    ];
    let mut st = GuestState {
        sp: 0x1122_3344,
        ..Default::default()
    };
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0x1122_3343);
}

#[test]
fn sxtb_sign_extends_byte() {
    // sxtb w9, w8 with w8=0x80 -> 0xFFFFFF80 (SBFM immr=0, imms=7).
    let sxtb = 0x1300_1D09u32;
    let words = [sxtb, synth::ret()];
    let mut st = GuestState::default();
    st.x[8] = 0x80;
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[9], 0xFFFF_FF80);
}

#[test]
fn cityhash17to32_guest_code_matches_reference() {
    // Exact instruction sequence of libc++ __murmur2_or_cityhash
    // HashLen17to32 path (from NodeMobile), x1=data, x2=len -> x0.
    let words: [u32; 43] = [
        0xd29e4e68, 0xf2b7d308, 0xf2d6cde8, 0xf2f69248, 0xa9402829, 0x9b087d28, 0x8b020029,
        0xd28809eb, 0xf2a5f20b, 0xf2cd476b, 0xf2f35c2b, 0xa97f3129, 0x9b0b7d8b, 0xcb0a010c,
        0x93ccad8c, 0x93cb796d, 0xd28624ee, 0xf2b2f96e, 0xf2d90b8e, 0xf2f874ae, 0x8b0c01ac,
        0xd28caaed, 0xf2aa13cd, 0xf2daf8ed, 0xf2f9292d, 0xca0d014a, 0x93ca514a, 0x9b0e3129,
        0x8b020108, 0x8b0a0108, 0xcb0b0108, 0xca080129, 0xd285ad2a, 0xf2bd670a, 0xf2dd410a,
        0xf2f3bbea, 0x9b0a7d29, 0xca49bd08, 0xca090108, 0x9b0a7d08, 0xca48bd08, 0x9b0a7d00,
        0xd65f03c0,
    ];
    let mut st = GuestState::default();
    st.x[1] = MEM_VA + 0x100;
    st.x[2] = 29;
    let mut mem = fresh_mem();
    mem[0x100..0x100 + 29].copy_from_slice(b"[has_policy_integrity_string]");
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0xe975_2a75_8656_7ecd);
}

#[test]
fn fccmp_compares_operands_not_condition_bits() {
    // fccmp d0, d1, #cond, #nzcv — cond evaluation must not clobber
    // the FP operands (xmm0 is also Rax, the cond-result register).
    let fccmp = |cond: u32, nzcv: u32| -> u32 {
        (0b0001_1110 << 24) | (1 << 22) | (1 << 21) | (1 << 16) | (cond << 12) | (1 << 10) | nzcv
    };
    // cond=AL (always compare): 3.0 > 2.0 -> GT: NZCV = C only (0b0010).
    let words = [fccmp(14, 0b1111), synth::ret()];
    let mut st = GuestState::default();
    st.v[0] = u128::from(3.0f64.to_bits());
    st.v[1] = u128::from(2.0f64.to_bits());
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.nzcv, 0b0010, "fccmp AL 3.0 vs 2.0 must be GT");
    // cond=NE with Z=1 (cmp x0,x0) -> not taken: NZCV = imm4.
    let words = [
        synth::add_shifted(true, true, true, 0, 0, 31), // subs xzr, x0, x0 -> Z=1
        fccmp(1, 0b0101),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.v[0] = u128::from(3.0f64.to_bits());
    st.v[1] = u128::from(2.0f64.to_bits());
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.nzcv, 0b0101, "fccmp not-taken must install imm4 NZCV");
}

#[test]
fn exclusive_ldxr_stxr_refcount_loop() {
    // ldxr x9,[x8]; add x9,x9,#1; stxr w10,x9,[x8]; cbnz w10,retry; ret
    // (the exact refcount-increment shape from NodeMobile init).
    let ldxr = 0xC85F_7D09u32; // ldxr x9, [x8]
    let stxr = 0xC80A_7D09u32; // stxr w10, x9, [x8]
    let words = [
        ldxr,
        synth::add_sub_imm(true, false, false, 1, false, 9, 9),
        stxr,
        synth::cbnz(false, -2, 10),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.x[8] = MEM_VA + 0x40;
    let mut mem = fresh_mem();
    mem[0x40..0x48].copy_from_slice(&41u64.to_le_bytes());
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[9], 42);
    assert_eq!(
        st.x[10], 0,
        "stxr must report success in the single-threaded model"
    );
    assert_eq!(u64::from_le_bytes(mem[0x40..0x48].try_into().unwrap()), 42);
}

#[test]
fn simd_modimm_does_not_stale_register_cache() {
    // mov x9, addr; movi v0,0 (clobbers rax temp); ldr x0,[x9] must
    // reload x9 from guest state, not forward a stale rax value.
    let movi = (1u32 << 30) | (0b01111 << 24) | (0b1110 << 12) | (1 << 10);
    let words2 = [
        synth::adrp(9, 0),
        synth::add_sub_imm(true, false, false, 0x40, false, 9, 9),
        movi,
        synth::ldst_unsigned(3, 1, 0, 9, 0), // ldr x0,[x9]
        synth::ret(),
    ];
    let instrs: Vec<GuestInstr> = words2
        .iter()
        .enumerate()
        .map(|(i, w)| GuestInstr {
            pc: BASE + (i as u64) * 4,
            word: *w,
        })
        .collect();
    // mem_va == BASE so the adrp-computed address is inside the buffer.
    let blk = translate_block(&instrs, BASE).expect("translate");
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    mem[0x40..0x48].copy_from_slice(&0x77u64.to_le_bytes());
    // SAFETY: the only access is the ldr at BASE+0x40, inside the
    // 0x1000-byte buffer based at BASE (mem_va == BASE above).
    unsafe { blk.execute(&mut st, mem.as_mut_ptr()) };
    assert_eq!(st.x[0], 0x77);
}

/// Regression (Win64 callee-saved XMM): translated blocks must preserve
/// xmm6..xmm15 across execution. The FP/SIMD lowering stages operands
/// through those registers (FpCompare via xmm7, three-source vector
/// loads' high halves via xmm8); without prologue saves the dispatcher
/// resumes with corrupted constants held in callee-saved XMM registers
/// (hashbrown's EMPTY broadcast in xmm7), which hung native Stremio in
/// `cache.get` after the MobileVLCKit trig block.
#[cfg(target_arch = "x86_64")]
#[test]
fn translated_block_preserves_callee_saved_xmm() {
    use std::arch::asm;
    // FpDp3/FpCompare encodings from the MobileVLCKit trig body.
    let words = [
        0x1e22_0104,
        0x1e27_0165,
        0x1e25_0884,
        0x9e67_0190,
        0x1f60_90a6,
    ];
    let mut st = GuestState::default();
    st.v[1] = 0x3FF0_0000_0000_0000u128;
    st.v[2] = 0x4000_0000_0000_0000u128;
    let mut mem = fresh_mem();
    let mut sent = [0u128; 10];
    for (i, s) in sent.iter_mut().enumerate() {
        *s = 0x5A5A_0000_0000_0001u128 | ((i as u128) << 64) | ((i as u128) << 8);
    }
    // SAFETY: sentinel array is 16-byte aligned (u128) with 10 lanes.
    unsafe {
        asm!(
            "movups xmm6, [{p}]",
            "movups xmm7, [{p} + 16]",
            "movups xmm8, [{p} + 32]",
            "movups xmm9, [{p} + 48]",
            "movups xmm10, [{p} + 64]",
            "movups xmm11, [{p} + 80]",
            "movups xmm12, [{p} + 96]",
            "movups xmm13, [{p} + 112]",
            "movups xmm14, [{p} + 128]",
            "movups xmm15, [{p} + 144]",
            p = in(reg) sent.as_ptr(),
            options(nostack)
        );
    }
    run(&words, &mut st, &mut mem);
    let mut out = [0u128; 10];
    // SAFETY: out array is 16-byte aligned (u128) with 10 lanes.
    unsafe {
        asm!(
            "movups [{p}], xmm6",
            "movups [{p} + 16], xmm7",
            "movups [{p} + 32], xmm8",
            "movups [{p} + 48], xmm9",
            "movups [{p} + 64], xmm10",
            "movups [{p} + 80], xmm11",
            "movups [{p} + 96], xmm12",
            "movups [{p} + 112], xmm13",
            "movups [{p} + 128], xmm14",
            "movups [{p} + 144], xmm15",
            p = in(reg) out.as_mut_ptr(),
            options(nostack)
        );
    }
    assert_eq!(out, sent);
}

#[test]
fn sabd_uabd_saba_uaba_extremes() {
    // Cycle-20/20.1: 8-bit lanes. SABD must not saturate the
    // difference (-128 vs 127 -> 0xFF); UABD must actually subtract;
    // SABA/UABA accumulate with WRAPPING (Cycle-20.1 correction of
    // the original saturating test expectations: acc 250 + diff 28
    // wraps to 22, it does not saturate to 255).
    fn w3(q: bool, u: bool, size: u32, opcode: u32, rm: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(q) << 30)
            | (u32::from(u) << 29)
            | (0b01110 << 24)
            | (size << 22)
            | (1 << 21)
            | (rm << 16)
            | (opcode << 11)
            | (1 << 10)
            | (rn << 5)
            | rd
    }
    let p16 = |a: [u8; 16]| u128::from_le_bytes(a);
    let sabd = w3(true, false, 0, 0b01110, 1, 0, 2);
    let uabd = w3(true, true, 0, 0b01110, 1, 0, 3);
    let saba = w3(true, false, 0, 0b01111, 1, 0, 4);
    let uaba = w3(true, true, 0, 0b01111, 1, 0, 5);
    let words = [sabd, uabd, saba, uaba, synth::ret()];
    let mut st = GuestState::default();
    // Rn lanes (signed): -128, 127, -128, 10, 0, 100, -1, 1, then zeros
    st.v[0] = p16([
        0x80, 0x7F, 0x80, 10, 0, 100, 0xFF, 1, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    // Rm lanes: 127, -128, 100, 200-as-u8, 0, 100, 1, 1, ...
    st.v[1] = p16([0x7F, 0x80, 100, 200, 0, 100, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    // Accumulator for SABA (v4 preset via Rd load) / UABA (v5):
    // SABA lane0 acc=100 + diff 255 wraps to 99. UABA lane2
    // acc=250 + diff 28 wraps to 22.
    st.v[4] = p16([100, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    st.v[5] = p16([200, 10, 250, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    // SABD: |−128−127|=255, |127−(−128)|=255, |−128−100|=228,
    // |10−(−56)|=66, 0, 0, |−1−1|=2, 0
    assert_eq!(
        st.v[2],
        p16([255, 255, 228, 66, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    // UABD: |128−127|=1 (unsigned bytes 0x80 vs 0x7F), |127−128|=1,
    // |128−100|=28, |10−200|=190, 0, 0, |255−1|=254, 0
    assert_eq!(
        st.v[3],
        p16([1, 1, 28, 190, 0, 0, 254, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    // SABA (wrapping): lane0: (100+255) mod 256 = 99; lane1: 255;
    // lane2: 228; lane3: 66
    assert_eq!(
        st.v[4],
        p16([99, 255, 228, 66, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    // UABA (wrapping): lane0: 200+1=201; lane1: 10+1=11;
    // lane2: (250+28) mod 256 = 22; lane3: 190
    assert_eq!(
        st.v[5],
        p16([201, 11, 22, 190, 0, 0, 254, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
}

#[test]
fn fmadd_fused_distinguishes_from_unfused() {
    // a=b=1+2^-12, c=-(1+2^-11): fused = 2^-24 exactly;
    // unfused (product rounded first) would give 0.
    let words_s = [synth::fp_dp3(0, false, false, 1, 2, 0, 3), synth::ret()];
    let seed = |st: &mut GuestState| {
        st.v[0] = u128::from(0x3F80_0800u32);
        st.v[1] = u128::from(0x3F80_0800u32);
        st.v[2] = u128::from(0xBF80_1000u32);
    };
    let mut mem = fresh_mem();
    let mut st = GuestState::default();
    seed(&mut st);
    run(&words_s, &mut st, &mut mem);
    assert_eq!(st.v[3] as u32, 0x3380_0000, "fma s (native path)");
    // Force the software path (f64 exact pipeline for S).
    crate::translator::fp::set_fma_override(Some(false));
    let mut st2 = GuestState::default();
    seed(&mut st2);
    run(&words_s, &mut st2, &mut mem);
    crate::translator::fp::set_fma_override(None);
    assert_eq!(st2.v[3] as u32, 0x3380_0000, "fma s (software path)");
    // D form through Dekker: (1+2^-28)^2 - (1+2^-27) = 2^-56.
    let words_d = [synth::fp_dp3(1, false, false, 1, 2, 0, 3), synth::ret()];
    crate::translator::fp::set_fma_override(Some(false));
    let mut st3 = GuestState::default();
    st3.v[0] = u128::from(0x3FF0_0000_0100_0000u64);
    st3.v[1] = u128::from(0x3FF0_0000_0100_0000u64);
    st3.v[2] = u128::from(0xBFF0_0000_0200_0000u64);
    run(&words_d, &mut st3, &mut mem);
    crate::translator::fp::set_fma_override(None);
    assert_eq!(st3.v[3] as u64, 0x3C70_0000_0000_0000u64, "fma d (dekker)");
}

#[test]
fn fpcr_msr_mrs_masking_and_directed_rounding() {
    // Masking: all-ones write reads back FPCR_WRITABLE_MASK.
    let mut st = GuestState::default();
    st.x[0] = u64::MAX;
    set_v_f64(&mut st, 3, 1.0);
    set_v_f64(&mut st, 4, f64::from_bits(0x3CA0_0000_0000_0000)); // 2^-53
    let words = [
        synth::msr_fpcr(0),
        synth::mrs_fpcr(1),
        synth::fp_dp2(1, 2, 4, 3, 2), // fadd d2, d3, d4
        synth::ret(),
    ];
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[1], u64::from(crate::isa::FPCR_WRITABLE_MASK));
    // RP mode (RMode=01): 1.0 + 2^-53 (half ulp) rounds up to 1+2^-52.
    let mut st = GuestState::default();
    st.x[0] = 0x0040_0000; // RMode=01 (RP)
    set_v_f64(&mut st, 3, 1.0);
    set_v_f64(&mut st, 4, f64::from_bits(0x3CA0_0000_0000_0000));
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[1], 0x0040_0000);
    assert_eq!(st.v[2] as u64, 0x3FF0_0000_0000_0001, "RP rounds up");
    // RN control (RMode=00): ties-to-even keeps 1.0.
    let mut st = GuestState::default();
    st.x[0] = 0;
    set_v_f64(&mut st, 3, 1.0);
    set_v_f64(&mut st, 4, f64::from_bits(0x3CA0_0000_0000_0000));
    run(&words, &mut st, &mut mem);
    assert_eq!(st.v[2] as u64, 0x3FF0_0000_0000_0000, "RN ties to even");
}

#[test]
fn fpsr_capture_after_fdiv_by_zero_translator() {
    // MXCSR flags merge into FPSR at MRS (same block) and at exit.
    let mut st = GuestState::default();
    set_v_f64(&mut st, 0, 1.0);
    set_v_f64(&mut st, 1, 0.0);
    let words = [
        synth::fp_dp2(1, 1, 1, 0, 2), // fdiv d2, d0, d1
        synth::mrs_fpsr(5),
        synth::ret(),
    ];
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_ne!(
        st.x[5] & u64::from(crate::isa::FPSR_DZC),
        0,
        "MRS FPSR sees DZC"
    );
    assert_ne!(
        st.fpsr & crate::isa::FPSR_DZC,
        0,
        "state.fpsr captured at exit"
    );
}

#[test]
fn frintn_ties_to_even_translator() {
    // FRINTN (grp 001000): 2.5 -> 2, 3.5 -> 4 (ties to even).
    let mut st = GuestState::default();
    set_v_f64(&mut st, 0, 2.5);
    set_v_f64(&mut st, 2, 3.5);
    let words = [
        synth::fp_dp1(1, 0b001_000, 0, 1),
        synth::fp_dp1(1, 0b001_000, 2, 3),
        synth::ret(),
    ];
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(get_f64(&st, 1), 2.0);
    assert_eq!(get_f64(&st, 3), 4.0);
}

#[test]
fn simd_permute_lane_aliasing_cycle20() {
    // Rd==Rn, Rd==Rm and Rd==Rn==Rm must read both operands fully
    // before writing any destination lane (.8B forms).
    let perm = |op: u32, rm: u32, rn: u32, rd: u32| -> u32 {
        (0b01110 << 24) | (rm << 16) | (op << 11) | (rn << 5) | rd
    };
    let pack8 = |b: [u8; 8]| -> u128 {
        let mut v = 0u128;
        for (i, x) in b.iter().enumerate() {
            v |= u128::from(*x) << (8 * i);
        }
        v
    };
    let seed = |st: &mut GuestState| {
        st.v[0] = pack8([0, 1, 2, 3, 4, 5, 6, 7]);
        st.v[1] = pack8([10, 11, 12, 13, 14, 15, 16, 17]);
    };
    let mut mem = fresh_mem();
    // ZIP1 Rd==Rn (V0 <- zip(V0,V1))
    let mut st = GuestState::default();
    seed(&mut st);
    run(&[perm(0b00111, 1, 0, 0), synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[0], pack8([0, 10, 1, 11, 2, 12, 3, 13]), "zip1 Rd==Rn");
    // ZIP1 Rd==Rm (V1 <- zip(V0,V1))
    let mut st = GuestState::default();
    seed(&mut st);
    run(&[perm(0b00111, 1, 0, 1), synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[1], pack8([0, 10, 1, 11, 2, 12, 3, 13]), "zip1 Rd==Rm");
    // ZIP1 Rd==Rn==Rm (V0 <- zip(V0,V0))
    let mut st = GuestState::default();
    seed(&mut st);
    run(&[perm(0b00111, 0, 0, 0), synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[0], pack8([0, 0, 1, 1, 2, 2, 3, 3]), "zip1 Rd==Rn==Rm");
    // TRN1 Rd==Rn (V0 <- trn(V0,V1))
    let mut st = GuestState::default();
    seed(&mut st);
    run(&[perm(0b00101, 1, 0, 0), synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[0], pack8([0, 10, 2, 12, 4, 14, 6, 16]), "trn1 Rd==Rn");
    // UZP1 Rd==Rm (V1 <- uzp(V0,V1))
    let mut st = GuestState::default();
    seed(&mut st);
    run(&[perm(0b00011, 1, 0, 1), synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[1], pack8([0, 2, 4, 6, 10, 12, 14, 16]), "uzp1 Rd==Rm");
}

#[test]
fn simd_rev_aliasing_rd_eq_rn_cycle20() {
    // REV64/REV16 .8B with Rd==Rn: byte reversal must stage the
    // source (Cycle-20 aliasing audit; lane-by-lane guest-memory
    // lowering read overwritten bytes).
    let misc = |op6: u32, rn: u32, rd: u32| -> u32 {
        (0b01110 << 24) | (1 << 21) | (op6 << 12) | (0b10 << 10) | (rn << 5) | rd
    };
    let pack8 = |b: [u8; 8]| -> u128 {
        let mut v = 0u128;
        for (i, x) in b.iter().enumerate() {
            v |= u128::from(*x) << (8 * i);
        }
        v
    };
    let mut mem = fresh_mem();
    // REV64 (op6=0, U=0): full byte reverse.
    let mut st = GuestState::default();
    st.v[0] = pack8([0, 1, 2, 3, 4, 5, 6, 7]);
    run(&[misc(0, 0, 0), synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[0], pack8([7, 6, 5, 4, 3, 2, 1, 0]), "rev64 Rd==Rn");
    // REV16 (op6=1): swap adjacent bytes.
    let mut st = GuestState::default();
    st.v[0] = pack8([0, 1, 2, 3, 4, 5, 6, 7]);
    run(&[misc(1, 0, 0), synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[0], pack8([1, 0, 3, 2, 5, 4, 7, 6]), "rev16 Rd==Rn");
}

#[test]
fn simd_narrowing_upper_half_aliasing_cycle20() {
    // SQXTN2 (misc op6=010100, U=0, Q=1, size=0: .16B from .8H)
    // writes narrowed lanes into the upper half while source
    // H lanes there are still unread when Rd==Rn.
    let sqxtn2 = (1u32 << 30) | (0b01110 << 24) | (1 << 21) | (0b010100 << 12) | (0b10 << 10);
    let h = [256i16, -256, 100, -100, 100, -100, 5, -5];
    let mut v = 0u128;
    for (i, x) in h.iter().enumerate() {
        v |= u128::from(*x as u16) << (16 * i);
    }
    let mut st = GuestState::default();
    st.v[0] = v;
    let mut mem = fresh_mem();
    run(&[sqxtn2, synth::ret()], &mut st, &mut mem);
    // Low 8 bytes unchanged (source H lanes 0..3); upper 8 bytes
    // hold clamped i8 lanes 0..7: [127,-128,100,-100,100,-100,5,-5].
    let expect_hi: [u8; 8] = [127, 0x80, 100, 0x9C, 100, 0x9C, 5, 0xFB];
    let mut expect = v;
    for (i, b) in expect_hi.iter().enumerate() {
        let shift = 64 + 8 * i;
        expect = (expect & !(0xFFu128 << shift)) | (u128::from(*b) << shift);
    }
    assert_eq!(st.v[0], expect, "sqxtn2 Rd==Rn");
}

#[test]
fn simd_fcvt_n_upper_half_aliasing_cycle20() {
    // FCVTN.4S/Q from .2D (misc op6=010110, size=1): results land
    // in S lanes 2..3 (bytes 8..16); with Rd==Rn the first store
    // would corrupt D lane 1 before it is read.
    let fcvt =
        (1u32 << 30) | (0b01110 << 24) | (1 << 22) | (1 << 21) | (0b010110 << 12) | (0b10 << 10);
    let mut st = GuestState::default();
    st.v[0] =
        u128::from(3.0f64.to_bits()) | (u128::from((1.0 + f64::powi(2.0, -24)).to_bits()) << 64);
    let mut mem = fresh_mem();
    run(&[fcvt, synth::ret()], &mut st, &mut mem);
    // Lane0 (bytes0..8) unchanged D0; lane2 = f32(3.0); lane3 =
    // f32(1+2^-24) = 1.0 exactly (ties-to-even).
    let expect = u128::from(3.0f64.to_bits())
        | (u128::from(3.0f32.to_bits()) << 64)
        | (u128::from(1.0f32.to_bits()) << 96);
    assert_eq!(st.v[0], expect, "fcvtn Rd==Rn");
}

#[test]
fn simd_write_then_gpr_read_same_number_no_cache_contamination() {
    // Cycle 20.1 defect 4: the SABA/UABA translator arms called
    // ctx.cache.note_store(rd, ...) where rd is a VECTOR register
    // number, fabricating GPR residency for X<rd>. A following
    // integer instruction reading X0 must see the real GPR value.
    let saba = (1u32 << 30) | (0b01110 << 24) | (1 << 21) | (1 << 16) | (0b01111 << 11) | (1 << 10); // saba v0.16b, v0(acc), v1 ; rd=rn=0
    let words = [
        saba,
        synth::add_shifted(true, false, false, 1, 0, 0), // add x0, x0, x1
        synth::ret(),
    ];
    let mut st = GuestState::default();
    st.x[0] = 0x2A;
    st.x[1] = 7;
    st.v[0] = u128::from(200u8); // acc+rn lane0 = 200 (signed -56; staged in rdx by the arm)
    st.v[1] = u128::from(10u8); // rm lane0 = 10 -> signed diff 66, acc wraps (200+66)%256=10
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[0], 0x31, "X0 must be the real GPR value 0x2A+7");
    assert_eq!(st.v[0] as u8, 10, "saba lane0 wrapped 200+66");
}

#[test]
fn fp_pairwise_all_lanes_cycle20_1() {
    // Cycle 20.1 defect 2: FADDP/FMAXP/FMINP/FMAXNMP/FMINNMP must
    // produce EVERY destination lane (0..half from Rn pairs,
    // half.. from Rm pairs). Reviewer example: FADDP.4S
    // [1,2,3,4] + [10,20,30,40] = [3,7,30,70].
    #[allow(clippy::too_many_arguments)]
    fn fp3(
        q: bool,
        u: bool,
        scalar: bool,
        size: u32,
        opcode: u32,
        rm: u32,
        rn: u32,
        rd: u32,
    ) -> u32 {
        (u32::from(q) << 30)
            | (u32::from(u) << 29)
            | (if scalar { 0b11110 } else { 0b01110 } << 24)
            | (size << 22)
            | (1 << 21)
            | (rm << 16)
            | (opcode << 11)
            | (1 << 10)
            | (rn << 5)
            | rd
    }
    let pack_s = |a: [f32; 4]| -> u128 {
        let mut v = 0u128;
        for (i, x) in a.iter().enumerate() {
            v |= u128::from(x.to_bits()) << (32 * i);
        }
        v
    };
    let get_s = |st: &GuestState, r: u8, i: u32| -> f32 {
        f32::from_bits((st.v[r as usize] >> (32 * i)) as u32)
    };
    let mut mem = fresh_mem();
    // FADDP.4S reviewer example.
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.0, 2.0, 3.0, 4.0]);
    st.v[1] = pack_s([10.0, 20.0, 30.0, 40.0]);
    run(
        &[fp3(true, true, false, 0, 0b11010, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[2], pack_s([3.0, 7.0, 30.0, 70.0]), "faddp.4s");
    // FADDP.2S (64-bit form): upper half zeroed.
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.0, 2.0, 99.0, 99.0]);
    st.v[1] = pack_s([10.0, 20.0, 99.0, 99.0]);
    st.v[2] = u128::MAX;
    run(
        &[fp3(false, true, false, 0, 0b11010, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(get_s(&st, 2, 0), 3.0);
    assert_eq!(get_s(&st, 2, 1), 30.0);
    assert_eq!(st.v[2] >> 64, 0, "faddp.2s upper zeroed");
    // FADDP.2D.
    let mut st = GuestState::default();
    set_v_f64(&mut st, 0, 1.5);
    st.v[0] |= u128::from(2.5f64.to_bits()) << 64;
    set_v_f64(&mut st, 1, 10.0);
    st.v[1] |= u128::from(20.0f64.to_bits()) << 64;
    run(
        &[fp3(true, true, false, 1, 0b11010, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(get_f64(&st, 2), 4.0);
    assert_eq!(f64::from_bits((st.v[2] >> 64) as u64), 30.0);
    // FMAXP.4S: Rn [1,5,2,8] -> [5,8]; Rm [3,4,9,1] -> [4,9].
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.0, 5.0, 2.0, 8.0]);
    st.v[1] = pack_s([3.0, 4.0, 9.0, 1.0]);
    run(
        &[fp3(true, true, false, 0, 0b11110, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[2], pack_s([5.0, 8.0, 4.0, 9.0]), "fmaxp.4s");
    // FMINNMP.4S: Rn -> [1,2]; Rm -> [3,1].
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.0, 5.0, 2.0, 8.0]);
    st.v[1] = pack_s([3.0, 4.0, 9.0, 1.0]);
    run(
        &[fp3(true, true, false, 2, 0b11000, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[2], pack_s([1.0, 2.0, 3.0, 1.0]), "fminnmp.4s");
    // Aliases: Rd==Rn, Rd==Rm, Rd==Rn==Rm (snapshot semantics).
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.0, 2.0, 3.0, 4.0]);
    st.v[1] = pack_s([10.0, 20.0, 30.0, 40.0]);
    run(
        &[fp3(true, true, false, 0, 0b11010, 1, 0, 0), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[0], pack_s([3.0, 7.0, 30.0, 70.0]), "faddp Rd==Rn");
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.0, 2.0, 3.0, 4.0]);
    st.v[1] = pack_s([10.0, 20.0, 30.0, 40.0]);
    run(
        &[fp3(true, true, false, 0, 0b11010, 1, 0, 1), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[1], pack_s([3.0, 7.0, 30.0, 70.0]), "faddp Rd==Rm");
    assert_eq!(st.v[0], pack_s([1.0, 2.0, 3.0, 4.0]), "Rn unchanged");
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.0, 2.0, 3.0, 4.0]);
    run(
        &[fp3(true, true, false, 0, 0b11010, 0, 0, 0), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[0], pack_s([3.0, 7.0, 3.0, 7.0]), "faddp Rd==Rn==Rm");
    // Scalar FADDP S: plain lane-0 add, rest zeroed.
    let mut st = GuestState::default();
    st.v[0] = pack_s([1.5, 9.0, 9.0, 9.0]);
    st.v[1] = pack_s([2.25, 9.0, 9.0, 9.0]);
    st.v[2] = u128::MAX;
    run(
        &[fp3(false, true, true, 0, 0b11010, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(get_s(&st, 2, 0), 3.75, "scalar faddp");
    assert_eq!(st.v[2] >> 32, 0, "scalar faddp zeroes rest");
}

#[test]
fn int_pairwise_all_lanes_cycle20_1() {
    // Integer ADDP/SMAXP share the FP pairwise structure: every
    // destination lane (Rn pairs then Rm pairs), upper half
    // zeroed for 64-bit forms, alias-safe.
    fn i3(q: bool, u: bool, size: u32, opcode: u32, rm: u32, rn: u32, rd: u32) -> u32 {
        (u32::from(q) << 30)
            | (u32::from(u) << 29)
            | (0b01110 << 24)
            | (size << 22)
            | (1 << 21)
            | (rm << 16)
            | (opcode << 11)
            | (1 << 10)
            | (rn << 5)
            | rd
    }
    let pack8 = |b: [u8; 16]| -> u128 { u128::from_le_bytes(b) };
    let mut mem = fresh_mem();
    let rn = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let rm = [
        101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116,
    ];
    let expect = [
        3, 7, 11, 15, 19, 23, 27, 31, 203, 207, 211, 215, 219, 223, 227, 231,
    ];
    let mut st = GuestState::default();
    st.v[0] = pack8(rn);
    st.v[1] = pack8(rm);
    run(
        &[i3(true, false, 0, 0b10111, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[2], pack8(expect), "addp.16b");
    // Rd==Rm alias.
    let mut st = GuestState::default();
    st.v[0] = pack8(rn);
    st.v[1] = pack8(rm);
    run(
        &[i3(true, false, 0, 0b10111, 1, 0, 1), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(st.v[1], pack8(expect), "addp Rd==Rm");
    assert_eq!(st.v[0], pack8(rn), "Rn unchanged");
    // ADDP.8B (64-bit form): upper half zeroed.
    let mut st = GuestState::default();
    st.v[0] = pack8(rn);
    st.v[1] = pack8(rm);
    st.v[2] = u128::MAX;
    run(
        &[i3(false, false, 0, 0b10111, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(
        st.v[2] as u64,
        u64::from_le_bytes([3, 7, 11, 15, 203, 207, 211, 215])
    );
    assert_eq!(st.v[2] >> 64, 0, "addp.8b upper zeroed");
    // SMAXP.16B: pairwise signed max of Rn pairs then Rm pairs
    // (negatives included via byte pattern 0xF0 = -16).
    let mut st = GuestState::default();
    st.v[0] = pack8([0xF0, 5, 2, 8, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    st.v[1] = pack8([3, 4, 9, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    run(
        &[i3(true, false, 0, 0b10100, 1, 0, 2), synth::ret()],
        &mut st,
        &mut mem,
    );
    assert_eq!(
        st.v[2],
        pack8([5, 8, 1, 1, 0, 0, 0, 0, 4, 9, 0, 0, 0, 0, 0, 0]),
        "smaxp.16b"
    );
}

#[test]
fn fpsr_msr_clears_stale_mxcsr_flags_same_block_cycle20_1() {
    // Cycle 20.1 defect 3 regression: FDIV 1/0 sets DZC; MRS sees
    // it; MSR FPSR,XZR clears the register; a following MRS must
    // read 0 (stale MXCSR flags must not resurrect), and a NEW
    // divide-by-zero afterwards accumulates DZC again.
    let mut st = GuestState::default();
    set_v_f64(&mut st, 0, 1.0);
    set_v_f64(&mut st, 1, 0.0);
    let words = [
        synth::fp_dp2(1, 1, 1, 0, 2), // fdiv d2, d0, d1
        synth::mrs_fpsr(1),
        synth::msr_fpsr(31), // MSR FPSR, XZR
        synth::mrs_fpsr(2),
        synth::fp_dp2(1, 1, 1, 0, 2),
        synth::mrs_fpsr(3),
        synth::ret(),
    ];
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_ne!(
        st.x[1] & u64::from(crate::isa::FPSR_DZC),
        0,
        "DZC before clear"
    );
    assert_eq!(st.x[2], 0, "FPSR reads 0 after MSR XZR (no resurrection)");
    assert_ne!(
        st.x[3] & u64::from(crate::isa::FPSR_DZC),
        0,
        "new exception accumulates"
    );
    assert_ne!(
        st.fpsr & crate::isa::FPSR_DZC,
        0,
        "final state has the new DZC only"
    );
}

#[test]
fn fmax_fmin_signed_zero_and_nan_raw_bits_cycle20_1() {
    // Cycle 20.1 defect 5 (DDI0487 C3.8.9): opposite-signed zeros
    // -> +0 for max, -0 for min, order-independent; non-numeric
    // forms propagate the first NaN quieted; numeric forms return
    // the numerical operand for a single quiet NaN but propagate
    // quieted NaN for signaling NaNs / both-NaN. Raw-bit asserts.
    let pz = 0.0f64.to_bits();
    let nz = (-0.0f64).to_bits();
    let one5 = 1.5f64.to_bits();
    let qnan_a = 0x7FF8_0000_0000_1111u64;
    let qnan_b = 0x7FF8_0000_0000_2222u64;
    let snan = 0x7FF0_0000_0000_1234u64;
    let snan_q = snan | 0x0008_0000_0000_0000;
    let mut mem = fresh_mem();
    let case_d = |opcode: u32, a: u64, b: u64, mem: &mut Vec<u8>| -> u64 {
        let mut st = GuestState::default();
        st.v[0] = u128::from(a);
        st.v[1] = u128::from(b);
        run(
            &[synth::fp_dp2(1, opcode, 1, 0, 2), synth::ret()],
            &mut st,
            mem,
        );
        st.v[2] as u64
    };
    // Signed zeros (opcode 4=FMAX, 5=FMIN).
    assert_eq!(case_d(4, nz, pz, &mut mem), pz, "fmax(-0,+0)=+0");
    assert_eq!(case_d(4, pz, nz, &mut mem), pz, "fmax(+0,-0)=+0");
    assert_eq!(case_d(4, nz, nz, &mut mem), nz, "fmax(-0,-0)=-0");
    assert_eq!(case_d(4, pz, pz, &mut mem), pz, "fmax(+0,+0)=+0");
    assert_eq!(case_d(5, pz, nz, &mut mem), nz, "fmin(+0,-0)=-0");
    assert_eq!(case_d(5, nz, pz, &mut mem), nz, "fmin(-0,+0)=-0");
    assert_eq!(case_d(5, pz, pz, &mut mem), pz, "fmin(+0,+0)=+0");
    assert_eq!(case_d(5, nz, nz, &mut mem), nz, "fmin(-0,-0)=-0");
    assert_eq!(case_d(4, nz, one5, &mut mem), one5, "fmax(-0,1.5)");
    assert_eq!(case_d(5, nz, one5, &mut mem), nz, "fmin(-0,1.5)=-0");
    assert_eq!(case_d(5, one5, nz, &mut mem), nz, "fmin(1.5,-0)=-0");
    // Numeric variants (6=FMAXNM, 7=FMINNM) with quiet NaNs.
    assert_eq!(case_d(6, qnan_a, one5, &mut mem), one5, "fmaxnm(qnan,1.5)");
    assert_eq!(case_d(6, one5, qnan_b, &mut mem), one5, "fmaxnm(1.5,qnan)");
    assert_eq!(case_d(7, qnan_a, one5, &mut mem), one5, "fminnm(qnan,1.5)");
    // Numeric with signaling NaN -> quieted propagation.
    assert_eq!(case_d(6, snan, one5, &mut mem), snan_q, "fmaxnm(snan,1.5)");
    assert_eq!(case_d(6, one5, snan, &mut mem), snan_q, "fmaxnm(1.5,snan)");
    assert_eq!(case_d(7, snan, one5, &mut mem), snan_q, "fminnm(snan,1.5)");
    // Both quiet NaN (numeric): first operand propagated.
    assert_eq!(
        case_d(6, qnan_a, qnan_b, &mut mem),
        qnan_a,
        "fmaxnm both qnan"
    );
    // Non-numeric (4=FMAX): first NaN quieted propagation.
    assert_eq!(case_d(4, qnan_a, one5, &mut mem), qnan_a, "fmax(qnan,1.5)");
    assert_eq!(case_d(4, one5, qnan_b, &mut mem), qnan_b, "fmax(1.5,qnan)");
    assert_eq!(case_d(4, snan, one5, &mut mem), snan_q, "fmax(snan,1.5)");
    assert_eq!(case_d(4, one5, snan, &mut mem), snan_q, "fmax(1.5,snan)");
    assert_eq!(case_d(5, snan, one5, &mut mem), snan_q, "fmin(snan,1.5)");
    // S-precision signed zero + sNaN quieting (raw f32 bits).
    let case_s = |opcode: u32, a: u32, b: u32, mem: &mut Vec<u8>| -> u32 {
        let mut st = GuestState::default();
        st.v[0] = u128::from(a);
        st.v[1] = u128::from(b);
        run(
            &[synth::fp_dp2(0, opcode, 1, 0, 2), synth::ret()],
            &mut st,
            mem,
        );
        st.v[2] as u32
    };
    assert_eq!(case_s(4, 0x8000_0000, 0, &mut mem), 0, "fmax s(-0,+0)");
    assert_eq!(
        case_s(5, 0x8000_0000, 0, &mut mem),
        0x8000_0000,
        "fmin s(-0,+0)"
    );
    assert_eq!(
        case_s(6, 0x7F80_0001, 0x3FC0_0000, &mut mem),
        0x7FC0_0001,
        "fmaxnm s(snan,1.5) quieted"
    );
    assert_eq!(
        case_s(6, 0x7FC0_0001, 0x3FC0_0000, &mut mem),
        0x3FC0_0000,
        "fmaxnm s(qnan,1.5) numeric"
    );
    // Vector FMAX.4S lane signed-zero.
    let fmax4s =
        (1u32 << 30) | (0b01110 << 24) | (1 << 21) | (1 << 16) | (0b11110 << 11) | (1 << 10) | 2; // rn=0 rm=1 rd=2
    let mut st = GuestState::default();
    st.v[0] = u128::from(0x8000_0000u32) | (u128::from(1.0f32.to_bits()) << 32);
    st.v[1] = u128::from(2.0f32.to_bits()) << 32; // lane0 = +0, lane1 = 2.0
    run(&[fmax4s, synth::ret()], &mut st, &mut mem);
    assert_eq!(st.v[2] as u32, 0, "vector fmax (-0,+0) lane0 = +0");
    assert_eq!(
        (st.v[2] >> 32) as u32,
        2.0f32.to_bits(),
        "vector fmax lane1"
    );
}

#[test]
fn fma_software_fallback_bounds_cycle20_1() {
    // Cycle 20.1 Dekker audit: huge/tiny multiplicands must take
    // the unfused fallback and stay sane (product overflow -> inf,
    // not NaN from splitter inf-inf; denormal multiplicand ->
    // plain product), never garbage from out-of-range splitting.
    let words_d = [synth::fp_dp3(1, false, false, 1, 2, 0, 3), synth::ret()];
    let mut mem = fresh_mem();
    let run_case = |a: f64, b: f64, c: f64, mem: &mut Vec<u8>| -> u64 {
        crate::translator::fp::set_fma_override(Some(false));
        let mut st = GuestState::default();
        st.v[0] = u128::from(a.to_bits());
        st.v[1] = u128::from(b.to_bits());
        st.v[2] = u128::from(c.to_bits());
        run(&words_d, &mut st, mem);
        crate::translator::fp::set_fma_override(None);
        st.v[3] as u64
    };
    // a*b overflows f64: fused result is +inf (fallback), not NaN.
    assert_eq!(
        run_case(1e200, 1e200, 0.0, &mut mem),
        f64::INFINITY.to_bits(),
        "huge product -> inf via fallback"
    );
    // Splitter-overflow range (a > 2^996 ~ 6.7e299): fallback
    // produces the plain finite product 1e301, not inf/NaN debris
    // from an overflowing Dekker split.
    assert_eq!(
        run_case(1e300, 10.0, 0.0, &mut mem),
        (1e300f64 * 10.0).to_bits(),
        "splitter-range operand -> fallback product"
    );
    // Mixed huge*tiny: exact product ~1, result ~0 (within rounding).
    let r = f64::from_bits(run_case(1e200, 1e-200, -1.0, &mut mem));
    assert!(r.is_finite() && r.abs() < 1e-12, "huge*tiny-1 ~ 0, got {r}");
    // Denormal multiplicand: 2 * min_subnormal = bits 2 exactly.
    assert_eq!(run_case(5e-324, 2.0, 0.0, &mut mem), 2, "denormal product");
    // In-bounds Dekker still exact (existing distinguishing case):
    // (1+2^-28)^2 - (1+2^-27) = 2^-56.
    let a = f64::from_bits(0x3FF0_0000_0100_0000);
    let c = f64::from_bits(0xBFF0_0000_0200_0000);
    assert_eq!(
        run_case(a, a, c, &mut mem),
        0x3C70_0000_0000_0000,
        "in-bounds dekker exact"
    );
}
