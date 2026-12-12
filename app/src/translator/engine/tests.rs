use super::*;
use crate::arm64::synth;
use crate::loader;
use crate::macho::MachO;
use crate::translator::GuestState;
use crate::translator::bench::synth_macho;

fn image_from_words(words: &[u32]) -> (LoadedImage, u64) {
    let macho = MachO::parse(synth_macho(words), "synth").expect("synth macho");
    let entry = macho.entry_point();
    let image = loader::load_images(&macho, "synth", &[]).expect("load synth");
    (image, entry)
}

/// Multi-block loop: body spans a 64-instruction block boundary, so the
/// loop necessarily crosses block edges (fallthrough + conditional back).
fn multiblock_words() -> Vec<u32> {
    let mut w = vec![
        synth::movz(true, 0, 0, 0),
        synth::movz(true, 50, 0, 1),
        synth::add_shifted(true, false, false, 1, 0, 0), // L1 (index 2)
    ];
    w.extend(std::iter::repeat_n(0xD503_201F, 70)); // nop sled
    w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1)); // sub x1
    w.push(synth::cbnz(true, -72, 1)); // back to L1 (index 2)
    w.push(synth::ret());
    w
}

#[test]
fn engine_multiblock_loop_chains_without_dispatcher() {
    let (image, entry) = image_from_words(&multiblock_words());
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[0], 1275);
    assert_eq!(engine.stats.fallback_count, 0);
    assert!(engine.stats.blocks_compiled >= 3, "{:?}", engine.stats);
    // 50 loop iterations must not re-enter the dispatcher per iteration:
    // chained edges (fallthrough + conditional back-edge) carry the loop.
    assert!(
        engine.stats.dispatcher_entries < 50,
        "dispatcher entries too high (chaining ineffective?): {:?}",
        engine.stats
    );
}

#[test]
fn engine_instruction_budget_is_enforced_through_chaining() {
    // The multiblock loop runs ~3,800 guest instructions through
    // chained edges. A 100-instruction budget must trip the block
    // gate even though the dispatcher barely re-enters.
    let (image, entry) = image_from_words(&multiblock_words());
    let mut engine = DynEngine::new(image).expect("engine");
    engine.config.max_instructions = 100;
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::BudgetExceeded),
        "expected BudgetExceeded through chained loop, got {outcome}"
    );
    assert!(st.budget_remaining < 0, "gate leaves counter negative");
    // Same program with a generous budget completes (gate is exact
    // block-granular accounting, not a spurious trip).
    let (image, entry) = image_from_words(&multiblock_words());
    let mut engine = DynEngine::new(image).expect("engine");
    engine.config.max_instructions = 1_000_000;
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[0], 1275);
}

#[test]
fn engine_cityhash17to32_matches_reference() {
    // Same guest sequence as translator::tests cityhash test, but
    // executed through DynEngine (bounds-checked loads, chaining).
    let hash_words: [u32; 43] = [
        0xd29e4e68, 0xf2b7d308, 0xf2d6cde8, 0xf2f69248, 0xa9402829, 0x9b087d28, 0x8b020029,
        0xd28809eb, 0xf2a5f20b, 0xf2cd476b, 0xf2f35c2b, 0xa97f3129, 0x9b0b7d8b, 0xcb0a010c,
        0x93ccad8c, 0x93cb796d, 0xd28624ee, 0xf2b2f96e, 0xf2d90b8e, 0xf2f874ae, 0x8b0c01ac,
        0xd28caaed, 0xf2aa13cd, 0xf2daf8ed, 0xf2f9292d, 0xca0d014a, 0x93ca514a, 0x9b0e3129,
        0x8b020108, 0x8b0a0108, 0xcb0b0108, 0xca080129, 0xd285ad2a, 0xf2bd670a, 0xf2dd410a,
        0xf2f3bbea, 0x9b0a7d29, 0xca49bd08, 0xca090108, 0x9b0a7d08, 0xca48bd08, 0x9b0a7d00,
        0xd65f03c0,
    ];
    let mut w: Vec<u32> = vec![
        synth::adrp(1, 0),
        synth::add_sub_imm(true, false, false, 0x800, false, 1, 1),
        synth::movz(true, 29, 0, 2),
    ];
    w.extend_from_slice(&hash_words[..42]); // drop the ret; add ours below
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    // Data buffer at BASE+0x800 (past the code words), prefilled via
    // the backing store (the segment is RX for guest writes).
    let base_va = image.memory.host_base().1;
    let data_va = 0x1_0000_0000u64 + 0x800;
    let off = (data_va - base_va) as usize;
    image.memory.data[off..off + 29].copy_from_slice(b"[has_policy_integrity_string]");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[0], 0xe975_2a75_8656_7ecd);
}

#[test]
fn engine_unchained_uses_dispatcher_per_edge() {
    let run = |chaining: bool| {
        let (image, entry) = image_from_words(&multiblock_words());
        let mut engine = DynEngine::new(image).expect("engine");
        engine.config.chaining = chaining;
        let mut st = GuestState::default();
        let outcome = engine.run(entry, &mut st);
        assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
        assert_eq!(st.x[0], 1275);
        engine.stats.dispatcher_entries
    };
    let chained = run(true);
    let unchained = run(false);
    assert!(
        unchained > chained * 5,
        "chaining should cut dispatcher entries substantially: chained={chained} unchained={unchained}"
    );
}

#[test]
fn engine_sequential_memory_sum() {
    let mut w = vec![synth::movz(true, 0, 0, 0), synth::movz(true, 64, 0, 1)];
    let loop_idx = w.len();
    w.push(synth::ldst_unsigned(3, 1, 0, 2, 3));
    w.push(synth::add_shifted(true, false, false, 3, 0, 0));
    w.push(synth::ldst_unsigned(3, 0, 0, 2, 0));
    w.push(synth::add_sub_imm(true, false, false, 8, false, 2, 2));
    w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1));
    let cbnz_idx = w.len();
    w.push(synth::cbnz(true, loop_idx as i32 - cbnz_idx as i32, 1));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let mut buf = vec![0u8; 64 * 8];
    for i in 0..64u64 {
        buf[(i as usize) * 8..][..8].copy_from_slice(&(i + 1).to_le_bytes());
    }
    // Buffer in the RW heap (Cycle 21: the loop stores back to the
    // buffer, so it cannot live in the RX __TEXT segment anymore -
    // engine permission checks now fault there, matching the
    // interpreter). Cursor x2 is preset to the buffer.
    let buf_va = image.host_malloc(64 * 8);
    let base_va = image.memory.host_base().1;
    let off = (buf_va - base_va) as usize;
    image.memory.data[off..off + buf.len()].copy_from_slice(&buf);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[2] = buf_va;
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[0], (1..=64u64).sum::<u64>());
}

/// Stack-floor enforcement: setting sp below the floor must fault in
/// both backends instead of scribbling over image mappings.
#[test]
fn stack_floor_enforced_in_both_backends() {
    use crate::cpu::{CpuBackend, Interpreter};
    // Drive SP below the floor with repeated `sub sp, sp, #0xFFF000`
    // (ADD/SUB immediate is the form where Rd/Rn=31 mean SP; the
    // shifted-register form reads/writes ZR there instead — see
    // shifted_addsub_rn31_is_zr_not_sp). 20 * ~16 MiB exceeds the
    // 256 MiB stack reserve. An indirect branch then exits to the
    // dispatcher, whose loop-top floor check must fire before the
    // target block executes (chained edges bypass that check).
    // synth_macho layout: entry = BASE+128.
    let mut words: Vec<u32> = vec![synth::movz(true, 0, 0, 0)];
    for _ in 0..20 {
        words.push(synth::add_sub_imm(true, true, false, 0xFFF, true, 31, 31));
    }
    let target_idx = words.len() + 3; // after adrp/add/br
    words.push(synth::adrp(4, 0));
    words.push(synth::add_sub_imm(
        true,
        false,
        false,
        (128 + target_idx * 4) as u32,
        false,
        4,
        4,
    ));
    words.push(0xD61F_0080); // br x4
    words.push(synth::movz(true, 1, 0, 1));
    words.push(synth::ret());
    // Interpreter: must fault (memory fault) rather than continue.
    {
        let (image, entry) = image_from_words(&words);
        let mut interp = Interpreter::new(image, entry, None);
        let err = interp
            .run_to_first_external()
            .expect_err("stack floor fault");
        assert!(err.to_string().contains("memory fault"), "{err}");
    }
    // Engine: dispatcher loop-top check must stop with MemoryFault.
    {
        let (image, entry) = image_from_words(&words);
        let mut engine = DynEngine::new(image).expect("engine");
        let mut st = GuestState::default();
        let outcome = engine.run(entry, &mut st);
        assert!(
            matches!(outcome, EngineOutcome::MemoryFault { .. }),
            "{outcome}"
        );
    }
}

#[test]
fn engine_memory_fault_is_precise() {
    // ldr x0,[x1] with x1 far outside the guest span.
    let words = [
        synth::movz(true, 0, 0, 1),
        synth::ldst_unsigned(3, 1, 0, 1, 0),
        synth::ret(),
    ];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let bad = engine.ctx().mem_va() + engine.ctx().mem_len as u64 + 0x1000;
    let mut st = GuestState::default();
    st.x[1] = bad;
    let outcome = engine.run(entry, &mut st);
    match outcome {
        EngineOutcome::MemoryFault { pc } => assert_eq!(pc, entry + 4),
        other => panic!("expected MemoryFault at ldr pc, got {other}"),
    }
}

#[test]
fn engine_indirect_branch_to_zero_is_loud_unsupported() {
    let words = [synth::movz(true, 0, 0, 0), 0xD61F_0000, synth::ret()]; // br x0
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::Unsupported { .. }),
        "{outcome}"
    );
    assert_eq!(engine.stats.fallback_count, 0);
}

// ---- Gate E fixture: a real (synthetic) IPA through the full pipeline ----

const FIXTURE_BASE: u64 = 0x1_0000_0000;

fn uleb(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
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
    out
}

fn fixture_macho() -> Vec<u8> {
    // Layout (file offsets = VA offsets from FIXTURE_BASE):
    //   0x000 header+cmds, 0x100 code, 0x400 stubs, 0x800 GOT, 0x900 binds
    let mut b = vec![0u8; 0x1000];
    fn put32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    put32(&mut b, 0, 0xFEED_FACF);
    put32(&mut b, 4, 0x0100_000C);
    put32(&mut b, 12, 2);
    put32(&mut b, 16, 3); // ncmds
    put32(&mut b, 20, 152 + 24 + 48);
    // LC_SEGMENT_64 __TEXT at 32
    put32(&mut b, 32, 0x19);
    put32(&mut b, 36, 152); // cmdsize incl. one section
    b[40..46].copy_from_slice(b"__TEXT");
    put64(&mut b, 32 + 24, FIXTURE_BASE);
    put64(&mut b, 32 + 32, 0x4000);
    put64(&mut b, 32 + 48, 0x1000); // filesize (whole fixture file)
    put32(&mut b, 32 + 56, 7);
    put32(&mut b, 32 + 60, 7);
    // One section (__stubs) inside the segment command at 32+72.
    put32(&mut b, 32 + 64, 1); // nsects
    let sect = 32 + 72;
    b[sect..sect + 7].copy_from_slice(b"__stubs");
    b[sect + 16..sect + 22].copy_from_slice(b"__TEXT");
    put64(&mut b, sect + 32, FIXTURE_BASE + 0x400); // addr
    put64(&mut b, sect + 40, 24); // size (2 stubs x 12)
    put32(&mut b, sect + 48, 0x400); // file offset
    put32(&mut b, sect + 72, 12); // reserved2 = stub size
    // LC_MAIN at 184
    put32(&mut b, 184, 0x8000_0028);
    put32(&mut b, 188, 24);
    put64(&mut b, 184 + 8, 0x100);
    // Guest code words (indices relative to entry at 0x100).
    let stub_malloc = FIXTURE_BASE + 0x400;
    let stub_exit = FIXTURE_BASE + 0x40C;
    let pc_of = |idx: usize| FIXTURE_BASE + 0x100 + (idx as u64) * 4;
    let bl_to = |idx: usize, target: u64| -> u32 {
        let imm = ((target as i64 - pc_of(idx) as i64) / 4) as i32;
        synth::branch(true, imm)
    };
    let mut words: Vec<u32> = vec![synth::movz(true, 32, 0, 0)]; // mov x0,#32
    words.push(bl_to(1, stub_malloc)); // bl malloc
    words.push(synth::mov_reg(1, 0)); // mov x1,x0
    words.push(synth::movz(true, 0xBEEF, 0, 2)); // movz x2,#0xbeef
    words.push(synth::ldst_unsigned(3, 0, 0, 1, 2)); // str x2,[x1]
    words.push(synth::ldst_unsigned(3, 1, 0, 1, 3)); // ldr x3,[x1]
    words.push(synth::add_shifted(true, true, true, 2, 3, 31)); // cmp x3,x2
    let bne_idx = words.len();
    words.push(0); // b.ne fail (patched below)
    words.push(synth::movz(true, 3, 0, 4)); // mov x4,#3
    let loop_idx = words.len();
    words.push(synth::add_sub_imm(true, true, false, 1, false, 4, 4));
    words.extend(std::iter::repeat_n(0xD503_201F, 70)); // nop sled
    let cbnz_idx = words.len();
    words.push(synth::cbnz(true, loop_idx as i32 - cbnz_idx as i32, 4));
    words.push(synth::movz(true, 7, 0, 0)); // success exit code 7
    words.push(bl_to(words.len(), stub_exit));
    let fail_idx = words.len();
    words.push(synth::movz(true, 9, 0, 0)); // failure exit code 9
    words.push(bl_to(words.len(), stub_exit));
    words.push(synth::ret());
    words[bne_idx] = synth::b_cond(1, fail_idx as i32 - bne_idx as i32);
    for (i, w) in words.iter().enumerate() {
        put32(&mut b, 0x100 + i * 4, *w);
    }
    // Stubs at 0x400 / 0x40C: adrp x16,page; ldr x16,[x16,#got]; br x16
    let stub = |got_off: usize, imm12: u32| -> [u32; 3] {
        // got VA is on the same page as the stub (imm21 = 0).
        let _ = got_off;
        [
            synth::adrp(16, 0),
            synth::ldst_unsigned(3, 1, imm12, 16, 16),
            0xD61F_0200, // br x16
        ]
    };
    for (i, w) in stub(0x800, 0x800 / 8).iter().enumerate() {
        put32(&mut b, 0x400 + i * 4, *w);
    }
    for (i, w) in stub(0x808, 0x808 / 8).iter().enumerate() {
        put32(&mut b, 0x40C + i * 4, *w);
    }
    // Legacy bind stream at 0x900.
    let mut binds: Vec<u8> = Vec::new();
    for (sym, off) in [
        (b"_malloc".as_slice(), 0x800u64),
        (b"_exit".as_slice(), 0x808u64),
    ] {
        binds.push(0x40); // SET_SYMBOL_TRAILING_FLAGS_IMM(0)
        binds.extend_from_slice(sym);
        binds.push(0);
        binds.push(0x51); // SET_TYPE_IMM(pointer)
        binds.push(0x70); // SET_SEGMENT_AND_OFFSET_ULEB(seg 0)
        binds.extend(uleb(off));
        binds.push(0x90); // DO_BIND
    }
    binds.push(0x00); // DONE
    let bind_len = binds.len() as u32;
    b[0x900..0x900 + binds.len()].copy_from_slice(&binds);
    // LC_DYLD_INFO_ONLY at 208.
    put32(&mut b, 208, 0x8000_0022);
    put32(&mut b, 212, 48);
    put32(&mut b, 208 + 16, 0x900);
    put32(&mut b, 208 + 20, bind_len);
    b
}

fn fixture_ipa_bytes() -> Vec<u8> {
    use std::io::Write;
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>FixtureApp</string>
<key>CFBundleIdentifier</key><string>com.example.fixture</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>CFBundleVersion</key><string>1</string>
<key>MinimumOSVersion</key><string>15.0</string>
</dict></plist>"#;
    let cursor = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file("Payload/FixtureApp.app/Info.plist", opts)
        .expect("zip plist");
    zip.write_all(plist.as_bytes()).expect("zip plist data");
    zip.start_file("Payload/FixtureApp.app/FixtureApp", opts)
        .expect("zip exe");
    zip.write_all(&fixture_macho()).expect("zip exe data");
    zip.finish().expect("zip finish").into_inner()
}

/// Regression (Stremio x30 root cause): a guest load from a *function*
/// bind slot must read guest memory (which holds the materialised
/// trampoline), not an intercepted bind value. We overwrite the slot
/// with a sentinel; the interpreter must observe the sentinel.
#[test]
fn interpreter_reads_materialized_function_bind_memory() {
    use crate::cpu::{CpuBackend, FirstExternal, Interpreter};
    let mut bytes = fixture_macho();
    // Entry code: adrp x1,0 ; add x1,x1,#0x800 ; ldr x0,[x1] ; bl stub_exit
    let entry = FIXTURE_BASE + 0x100;
    let words = [
        synth::adrp(1, 0),
        synth::add_sub_imm(true, false, false, 0x800, false, 1, 1),
        synth::ldst_unsigned(3, 1, 0, 1, 0),
        synth::branch(
            true,
            ((FIXTURE_BASE + 0x40C) as i64 - (entry + 12) as i64) as i32 / 4,
        ),
    ];
    for (i, w) in words.iter().enumerate() {
        bytes[0x100 + i * 4..0x104 + i * 4].copy_from_slice(&w.to_le_bytes());
    }
    let macho = MachO::parse(bytes, "FixtureApp").expect("parse");
    let entry_point = macho.entry_point();
    let mut image = loader::load_images(&macho, "FixtureApp", &[]).expect("load");
    const SENTINEL: u64 = 0x1122_3344_5566_7788;
    image
        .memory
        .write_u64(FIXTURE_BASE + 0x800, SENTINEL)
        .expect("write sentinel");
    let mut interp = Interpreter::new(image, entry_point, None);
    match interp.run_to_first_external().expect("run to stub") {
        FirstExternal::Stub { regs, .. } => assert_eq!(regs[0], SENTINEL),
        other => panic!("expected stub stop, got {other:?}"),
    }
}

#[test]
fn fixture_ipa_end_to_end_native() {
    let path = std::env::temp_dir().join(format!("ipa-fixture-{}.ipa", std::process::id()));
    std::fs::write(&path, fixture_ipa_bytes()).expect("write fixture ipa");
    let pkg = crate::package::load_package(path.to_str().unwrap()).expect("load package");
    let macho = MachO::parse(pkg.executable_bytes.clone(), &pkg.executable).expect("parse");
    let entry = macho.entry_point();
    let image = loader::load_images(&macho, &pkg.executable, &[]).expect("load images");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    let s1 = engine.stats.clone();
    match outcome {
        EngineOutcome::GuestExit(code) => assert_eq!(code, 7),
        other => panic!(
            "expected GuestExit(7), got {other}; stats={:?} pc={:#x} x0={} x1={:#x} x30={:#x}",
            engine.stats, st.pc, st.x[0], st.x[1], st.x[30]
        ),
    }
    assert_eq!(s1.fallback_count, 0, "engine must not fall back: {s1:?}");
    assert_eq!(s1.callouts, 2, "malloc + exit callouts: {s1:?}");
    assert!(s1.blocks_compiled >= 3, "{s1:?}");
    assert!(
        s1.dispatcher_entries < 40,
        "chained loop should keep dispatcher entries low: {s1:?}"
    );
    // Warm rerun on the same engine: no new compilations, cache hits.
    let mut st2 = GuestState::default();
    let outcome2 = engine.run(entry, &mut st2);
    assert!(
        matches!(outcome2, EngineOutcome::GuestExit(7)),
        "{outcome2}"
    );
    assert_eq!(
        engine.stats.blocks_compiled, s1.blocks_compiled,
        "warm run must not recompile"
    );
    assert!(
        engine.stats.cache_hits > s1.cache_hits,
        "warm run must hit the translation cache"
    );
    let _ = std::fs::remove_file(&path);
}

/// Regression: libc++ SSO size byte holds the RAW element count
/// (bit 7 = is_long), not size<<1. A size<<1 model truncated
/// guest-built option keys on modelled copies
/// ("--verify-base-objects" stored as "--verify-b"), so NodeMobile's
/// OptionsParser::Implies find missed and the guest CHECK aborted.
#[test]
fn cpp_string_model_uses_raw_size_byte() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    // Guest-encoded fixture: content plus raw size byte 21 at +23.
    let s = b"--verify-base-objects";
    assert_eq!(s.len(), 21);
    let addr = image.host_malloc(64);
    assert_ne!(addr, 0);
    image
        .memory
        .write_bytes(addr, s)
        .expect("guest fixture write");
    image.memory.write_bytes(addr + 21, &[0]).expect("nul");
    image
        .memory
        .write_bytes(addr + 23, &[21])
        .expect("raw size");
    assert_eq!(
        image.cpp_string_read(addr),
        s,
        "guest-encoded SSO must read in full"
    );
    // Modelled write: raw count byte at +23, round-trips.
    let addr2 = image.host_malloc(64);
    image.cpp_string_write(addr2, b"--inspect");
    assert_eq!(
        image.memory.read_bytes(addr2 + 23, 1).expect("flag"),
        vec![9],
        "short size byte must be the raw count"
    );
    assert_eq!(image.cpp_string_read(addr2), b"--inspect");
    // Wide short string: raw unit count at +20.
    let addr3 = image.host_malloc(64);
    image.cpp_wstring_write(addr3, &[0x41, 0x42, 0x43]);
    assert_eq!(
        image.memory.read_bytes(addr3 + 20, 1).expect("wide flag"),
        vec![3],
        "wide short size byte must be the raw unit count"
    );
    assert_eq!(image.cpp_wstring_read(addr3), vec![0x41, 0x42, 0x43]);
}

/// Regression: `pthread_once` must execute the guest init routine
/// exactly once (sentinel callback stack), mark the control __state
/// byte at +8, and return 0 on both calls.
#[test]
fn engine_pthread_once_runs_init_exactly_once() {
    fn put32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
    let base = FIXTURE_BASE;
    let mut b = vec![0u8; 0x1000];
    put32(&mut b, 0, 0xFEED_FACF);
    put32(&mut b, 4, 0x0100_000C);
    put32(&mut b, 12, 2);
    put32(&mut b, 16, 3);
    put32(&mut b, 20, 152 + 24 + 48);
    // LC_SEGMENT_64 __TEXT with one __stubs section.
    put32(&mut b, 32, 0x19);
    put32(&mut b, 36, 152);
    b[40..46].copy_from_slice(b"__TEXT");
    put64(&mut b, 32 + 24, base);
    put64(&mut b, 32 + 32, 0x4000);
    put64(&mut b, 32 + 48, 0x1000);
    put32(&mut b, 32 + 56, 7);
    put32(&mut b, 32 + 60, 7);
    put32(&mut b, 32 + 64, 1);
    let sect = 32 + 72;
    b[sect..sect + 7].copy_from_slice(b"__stubs");
    b[sect + 16..sect + 22].copy_from_slice(b"__TEXT");
    put64(&mut b, sect + 32, base + 0x400);
    put64(&mut b, sect + 40, 24);
    put32(&mut b, sect + 48, 0x400);
    put32(&mut b, sect + 72, 12);
    // LC_MAIN at 184.
    put32(&mut b, 184, 0x8000_0028);
    put32(&mut b, 188, 24);
    put64(&mut b, 184 + 8, 0x100);
    // LC_DYLD_INFO_ONLY at 208 (filled below).
    let stub_once = base + 0x400;
    let stub_exit = base + 0x40C;
    let pc_of = |idx: usize| base + 0x100 + (idx as u64) * 4;
    let bl_to = |idx: usize, target: u64| -> u32 {
        synth::branch(true, ((target as i64 - pc_of(idx) as i64) / 4) as i32)
    };
    // Guest code: call pthread_once twice, then exit(counter).
    // control at base+0x3000, counter at base+0x3100, both zero-filled.
    let mut words: Vec<u32> = Vec::new();
    let emit = |w: &mut Vec<u32>, word: u32| w.push(word);
    // idx0: adrp x0, 3 ; idx1: add x0,x0,#0   (control)
    // idx2: adrp x1, 3 ; idx3: add x1,x1,#0x100 (init routine, patched)
    // idx4: bl stub_once
    // idx5: adrp x0, 3 ; idx6: add x0,x0,#0
    // idx7: adrp x1, 3 ; idx8: add x1,x1,#0x100
    // idx9: bl stub_once
    // idx10: adrp x2, 3 ; idx11: add x2,x2,#0x100 (counter is at +0x100
    //        from control page? control+0x3000 page=3, counter at
    //        control+0x100 = page 3 offset 0x100) -> use +0x100 for both
    //        counter and init slot shares page; init routine placed at
    //        idx12 below in code stream instead (see init_idx).
    emit(&mut words, synth::adrp(0, 3));
    emit(
        &mut words,
        synth::add_sub_imm(true, false, false, 0, false, 0, 0),
    );
    emit(&mut words, synth::adrp(1, 3));
    emit(
        &mut words,
        synth::add_sub_imm(true, false, false, 0x100, false, 1, 1),
    );
    emit(&mut words, bl_to(4, stub_once));
    emit(&mut words, synth::adrp(0, 3));
    emit(
        &mut words,
        synth::add_sub_imm(true, false, false, 0, false, 0, 0),
    );
    emit(&mut words, synth::adrp(1, 3));
    emit(
        &mut words,
        synth::add_sub_imm(true, false, false, 0x100, false, 1, 1),
    );
    emit(&mut words, bl_to(9, stub_once));
    emit(&mut words, synth::adrp(2, 3));
    emit(
        &mut words,
        synth::add_sub_imm(true, false, false, 256, false, 2, 2),
    );
    // ldr w0,[x2]
    emit(&mut words, synth::ldst_unsigned(2, 1, 0, 2, 0));
    emit(&mut words, bl_to(13, stub_exit));
    // init routine entry (idx14): counter++ ; ret. But x1 arg above
    // points at control+0x100 (page3+0x100) which equals counter slot,
    // NOT code. Fix: point x1 at code instead via adrp+add to entry.
    // (Patched below after layout known.)
    let init_idx = words.len();
    emit(&mut words, synth::adrp(1, 3));
    emit(
        &mut words,
        synth::add_sub_imm(true, false, false, 256, false, 1, 1),
    );
    emit(&mut words, synth::ldst_unsigned(2, 1, 0, 1, 2)); // ldr w2,[x1]
    emit(
        &mut words,
        synth::add_sub_imm(false, false, false, 1, false, 2, 2),
    );
    emit(&mut words, synth::ldst_unsigned(2, 0, 0, 1, 2)); // str w2,[x1]
    emit(&mut words, synth::ret());
    // Patch x1 setup at idx2/idx3 and idx7/idx8 to adrp/add targeting
    // the init routine in the code page (page 0, offset 0x100+init*4).
    let init_off = 0x100 + (init_idx as u64) * 4;
    let init_page = (init_off >> 12) as u32;
    let init_lo = (init_off & 0xFFF) as u32;
    for base_idx in [2usize, 7] {
        words[base_idx] = synth::adrp(1, init_page);
        words[base_idx + 1] = synth::add_sub_imm(true, false, false, init_lo, false, 1, 1);
    }
    for (i, w) in words.iter().enumerate() {
        put32(&mut b, 0x100 + i * 4, *w);
    }
    // Stubs at 0x400 (pthread_once, GOT 0x800) and 0x40C (exit, GOT 0x808).
    let stub = |imm12: u32| -> [u32; 3] {
        [
            synth::adrp(16, 0),
            synth::ldst_unsigned(3, 1, imm12, 16, 16),
            0xD61F_0200,
        ]
    };
    for (i, w) in stub(0x800 / 8).iter().enumerate() {
        put32(&mut b, 0x400 + i * 4, *w);
    }
    for (i, w) in stub(0x808 / 8).iter().enumerate() {
        put32(&mut b, 0x40C + i * 4, *w);
    }
    // Legacy bind stream at 0x900.
    let mut binds: Vec<u8> = Vec::new();
    for (sym, off) in [
        (b"_pthread_once".as_slice(), 0x800u64),
        (b"_exit".as_slice(), 0x808u64),
    ] {
        binds.push(0x40);
        binds.extend_from_slice(sym);
        binds.push(0);
        binds.push(0x51);
        binds.push(0x70);
        binds.extend(uleb(off));
        binds.push(0x90);
    }
    binds.push(0x00);
    let bind_len = binds.len() as u32;
    b[0x900..0x900 + binds.len()].copy_from_slice(&binds);
    put32(&mut b, 208, 0x8000_0022);
    put32(&mut b, 212, 48);
    put32(&mut b, 208 + 16, 0x900);
    put32(&mut b, 208 + 20, bind_len);

    let macho = MachO::parse(b, "once").expect("parse");
    let entry = macho.entry_point();
    let image = loader::load_images(&macho, "once", &[]).expect("load");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::GuestExit(1)),
        "init routine must run exactly once (counter==1), got {outcome}"
    );
    assert_eq!(
        engine
            .ctx()
            .image
            .memory
            .read_bytes(base + 0x3000 + 8, 1)
            .expect("state byte"),
        vec![1],
        "pthread_once __state byte must be marked done"
    );
}

/// Regression: Swift error-box roundtrip (`swift_allocError` /
/// `swift_getErrorValue`) with the Darwin ObjC-bridged box layout:
/// type at +40, conformance at +48, payload copied after the 72-byte
/// header; native boxes report the payload pointer, bridged objects
/// report the scratch slot.
#[test]
fn swift_error_box_roundtrip() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    // Value-witness table: size 1, alignment mask 7.
    let vw = image.host_malloc(96);
    image.memory.write_u64(vw + 64, 1).expect("vw size");
    image.memory.write_u64(vw + 80, 7).expect("vw flags");
    // Type metadata with VW pointer at meta-8.
    let meta_base = image.host_malloc(32);
    let meta = meta_base + 16;
    image.memory.write_u64(meta - 8, vw).expect("meta vw");
    // Error value: one payload byte.
    let value = image.host_malloc(8);
    image.memory.write_bytes(value, &[7]).expect("value");
    let (bx, payload) = image.swift_alloc_error(meta, 0xABC, value);
    assert_ne!(bx, 0);
    assert_eq!(payload, bx + 72, "8-byte alignment: payload at +72");
    assert_eq!(
        image.memory.read_bytes(payload, 1).expect("payload"),
        vec![7]
    );
    assert_eq!(image.memory.read_u64(bx + 40).expect("type"), meta);
    assert_eq!(
        image.memory.read_u64(bx + 48).expect("conf"),
        0xABC,
        "error conformance at +48"
    );
    // Native path: out = {payload, type, conformance}.
    let out = image.host_malloc(24);
    let scratch = image.host_malloc(8);
    image.swift_get_error_value(bx, scratch, out);
    assert_eq!(image.memory.read_u64(out).expect("out value"), payload);
    assert_eq!(image.memory.read_u64(out + 8).expect("out type"), meta);
    assert_eq!(image.memory.read_u64(out + 16).expect("out conf"), 0xABC);
    // Bridged path: out.value is the scratch slot holding the object.
    let class = image.external_class("NSError").expect("class");
    let err_obj = image.host_malloc(16);
    image.memory.write_u64(err_obj, class).expect("isa");
    image.swift_get_error_value(err_obj, scratch, out);
    assert_eq!(image.memory.read_u64(out).expect("out value"), scratch);
    assert_eq!(image.memory.read_u64(scratch).expect("scratch"), err_obj);
    assert_eq!(image.memory.read_u64(out + 8).expect("out type"), class);
}

/// Regression: witness tables are built from the guest conformance
/// pattern (Description back-reference at word 0, requirement IMPs
/// from word 1 in requirement order) and cached per (conformance,
/// type).
#[test]
fn witness_table_from_conformance_pattern() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let conf = image.host_malloc(64);
    let proto = image.host_malloc(64);
    let pattern = image.host_malloc(64);
    let ty = image.host_malloc(16);
    // Protocol: NumRequirements = 2 at +16.
    image.memory.write_u64(proto + 16, 2).expect("numreq");
    // Conformance: direct Protocol rel32, pattern rel32, flags 0.
    let prel = i32::try_from(proto - conf).expect("rel fits");
    image
        .memory
        .write_u64(conf, u64::from(prel as u32))
        .expect("proto rel");
    let patrel = i32::try_from(pattern - (conf + 8)).expect("rel fits");
    image
        .memory
        .write_u64(conf + 8, u64::from(patrel as u32))
        .expect("pattern rel");
    image.memory.write_u64(conf + 12, 0).expect("flags");
    // Pattern: Description back-reference + two requirement IMPs.
    image.memory.write_u64(pattern, conf).expect("desc");
    image.memory.write_u64(pattern + 8, 0x1111).expect("req0");
    image.memory.write_u64(pattern + 16, 0x2222).expect("req1");
    let crate::loader::WitnessOutcome::Ready(table) = image.prepare_witness_table(conf, ty) else {
        panic!("non-generic pattern table must be Ready");
    };
    assert_ne!(table, 0);
    assert_eq!(image.memory.read_u64(table).expect("desc"), conf);
    assert_eq!(image.memory.read_u64(table + 8).expect("req0"), 0x1111);
    assert_eq!(image.memory.read_u64(table + 16).expect("req1"), 0x2222);
    // Cached: second resolution returns the same table.
    let crate::loader::WitnessOutcome::Ready(again) = image.prepare_witness_table(conf, ty) else {
        panic!("cached table must be Ready");
    };
    assert_eq!(again, table);
}

/// Regression: modelled Optional<payload> metadata (kind 0x202,
/// payload generic arg, tag byte after the payload) and its
/// value-witness/trampoline operations, plus `String(describing:)`
/// over an enum value using real field-descriptor case names.
#[test]
fn optional_metadata_vw_and_describing() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    // Payload struct metadata "Thing": VW size 8, align mask 7.
    let pvw = image.host_malloc(96);
    image.memory.write_u64(pvw + 64, 8).expect("size");
    image.memory.write_u64(pvw + 80, 7).expect("flags");
    let pbase = image.host_malloc(48);
    let pmeta = pbase + 16;
    image.memory.write_u64(pmeta - 8, pvw).expect("vw ptr");
    image.memory.write_u64(pmeta, 0x200).expect("struct kind");
    let desc = image.host_malloc(64);
    let name_va = image.host_malloc(8);
    image.memory.write_bytes(name_va, b"Thing\0").expect("name");
    let nrel = i32::try_from(name_va - (desc + 8)).expect("rel fits");
    image
        .memory
        .write_u64(desc + 8, u64::from(nrel as u32))
        .expect("name rel");
    image.memory.write_u64(pmeta + 8, desc).expect("descriptor");
    // Optional<Thing>: kind, payload arg, tag offset = payload size.
    let opt = image.make_optional_metadata(pmeta);
    assert_ne!(opt, 0);
    assert_eq!(image.memory.read_u64(opt).expect("kind"), 0x202);
    assert_eq!(image.memory.read_u64(opt + 16).expect("payload"), pmeta);
    assert_eq!(image.memory.read_u64(opt + 24).expect("tagoff"), 8);
    // VW copy: payload bytes + tag byte; tag store/get round-trip.
    let src = image.host_malloc(16);
    let dst = image.host_malloc(16);
    image
        .memory
        .write_bytes(src, &[1, 2, 3, 4, 5, 6, 7, 8, 0])
        .expect("src");
    let ret = image.vw_initialize_with_copy(dst, src, opt);
    assert_eq!(ret, dst);
    assert_eq!(
        image.memory.read_bytes(dst, 9).expect("dst"),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 0]
    );
    assert_eq!(image.vw_get_tag(src, opt), 0, "tag 0 = some");
    image.vw_store_tag(src, 1, opt);
    assert_eq!(image.vw_get_tag(src, opt), 1, "tag 1 = none");
    // Enum describing: case name from the field descriptor.
    let edesc = image.host_malloc(64);
    let ename = image.host_malloc(16);
    image.memory.write_bytes(ename, b"MyEnum\0").expect("ename");
    let erel = i32::try_from(ename - (edesc + 8)).expect("rel fits");
    image
        .memory
        .write_u64(edesc + 8, u64::from(erel as u32))
        .expect("ename rel");
    let fdesc = image.host_malloc(96);
    image.memory.write_u64(fdesc + 12, 2).expect("numfields");
    let fields = edesc + 16;
    let frel = i32::try_from(fdesc - fields).expect("rel fits");
    image
        .memory
        .write_u64(fields, u64::from(frel as u32))
        .expect("fields rel");
    for (i, case) in ["firstCase", "secondCase"].iter().enumerate() {
        let rec = fdesc + 16 + (i as u64) * 12;
        let cva = image.host_malloc(16);
        let mut bytes = case.as_bytes().to_vec();
        bytes.push(0);
        image.memory.write_bytes(cva, &bytes).expect("case");
        let crel = i32::try_from(cva - (rec + 8)).expect("rel fits");
        image
            .memory
            .write_u64(rec + 8, u64::from(crel as u32))
            .expect("case rel");
    }
    let evw = image.host_malloc(96);
    image.memory.write_u64(evw + 64, 1).expect("enum size");
    let ebase = image.host_malloc(48);
    let emeta = ebase + 16;
    image.memory.write_u64(emeta - 8, evw).expect("enum vw");
    image.memory.write_u64(emeta, 0x201).expect("enum kind");
    image.memory.write_u64(emeta + 8, edesc).expect("enum desc");
    image
        .memory
        .write_u64(edesc + 20, 0)
        .expect("payload cases");
    let val = image.host_malloc(8);
    image.memory.write_bytes(val, &[1]).expect("tag");
    let (w0, w1) = image.string_describing(val, emeta);
    // Decode the small-string pair.
    let count = ((w1 >> 56) & 0x1F) as usize;
    let mut bytes = w0.to_le_bytes().to_vec();
    bytes.extend_from_slice(&w1.to_le_bytes()[..7]);
    bytes.truncate(count);
    assert_eq!(bytes, b"secondCase");
}

/// Regression: Swift 6.0.3 `_StringObject` pair layout
/// (_countAndFlags first, discriminated object second) for
/// modelled String producers (`_fromUTF8Repairing`), including
/// small-string and immortal-heap encodings. The reversed layout
/// made guest size-visitor code read a buffer pointer as the
/// string count (requiredSize overflow in serializedBytes).
#[test]
fn swift_string_pair_layout_v6() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let decode = |image: &LoadedImage, w0: u64, w1: u64| -> Vec<u8> {
        if w1 & 0x2000_0000_0000_0000 != 0 {
            let count = ((w1 >> 56) & 0xF) as usize;
            let mut b = w0.to_le_bytes().to_vec();
            b.extend_from_slice(&w1.to_le_bytes()[..7]);
            b.truncate(count);
            b
        } else {
            let count = (w0 & 0x0000_FFFF_FFFF_FFFF) as usize;
            let start = (w1 & 0x0FFF_FFFF_FFFF_FFFF) + 32;
            image.memory.read_bytes(start, count).expect("heap bytes")
        }
    };
    // Small ASCII string.
    let src = image.host_malloc(16);
    image.memory.write_bytes(src, b"arm64").expect("src");
    let (w0, w1, repairs) = image.string_from_utf8_repairing(src, 5).expect("repairing");
    assert_eq!(repairs, 0);
    assert_eq!(decode(&image, w0, w1), b"arm64");
    assert_eq!(
        (w0 & 0x0000_FFFF_FFFF_FFFF),
        u64::from_le_bytes(*b"arm64\0\0\0") & 0x0000_FFFF_FFFF_FFFF
    );
    // Invalid UTF-8 is repaired with U+FFFD and counted.
    let src2 = image.host_malloc(16);
    image.memory.write_bytes(src2, &[0xFF, b'A']).expect("src2");
    let (w0, w1, repairs) = image
        .string_from_utf8_repairing(src2, 2)
        .expect("repairing2");
    assert_eq!(repairs, 1);
    assert_eq!(decode(&image, w0, w1), "�A".as_bytes());
    // Heap (immortal) form: count in word0 low 48, discriminator 8
    // in word1 top nibble, bytes at masked address + 32.
    let long = vec![b'a'; 40];
    let src3 = image.host_malloc(64);
    image.memory.write_bytes(src3, &long).expect("src3");
    let (w0, w1, repairs) = image
        .string_from_utf8_repairing(src3, 40)
        .expect("repairing3");
    assert_eq!(repairs, 0);
    assert_eq!(w0 & 0x0000_FFFF_FFFF_FFFF, 40);
    assert_eq!(w1 >> 60, 0x8, "large-immortal discriminator");
    assert_eq!(decode(&image, w0, w1), long);
}

/// Regression: modelled __DataStorage layout + Data bridges in
/// both directions (storage form), and dyld image enumeration.
#[test]
fn data_storage_bridge_and_dyld_images() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    // initWithBytes storage: header 32 bytes, bytes at +32.
    let src = image.host_malloc(16);
    image.memory.write_bytes(src, b"hello-data").expect("src");
    let storage = image.data_storage_init_with_bytes(src, 10, 0);
    assert_ne!(storage, 0);
    assert_eq!(image.data_storage_bytes(storage), storage + 32);
    assert_eq!(image.data_storage_length(storage), 10);
    assert_eq!(image.data_storage_offset(storage), 0);
    assert_eq!(
        image.memory.read_bytes(storage + 32, 10).expect("bytes"),
        b"hello-data"
    );
    // NSData -> Data -> NSData round-trip through the bridges.
    let isa = image.external_class("NSData").expect("nsdata class");
    let buffer = image.host_malloc(16);
    image
        .memory
        .write_bytes(buffer, b"hello-data")
        .expect("buf");
    let nsdata = image.host_malloc(32);
    image.memory.write_u64(nsdata, isa).expect("isa");
    image
        .memory
        .write_u64(nsdata + 16, buffer)
        .expect("bytes ptr");
    image.memory.write_u64(nsdata + 24, 10).expect("len");
    let (w0, w1, w2) = image.data_unconditionally_bridge(nsdata);
    assert_eq!(w2, 0);
    assert_eq!(w0, 10 << 32);
    assert_eq!(w1 >> 62, 1, "storage form tag");
    let back = image
        .data_bridge_to_objective_c(w0, w1)
        .expect("bridge back");
    assert_eq!(image.memory.read_u64(back + 24).expect("len2"), 10);
    let back_ptr = image.memory.read_u64(back + 16).expect("ptr2");
    assert_eq!(
        image.memory.read_bytes(back_ptr, 10).expect("bytes2"),
        b"hello-data"
    );
    // dyld images: synth fixture is image 0 with slide 0.
    assert!(image.dyld_image_count() >= 1);
    assert_ne!(image.dyld_image_header(0), 0);
    assert_eq!(image.dyld_image_slide(0), 0);
    assert_eq!(image.dyld_image_header(999), 0);
    let name_ptr = image.dyld_image_name(0);
    assert_eq!(
        image.memory.read_cstring(name_ptr).as_deref(),
        Some("synth")
    );
}

/// Regression: TLS bootstrap installs the fast thunk (descriptor
/// word0) and stores the block at descriptor+16; the fast thunk
/// returns the same block on repeated calls. Also covers selector
/// interning identity.
#[test]
fn tlv_fast_thunk_and_selector_interning() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let desc = image.host_malloc(32);
    let block = image.tlv_bootstrap(desc).expect("bootstrap");
    assert_ne!(block, 0);
    assert_eq!(image.memory.read_u64(desc + 16).expect("data"), block);
    let thunk = image.memory.read_u64(desc).expect("thunk");
    assert_ne!(thunk, 0);
    assert_ne!(thunk, block, "thunk replaced, not overwritten by data");
    assert_eq!(image.tlv_fast_thunk(desc), block);
    assert_eq!(
        image.tlv_bootstrap(desc).expect("again"),
        block,
        "bootstrap is idempotent"
    );
    let name = image.host_malloc(16);
    image
        .memory
        .write_bytes(name, b"someSelector:\0")
        .expect("sel name");
    let sel1 = image.sel_register_name(name);
    let sel2 = image.sel_register_name(name);
    assert_ne!(sel1, 0);
    assert_eq!(sel1, sel2, "selector identity is interned");
    assert_eq!(image.sel_get_name(sel1), sel1);
}

/// Regression: device/OS identity comes from the centralized
/// profile (sysctl hw.model, ProcessInfo version, UIScreen
/// geometry/scale/refresh, UIDevice strings), and modelled
/// UIWindow creation is tracked (frame, root VC, key window).
#[test]
fn device_profile_identity_and_window() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let sel = |image: &mut LoadedImage, name: &str| -> u64 {
        let mut bytes = name.as_bytes().to_vec();
        bytes.push(0);
        let ptr = image.host_malloc(bytes.len() as u64);
        image.memory.write_bytes(ptr, &bytes).expect("sel");
        ptr
    };
    let fp = [0.0; 4];
    // sysctlbyname hw.model / kern.osversion from the profile.
    let name_ptr = image.host_malloc(16);
    image
        .memory
        .write_bytes(name_ptr, b"hw.model\0")
        .expect("name");
    let out = image.host_malloc(64);
    let out_len = image.host_malloc(8);
    image.memory.write_u64(out_len, 64).expect("len");
    assert_eq!(image.sysctlbyname(name_ptr, out, out_len), 0);
    assert_eq!(
        image.memory.read_bytes(out, 11).expect("hw.model"),
        b"iPhone19,7\0".to_vec()
    );
    // ProcessInfo version from the profile (27.2.0).
    let pi_cls = image.external_class("NSProcessInfo").expect("pi class");
    let pi_sel = sel(&mut image, "processInfo");
    let pi = image.objc_msg_send(pi_cls, pi_sel, false, fp, 0, 0, 0, 0, 0);
    assert_ne!(pi, 0);
    let sret = image.host_malloc(32);
    let ver_sel = sel(&mut image, "operatingSystemVersion");
    image.objc_msg_send(pi, ver_sel, false, fp, sret, 0, 0, 0, 0);
    assert_eq!(image.memory.read_u64(sret).expect("major"), 27);
    assert_eq!(image.memory.read_u64(sret + 8).expect("minor"), 2);
    assert_eq!(image.memory.read_u64(sret + 16).expect("patch"), 0);
    // UIScreen: bounds/scale/nativeBounds/refresh from the profile.
    let screen = image.uiscreen();
    let bounds_sel = sel(&mut image, "bounds");
    image.objc_msg_send(screen, bounds_sel, false, fp, sret, 0, 0, 0, 0);
    let vals: Vec<f64> = (0..4)
        .map(|i| f64::from_bits(image.memory.read_u64(sret + i * 8).expect("bound")))
        .collect();
    assert_eq!(vals, vec![0.0, 0.0, 440.0, 956.0]);
    let scale_sel = sel(&mut image, "scale");
    assert_eq!(
        image.objc_msg_send(screen, scale_sel, false, fp, 0, 0, 0, 0, 0),
        3.0f64.to_bits()
    );
    let fps_sel = sel(&mut image, "maximumFramesPerSecond");
    assert_eq!(
        image.objc_msg_send(screen, fps_sel, false, fp, 0, 0, 0, 0, 0),
        120
    );
    // UIDevice identity strings.
    let dev_cls = image.external_class("UIDevice").expect("dev class");
    let cur_sel = sel(&mut image, "currentDevice");
    let dev = image.objc_msg_send(dev_cls, cur_sel, false, fp, 0, 0, 0, 0, 0);
    assert_ne!(dev, 0);
    let ver_str_sel = sel(&mut image, "systemVersion");
    let ver_str = image.objc_msg_send(dev, ver_str_sel, false, fp, 0, 0, 0, 0, 0);
    assert_eq!(image.string_object_text(ver_str), "27.2");
    // UIWindow tracking: initWithFrame -> root VC -> key window.
    let win_cls = image.external_class("UIWindow").expect("window class");
    let win = image.alloc_object(win_cls).expect("window");
    let init_sel = sel(&mut image, "initWithFrame:");
    let frame_fp = [0.0, 0.0, 440.0, 956.0];
    assert_eq!(
        image.objc_msg_send(win, init_sel, false, frame_fp, 0, 0, 0, 0, 0),
        win
    );
    let vc_cls = image.external_class("UIViewController").expect("vc class");
    let vc = image.alloc_object(vc_cls).expect("vc");
    let root_sel = sel(&mut image, "setRootViewController:");
    image.objc_msg_send(win, root_sel, false, fp, 0, vc, 0, 0, 0);
    let key_sel = sel(&mut image, "makeKeyAndVisible");
    image.objc_msg_send(win, key_sel, false, fp, 0, 0, 0, 0, 0);
    assert_eq!(image.key_window(), Some(win));
    assert_eq!(image.key_window_root(), Some(vc));
}

/// Regression: `_StringGuts.grow` reallocates preserving
/// contents/count, and `String.append` concatenates through the
/// Swift 6 pair encoding (scene-connect string building).
#[test]
fn init_with_data_copies_bytes_and_length() {
    // Regression: NSData initWithData: fell through to the generic
    // init arm, leaving the receiver empty; Rust core init then
    // deserialized an empty config. It must copy bytes+length from
    // the argument modelled NSData into an independent buffer.
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let isa = image.external_class("NSData").expect("NSData class");
    let make_nsdata = |image: &mut LoadedImage, bytes: &[u8]| -> u64 {
        let buf = image.host_malloc(bytes.len().max(1) as u64);
        image.memory.write_bytes(buf, bytes).expect("buf");
        let obj = image.host_malloc(32);
        image.memory.write_u64(obj, isa).expect("isa");
        image.memory.write_u64(obj + 16, buf).expect("bytes ptr");
        image
            .memory
            .write_u64(obj + 24, bytes.len() as u64)
            .expect("len");
        obj
    };
    let src = make_nsdata(&mut image, b"hello-config");
    let dst = make_nsdata(&mut image, b"");
    let name_ptr = image.host_malloc(32);
    image
        .memory
        .write_bytes(name_ptr, b"initWithData:\0")
        .expect("sel name");
    let sel = image.sel_register_name(name_ptr);
    let ret = image.objc_msg_send(dst, sel, false, [0.0; 4], 0, src, 0, 0, 0);
    assert_eq!(ret, dst);
    assert_eq!(image.memory.read_u64(dst + 24).expect("dst len"), 12);
    let dst_buf = image.memory.read_u64(dst + 16).expect("dst buf");
    assert_ne!(dst_buf, image.memory.read_u64(src + 16).expect("src buf"));
    let copied = image.memory.read_bytes(dst_buf, 12).expect("dst bytes");
    assert_eq!(copied, b"hello-config");
    // Independent copy: mutating the source afterwards does not
    // affect the destination.
    let src_buf = image.memory.read_u64(src + 16).expect("src buf");
    image
        .memory
        .write_bytes(src_buf, b"HELLO-CONFIG")
        .expect("mutate");
    let copied2 = image.memory.read_bytes(dst_buf, 12).expect("dst bytes2");
    assert_eq!(copied2, b"hello-config");
}

#[test]
fn clock_gettime_accepts_darwin_monotonic_ids() {
    // Regression: Darwin CLOCK_UPTIME_RAW (8) returned -1,
    // making Rust std's Timespec::new unwrap panic. Valid ids
    // are exactly Apple's enum {0, 4, 5, 6, 8, 9, 12, 16}
    // (Libc sys/_time.h), writing a valid {sec>=0, 0<=nsec<1e9}
    // timespec; other ids fail with errno EINVAL (22).
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let tp = image.host_malloc(16);
    for clk in [0u64, 4, 5, 6, 8, 9, 12, 16] {
        assert_eq!(image.write_timespec(clk, tp), 0, "clk={clk}");
        let sec = image.memory.read_u64(tp).expect("sec") as i64;
        let nsec = image.memory.read_u64(tp + 8).expect("nsec");
        assert!(sec >= 0, "clk={clk} sec={sec}");
        assert!(nsec < 1_000_000_000, "clk={clk} nsec={nsec}");
    }
    for clk in [1u64, 2, 3, 7, 99] {
        assert_eq!(image.write_timespec(clk, tp), u64::MAX, "clk={clk}");
        let cell = image.errno_ptr();
        assert_eq!(image.memory.read_u64(cell).expect("errno"), 22, "clk={clk}");
    }
}

#[test]
fn thread_tls_and_errno_isolation() {
    // Per-thread TLS blocks and errno cells: spawned thread
    // must not observe main thread's TLS contents or errno.
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let desc = image.host_malloc(32);
    let main_block = image.tlv_bootstrap(desc).expect("main tls block");
    image
        .memory
        .write_u64(main_block, 0xAAAA)
        .expect("write main tls");
    let main_errno = image.errno_ptr();
    image.memory.write_u64(main_errno, 22).expect("set errno");
    let out = image.host_malloc(8);
    assert_eq!(image.pthread_create(out, 0, 0x1000, 0), 0);
    let handle = image.memory.read_u64(out).expect("handle");
    assert_ne!(handle, 0);
    image.set_current_thread(handle);
    let spawn_block = image.tlv_block_for(desc).expect("spawn tls block");
    assert_ne!(spawn_block, main_block);
    assert_eq!(image.memory.read_u64(spawn_block).expect("spawn tls"), 0);
    let spawn_errno = image.errno_ptr();
    assert_ne!(spawn_errno, main_errno);
    assert_eq!(image.memory.read_u64(spawn_errno).expect("spawn errno"), 0);
    image
        .memory
        .write_u64(spawn_block, 0xBBBB)
        .expect("write spawn tls");
    image.set_current_thread(0);
    assert_eq!(
        image.memory.read_u64(main_block).expect("main tls again"),
        0xAAAA
    );
    assert_eq!(
        image.memory.read_u64(main_errno).expect("main errno again"),
        22
    );
}

#[test]
fn thread_mutex_block_and_wake() {
    // Contended mutex_lock blocks (pending_block set); unlock
    // transfers ownership to the waiter and queues resume 0.
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let mutex = image.host_malloc(64);
    assert_eq!(image.mutex_init(mutex, 0), 0);
    assert_eq!(
        image.mutex_lock(mutex),
        crate::loader::threads::BlockOutcome::Done(0)
    );
    let out = image.host_malloc(8);
    assert_eq!(image.pthread_create(out, 0, 0x1000, 0), 0);
    let handle = image.memory.read_u64(out).expect("handle");
    image.set_current_thread(handle);
    assert_eq!(
        image.mutex_lock(mutex),
        crate::loader::threads::BlockOutcome::Blocked
    );
    assert_eq!(
        image.take_pending_block(),
        Some(crate::loader::threads::BlockKey::Mutex(mutex))
    );
    assert!(image.thread_is_blocked(handle));
    image.set_current_thread(0);
    assert_eq!(image.mutex_unlock(mutex), 0);
    assert!(!image.thread_is_blocked(handle));
    assert_eq!(image.take_resume_code(handle), Some(0));
    // Ownership transferred: spawned thread can now unlock.
    image.set_current_thread(handle);
    assert_eq!(image.mutex_unlock(mutex), 0);
}

#[test]
fn thread_join_and_semaphore_handoff() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    // Join blocks until the target exits, then writes exit code.
    let out = image.host_malloc(8);
    assert_eq!(image.pthread_create(out, 0, 0x1000, 0), 0);
    let handle = image.memory.read_u64(out).expect("handle");
    let retval = image.host_malloc(8);
    assert_eq!(
        image.pthread_join(handle, retval),
        crate::loader::threads::BlockOutcome::Blocked
    );
    assert_eq!(
        image.take_pending_block(),
        Some(crate::loader::threads::BlockKey::Join(handle))
    );
    image.set_current_thread(handle);
    image.thread_exit_current(0x1234);
    image.take_pending_exit();
    assert!(!image.thread_is_blocked(0));
    assert_eq!(image.take_resume_code(0), Some(0));
    assert_eq!(image.memory.read_u64(retval).expect("retval"), 0x1234);
    image.set_current_thread(0);
    // Dispatch semaphore: wait blocks at count 0, signal hands off.
    let sem = image.dispatch_semaphore_create(0);
    assert_ne!(sem, 0);
    assert_eq!(
        image.dispatch_semaphore_wait2(sem, u64::MAX),
        crate::loader::threads::BlockOutcome::Blocked
    );
    assert_eq!(
        image.take_pending_block(),
        Some(crate::loader::threads::BlockKey::DispatchSemaphore(sem))
    );
    assert_eq!(image.dispatch_semaphore_signal(sem), 1);
    assert_eq!(image.take_resume_code(0), Some(0));
    // Count unchanged by handoff: next wait still blocks.
    assert_eq!(
        image.dispatch_semaphore_wait2(sem, 0),
        crate::loader::threads::BlockOutcome::Done(1)
    );
}

#[test]
fn engine_self_branch_respects_budget() {
    // Diagnostic: single-insn self-branch block must exit via
    // the budget gate (EXIT_BUDGET), not loop host-side forever.
    let words = [synth::branch(false, 0)];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    engine.config.max_instructions = 1000;
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::BudgetExceeded),
        "{outcome}"
    );
}

#[test]
fn engine_runs_spawned_thread_under_quantum() {
    // Main thread spins forever; scheduling quantum must run
    // the spawned thread, which stores a marker and returns.
    // Layout: [0]=b . (main spin), [1..]=start routine.
    let words = [
        synth::branch(false, 0),
        synth::movz(true, 0x77, 0, 2),
        synth::ldst_unsigned(3, 0, 0, 0, 2), // str x2,[x0]
        synth::ret(),
    ];
    let (mut image, entry) = image_from_words(&words);
    let counter = image.host_malloc(8);
    let out = image.host_malloc(8);
    assert_eq!(image.pthread_create(out, 0, entry + 4, counter), 0);
    let mut engine = DynEngine::new(image).expect("engine");
    engine.config.max_instructions = 2_000_000;
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::BudgetExceeded),
        "{outcome}"
    );
    assert_eq!(
        engine
            .ctx()
            .image
            .memory
            .read_u64(counter)
            .expect("counter"),
        0x77
    );
}

#[test]
fn string_append_and_grow() {
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let src = image.host_malloc(16);
    image.memory.write_bytes(src, b"hel").expect("src");
    let (w0, w1, _) = image.string_from_utf8_repairing(src, 3).expect("pair");
    let struct_ptr = image.host_malloc(16);
    image.memory.write_u64(struct_ptr, w0).expect("w0");
    image.memory.write_u64(struct_ptr + 8, w1).expect("w1");
    let src2 = image.host_malloc(16);
    image.memory.write_bytes(src2, b"lo").expect("src2");
    let (ow0, ow1, _) = image.string_from_utf8_repairing(src2, 2).expect("pair2");
    image.string_append(struct_ptr, ow0, ow1);
    let r0 = image.memory.read_u64(struct_ptr).expect("rw0");
    let r1 = image.memory.read_u64(struct_ptr + 8).expect("rw1");
    assert_eq!(image.decode_string_pair(r0, r1).expect("decode"), b"hello");
    // Grow by 5, then append manually at the buffer tail.
    image.string_guts_grow(struct_ptr, 5);
    let g0 = image.memory.read_u64(struct_ptr).expect("gw0");
    let g1 = image.memory.read_u64(struct_ptr + 8).expect("gw1");
    assert_eq!(image.decode_string_pair(g0, g1).expect("decode2"), b"hello");
    let start = (g1 & 0x0FFF_FFFF_FFFF_FFFF) + 32;
    image.memory.write_bytes(start + 5, b"world").expect("tail");
    image
        .memory
        .write_u64(struct_ptr, (g0 & !0x0000_FFFF_FFFF_FFFF) | 10)
        .expect("count");
    let f0 = image.memory.read_u64(struct_ptr).expect("fw0");
    let f1 = image.memory.read_u64(struct_ptr + 8).expect("fw1");
    assert_eq!(
        image.decode_string_pair(f0, f1).expect("decode3"),
        b"helloworld"
    );
}

/// Regression: arena flush at a dispatcher boundary clears the
/// block cache and resets linkage allocation, and execution
/// recompiles correctly afterwards (unbounded guest execution
/// must not die with "linkage slots exhausted").
#[test]
fn arena_flush_recompiles_cleanly() {
    let (image, entry) = image_from_words(&multiblock_words());
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert!(!engine.cache.is_empty());
    engine.flush_arena().expect("flush");
    assert!(engine.cache.is_empty());
    assert_eq!(engine.next_slot, 0);
    assert_eq!(engine.arena.cursor(), engine.epi_len);
    let mut st2 = GuestState::default();
    let outcome2 = engine.run(entry, &mut st2);
    assert!(
        matches!(outcome2, EngineOutcome::MainReturned),
        "{outcome2}"
    );
    assert_eq!(st2.x[0], 1275);
    assert_eq!(engine.stats.fallback_count, 0);
}

// ---- Cycle 18: specification-derived atomic tests (DDI0487) ----
// These assert architectural semantics (result registers, widths,
// reservation behaviour), not merely backend parity.

fn cas_word(size: u32, rs: u32, rt: u32, rn: u32) -> u32 {
    (size << 30) | (0x08 << 24) | (1 << 23) | (1 << 21) | (rs << 16) | (31 << 10) | (rn << 5) | rt
}
fn casp_word(sz: u32, rs: u32, rt: u32, rn: u32) -> u32 {
    (sz << 30) | (0x08 << 24) | (1 << 21) | (rs << 16) | (31 << 10) | (rn << 5) | rt
}
fn ldxr_word(size: u32, rt: u32, rn: u32) -> u32 {
    (size << 30) | (0x08 << 24) | (1 << 22) | (31 << 16) | (31 << 10) | (rn << 5) | rt
}
fn stxr_word(size: u32, rs: u32, rt: u32, rn: u32) -> u32 {
    (size << 30) | (0x08 << 24) | (rs << 16) | (31 << 10) | (rn << 5) | rt
}
fn ldxp_word(size: u32, rt: u32, rt2: u32, rn: u32) -> u32 {
    (size << 30) | (0x08 << 24) | (1 << 22) | (1 << 21) | (31 << 16) | (rt2 << 10) | (rn << 5) | rt
}
fn stxp_word(size: u32, rs: u32, rt: u32, rt2: u32, rn: u32) -> u32 {
    (size << 30) | (0x08 << 24) | (1 << 21) | (rs << 16) | (rt2 << 10) | (rn << 5) | rt
}
fn mov64(rd: u32, v: u64) -> Vec<u32> {
    vec![
        synth::movz(true, (v & 0xFFFF) as u16, 0, rd),
        synth::movk(true, ((v >> 16) & 0xFFFF) as u16, 1, rd),
        synth::movk(true, ((v >> 32) & 0xFFFF) as u16, 2, rd),
        synth::movk(true, ((v >> 48) & 0xFFFF) as u16, 3, rd),
    ]
}
fn mov32(rd: u32, v: u32) -> Vec<u32> {
    vec![
        synth::movz(false, (v & 0xFFFF) as u16, 0, rd),
        synth::movk(false, ((v >> 16) & 0xFFFF) as u16, 1, rd),
    ]
}
fn str_x(rt: u32, rn: u32, byte_off: u32) -> u32 {
    synth::ldst_unsigned(3, 0, byte_off / 8, rn, rt)
}
fn ldr_x(rt: u32, rn: u32, byte_off: u32) -> u32 {
    synth::ldst_unsigned(3, 1, byte_off / 8, rn, rt)
}

#[test]
fn cas32_success_loaded_value_returns_in_rs_not_rt() {
    // DDI0487: CAS compares Rs, stores Rt on match, writes the
    // loaded value back to Rs (zero-extended); Rt is unchanged.
    let mut w = vec![synth::mov_reg(5, 0)];
    w.extend(mov32(1, 0x1122_3344));
    w.extend(mov32(2, 0xAABB_CCDD));
    w.push(cas_word(2, 1, 2, 5));
    w.push(str_x(1, 5, 16));
    w.push(str_x(2, 5, 24));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(64);
    image.memory.write_u64(cell, 0x1122_3344).expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("cell"), 0xAABB_CCDD);
    assert_eq!(img.memory.read_u64(cell + 16).expect("rs"), 0x1122_3344);
    assert_eq!(img.memory.read_u64(cell + 24).expect("rt"), 0xAABB_CCDD);
    assert_eq!(engine.stats.fallback_count, 0);
}

#[test]
fn cas32_failure_leaves_memory_and_rt_untouched() {
    let mut w = vec![synth::mov_reg(5, 0)];
    w.extend(mov32(1, 0xDEAD_BEEF));
    w.extend(mov32(2, 0xAABB_CCDD));
    w.push(cas_word(2, 1, 2, 5));
    w.push(str_x(1, 5, 16));
    w.push(str_x(2, 5, 24));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(64);
    image.memory.write_u64(cell, 0x1122_3344).expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("cell"), 0x1122_3344);
    assert_eq!(img.memory.read_u64(cell + 16).expect("rs"), 0x1122_3344);
    assert_eq!(img.memory.read_u64(cell + 24).expect("rt"), 0xAABB_CCDD);
}

#[test]
fn casb_byte_compare_and_zeroextended_writeback() {
    // CASB: compare/store low byte only; Rs gets the loaded byte
    // zero-extended into W(Rs); Rt keeps its full previous value.
    let mut w = vec![synth::mov_reg(5, 0)];
    w.extend(mov32(1, 0x142));
    w.extend(mov32(2, 0x1FF));
    w.push(cas_word(0, 1, 2, 5));
    w.push(str_x(1, 5, 16));
    w.push(str_x(2, 5, 24));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(64);
    image.memory.write_u64(cell, 0x42).expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("cell") & 0xFF, 0xFF);
    assert_eq!(img.memory.read_u64(cell + 16).expect("rs"), 0x42);
    assert_eq!(img.memory.read_u64(cell + 24).expect("rt"), 0x1FF);
}

#[test]
fn casp64_pair_compare_store_and_writeback() {
    let mut w = vec![synth::mov_reg(6, 0)];
    w.extend(mov64(2, 0x1111_2222_3333_4444));
    w.extend(mov64(3, 0x5555_6666_7777_8888));
    w.extend(mov64(4, 0xAAAA_BBBB_CCCC_DDDD));
    w.extend(mov64(5, 0x9999_8888_7777_6666));
    w.push(casp_word(1, 2, 4, 6));
    w.push(str_x(2, 6, 32));
    w.push(str_x(3, 6, 40));
    w.push(str_x(4, 6, 48));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(96);
    image
        .memory
        .write_u64(cell, 0x1111_2222_3333_4444)
        .expect("seed lo");
    image
        .memory
        .write_u64(cell + 8, 0x5555_6666_7777_8888)
        .expect("seed hi");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(
        img.memory.read_u64(cell).expect("lo"),
        0xAAAA_BBBB_CCCC_DDDD
    );
    assert_eq!(
        img.memory.read_u64(cell + 8).expect("hi"),
        0x9999_8888_7777_6666
    );
    assert_eq!(
        img.memory.read_u64(cell + 32).expect("rs"),
        0x1111_2222_3333_4444
    );
    assert_eq!(
        img.memory.read_u64(cell + 40).expect("rs1"),
        0x5555_6666_7777_8888
    );
    assert_eq!(
        img.memory.read_u64(cell + 48).expect("rt"),
        0xAAAA_BBBB_CCCC_DDDD
    );
}

#[test]
fn ldxr_stxr_success_and_clrex_failure() {
    // Success: LDXR then STXR in the same slice stores, status 0.
    let mut w = vec![synth::mov_reg(5, 0), ldxr_word(3, 1, 5)];
    w.extend(mov64(2, 0xCAFE_F00D));
    w.push(stxr_word(3, 3, 2, 5));
    w.push(str_x(3, 5, 16));
    w.push(str_x(1, 5, 24));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(64);
    image.memory.write_u64(cell, 0x1234).expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("cell"), 0xCAFE_F00D);
    assert_eq!(img.memory.read_u64(cell + 16).expect("status"), 0);
    assert_eq!(img.memory.read_u64(cell + 24).expect("loaded"), 0x1234);

    // Failure: CLREX between LDXR and STXR clears the reservation;
    // STXR writes nothing and reports status 1.
    let mut w = vec![synth::mov_reg(5, 0), ldxr_word(3, 1, 5), 0xD503_3F5F];
    w.extend(mov64(2, 0xCAFE_F00D));
    w.push(stxr_word(3, 3, 2, 5));
    w.push(str_x(3, 5, 16));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(64);
    image.memory.write_u64(cell, 0x1234).expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("cell"), 0x1234);
    assert_eq!(img.memory.read_u64(cell + 16).expect("status"), 1);
}

#[test]
fn exclusive_pair_sizes_32_and_64() {
    // size=2: two 32-bit elements (zero-extended loads);
    // size=3: two 64-bit elements. STXP after LDXP succeeds.
    let mut w = vec![synth::mov_reg(5, 0), ldxp_word(2, 1, 2, 5)];
    w.push(str_x(1, 5, 32));
    w.push(str_x(2, 5, 40));
    w.push(ldxp_word(3, 3, 4, 5));
    w.push(str_x(3, 5, 48));
    w.push(str_x(4, 5, 56));
    w.extend(mov32(6, 0x5566_7788));
    w.extend(mov32(7, 0x99AA_BBCC));
    w.push(ldxp_word(2, 9, 10, 5));
    w.push(stxp_word(2, 8, 6, 7, 5));
    w.push(str_x(8, 5, 64));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(96);
    image
        .memory
        .write_u64(cell, 0x1122_3344_AABB_CCDD)
        .expect("seed lo");
    image.memory.write_u64(cell + 8, 0x99).expect("seed hi");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell + 32).expect("w1"), 0xAABB_CCDD);
    assert_eq!(img.memory.read_u64(cell + 40).expect("w2"), 0x1122_3344);
    assert_eq!(
        img.memory.read_u64(cell + 48).expect("x3"),
        0x1122_3344_AABB_CCDD
    );
    assert_eq!(img.memory.read_u64(cell + 56).expect("x4"), 0x99);
    assert_eq!(img.memory.read_u64(cell + 64).expect("status"), 0);
    assert_eq!(
        img.memory.read_u64(cell).expect("lo32"),
        0x99AA_BBCC_5566_7788
    );
}

#[test]
fn exclusive_cross_thread_interference_fails_stxr() {
    // Deterministic: spawned thread reserves, flags, then spins
    // past one quantum; main performs an interfering store; the
    // spawned thread's STXR must fail (status 1, no store).
    let mut main_w = vec![
        synth::mov_reg(5, 0),
        synth::add_sub_imm(true, false, false, 64, false, 5, 5),
        ldr_x(1, 5, 0),
        synth::cbz(true, -1, 1),
    ];
    main_w.extend(mov64(3, 0xDEAD_BEEF_CAFE_F00D));
    main_w.push(str_x(3, 0, 0));
    main_w.push(synth::branch(false, 0));
    let thread_start_idx = main_w.len();
    let mut tw = vec![synth::mov_reg(5, 0), ldxr_word(3, 1, 5)];
    tw.extend(mov64(2, 1));
    tw.push(synth::add_sub_imm(true, false, false, 64, false, 5, 6));
    tw.push(str_x(2, 6, 0));
    tw.extend(mov64(3, 60_000));
    tw.push(synth::add_sub_imm(true, true, true, 1, false, 3, 3));
    tw.push(synth::b_cond(1, -1));
    tw.extend(mov64(4, 0x777));
    tw.push(stxr_word(3, 7, 4, 5));
    tw.push(str_x(7, 0, 80));
    tw.push(synth::ret());
    let mut words = main_w;
    words.extend(tw);
    let (mut image, entry) = image_from_words(&words);
    let cell = image.host_malloc(128);
    image.memory.write_u64(cell, 0x1111).expect("seed");
    let out = image.host_malloc(8);
    assert_eq!(
        image.pthread_create(out, 0, entry + (thread_start_idx as u64) * 4, cell),
        0
    );
    let mut engine = DynEngine::new(image).expect("engine");
    engine.config.max_instructions = 4_000_000;
    let mut st = GuestState::default();
    st.x[0] = cell;
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::BudgetExceeded),
        "{outcome}"
    );
    let img = &engine.ctx().image;
    assert_eq!(
        img.memory.read_u64(cell).expect("cell"),
        0xDEAD_BEEF_CAFE_F00D
    );
    assert_eq!(img.memory.read_u64(cell + 80).expect("status"), 1);
    assert_eq!(engine.stats.fallback_count, 0);
}

#[test]
fn cas32_expected_upper_bits_are_ignored() {
    // Cycle-18.1 regression: the compare operand mask must be a
    // 32-bit AND (zero-extending), not a sign-extended 64-bit AND
    // with imm32 0xFFFFFFFF (which becomes an all-ones mask).
    // Rs carries garbage in its upper 32 bits; CAS32 compares only
    // the low word, and the Rs writeback is zero-extended.
    let mut w = vec![synth::mov_reg(5, 0)];
    w.extend(mov64(1, 0xDEAD_0000_1122_3344));
    w.extend(mov64(2, 0x1234_5678_9ABC_DEF0));
    w.push(cas_word(2, 1, 2, 5));
    w.push(str_x(1, 5, 16));
    w.push(str_x(2, 5, 24));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(64);
    image.memory.write_u64(cell, 0x1122_3344).expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("cell"), 0x9ABC_DEF0);
    assert_eq!(img.memory.read_u64(cell + 16).expect("rs"), 0x1122_3344);
    assert_eq!(
        img.memory.read_u64(cell + 24).expect("rt"),
        0x1234_5678_9ABC_DEF0
    );
}

#[test]
fn casp32_expected_upper_bits_are_ignored() {
    let mut w = vec![synth::mov_reg(6, 0)];
    w.extend(mov64(2, 0xAAAA_0000_1111_1111));
    w.extend(mov64(3, 0xBBBB_0000_2222_2222));
    w.extend(mov32(4, 0x3333_3333));
    w.extend(mov32(5, 0x4444_4444));
    w.push(casp_word(0, 2, 4, 6));
    w.push(str_x(2, 6, 32));
    w.push(str_x(3, 6, 40));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(96);
    image
        .memory
        .write_u64(cell, 0x2222_2222_1111_1111)
        .expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(
        img.memory.read_u64(cell).expect("pair"),
        0x4444_4444_3333_3333
    );
    assert_eq!(img.memory.read_u64(cell + 32).expect("rs"), 0x1111_1111);
    assert_eq!(img.memory.read_u64(cell + 40).expect("rs1"), 0x2222_2222);
}

#[test]
fn ldxp_stxp_second_register_xzr() {
    // LDXP/STXP with Rt2=31 (XZR): legal pair encoding (size>=2);
    // the second element loads to / stores from XZR (discarded/0).
    let mut w = vec![synth::mov_reg(5, 0), ldxp_word(3, 3, 31, 5)];
    w.push(str_x(3, 5, 32));
    w.extend(mov64(4, 0xFEED));
    w.push(stxp_word(3, 8, 4, 31, 5));
    w.push(str_x(8, 5, 40));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(96);
    image.memory.write_u64(cell, 0xABCD).expect("seed lo");
    image.memory.write_u64(cell + 8, 0x5555).expect("seed hi");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell + 32).expect("lo"), 0xABCD);
    assert_eq!(img.memory.read_u64(cell + 40).expect("status"), 0);
    assert_eq!(img.memory.read_u64(cell).expect("cell lo"), 0xFEED);
    assert_eq!(img.memory.read_u64(cell + 8).expect("cell hi"), 0);
}

#[test]
fn cmp_sp_immediate_reads_sp_not_zr() {
    // SD-18 (Cycle 19): Rn=31 is SP in ADD/SUB immediate even when
    // setting flags. ADDS X3, SP, #0 materialises SP itself; the
    // following SUBS XZR, SP, #0 must see nonzero SP (EQ false ->
    // CSEL picks 0xBB). Reading ZR would give X3=0 and EQ true.
    // (SP is the engine-set stack_top; a synthetic tiny SP would
    // trip the dispatcher's stack_floor check.)
    let w = vec![
        synth::add_sub_imm(true, false, true, 0, false, 31, 3),
        str_x(3, 0, 0),
        synth::add_sub_imm(true, true, true, 0, false, 31, 31),
        synth::movz(true, 0xAA, 0, 1),
        synth::movz(true, 0xBB, 0, 2),
        synth::csel(true, 0, 0, 2, 0, 1, 3),
        str_x(3, 0, 8),
        synth::ret(),
    ];
    let (mut image, entry) = image_from_words(&w);
    let top = image.memory.stack_top();
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("sp"), top);
    assert_eq!(img.memory.read_u64(cell + 8).expect("sel"), 0xBB);
}

#[test]
fn adds_extended_rn_is_sp_including_flags_form() {
    // ADDS extended register: Rn=31 is SP (DDI0487), even for the
    // flag-setting form. Result and CMP-style zero detection.
    let adds_ext =
        (1u32 << 31) | (1 << 29) | (0x0B << 24) | (1 << 21) | (4 << 16) | (2 << 13) | (31 << 5) | 3;
    let subs_ext_xzr = (1u32 << 31)
        | (1 << 30)
        | (1 << 29)
        | (0x0B << 24)
        | (1 << 21)
        | (4 << 16)
        | (2 << 13)
        | (31 << 5)
        | 31;
    let w = vec![
        adds_ext,
        str_x(3, 0, 0),
        subs_ext_xzr,
        synth::movz(true, 0xAA, 0, 1),
        synth::movz(true, 0xBB, 0, 2),
        synth::csel(true, 0, 0, 2, 0, 1, 3),
        str_x(3, 0, 8),
        synth::ret(),
    ];
    let (mut image, entry) = image_from_words(&w);
    let top = image.memory.stack_top();
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    st.x[4] = 0x10;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("sum"), top + 0x10);
    // Second instruction compared SP (stack_top) with 0x10 -> not zero.
    assert_eq!(img.memory.read_u64(cell + 8).expect("cmp"), 0xBB);
}

fn adc_word(sf: bool, sub: bool, s: bool, rm: u32, rn: u32, rd: u32) -> u32 {
    (u32::from(sf) << 31)
        | (u32::from(sub) << 30)
        | (u32::from(s) << 29)
        | (0xD0 << 21)
        | (rm << 16)
        | (rn << 5)
        | rd
}

#[test]
fn adc_consumes_carry_from_preceding_adds() {
    // ADDS WZR, W1(=0xFFFFFFFF), #1 sets C=1 (and Z=1); ADC then
    // computes W2 + W3 + C = 5 + 7 + 1 = 13.
    let w = vec![
        synth::movz(false, 0xFFFF, 0, 1),
        synth::movk(false, 0xFFFF, 1, 1),
        synth::add_sub_imm(false, false, true, 1, false, 1, 31),
        synth::movz(false, 5, 0, 2),
        synth::movz(false, 7, 0, 3),
        adc_word(false, false, false, 3, 2, 4),
        str_x(4, 0, 0),
        synth::ret(),
    ];
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("adc"), 13);
}

#[test]
fn adcs_carry_out_visible_to_csel() {
    // ADCS with C-in=1: MAX + MAX + 1 wraps to 0xFFFF...FE with
    // C=1,Z=0,N=1. CSEL CS picks the carry marker.
    let mut w = vec![];
    w.extend(mov64(2, u64::MAX));
    w.extend(mov64(3, u64::MAX));
    w.push(synth::add_sub_imm(true, false, true, 1, false, 2, 31));
    w.push(adc_word(true, false, true, 3, 2, 4));
    w.push(synth::movz(true, 0x111, 0, 6));
    w.push(synth::movz(true, 0x222, 0, 7));
    w.push(synth::csel(true, 0, 0, 7, 2, 6, 5));
    w.push(str_x(4, 0, 0));
    w.push(str_x(5, 0, 8));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    // MAX + MAX + C(1) = 2^65 - 1 -> low64 = MAX, carry-out 1.
    assert_eq!(img.memory.read_u64(cell).expect("adcs"), u64::MAX);
    assert_eq!(img.memory.read_u64(cell + 8).expect("sel"), 0x111);
}

#[test]
fn sbc_subtracts_borrow_when_carry_clear() {
    // SUBS XZR, XZR, #1 sets C=0 (borrow). SBC computes
    // Rn - Rm - (1-C): 10 - 3 - 1 = 6.
    // Then with C=1 (ADDS overflow): SBCS 3 - 10 - 0 = -7, C=0,
    // so CSEL CS falls through to the no-carry marker.
    let mut w = vec![
        synth::movz(true, 0, 0, 1),
        synth::add_sub_imm(true, true, true, 1, false, 1, 31),
        synth::movz(true, 10, 0, 2),
        synth::movz(true, 3, 0, 3),
        adc_word(true, true, false, 3, 2, 4),
        str_x(4, 0, 0),
    ];
    w.extend(mov64(1, u64::MAX));
    w.push(synth::add_sub_imm(true, false, true, 1, false, 1, 31));
    w.push(synth::movz(true, 3, 0, 2));
    w.push(synth::movz(true, 10, 0, 3));
    w.push(adc_word(true, true, true, 3, 2, 5));
    w.push(synth::movz(true, 0x111, 0, 6));
    w.push(synth::movz(true, 0x222, 0, 7));
    w.push(synth::csel(true, 0, 0, 7, 2, 6, 8));
    w.push(str_x(5, 0, 8));
    w.push(str_x(8, 0, 16));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("sbc"), 6);
    assert_eq!(img.memory.read_u64(cell + 8).expect("sbcs"), u64::MAX - 6);
    assert_eq!(img.memory.read_u64(cell + 16).expect("sel"), 0x222);
}

fn ccmp_reg_word(sf: bool, sub: bool, rm: u32, cond: u32, nzcv: u32, rn: u32) -> u32 {
    (u32::from(sf) << 31)
        | (u32::from(sub) << 30)
        | (1 << 29)
        | (0xD2 << 21)
        | (rm << 16)
        | (cond << 12)
        | (rn << 5)
        | nzcv
}
fn ccmn_imm_word(sf: bool, imm5: u32, cond: u32, nzcv: u32, rn: u32) -> u32 {
    (u32::from(sf) << 31)
        | (1 << 29)
        | (0xD2 << 21)
        | (imm5 << 16)
        | (cond << 12)
        | (1 << 11)
        | (rn << 5)
        | nzcv
}

#[test]
fn ccmp_taken_and_nztaken_paths() {
    // Taken (reg): flags from compare. Not-taken: flags = imm4.
    // CCMN immediate with AL: flags from the addition.
    let mut w = vec![
        synth::movz(true, 5, 0, 1),
        synth::add_sub_imm(true, true, true, 0, false, 1, 31), // cmp x1,x1 -> Z=1
        synth::movz(true, 7, 0, 3),
        synth::movz(true, 7, 0, 4),
        ccmp_reg_word(true, true, 4, 0, 0b1111, 3), // ccmp x3,x4,#15,eq (taken: 7-7 Z=1)
        synth::movz(true, 0xAA, 0, 6),
        synth::movz(true, 0xBB, 0, 7),
        synth::csel(true, 0, 0, 7, 0, 6, 5), // eq -> AA
        str_x(5, 0, 0),
        ccmp_reg_word(true, true, 4, 1, 0, 3), // ccmp x3,x4,#0,ne (not taken: NZCV=0)
        synth::csel(true, 0, 0, 7, 0, 6, 5),   // eq? Z=0 -> BB
        str_x(5, 0, 8),
    ];
    w.extend(mov64(3, u64::MAX));
    w.push(ccmn_imm_word(true, 1, 14, 0, 3)); // ccmn x3,#1,#0,al -> MAX+1=0: Z=1,C=1
    w.push(synth::csel(true, 0, 0, 7, 0, 6, 5)); // eq -> AA
    w.push(str_x(5, 0, 16));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("taken"), 0xAA);
    assert_eq!(img.memory.read_u64(cell + 8).expect("nztaken"), 0xBB);
    assert_eq!(img.memory.read_u64(cell + 16).expect("ccmn"), 0xAA);
    assert_eq!(engine.stats.fallback_count, 0);
}

fn dp2_word(sf: bool, opcode: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    (u32::from(sf) << 31) | (0xD6 << 21) | (rm << 16) | (opcode << 10) | (rn << 5) | rd
}

#[test]
fn sdiv32_overflow_wraps_and_zero_extends() {
    // SDIV W3, W1, W2 with W1=INT32_MIN, W2=-1: architectural
    // result is INT32_MIN (0x80000000) with upper bits zeroed --
    // the x86 idiv overflow path must not #DE and must not leave
    // sign-extension junk in the upper half. UDIV by XZR = 0.
    let mut w = vec![];
    w.extend(mov32(1, 0x8000_0000));
    w.extend(mov32(2, 0xFFFF_FFFF));
    w.push(dp2_word(false, 0b000011, 2, 1, 3));
    w.push(str_x(3, 0, 0));
    w.push(synth::movz(false, 5, 0, 4));
    w.push(dp2_word(false, 0b000010, 31, 4, 5));
    w.push(str_x(5, 0, 8));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("sdiv"), 0x8000_0000);
    assert_eq!(img.memory.read_u64(cell + 8).expect("udiv0"), 0);
}

#[test]
fn extr32_imm0_zero_extends() {
    // EXTR W3, W1, W1, #0 is a W-register copy: upper bits of the
    // source X register must not leak into the result.
    let extr0 = 0x1380_0000u32 | (1 << 16) | (1 << 5) | 3;
    let mut w = vec![];
    w.extend(mov64(1, 0xDEAD_0000_1122_3344));
    w.push(extr0);
    w.push(str_x(3, 0, 0));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("extr"), 0x1122_3344);
}

#[test]
fn sbfiz_sign_fill_at_full_width() {
    // SBFIZ X3, X1, #32, #32 (SBFM immr=32, imms=31): the field
    // lands at bits[63:32] with an empty sign-fill mask above
    // bit 63. Shifting the fill mask by 64 must yield 0 (x86
    // would mask the count to 0 and wrongly produce all-ones).
    let sbfiz =
        (1u32 << 31) | (0b100110 << 23) | (1 << 22) | (32 << 16) | (31 << 10) | (1 << 5) | 3;
    let mut w = vec![];
    w.extend(mov32(1, 0x8000_0000));
    w.push(sbfiz);
    w.push(str_x(3, 0, 0));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(
        img.memory.read_u64(cell).expect("sbfiz"),
        0x8000_0000_0000_0000
    );
}

fn dp1_word(sf: bool, opcode: u32, rn: u32, rd: u32) -> u32 {
    (u32::from(sf) << 31) | 0x5AC0_0000 | (opcode << 10) | (rn << 5) | rd
}

#[test]
fn dp1_rev64_and_cls_boundaries() {
    // REV64 reverses all byte lanes; CLS(0) = datasize-1 = 63;
    // CLS(INT64_MIN) = 0 (sign bit is the leading run).
    let mut w = vec![];
    w.extend(mov64(1, 0x0123_4567_89AB_CDEF));
    w.push(dp1_word(true, 3, 1, 2)); // rev x2, x1
    w.push(str_x(2, 0, 0));
    w.push(synth::movz(true, 0, 0, 1));
    w.push(dp1_word(true, 5, 1, 3)); // cls x3, x1
    w.push(str_x(3, 0, 8));
    w.extend(mov64(1, 0x8000_0000_0000_0000));
    w.push(dp1_word(true, 5, 1, 4)); // cls x4, x1
    w.push(str_x(4, 0, 16));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(
        img.memory.read_u64(cell).expect("rev"),
        0xEFCD_AB89_6745_2301
    );
    assert_eq!(img.memory.read_u64(cell + 8).expect("cls0"), 63);
    assert_eq!(img.memory.read_u64(cell + 16).expect("clsmin"), 0);
}

fn extr_word(sf: bool, rm: u32, imms: u32, rn: u32, rd: u32) -> u32 {
    (u32::from(sf) << 31)
        | 0x1380_0000
        | (u32::from(sf) << 22)
        | (rm << 16)
        | (imms << 10)
        | (rn << 5)
        | rd
}

#[test]
fn extr_distinct_operands_both_widths() {
    // DDI0487 EXTR: result = (Rm >> lsb) | (Rn << (datasize-lsb)),
    // operands masked to datasize first. Distinct Rn/Rm values
    // expose operand-order errors (Cycle-19.1).
    let mut w = vec![];
    w.extend(mov64(1, 0xDEAD_0000_1122_3345));
    w.extend(mov64(2, 0xCAFE_BABE_5566_7788));
    w.push(extr_word(false, 2, 8, 1, 3)); // W3 = (W2>>8)|(W1<<24)
    w.push(str_x(3, 0, 0));
    w.push(extr_word(false, 2, 0, 1, 4)); // W4 = W2
    w.push(str_x(4, 0, 8));
    w.push(extr_word(false, 2, 1, 1, 5)); // W5 = (W2>>1)|(W1<<31)
    w.push(str_x(5, 0, 16));
    w.push(extr_word(false, 2, 31, 1, 6)); // W6 = (W2>>31)|(W1<<1)
    w.push(str_x(6, 0, 24));
    w.extend(mov64(1, 0x0123_4567_89AB_CDEF));
    w.extend(mov64(2, 0xFEDC_BA98_7654_3210));
    w.push(extr_word(true, 2, 1, 1, 7)); // X7 = (X2>>1)|(X1<<63)
    w.push(str_x(7, 0, 32));
    w.push(extr_word(true, 2, 63, 1, 8)); // X8 = (X2>>63)|(X1<<1)
    w.push(str_x(8, 0, 40));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(64);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let _ = engine.run(entry, &mut st);
    let img = &engine.ctx().image;
    assert_eq!(img.memory.read_u64(cell).expect("e8"), 0x4555_6677);
    assert_eq!(img.memory.read_u64(cell + 8).expect("e0"), 0x5566_7788);
    assert_eq!(img.memory.read_u64(cell + 16).expect("e1"), 0xAAB3_3BC4);
    assert_eq!(img.memory.read_u64(cell + 24).expect("e31"), 0x2244_668A);
    assert_eq!(
        img.memory.read_u64(cell + 32).expect("x1"),
        0xFF6E_5D4C_3B2A_1908
    );
    assert_eq!(
        img.memory.read_u64(cell + 40).expect("x63"),
        0x0246_8ACF_1357_9BDF
    );
}

#[test]
fn rev32_64bit_form_reverses_each_half() {
    // REV32 Xd, Xn (sf=1, DP1 opcode 2) is valid: byte-reverse
    // within each 32-bit half independently.
    let mut w = vec![];
    w.extend(mov64(1, 0x0123_4567_89AB_CDEF));
    w.push(dp1_word(true, 2, 1, 2));
    w.push(str_x(2, 0, 0));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    let cell = image.host_malloc(32);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = cell;
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    let img = &engine.ctx().image;
    assert_eq!(
        img.memory.read_u64(cell).expect("rev32"),
        0x6745_2301_EFCD_AB89
    );
}

#[test]
fn vector_fmla_fused_lane0() {
    // FMLA V3.4S, V0.4S, V1.4S: the accumulator is Rd's previous
    // value (preset in V3 lane0 = c). Lane0 distinguishes fused
    // (2^-24) from unfused (0); lane1: 1*1+0 = 1.
    let fmla =
        (1u32 << 30) | (0b01110 << 24) | (1 << 21) | (1 << 16) | (0b11001 << 11) | (1 << 10) | 3;
    let words = [fmla, synth::ret()];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.v[0] = u128::from(0x3F80_0800u32) | (u128::from(0x3F80_0000u32) << 32);
    st.v[1] = u128::from(0x3F80_0800u32) | (u128::from(0x3F80_0000u32) << 32);
    st.v[3] = u128::from(0xBF80_1000u32);
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.v[3] as u32, 0x3380_0000, "fmla lane0 fused");
    assert_eq!((st.v[3] >> 32) as u32, 0x3F80_0000, "fmla lane1");
}

#[test]
fn fpcr_fpsr_engine_entry_and_epilogue_capture() {
    // Engine path: MSR FPCR (RP) + MRS readback, FDIV by zero, MRS
    // FPSR same block (DZC via merge), epilogue merge into state.
    let words = [
        synth::msr_fpcr(0),
        synth::mrs_fpcr(1),
        synth::fp_dp2(1, 1, 1, 2, 3), // fdiv d3, d2, d1
        synth::mrs_fpsr(4),
        synth::ret(),
    ];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = 0x0040_0000; // RMode=01 (RP)
    st.v[2] = u128::from(1.0f64.to_bits());
    st.v[1] = 0;
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[1], 0x0040_0000, "FPCR readback");
    assert_eq!(st.fpcr, 0x0040_0000, "fpcr in state");
    assert_ne!(st.x[4] & u64::from(crate::isa::FPSR_DZC), 0, "MRS FPSR DZC");
    assert_ne!(st.fpsr & crate::isa::FPSR_DZC, 0, "epilogue merge DZC");
}

#[test]
fn fpsr_msr_stale_flags_chained_and_exit_cycle20_1() {
    // Chained-block path: FDIV in block 1 (ends with a branch),
    // MSR FPSR,XZR + MRS in the chained block 2. The label-0
    // capture at block 2 entry merges DZC correctly, then MSR
    // must clear both the register and MXCSR so the MRS (and the
    // epilogue merge at RET) read 0.
    let words = [
        synth::fp_dp2(1, 1, 1, 0, 2), // fdiv d2, d0, d1
        synth::branch(false, 2),      // b +8 -> index 3
        synth::movz(true, 9, 0, 9),   // skipped filler
        synth::msr_fpsr(31),
        synth::mrs_fpsr(2),
        synth::ret(),
    ];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.v[0] = u128::from(1.0f64.to_bits());
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[2], 0, "chained MRS after MSR reads 0");
    assert_eq!(st.fpsr, 0, "epilogue merge must not resurrect DZC");
    // Dispatcher-exit path: clear as the last action before RET.
    let words2 = [
        synth::fp_dp2(1, 1, 1, 0, 2),
        synth::msr_fpsr(31),
        synth::ret(),
    ];
    let (image2, entry2) = image_from_words(&words2);
    let mut engine2 = DynEngine::new(image2).expect("engine");
    let mut st2 = GuestState::default();
    st2.v[0] = u128::from(1.0f64.to_bits());
    let outcome2 = engine2.run(entry2, &mut st2);
    assert!(
        matches!(outcome2, EngineOutcome::MainReturned),
        "{outcome2}"
    );
    assert_eq!(st2.fpsr, 0, "exit merge must not resurrect DZC");
}

#[test]
fn fpsr_msr_stale_flags_thread_switch_cycle20_1() {
    // Thread-switch path: main thread spins; the spawned thread
    // does FDIV-by-zero, MSR FPSR,XZR, MRS FPSR and stores the
    // result to its argument cell. The read-back must be 0 (the
    // thread's stale MXCSR flags must not resurrect across the
    // switch in either direction).
    // Layout: [0] main spin (b .), [1..] start routine.
    let words = [
        synth::branch(false, 0),             // main: b . (spin)
        synth::movz(true, 0x3FF0, 3, 3),     // movz x3, #0x3FF0, lsl 48
        synth::fp_conv(true, 1, 0, 7, 3, 0), // fmov d0, x3 (1.0)
        synth::fp_dp2(1, 1, 1, 0, 0),        // fdiv d0, d0, d1 (d1=0 fresh)
        synth::msr_fpsr(31),
        synth::mrs_fpsr(2),
        synth::ldst_unsigned(3, 0, 0, 0, 2), // str x2, [x0] (arg = cell)
        synth::ret(),
    ];
    let (mut image, entry) = image_from_words(&words);
    let cell = image.host_malloc(8);
    let out = image.host_malloc(8);
    assert_eq!(image.pthread_create(out, 0, entry + 4, cell), 0);
    let mut engine = DynEngine::new(image).expect("engine");
    engine.config.max_instructions = 2_000_000;
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::BudgetExceeded),
        "{outcome}"
    );
    assert_eq!(
        engine.ctx().image.memory.read_u64(cell).expect("cell"),
        0,
        "spawned thread MRS after MSR reads 0"
    );
}

#[test]
fn engine_perm_faults_cycle21() {
    // Cycle 21 / SD-16: translated stores to RO (__TEXT) and loads
    // from unmapped span gaps fault with MemoryFault at the exact
    // instruction pc; cross-page stores write nothing.
    const BASE: u64 = 0x1_0000_0000;
    // Store into the RX code page.
    let words = [synth::ldst_unsigned(3, 0, 0, 0, 1), synth::ret()];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = entry;
    st.x[1] = 0xAA;
    match engine.run(entry, &mut st) {
        EngineOutcome::MemoryFault { pc } => assert_eq!(pc, entry, "store-to-TEXT fault pc"),
        other => panic!("expected MemoryFault, got {other}"),
    }
    // Load from unmapped gap (BASE+0x10000: inside span, prot 0).
    let words = [synth::ldst_unsigned(3, 1, 0, 0, 2), synth::ret()];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = BASE + 0x1_0000;
    match engine.run(entry, &mut st) {
        EngineOutcome::MemoryFault { pc } => assert_eq!(pc, entry, "gap-load fault pc"),
        other => panic!("expected MemoryFault, got {other}"),
    }
    // Cross-page store at heap_end-4 faults and writes nothing.
    let heap_end = BASE + 0x101000 + 16 * 1024 * 1024;
    let words = [synth::ldst_unsigned(3, 0, 0, 0, 1), synth::ret()];
    let (image, entry) = image_from_words(&words);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = heap_end - 4;
    st.x[1] = u64::MAX;
    match engine.run(entry, &mut st) {
        EngineOutcome::MemoryFault { pc } => assert_eq!(pc, entry, "cross-page fault pc"),
        other => panic!("expected MemoryFault, got {other}"),
    }
    let off = (heap_end - 4 - BASE) as usize;
    assert_eq!(
        &engine.ctx().image.memory.data[off..off + 4],
        &[0u8; 4],
        "no partial write on perm fault"
    );
}

#[test]
fn engine_self_modifying_code_invalidation_cycle21() {
    // Guest stores a RET over the movz at instr6, then branches
    // there. The code page is made writable for the test (RWX
    // segment analogue). Without invalidation the stale compiled
    // movz would execute (x0=0x11); with it the block recompiles
    // and RET executes (x0 keeps the RET bit pattern).
    let movk_ret = 0xF280_0000u32 | (1 << 21) | (0xD65F << 5);
    let words = [
        synth::movz(true, 0x03C0, 0, 0),
        movk_ret,
        synth::adrp(1, 0),
        synth::add_sub_imm(true, false, false, 24, false, 1, 1),
        synth::ldst_unsigned(3, 0, 0, 1, 0), // str x0, [x1]
        0xD61F_0020,                         // br x1 (indirect: exits block to dispatcher)
        synth::movz(true, 0x11, 0, 0),       // overwritten by RET at runtime
        synth::ret(),
    ];
    let (mut image, entry) = image_from_words(&words);
    // Make the code page writable (test-only RWX analogue).
    image.memory.set_range_prot(
        entry & !0xFFF,
        (entry & !0xFFF) + 0x1000,
        crate::loader::guest_memory::PROT_W,
        true,
    );
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(
        st.x[0], 0xD65F_03C0,
        "recompiled RET executed, not stale movz"
    );
}

#[test]
fn thread_stack_guards_cycle21() {
    // Each spawned thread stack has a permission-cleared guard
    // page below its base; the main stack bottom has one too.
    // A store into a guard faults in the engine at the exact pc.
    let words = [synth::ldst_unsigned(3, 0, 0, 1, 0), synth::ret()]; // str x0,[x1]
    let (mut image, entry) = image_from_words(&words);
    let out1 = image.host_malloc(8);
    let out2 = image.host_malloc(8);
    assert_eq!(image.pthread_create(out1, 0, entry, 0), 0);
    assert_eq!(image.pthread_create(out2, 0, entry, 0), 0);
    let h1 = image.memory.read_u64(out1).expect("handle1");
    let h2 = image.memory.read_u64(out2).expect("handle2");
    let t1 = image.thread_info(h1).expect("thread1").stack_top;
    let t2 = image.thread_info(h2).expect("thread2").stack_top;
    assert!(t1 > t2, "stacks carve downward");
    assert!(t1 - t2 >= (1 << 20) + 0x1000, "guard page between stacks");
    let mem = &image.memory;
    assert_eq!(
        mem.prot_at(t1 - (1 << 20) - 1),
        0,
        "guard below thread1 stack"
    );
    assert_ne!(
        mem.prot_at(t1 - (1 << 20)),
        0,
        "thread1 stack bottom mapped"
    );
    assert_eq!(
        mem.prot_at(t2 - (1 << 20) - 1),
        0,
        "guard below thread2 stack"
    );
    let main_bottom = mem.stack_top() - (64 << 20);
    assert_eq!(mem.prot_at(main_bottom - 1), 0, "guard below main stack");
    assert_ne!(mem.prot_at(main_bottom), 0, "main stack bottom mapped");
    // Store into thread1's guard faults in the engine.
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[0] = 0xAA;
    st.x[1] = t1 - (1 << 20) - 8;
    match engine.run(entry, &mut st) {
        EngineOutcome::MemoryFault { pc } => assert_eq!(pc, entry),
        other => panic!("expected MemoryFault, got {other}"),
    }
}

#[test]
fn atomic_alignment_and_clear_on_attempt_engine_cycle21() {
    // Misaligned LDXR faults in the engine at the exact pc.
    let words = [ldxr_word(3, 0, 1), synth::ret()];
    let (mut image, entry) = image_from_words(&words);
    let cell = image.host_malloc(4096);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[1] = cell + 4;
    match engine.run(entry, &mut st) {
        EngineOutcome::MemoryFault { pc } => assert_eq!(pc, entry, "misaligned ldxr pc"),
        other => panic!("expected MemoryFault, got {other}"),
    }
    // Failed STXR clears the reservation (DDI0487 B2.12.1): the
    // follow-up STXR to the originally reserved address also fails.
    let words = [
        ldxr_word(3, 0, 1),
        stxr_word(3, 2, 3, 4),
        stxr_word(3, 5, 3, 1),
        synth::ret(),
    ];
    let (mut image, entry) = image_from_words(&words);
    let cell = image.host_malloc(8192);
    image.memory.write_u64(cell, 0xDEAD).expect("seed");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[1] = cell;
    st.x[4] = cell + 0x1000;
    st.x[3] = 0xBEEF;
    let outcome = engine.run(entry, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[2] & 0xFFFF_FFFF, 1, "first stxr fails (wrong granule)");
    assert_eq!(
        st.x[5] & 0xFFFF_FFFF,
        1,
        "second stxr fails (cleared on attempt)"
    );
    assert_eq!(
        engine.ctx().image.memory.read_u64(cell).expect("cell"),
        0xDEAD,
        "no store happened"
    );
    // Misaligned STXR with a covering reservation faults.
    let words = [ldxr_word(3, 0, 1), stxr_word(3, 2, 3, 4), synth::ret()];
    let (mut image, entry) = image_from_words(&words);
    let cell = image.host_malloc(4096);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    st.x[1] = cell;
    st.x[4] = cell + 4;
    st.x[3] = 1;
    match engine.run(entry, &mut st) {
        EngineOutcome::MemoryFault { pc } => assert_eq!(pc, entry + 4, "misaligned stxr pc"),
        other => panic!("expected MemoryFault, got {other}"),
    }
}

#[test]
fn engine_vm_allocate_abi_cycle21_1() {
    // Guest-level ABI through the real import dispatcher:
    // _vm_allocate(task, addr*, size VALUE, flags). Size must NOT
    // be treated as a pointer (the Cycle-21 defect).
    use crate::loader::guest_memory::{PROT_R, PROT_W, PROT_X, SIM_TASK_TOKEN};
    let (_image, entry) = image_from_words(&[synth::ret()]);
    let mut engine = DynEngine::new(_image).expect("engine");
    let cell = engine.ctx_mut().image.host_malloc(16);
    engine
        .ctx_mut()
        .image
        .memory
        .write_u64(cell, 0)
        .expect("hint cell");
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = cell;
    st.x[2] = 0x1800; // size VALUE (rounded to 0x2000 internally)
    st.x[3] = 1; // VM_FLAGS_ANYWHERE
    let action = engine.handle_import("_vm_allocate", &mut st);
    assert!(matches!(action, ImportAction::Continue));
    assert_eq!(st.x[0], 0, "KERN_SUCCESS");
    let va = engine.ctx().image.memory.read_u64(cell).expect("addr out");
    assert_ne!(va, 0);
    assert_eq!(
        engine.ctx().image.memory.prot_at(va) & (PROT_R | PROT_W | PROT_X),
        PROT_R | PROT_W | PROT_X,
        "vm_allocate default protection RWX"
    );
    assert!(
        engine
            .ctx_mut()
            .image
            .memory
            .write_bytes(va, &[1, 2, 3])
            .is_ok()
    );
    // Bad task port -> KERN_INVALID_TASK (16).
    let mut st = GuestState::default();
    st.x[0] = 77;
    st.x[1] = cell;
    st.x[2] = 0x1000;
    st.x[3] = 1;
    engine.handle_import("_vm_allocate", &mut st);
    assert_eq!(st.x[0], 16, "KERN_INVALID_TASK");
    // Size zero -> KERN_INVALID_ARGUMENT (4), *address zeroed.
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = cell;
    st.x[2] = 0;
    st.x[3] = 1;
    engine.handle_import("_vm_allocate", &mut st);
    assert_eq!(st.x[0], 4, "KERN_INVALID_ARGUMENT");
    assert_eq!(engine.ctx().image.memory.read_u64(cell).unwrap(), 0);
    // Bad out-pointer -> KERN_INVALID_ADDRESS (1).
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = 0xDEAD_0000;
    st.x[2] = 0x1000;
    st.x[3] = 1;
    engine.handle_import("_vm_allocate", &mut st);
    assert_eq!(st.x[0], 1, "KERN_INVALID_ADDRESS");
    // Readable-but-not-writable out-pointer (RX code page): must
    // fail BEFORE allocating - no mapping may leak (Cycle 21.1
    // review). The next good allocation must land immediately
    // after `va` (one 16KiB guest page), not one page later.
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = entry;
    st.x[2] = 0x1000;
    st.x[3] = 1;
    engine.handle_import("_vm_allocate", &mut st);
    assert_eq!(st.x[0], 1, "RX out-pointer -> KERN_INVALID_ADDRESS");
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = cell;
    st.x[2] = 0x1000;
    st.x[3] = 1;
    engine.handle_import("_vm_allocate", &mut st);
    assert_eq!(st.x[0], 0, "good alloc after rejected out-pointer");
    assert_eq!(
        engine.ctx().image.memory.read_u64(cell).unwrap(),
        va + 0x4000,
        "no leaked mapping from the rejected vm_allocate"
    );
    // _vm_protect / _vm_deallocate through the same dispatcher.
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = va;
    st.x[2] = 0x2000;
    st.x[3] = 0; // set_maximum=false
    st.x[4] = (PROT_R | PROT_X) as u64;
    engine.handle_import("_vm_protect", &mut st);
    assert_eq!(st.x[0], 0, "vm_protect RX within RWX max");
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = va;
    st.x[2] = 0x2000;
    engine.handle_import("_vm_deallocate", &mut st);
    assert_eq!(st.x[0], 0, "vm_deallocate");
    let mut st = GuestState::default();
    st.x[0] = SIM_TASK_TOKEN;
    st.x[1] = va;
    st.x[2] = 0x2000;
    engine.handle_import("_vm_deallocate", &mut st);
    assert_eq!(st.x[0], 1, "double vm_deallocate -> KERN_INVALID_ADDRESS");
    // _mach_task_self returns the modelled token; page-size APIs
    // report the profile guest page (16 KiB).
    let mut st = GuestState::default();
    engine.handle_import("_mach_task_self", &mut st);
    assert_eq!(st.x[0], SIM_TASK_TOKEN);
    let mut st = GuestState::default();
    engine.handle_import("_getpagesize", &mut st);
    assert_eq!(st.x[0], 16384);
    let mut st = GuestState::default();
    st.x[0] = 30; // _SC_PAGESIZE
    engine.handle_import("_sysconf", &mut st);
    assert_eq!(st.x[0], 16384);
}

fn prog_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn engine_dynamic_exec_perm_cycle21_1() {
    // mmap RW -> write code -> mprotect RX: fetch follows the
    // CURRENT bitmap X state, not load-time exec ranges.
    use crate::loader::guest_memory::{PROT_R, PROT_W, PROT_X};
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let va = image
        .memory
        .guest_mmap(0, 0x1000, PROT_R | PROT_W, 0x1000, -1)
        .expect("mmap RW");
    let prog = [synth::movz(true, 41, 0, 0), synth::ret()];
    image
        .memory
        .write_bytes(va, &prog_bytes(&prog))
        .expect("write RW");
    assert_eq!(
        image.memory.mprotect_range(va, 0x1000, PROT_R | PROT_X),
        Ok(())
    );
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(va, &mut st);
    assert!(matches!(outcome, EngineOutcome::MainReturned), "{outcome}");
    assert_eq!(st.x[0], 41);
    // Removing X (mprotect to R) must stop fetch of the cached
    // block: host dirty flushing + bitmap fetch gate.
    assert_eq!(
        engine
            .ctx_mut()
            .image
            .memory
            .mprotect_range(va, 0x1000, PROT_R),
        Ok(())
    );
    let mut st = GuestState::default();
    let outcome = engine.run(va, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::Unsupported { .. }),
        "fetch from non-X page must not execute stale block: {outcome}"
    );
}

#[test]
fn engine_host_write_to_exec_page_invalidates_cycle21_1() {
    // Host-path write (write_bytes, as import handlers do) into an
    // RWX page must invalidate compiled blocks via code_dirty.
    use crate::loader::guest_memory::{PROT_R, PROT_W, PROT_X};
    let (mut image, _entry) = image_from_words(&[synth::ret()]);
    let va = image
        .memory
        .guest_mmap(0, 0x1000, PROT_R | PROT_W | PROT_X, 0x1000, -1)
        .expect("mmap RWX");
    let prog_a = [synth::movz(true, 1, 0, 0), synth::ret()];
    image
        .memory
        .write_bytes(va, &prog_bytes(&prog_a))
        .expect("write A");
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    assert!(matches!(
        engine.run(va, &mut st),
        EngineOutcome::MainReturned
    ));
    assert_eq!(st.x[0], 1);
    // Patch the first instruction from the host side.
    let prog_b = [synth::movz(true, 2, 0, 0), synth::ret()];
    engine
        .ctx_mut()
        .image
        .memory
        .write_bytes(va, &prog_bytes(&prog_b))
        .expect("host patch");
    let mut st = GuestState::default();
    assert!(matches!(
        engine.run(va, &mut st),
        EngineOutcome::MainReturned
    ));
    assert_eq!(
        st.x[0], 2,
        "patched code must recompile, not run stale block"
    );
}

#[test]
fn engine_smc_patch_cycle21_1() {
    // Genuine self-modifying code: each iteration stores a patched
    // `add x0,x0,#5` word over the upcoming target instruction in
    // the executable code page, branches to it, and loops back.
    // The translated-store dirty flush must recompile the target
    // block every iteration (x0 == 100 * 5).
    use crate::loader::guest_memory::PROT_W;
    let target_idx = 8i32;
    let mut w = vec![
        synth::movz(true, 0, 0, 0),
        synth::movz(true, 100, 0, 1),
        synth::movz(true, 0x1400, 0, 3),
        synth::movk(true, 0x9100, 1, 3),
    ];
    let loop_idx = w.len() as i32;
    w.push(synth::adrp(2, 0));
    w.push(synth::add_sub_imm(
        true,
        false,
        false,
        128 + (target_idx as u32) * 4,
        false,
        2,
        2,
    ));
    // 32-bit store: patch exactly one instruction word (a 64-bit
    // store would zero the following instruction).
    w.push(synth::ldst_unsigned(2, 0, 0, 2, 3)); // str w3,[x2]
    w.push(synth::branch(false, target_idx - w.len() as i32)); // b target
    assert_eq!(w.len() as i32, target_idx);
    w.push(synth::add_sub_imm(true, false, false, 1, false, 0, 0)); // target add #1
    w.push(synth::add_sub_imm(true, true, false, 1, false, 1, 1)); // sub x1
    let cbnz_idx = w.len() as i32;
    w.push(synth::cbnz(true, loop_idx - cbnz_idx, 1));
    w.push(synth::ret());
    let (mut image, entry) = image_from_words(&w);
    // Grant W on the code page (harness scratch segment, as in bench).
    let page = entry & !0xFFF;
    image
        .memory
        .set_range_prot(page, page + 0x1000, PROT_W, true);
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState::default();
    let outcome = engine.run(entry, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::MainReturned),
        "smc outcome {outcome} x0={} x1={} x2={:#x} x3={:#x}",
        st.x[0],
        st.x[1],
        st.x[2],
        st.x[3]
    );
    assert_eq!(st.x[0], 500, "patched add #5 must run every iteration");
}

// ---- Cycle 22 synthetic unwinder fixtures (both backends) ----

/// Runs one synthetic unwind scenario to completion in the engine.
/// Returns (final x0, exc ptr, marker cells in offset order
/// [clean_ttype, clean_x19, clean_exc, seq, handler_ttype, handler_exc]).
fn engine_unwind_run(spec: &crate::loader::unwind::synthetic::Spec) -> (u64, u64, [u64; 6]) {
    use crate::loader::unwind::synthetic::{
        F_THROW, M_CLEAN_EXC, M_CLEAN_TTYPE, M_CLEAN_X19, M_HANDLER_EXC, M_HANDLER_TTYPE, M_SEQ,
        build,
    };
    let (image, sc) = build(spec);
    let exc = sc.exc;
    let marker = sc.marker;
    let mut engine = DynEngine::new(image).expect("engine");
    let mut st = GuestState {
        x: sc.initial.gpr,
        sp: sc.initial.sp,
        ..GuestState::default()
    };
    let outcome = engine.run(F_THROW, &mut st);
    assert!(
        matches!(outcome, EngineOutcome::MainReturned),
        "unwind run outcome {outcome} x0={:#x}",
        st.x[0]
    );
    assert_eq!(engine.stats.fallback_count, 0);
    let rd = |off: usize| {
        engine
            .ctx()
            .image
            .memory
            .read_u64(marker + off as u64)
            .expect("marker cell")
    };
    (
        st.x[0],
        exc,
        [
            rd(M_CLEAN_TTYPE),
            rd(M_CLEAN_X19),
            rd(M_CLEAN_EXC),
            rd(M_SEQ),
            rd(M_HANDLER_TTYPE),
            rd(M_HANDLER_EXC),
        ],
    )
}

#[test]
fn engine_unwind_cleanup_then_catchall_cycle22() {
    use crate::loader::unwind::synthetic::{MARKER_RETVAL, Spec, X19_SENTINEL};
    let (x0, exc, m) = engine_unwind_run(&Spec::default());
    assert_eq!(x0, MARKER_RETVAL, "handler pad ran and returned 42");
    assert_eq!(m[0], 0, "cleanup pad saw ttype 0");
    assert_eq!(m[1], X19_SENTINEL, "x19 restored by CFI into cleanup pad");
    assert_eq!(m[2], exc, "cleanup pad saw the exception object");
    assert_eq!(m[3], 2, "cleanup ran before handler (sequence counter)");
    assert_eq!(m[4], 1, "handler saw catch-all ttype 1");
    assert_eq!(m[5], exc, "handler saw the exception object");
}

#[test]
fn engine_unwind_native_typed_match_cycle22() {
    use crate::loader::unwind::synthetic::{HandlerAction, MARKER_RETVAL, Spec};
    let spec = Spec {
        native: true,
        handler: HandlerAction::TypedName("i"),
        ..Spec::default()
    };
    let (x0, _exc, m) = engine_unwind_run(&spec);
    assert_eq!(x0, MARKER_RETVAL);
    assert_eq!(m[4], 1, "typed handler ttype index");
    assert_eq!(m[3], 2, "cleanup before typed handler");
}

#[test]
fn engine_unwind_typed_mismatch_returns_end_of_stack_cycle22() {
    use crate::loader::unwind::synthetic::{HandlerAction, Spec};
    let spec = Spec {
        native: true,
        handler: HandlerAction::TypedName("c"),
        ..Spec::default()
    };
    let (x0, _exc, m) = engine_unwind_run(&spec);
    assert_eq!(
        x0, 0xE05,
        "RaiseException returned URC_END_OF_STACK to thrower"
    );
    assert_eq!(m[3], 0, "no cleanup/handler pad ran when search exhausts");
    assert_eq!(m[4], 0, "handler pad never ran");
}
