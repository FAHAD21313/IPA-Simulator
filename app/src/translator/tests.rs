use super::*;
use crate::arm64::synth;

use super::*;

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
