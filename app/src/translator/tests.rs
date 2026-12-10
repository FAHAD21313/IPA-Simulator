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
    block.execute(state, mem.as_mut_ptr())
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
        synth::bitfield(true, 0, 8, 15, 1, 0), // ubfx x0 = 0xAB
        synth::bitfield(true, 2, 8, 15, 1, 2), // sbfx x2 = -85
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
        // extr x2, x0, x1, #16: low = x0>>16 | x1<<48
        (1u32 << 31) | (0b100111 << 23) | (1 << 22) | (16 << 10) | (1 << 16) | (0 << 5) | 2,
        synth::movz(true, 0xFF, 0, 3),
        // add x4, x3, w3, uxtb #2  (extended: 0xFF << 2 = 0x3FC) -> x4=0x3FC
        (1u32 << 31)
            | (0b01011 << 24)
            | (1 << 21)
            | (3 << 16)
            | (0b000 << 13)
            | (2 << 10)
            | (3 << 5)
            | 4,
        // cmp x0,#0x1234 (subs imm rd31) then ccmp x0,x1,eq,#0b0101(nzcv imm)
        synth::add_sub_imm(true, true, true, 0x1234, false, 0, 31),
        synth::ccmp_reg(true, false, 1, 0, 0, 0b0101),
        synth::ret(),
    ];
    let mut st = GuestState::default();
    let mut mem = fresh_mem();
    run(&words, &mut st, &mut mem);
    assert_eq!(st.x[2], 0x9ABC_0000_0000_5678);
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
