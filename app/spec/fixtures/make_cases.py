#!/usr/bin/env python3
"""Generate the spec cases in ../cases (synthetic IPAs + expected outputs).

One-shot generator: the cases it writes are the approved ground truth, so
re-running this file after approval changes cases and they fail as
"changed since approval" until the user approves them again.

The Stremio expected output is computed from the real IPA in
../../samples/Stremio-2.1.4-29-plain.ipa (relative to the project root),
which this script also copies into the two Stremio cases.
"""

import json
import plistlib
import shutil
import struct
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
CASES = HERE.parent / "cases"
SAMPLES = HERE.parents[2] / "samples"
STREMIO_IPA = SAMPLES / "Stremio-2.1.4-29-plain.ipa"

TEXT_VMADDR = 0x100000000
TEXT_SIZE = 0x4000
DATA_VMADDR = TEXT_VMADDR + TEXT_SIZE
CODE_OFF = 0x400
CODE_VA = TEXT_VMADDR + CODE_OFF
STUB_OFF = 0x420
STUB_VA = TEXT_VMADDR + STUB_OFF
GOT_VA = DATA_VMADDR
STACK_TOP = DATA_VMADDR + TEXT_SIZE + 0x100000  # segment end + 1 MiB (spec formula)


def adrp_word(pc: int, rd: int, target_page: int) -> int:
    imm = ((target_page - (pc & ~0xFFF)) >> 12) & 0x1FFFFF
    return 0x90000000 | ((imm & 0x3) << 29) | (0b10000 << 24) | ((imm >> 2) << 5) | rd


def stub_words_for(stub_va: int, got_va: int) -> bytes:
    adrp = adrp_word(stub_va, 16, got_va & ~0xFFF)
    imm12 = ((got_va & 0xFFF) // 8) & 0xFFF
    ldr = 0xF9400000 | (imm12 << 10) | (16 << 5) | 16  # ldr x16, [x16, #imm]
    br = 0xD61F0200  # br x16
    return struct.pack("<III", adrp, ldr, br)


def stub_words() -> bytes:
    return stub_words_for(STUB_VA, GOT_VA)


def section(name: str, segname: str, addr: int, size: int, offset: int,
            flags: int = 0, reserved2: int = 0) -> bytes:
    return struct.pack(
        "<16s16sQQIIIIIIII",
        name.encode().ljust(16, b"\0"), segname.encode().ljust(16, b"\0"),
        addr, size, offset, 2, 0, 0, flags, 0, reserved2, 0,
    )


def segment64(name: str, vmaddr: int, vmsize: int, fileoff: int, filesize: int,
              initprot: int, sections: list[bytes]) -> bytes:
    head = struct.pack(
        "<II16sQQQQIIII",
        0x19, 72 + 80 * len(sections), name.encode().ljust(16, b"\0"),
        vmaddr, vmsize, fileoff, filesize, 5, initprot, len(sections), 0,
    )
    return head + b"".join(sections)


def build_macho(cputype: int, code: list[int]) -> bytes:
    bind = (
        bytes([0x40]) + b"_hello_external\0"      # SET_SYMBOL (flags=0)
        + bytes([0x51])                            # SET_TYPE_IMM pointer
        + bytes([0x11])                            # SET_ORDINAL_IMM 1 (libSystem)
        + bytes([0x71]) + b"\x00"                  # SET_SEGMENT_AND_OFFSET seg=1 (DATA_CONST), off=0
        + bytes([0x90, 0x00])                      # DO_BIND, DONE
    )
    bind_off = 0x800

    libname = b"/usr/lib/libSystem.B.dylib\0"
    libcmdsize = (24 + len(libname) + 7) & ~7
    load_dylib = struct.pack("<IIIIII", 0xC, libcmdsize, 24, 2, 0, 0) + libname
    load_dylib = load_dylib.ljust(libcmdsize, b"\0")

    text_sect_text = section("__text", "__TEXT", CODE_VA, 4 * len(code), CODE_OFF)
    text_sect_stubs = section(
        "__stubs", "__TEXT", STUB_VA, 12, STUB_OFF,
        flags=0x80000408, reserved2=12,
    )
    data_sect_got = section("__got", "__DATA_CONST", GOT_VA, 8, TEXT_SIZE, flags=6)

    cmds = b"".join([
        segment64("__TEXT", TEXT_VMADDR, TEXT_SIZE, 0, TEXT_SIZE, 5,
                  [text_sect_text, text_sect_stubs]),
        segment64("__DATA_CONST", DATA_VMADDR, TEXT_SIZE, TEXT_SIZE, TEXT_SIZE, 3,
                  [data_sect_got]),
        struct.pack("<IIIIII", 0x2C, 24, CODE_OFF, TEXT_SIZE, 0, 0),
        struct.pack("<IIIIII", 0x32, 24, 2, 0x000F0000, 0x00110000, 0),
        struct.pack("<IIQQ", 0x80000028, 24, CODE_OFF, 0),
        load_dylib,
        struct.pack("<II" + "I" * 10, 0x80000022, 48,
                    0, 0, bind_off, len(bind), 0, 0, 0, 0, 0, 0),
    ])
    ncmds = 7
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, cputype, 0, 2, ncmds, len(cmds), 0xA10085, 0)

    buf = bytearray(TEXT_SIZE * 2)
    buf[:len(header)] = header
    buf[32:32 + len(cmds)] = cmds
    code_bytes = b"".join(struct.pack("<I", w) for w in code)
    buf[CODE_OFF:CODE_OFF + len(code_bytes)] = code_bytes
    buf[STUB_OFF:STUB_OFF + 12] = stub_words()
    buf[bind_off:bind_off + len(bind)] = bind
    return bytes(buf)


def _load_dylib_cmd(name: bytes) -> bytes:
    size = (24 + len(name) + 1 + 7) & ~7
    return (struct.pack("<IIIIII", 0xC, size, 24, 2, 0, 0) + name + b"\0").ljust(size, b"\0")


def build_macho_trace(code: list[int]) -> bytes:
    """Two-stub / two-GOT-slot Mach-O for trace cases."""
    bind = (
        bytes([0x40]) + b"_hello_external\0" + bytes([0x51, 0x11, 0x71, 0x00, 0x90])
        + bytes([0x40]) + b"_hello_second\0" + bytes([0x51, 0x12, 0x71, 0x08, 0x90])
        + bytes([0x00])
    )
    bind_off = 0x800
    text_sect_text = section("__text", "__TEXT", CODE_VA, 4 * len(code), CODE_OFF)
    text_sect_stubs = section(
        "__stubs", "__TEXT", STUB_VA, 24, STUB_OFF,
        flags=0x80000408, reserved2=12,
    )
    data_sect_got = section("__got", "__DATA_CONST", GOT_VA, 16, TEXT_SIZE, flags=6)
    cmds = b"".join([
        segment64("__TEXT", TEXT_VMADDR, TEXT_SIZE, 0, TEXT_SIZE, 5,
                  [text_sect_text, text_sect_stubs]),
        segment64("__DATA_CONST", DATA_VMADDR, TEXT_SIZE, TEXT_SIZE, TEXT_SIZE, 3,
                  [data_sect_got]),
        struct.pack("<IIIIII", 0x2C, 24, CODE_OFF, TEXT_SIZE, 0, 0),
        struct.pack("<IIIIII", 0x32, 24, 2, 0x000F0000, 0x00110000, 0),
        struct.pack("<IIQQ", 0x80000028, 24, CODE_OFF, 0),
        _load_dylib_cmd(b"/usr/lib/libSystem.B.dylib"),
        _load_dylib_cmd(b"/usr/lib/libobjc.A.dylib"),
        struct.pack("<II" + "I" * 10, 0x80000022, 48,
                    0, 0, bind_off, len(bind), 0, 0, 0, 0, 0, 0),
    ])
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, ARM64, 0, 2, 8, len(cmds), 0xA10085, 0)
    buf = bytearray(TEXT_SIZE * 2)
    buf[:len(header)] = header
    buf[32:32 + len(cmds)] = cmds
    buf[CODE_OFF:CODE_OFF + 4 * len(code)] = b"".join(
        struct.pack("<I", w) for w in code)
    buf[STUB_OFF:STUB_OFF + 12] = stub_words_for(STUB_VA, GOT_VA)
    buf[STUB_OFF + 12:STUB_OFF + 24] = stub_words_for(STUB_VA + 12, GOT_VA + 8)
    buf[bind_off:bind_off + len(bind)] = bind
    return bytes(buf)


def build_macho_policy(code: list[int], stubs=None, stub_off=None) -> bytes:
    """Multi-stub Mach-O for return-policy cases."""
    if stubs is None:
        stubs = [
            ("_objc_retain", "/usr/lib/libobjc.A.dylib", 1),
            ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
            ("_objc_release", "/usr/lib/libobjc.A.dylib", 1),
            ("_hello_after2", "/usr/lib/libSystem.B.dylib", 2),
        ]
    bind = b""
    for i, (symbol, _lib, ordinal) in enumerate(stubs):
        bind += (
            bytes([0x40]) + symbol.encode() + b"\0"
            + bytes([0x51, 0x10 | ordinal, 0x71, i * 8, 0x90])
        )
    bind += bytes([0x00])
    bind_off = 0x800
    libs: list[str] = []
    for _sym, lib, _ord in stubs:
        if lib not in libs:
            libs.append(lib)
    text_sect_text = section("__text", "__TEXT", CODE_VA, 4 * len(code), CODE_OFF)
    if stub_off is None:
        stub_off = STUB_OFF
    stub_va = TEXT_VMADDR + stub_off
    text_sect_stubs = section(
        "__stubs", "__TEXT", stub_va, 12 * len(stubs), stub_off,
        flags=0x80000408, reserved2=12,
    )
    data_sect_got = section(
        "__got", "__DATA_CONST", GOT_VA, 8 * len(stubs), TEXT_SIZE, flags=6)
    cmds = b"".join([
        segment64("__TEXT", TEXT_VMADDR, TEXT_SIZE, 0, TEXT_SIZE, 5,
                  [text_sect_text, text_sect_stubs]),
        segment64("__DATA_CONST", DATA_VMADDR, TEXT_SIZE, TEXT_SIZE, TEXT_SIZE, 3,
                  [data_sect_got]),
        struct.pack("<IIIIII", 0x2C, 24, CODE_OFF, TEXT_SIZE, 0, 0),
        struct.pack("<IIIIII", 0x32, 24, 2, 0x000F0000, 0x00110000, 0),
        struct.pack("<IIQQ", 0x80000028, 24, CODE_OFF, 0),
        *[_load_dylib_cmd(lib.encode()) for lib in libs],
        struct.pack("<II" + "I" * 10, 0x80000022, 48,
                    0, 0, bind_off, len(bind), 0, 0, 0, 0, 0, 0),
    ])
    ncmds = 5 + len(libs) + 1
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, ARM64, 0, 2, ncmds, len(cmds), 0xA10085, 0)
    buf = bytearray(TEXT_SIZE * 2)
    buf[:len(header)] = header
    buf[32:32 + len(cmds)] = cmds
    buf[CODE_OFF:CODE_OFF + 4 * len(code)] = b"".join(
        struct.pack("<I", w) for w in code)
    for i in range(len(stubs)):
        start = stub_off + 12 * i
        buf[start:start + 12] = stub_words_for(stub_va + 12 * i, GOT_VA + 8 * i)
    buf[bind_off:bind_off + len(bind)] = bind
    return bytes(buf)


OBJC_CLASS_VA = DATA_VMADDR + 0x100
OBJC_META_VA = DATA_VMADDR + 0x180
OBJC_RW_VA = DATA_VMADDR + 0x200
OBJC_NAME_VA = DATA_VMADDR + 0x280
OBJC_STUB_OFF = 0x440


def _uleb(value: int) -> bytes:
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def build_macho_objc(code: list[int], stubs=None, stub_off=None, place_imp=False) -> bytes:
    """Mach-O with a fake ObjC class in __DATA_CONST for runtime cases."""
    if stub_off is None:
        stub_off = OBJC_STUB_OFF
    if stubs is None:
        stubs = [
            ("_objc_opt_self", "/usr/lib/libobjc.A.dylib"),
            ("_hello_after", "/usr/lib/libSystem.B.dylib"),
            ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
            ("_hello_after3", "/usr/lib/libSystem.B.dylib"),
        ]
    # (symbol, library install name, segment offset in DATA_CONST)
    binds = [(sym, lib, 8 * i) for i, (sym, lib) in enumerate(stubs)]
    binds += [
        ("_OBJC_CLASS_$_NSObject",
         "/System/Library/Frameworks/Foundation.framework/Foundation", 0x108),
        ("__objc_empty_cache", "/usr/lib/libobjc.A.dylib", 0x110),
    ]
    libs: list[str] = []
    for _sym, lib, _off in binds:
        if lib not in libs:
            libs.append(lib)
    bind = b""
    for symbol, lib, offset in binds:
        ordinal = libs.index(lib) + 1
        bind += (
            bytes([0x40]) + symbol.encode() + b"\0"
            + bytes([0x51, 0x10 | ordinal, 0x71]) + _uleb(offset) + bytes([0x90])
        )
    bind += bytes([0x00])
    bind_off = 0x800
    stub_va = TEXT_VMADDR + stub_off
    text_sect_text = section("__text", "__TEXT", CODE_VA, 4 * len(code), CODE_OFF)
    text_sect_stubs = section(
        "__stubs", "__TEXT", stub_va, 12 * len(stubs), stub_off,
        flags=0x80000408, reserved2=12,
    )
    data_sect_got = section(
        "__got", "__DATA_CONST", GOT_VA, 8 * len(stubs), TEXT_SIZE, flags=6)
    data_sect_objc = section(
        "__objc_data", "__DATA_CONST", OBJC_CLASS_VA, 0x300, TEXT_SIZE + 0x100, flags=0)
    cmds = b"".join([
        segment64("__TEXT", TEXT_VMADDR, TEXT_SIZE, 0, TEXT_SIZE, 5,
                  [text_sect_text, text_sect_stubs]),
        segment64("__DATA_CONST", DATA_VMADDR, TEXT_SIZE, TEXT_SIZE, TEXT_SIZE, 3,
                  [data_sect_got, data_sect_objc]),
        struct.pack("<IIIIII", 0x2C, 24, CODE_OFF, TEXT_SIZE, 0, 0),
        struct.pack("<IIIIII", 0x32, 24, 2, 0x000F0000, 0x00110000, 0),
        struct.pack("<IIQQ", 0x80000028, 24, CODE_OFF, 0),
        *[_load_dylib_cmd(lib.encode()) for lib in libs],
        struct.pack("<II" + "I" * 10, 0x80000022, 48,
                    0, 0, bind_off, len(bind), 0, 0, 0, 0, 0, 0),
    ])
    ncmds = 5 + len(libs) + 1
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, ARM64, 0, 2, ncmds, len(cmds), 0xA10085, 0)
    buf = bytearray(TEXT_SIZE * 2)
    buf[:len(header)] = header
    buf[32:32 + len(cmds)] = cmds
    buf[CODE_OFF:CODE_OFF + 4 * len(code)] = b"".join(
        struct.pack("<I", w) for w in code)
    for i in range(len(stubs)):
        start = stub_off + 12 * i
        buf[start:start + 12] = stub_words_for(stub_va + 12 * i, GOT_VA + 8 * i)
    buf[bind_off:bind_off + len(bind)] = bind

    def put64(data_off: int, value: int):
        struct.pack_into("<Q", buf, data_off, value)

    base = TEXT_SIZE
    # Class struct at +0x100: isa, superclass=0, cache=0, vtable=0, data=rw.
    put64(base + 0x100, OBJC_META_VA)
    put64(base + 0x120, OBJC_RW_VA)
    # Metaclass at +0x180.
    put64(base + 0x180, OBJC_META_VA)
    put64(base + 0x1A0, OBJC_RW_VA)
    # class_rw_data at +0x200: instanceSize=8 at +8, name pointer at +24.
    put64(base + 0x208, 8)
    put64(base + 0x218, OBJC_NAME_VA)
    buf[base + 0x280:base + 0x280 + 18] = b"SyntheticDelegate\0"
    # Fake NSString object at +0x300: isa, refcount, name pointer, length (17).
    put64(base + 0x300, OBJC_META_VA)
    put64(base + 0x308, 0x100000000)
    put64(base + 0x310, OBJC_NAME_VA)
    put64(base + 0x318, 17)
    # Selector strings and an objc_super struct ({self, superclass}) whose
    # self is the first guest-heap allocation address (STACK_TOP).
    buf[base + 0x2A0:base + 0x2A6] = b"alloc\0"
    buf[base + 0x2A8:base + 0x2AD] = b"init\0"
    buf[base + 0x2B0:base + 0x2B6] = b"class\0"
    put64(base + 0x320, STACK_TOP)
    put64(base + 0x328, OBJC_CLASS_VA)
    # Method list at +0x340 (relative entries): one IMP for
    # application:didFinishLaunchingWithOptions: ; rw.baseMethods at +0x220.
    method_list_va = DATA_VMADDR + 0x340
    sel_method_va = DATA_VMADDR + 0x360
    types_va = DATA_VMADDR + 0x390
    imp_va = TEXT_VMADDR + 0x480
    put64(base + 0x220, method_list_va)
    struct.pack_into("<II", buf, base + 0x340, 0x8000000C, 1)
    selref_va = DATA_VMADDR + 0x3A0
    struct.pack_into(
        "<iii", buf, base + 0x348,
        selref_va - (method_list_va + 8),
        types_va - (method_list_va + 12),
        imp_va - (method_list_va + 16),
    )
    put64(base + 0x3A0, sel_method_va)
    buf[base + 0x360:base + 0x360 + 43] = b"application:didFinishLaunchingWithOptions:\0"
    buf[base + 0x390:base + 0x390 + 9] = b"B24@0:8@\0"
    buf[base + 0x3B0:base + 0x3B0 + 33] = b"ySo25UIApplicationShortcutItemCG\0"
    buf[base + 0x3C0:base + 0x3C0 + 11] = b"hw.machine\0"
    if place_imp:
        idx_after = next(i for i, (s, _l) in enumerate(stubs) if s == "_hello_after")
        idx_after2 = next(i for i, (s, _l) in enumerate(stubs) if s == "_hello_after2")
        imp_code = [
            0xA9BF7BFD,                    # stp x29, x30, [sp, #-16]!
            0xAA0003F3,                    # mov x19, x0
            0xAA0203F4,                    # mov x20, x2
            0xF9400260,                    # ldr x0, [x19, #0]
            bl_word(imp_va + 16, stub_va + 12 * idx_after),
            0xAA1403E0,                    # mov x0, x20
            0xF9400280,                    # ldr x0, [x20, #0]
            bl_word(imp_va + 28, stub_va + 12 * idx_after2),
            0xD2800020,                    # mov x0, #1
            0xA8C17BFD,                    # ldp x29, x30, [sp], #16
            0xD65F03C0,                    # ret
        ]
        imp_bytes = b"".join(struct.pack("<I", w) for w in imp_code)
        buf[0x480:0x480 + len(imp_bytes)] = imp_bytes
    return bytes(buf)


def build_macho_format1(code: list[int]) -> bytes:
    """Mach-O whose DATA_CONST slots use ARM64E chained fixups (format 1):
    an auth bind (GOT), an auth rebase (data pointer), an auth bind (fn ptr)."""
    symbols = b"_hello_after\0_hello_after2\0"
    imports = [
        struct.pack("<I", 1 | (0 << 9)),                    # ordinal 0: lib 1, name off 0
        struct.pack("<I", 1 | (13 << 9)),                   # ordinal 1: lib 1, name off 13
    ]
    starts_in_seg = struct.pack(
        "<IHHQIHHHHH", 30, 0x1000, 1, TEXT_SIZE, 0, 4, 0, 0xFFFF, 0xFFFF, 0xFFFF)
    starts = struct.pack("<III", 2, 0, 12) + starts_in_seg
    payload = bytearray()
    payload += b"\0" * 28
    payload += starts
    imports_off = len(payload)
    for entry in imports:
        payload += entry
    symbols_off = len(payload)
    payload += symbols
    struct.pack_into(
        "<IIIIIII", payload, 0, 0, 28, imports_off, symbols_off, 2, 1, 0)

    def auth_bind(ordinal, nxt):
        return (1 << 63) | (1 << 62) | (nxt << 51) | (0x1234 << 32) | ordinal

    def auth_rebase(target_off, nxt):
        return (1 << 63) | (nxt << 51) | (0x1234 << 32) | target_off

    text_sect_text = section("__text", "__TEXT", CODE_VA, 4 * len(code), CODE_OFF)
    text_sect_stubs = section(
        "__stubs", "__TEXT", TEXT_VMADDR + 0x440, 12, 0x440,
        flags=0x80000408, reserved2=12,
    )
    data_sect_got = section("__got", "__DATA_CONST", GOT_VA, 8, TEXT_SIZE, flags=6)
    cmds = b"".join([
        segment64("__TEXT", TEXT_VMADDR, TEXT_SIZE, 0, TEXT_SIZE, 5,
                  [text_sect_text, text_sect_stubs]),
        segment64("__DATA_CONST", DATA_VMADDR, TEXT_SIZE, TEXT_SIZE, TEXT_SIZE, 3,
                  [data_sect_got]),
        struct.pack("<IIIIII", 0x2C, 24, CODE_OFF, TEXT_SIZE, 0, 0),
        struct.pack("<IIIIII", 0x32, 24, 2, 0x000F0000, 0x00110000, 0),
        struct.pack("<IIQQ", 0x80000028, 24, CODE_OFF, 0),
        _load_dylib_cmd(b"/usr/lib/libSystem.B.dylib"),
        struct.pack("<IIII", 0x80000034, 16, 0x800, len(payload)),
    ])
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, ARM64, 0, 2, 7, len(cmds), 0xA10085, 0)
    buf = bytearray(TEXT_SIZE * 2)
    buf[:len(header)] = header
    buf[32:32 + len(cmds)] = cmds
    buf[CODE_OFF:CODE_OFF + 4 * len(code)] = b"".join(
        struct.pack("<I", w) for w in code)
    buf[0x440:0x440 + 12] = stub_words_for(TEXT_VMADDR + 0x440, GOT_VA)
    buf[0x600] = 0x5A
    base = TEXT_SIZE
    struct.pack_into("<Q", buf, base + 0x00, auth_bind(0, 2))
    struct.pack_into("<Q", buf, base + 0x10, auth_rebase(0x600, 2))
    struct.pack_into("<Q", buf, base + 0x20, auth_bind(1, 0))
    buf[0x800:0x800 + len(payload)] = payload
    return bytes(buf)


def build_ipa(cputype: int, code: list[int], macho_bytes: bytes | None = None,
              extra_files: list | None = None) -> bytes:
    info = {
        "CFBundleExecutable": "Hello",
        "CFBundleIdentifier": "com.example.hello",
        "CFBundleShortVersionString": "1.0",
        "CFBundleVersion": "1",
        "MinimumOSVersion": "15.0",
    }
    macho = macho_bytes if macho_bytes is not None else build_macho(cputype, code)
    out = HERE / "_tmp_hello.ipa"
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        entries = [
            ("Payload/Hello.app/Info.plist", plistlib.dumps(info)),
            ("Payload/Hello.app/Hello", macho),
        ]
        if extra_files:
            entries += extra_files
        for name, data in entries:
            zi = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.external_attr = 0o644 << 16
            z.writestr(zi, data)
    data = out.read_bytes()
    out.unlink()
    return data


def bl_word(pc: int, target: int) -> int:
    return 0x94000000 | (((target - pc) // 4) & 0x3FFFFFF)


ARM64 = 0x100000C
X86_64 = 0x1000007
HELLO_CODE = [0xD2800540, 0xD28000E1, bl_word(CODE_VA + 8, STUB_VA), 0xD65F03C0]
SVC_CODE = [0xD2800060, 0xD4001001, 0xD65F03C0]
LOOP_CODE = [0x14000000]
BAD_CODE = [0xFFFFFFFF, 0xD65F03C0]

HELLO_IPA = build_ipa(ARM64, HELLO_CODE)
SVC_IPA = build_ipa(ARM64, SVC_CODE)
LOOP_IPA = build_ipa(ARM64, LOOP_CODE)
BADINSN_IPA = build_ipa(ARM64, BAD_CODE)
BADARCH_IPA = build_ipa(X86_64, HELLO_CODE)

STUB2_VA = STUB_VA + 12
TRACE_CODE = [
    0xD2800540,                    # mov x0, #42
    bl_word(CODE_VA + 4, STUB_VA),
    0xD28000E1,                    # mov x1, #7
    0xD2800C60,                    # mov x0, #99
    bl_word(CODE_VA + 16, STUB2_VA),
    0xD2800060,                    # mov x0, #3
    0xD4001001,                    # svc #0x80
    0xD65F03C0,                    # ret
]
TRACE_BAD_CODE = [
    0xD2800020,                    # mov x0, #1
    bl_word(CODE_VA + 4, STUB_VA),
    0xFFFFFFFF,
    0xD65F03C0,
]
TRACE_IPA = build_ipa(ARM64, TRACE_CODE, build_macho_trace(TRACE_CODE))
TRACE_BAD_IPA = build_ipa(ARM64, TRACE_BAD_CODE, build_macho_trace(TRACE_BAD_CODE))

POLICY_STUBS = [STUB_VA + 12 * i for i in range(4)]
POLICY_CODE = [
    0xD2800540,                    # mov x0, #42
    bl_word(CODE_VA + 4, POLICY_STUBS[0]),
    bl_word(CODE_VA + 8, POLICY_STUBS[1]),
    0xD28000E0,                    # mov x0, #7
    bl_word(CODE_VA + 16, POLICY_STUBS[2]),
    bl_word(CODE_VA + 20, POLICY_STUBS[3]),
    0xD4001001,                    # svc #0x80
    0xD65F03C0,                    # ret
]
POLICY_IPA = build_ipa(ARM64, POLICY_CODE, build_macho_policy(POLICY_CODE))

EXIT_STUBS = [
    ("_objc_retain", "/usr/lib/libobjc.A.dylib", 1),
    ("_exit", "/usr/lib/libSystem.B.dylib", 2),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
]
EXIT_CODE = [
    0xD2802580,                    # mov x0, #300
    bl_word(CODE_VA + 4, STUB_VA),
    bl_word(CODE_VA + 8, STUB_VA + 12),
    bl_word(CODE_VA + 12, STUB_VA + 24),
    0xD4001001,                    # svc #0x80 (unreachable)
]
EXIT_FIRST_CODE = [
    0xD2802580,                    # mov x0, #300
    bl_word(CODE_VA + 4, STUB_VA + 12),
    bl_word(CODE_VA + 8, STUB_VA + 24),
    0xD4001001,                    # svc #0x80 (unreachable)
]
EXIT_IPA = build_ipa(ARM64, EXIT_CODE, build_macho_policy(EXIT_CODE, EXIT_STUBS))
EXIT_FIRST_IPA = build_ipa(
    ARM64, EXIT_FIRST_CODE, build_macho_policy(EXIT_FIRST_CODE, EXIT_STUBS))

UIAPPLICATIONMAIN = "_$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF"
GUI_STUBS = [
    (UIAPPLICATIONMAIN, "/usr/lib/swift/libswiftUIKit.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
]
GUI_CODE = [
    0xD2800160,                    # mov x0, #11
    bl_word(CODE_VA + 4, STUB_VA),
    bl_word(CODE_VA + 8, STUB_VA + 12),
    0xD4001001,                    # svc #0x80
    0xD65F03C0,                    # ret
]
GUI_IPA = build_ipa(ARM64, GUI_CODE, build_macho_policy(GUI_CODE, GUI_STUBS))

OBJC_STUB_VA = TEXT_VMADDR + OBJC_STUB_OFF
OBJC_CODE = [
    adrp_word(CODE_VA, 0, OBJC_CLASS_VA & ~0xFFF),
    0x91040000,                    # add x0, x0, #0x100
    bl_word(CODE_VA + 8, OBJC_STUB_VA),
    0xAA0003E1,                    # mov x1, x0
    bl_word(CODE_VA + 16, OBJC_STUB_VA + 12),
    0xF9400420,                    # ldr x0, [x1, #8]
    0xAA0003F3,                    # mov x19, x0
    bl_word(CODE_VA + 28, OBJC_STUB_VA + 24),
    0xF9401260,                    # ldr x0, [x19, #32]
    0xF9400C00,                    # ldr x0, [x0, #24]
    bl_word(CODE_VA + 40, OBJC_STUB_VA + 36),
    0xD4001001,                    # svc #0x80
]
OBJC_IPA = build_ipa(ARM64, OBJC_CODE, build_macho_objc(OBJC_CODE))

SWIFT_UNSAFE_ARGV = "_$ss11CommandLineO10unsafeArgvSpySpys4Int8VGSgGvgZ"
SWIFT_ARGC = "_$ss11CommandLineO4argcs5Int32VvgZ"
SWIFT_CORE_LIB = "/usr/lib/swift/libswiftCore.dylib"
SWIFT_STUB_OFF = 0x480
SWIFT_STUB_VA = TEXT_VMADDR + SWIFT_STUB_OFF
SWIFT_STUBS = [
    (SWIFT_UNSAFE_ARGV, SWIFT_CORE_LIB),
    (SWIFT_ARGC, SWIFT_CORE_LIB),
    ("_swift_getObjCClassFromMetadata", SWIFT_CORE_LIB),
    ("_NSStringFromClass", "/System/Library/Frameworks/Foundation.framework/Foundation"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after3", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after4", "/usr/lib/libSystem.B.dylib"),
]
SWIFT_CODE = [
    adrp_word(CODE_VA, 0, OBJC_CLASS_VA & ~0xFFF),
    0x91040000,                    # add x0, x0, #0x100 (class ptr, ignored arg)
    bl_word(CODE_VA + 8, SWIFT_STUB_VA),
    0xAA0003F3,                    # mov x19, x0 (argv array)
    0xF9400260,                    # ldr x0, [x19, #0] (argv[0])
    bl_word(CODE_VA + 20, SWIFT_STUB_VA + 48),
    bl_word(CODE_VA + 24, SWIFT_STUB_VA + 12),
    bl_word(CODE_VA + 28, SWIFT_STUB_VA + 60),
    adrp_word(CODE_VA + 32, 0, OBJC_CLASS_VA & ~0xFFF),
    0x91040000,                    # add x0, x0, #0x100
    bl_word(CODE_VA + 40, SWIFT_STUB_VA + 24),
    0xAA0003E1,                    # mov x1, x0
    bl_word(CODE_VA + 48, SWIFT_STUB_VA + 72),
    0xAA0103E0,                    # mov x0, x1
    bl_word(CODE_VA + 56, SWIFT_STUB_VA + 36),
    0xAA0003E1,                    # mov x1, x0
    0xF9400820,                    # ldr x0, [x1, #16] (NSString name ptr)
    bl_word(CODE_VA + 68, SWIFT_STUB_VA + 84),
    0xD4001001,                    # svc #0x80
]
SWIFT_IPA = build_ipa(
    ARM64, SWIFT_CODE, build_macho_objc(SWIFT_CODE, SWIFT_STUBS, SWIFT_STUB_OFF))

BRIDGE_SYMBOL = "_$sSS10FoundationE36_unconditionallyBridgeFromObjectiveCySSSo8NSStringCSgFZ"
BRIDGE_OBJECT_VA = DATA_VMADDR + 0x300
BRIDGE_STUBS = [
    (BRIDGE_SYMBOL, "/usr/lib/swift/libswiftFoundation.dylib"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
]
BRIDGE_CODE = [
    adrp_word(CODE_VA, 0, BRIDGE_OBJECT_VA & ~0xFFF),
    0x910C0000,                    # add x0, x0, #0x300
    bl_word(CODE_VA + 8, OBJC_STUB_VA),
    0xAA0003F3,                    # mov x19, x0 (buffer)
    0xAA0103F4,                    # mov x20, x1 (count)
    0x39400260,                    # ldrb x0, [x19, #0]
    bl_word(CODE_VA + 24, OBJC_STUB_VA + 12),
    0xAA1403E0,                    # mov x0, x20
    bl_word(CODE_VA + 32, OBJC_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
BRIDGE_IPA = build_ipa(
    ARM64, BRIDGE_CODE, build_macho_objc(BRIDGE_CODE, BRIDGE_STUBS))

MSG_STUB_OFF = 0x480
MSG_STUB_VA = TEXT_VMADDR + MSG_STUB_OFF
MSG_STUBS = [
    ("_objc_msgSend", "/usr/lib/libobjc.A.dylib"),
    ("_objc_msgSendSuper2", "/usr/lib/libobjc.A.dylib"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after3", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after4", "/usr/lib/libSystem.B.dylib"),
]
SEL_ALLOC = DATA_VMADDR + 0x2A0
SEL_INIT = DATA_VMADDR + 0x2A8
SEL_CLASS = DATA_VMADDR + 0x2B0
SUPER_VA = DATA_VMADDR + 0x320


def _add_imm(rd, rn, imm):
    return 0x91000000 | (imm << 10) | (rn << 5) | rd


MSG_CODE = [
    adrp_word(CODE_VA, 0, OBJC_CLASS_VA & ~0xFFF),
    _add_imm(0, 0, 0x100),
    adrp_word(CODE_VA + 8, 1, SEL_ALLOC & ~0xFFF),
    _add_imm(1, 1, 0x2A0),
    bl_word(CODE_VA + 16, MSG_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    adrp_word(CODE_VA + 24, 1, SEL_INIT & ~0xFFF),
    _add_imm(1, 1, 0x2A8),
    0xAA1303E0,                    # mov x0, x19
    bl_word(CODE_VA + 36, MSG_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    0xF9400260,                    # ldr x0, [x19, #0]
    bl_word(CODE_VA + 48, MSG_STUB_VA + 24),
    0xAA1303E0,                    # mov x0, x19
    adrp_word(CODE_VA + 56, 1, SEL_CLASS & ~0xFFF),
    _add_imm(1, 1, 0x2B0),
    bl_word(CODE_VA + 64, MSG_STUB_VA),
    bl_word(CODE_VA + 68, MSG_STUB_VA + 36),
    adrp_word(CODE_VA + 72, 0, SUPER_VA & ~0xFFF),
    _add_imm(0, 0, 0x320),
    adrp_word(CODE_VA + 80, 1, SEL_INIT & ~0xFFF),
    _add_imm(1, 1, 0x2A8),
    bl_word(CODE_VA + 88, MSG_STUB_VA + 12),
    bl_word(CODE_VA + 92, MSG_STUB_VA + 48),
    0xD2800000,                    # mov x0, #0
    bl_word(CODE_VA + 100, MSG_STUB_VA),
    bl_word(CODE_VA + 104, MSG_STUB_VA + 60),
    0xD4001001,                    # svc #0x80
]
MSG_IPA = build_ipa(
    ARM64, MSG_CODE, build_macho_objc(MSG_CODE, MSG_STUBS, MSG_STUB_OFF))

TRAMP_ISLAND_VA = STACK_TOP + 16 * 1024 * 1024
TRAMP_CODE = [
    adrp_word(CODE_VA, 16, GOT_VA & ~0xFFF),
    0xF9400210,                    # ldr x16, [x16, #0]
    0xD2800540,                    # mov x0, #42
    0xD63F0200,                    # blr x16
    0xD28000E0,                    # mov x0, #7
    0xD63F0200,                    # blr x16
    0xD4001001,                    # svc #0x80
]
TRAMP_STUBS = [("_hello_after", "/usr/lib/libSystem.B.dylib", 1)]
TRAMP_IPA = build_ipa(ARM64, TRAMP_CODE, build_macho_policy(TRAMP_CODE, TRAMP_STUBS))

ATOM_SLOT_VA = DATA_VMADDR + 0x100
ATOM_STUB_VA = TEXT_VMADDR + 0x480
ATOM_CODE = [
    adrp_word(CODE_VA, 19, ATOM_SLOT_VA & ~0xFFF),
    _add_imm(19, 19, 0x100),
    0xD2800540,                    # mov x0, #42
    (3 << 30) | (8 << 24) | (1 << 23) | (31 << 16) | (31 << 10) | (19 << 5),  # stlr x0, [x19]
    (3 << 30) | (8 << 24) | (1 << 23) | (1 << 22) | (31 << 16) | (1 << 15) | (31 << 10) | (19 << 5),  # ldar x0, [x19]
    bl_word(CODE_VA + 20, ATOM_STUB_VA),
    0xD2800541,                    # mov x1, #42
    0xD2800C60,                    # mov x0, #99
    (3 << 30) | (8 << 24) | (1 << 23) | (1 << 21) | (1 << 16) | (31 << 10) | (19 << 5),  # cas x1, x0, [x19]
    bl_word(CODE_VA + 36, ATOM_STUB_VA + 12),
    (3 << 30) | (8 << 24) | (1 << 23) | (1 << 22) | (31 << 16) | (1 << 15) | (31 << 10) | (19 << 5),  # ldar x0, [x19]
    bl_word(CODE_VA + 44, ATOM_STUB_VA + 24),
    0xD28000E0,                    # mov x0, #7
    (3 << 30) | (8 << 24) | (1 << 16) | (31 << 10) | (19 << 5),  # stxr w1, x0, [x19]
    bl_word(CODE_VA + 56, ATOM_STUB_VA + 36),
    0xD4001001,                    # svc #0x80
]
ATOM_STUBS = [
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 1),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib", 1),
    ("_hello_after3", "/usr/lib/libSystem.B.dylib", 1),
    ("_hello_after4", "/usr/lib/libSystem.B.dylib", 1),
]
ATOM_STUB_VA = TEXT_VMADDR + 0x480
ATOM_IPA = build_ipa(ARM64, ATOM_CODE, build_macho_policy(ATOM_CODE, ATOM_STUBS, 0x480))

FMT1_STUB_VA = TEXT_VMADDR + 0x440
FMT1_CODE = [
    adrp_word(CODE_VA, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x10),
    0xF9400000,                    # ldr x0, [x0, #0]
    0x39400000,                    # ldrb w0, [x0, #0]
    bl_word(CODE_VA + 16, FMT1_STUB_VA),
    adrp_word(CODE_VA + 20, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x20),
    0xF9400020,                    # ldr x0, [x1, #0]
    0xD63F0000,                    # blr x0
    0xD4001001,                    # svc #0x80
]
FMT1_IPA = build_ipa(ARM64, FMT1_CODE, build_macho_format1(FMT1_CODE))


def _sbfm(rd, rn, immr, imms):
    return (1 << 31) | (2 << 29) | (0x26 << 23) | (1 << 22) | (immr << 16) | (imms << 10) | (rn << 5) | rd


def _ubfm(rd, rn, immr, imms):
    return (1 << 31) | (0 << 29) | (0x26 << 23) | (1 << 22) | (immr << 16) | (imms << 10) | (rn << 5) | rd


def _bfm(rd, rn, immr, imms):
    return (1 << 31) | (1 << 29) | (0x26 << 23) | (1 << 22) | (immr << 16) | (imms << 10) | (rn << 5) | rd


def _extr(rd, rn, rm, imm):
    return 0x93C00000 | (rm << 16) | (imm << 10) | (rn << 5) | rd


BIT_STUB_VA = TEXT_VMADDR + 0x480
BIT_CODE = [
    0x928001E0,                    # movn x0, #15 (x0 = -16)
    _sbfm(0, 0, 2, 63),            # asr x0, x0, #2
    bl_word(CODE_VA + 8, BIT_STUB_VA),
    0xD2800020,                    # mov x0, #1
    _ubfm(0, 0, 24, 23),           # lsl x0, x0, #40
    bl_word(CODE_VA + 20, BIT_STUB_VA + 12),
    0xD2801000,                    # mov x0, #128
    _sbfm(0, 0, 0, 7),             # sxtb x0, w0
    0xAA0003F3,                    # mov x19, x0
    bl_word(CODE_VA + 36, BIT_STUB_VA + 24),
    _extr(0, 19, 19, 8),           # extr x0, x19, x19, #8 (ror)
    bl_word(CODE_VA + 44, BIT_STUB_VA + 36),
    0xD2801FE0,                    # mov x0, #255
    0xD2800001,                    # mov x1, #0
    _bfm(1, 0, 56, 7),             # bfi x1, x0, #8, #8
    bl_word(CODE_VA + 60, BIT_STUB_VA + 48),
    0xD4001001,                    # svc #0x80
]
BIT_STUBS = [(f"_hello_after{i}" if i > 1 else "_hello_after",
              "/usr/lib/libSystem.B.dylib", 1) for i in range(1, 6)]
BIT_IPA = build_ipa(ARM64, BIT_CODE, build_macho_policy(BIT_CODE, BIT_STUBS, 0x480))

ONCE_TOKEN_VA = DATA_VMADDR + 0x400
ONCE_STUB_OFF = 0x4C0
ONCE_STUB_VA = TEXT_VMADDR + ONCE_STUB_OFF
ONCE_STUBS = [
    ("_dispatch_once_f", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
]
ONCE_WORK_VA = TEXT_VMADDR + 0x480
ONCE_CODE = [
    adrp_word(CODE_VA, 0, ONCE_TOKEN_VA & ~0xFFF),
    _add_imm(0, 0, 0x400),
    adrp_word(CODE_VA + 8, 1, OBJC_CLASS_VA & ~0xFFF),
    _add_imm(1, 1, 0x100),
    adrp_word(CODE_VA + 16, 2, ONCE_WORK_VA & ~0xFFF),
    _add_imm(2, 2, 0x480),
    bl_word(CODE_VA + 24, ONCE_STUB_VA),
    adrp_word(CODE_VA + 28, 0, ONCE_TOKEN_VA & ~0xFFF),
    _add_imm(0, 0, 0x400),
    0xF9400000,                    # ldr x0, [x0, #0]
    bl_word(CODE_VA + 40, ONCE_STUB_VA + 12),
    adrp_word(CODE_VA + 44, 0, ONCE_TOKEN_VA & ~0xFFF),
    _add_imm(0, 0, 0x400),
    adrp_word(CODE_VA + 52, 1, OBJC_CLASS_VA & ~0xFFF),
    _add_imm(1, 1, 0x100),
    adrp_word(CODE_VA + 60, 2, ONCE_WORK_VA & ~0xFFF),
    _add_imm(2, 2, 0x480),
    bl_word(CODE_VA + 68, ONCE_STUB_VA),
    adrp_word(CODE_VA + 72, 0, ONCE_TOKEN_VA & ~0xFFF),
    _add_imm(0, 0, 0x400),
    0xF9400000,                    # ldr x0, [x0, #0]
    bl_word(CODE_VA + 84, ONCE_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
ONCE_IPA = build_ipa(
    ARM64, ONCE_CODE, build_macho_objc(ONCE_CODE, ONCE_STUBS, ONCE_STUB_OFF, place_imp=True))

EXT_STUB_VA = TEXT_VMADDR + 0x480
EXT_CODE = [
    0x92800009,                    # movn x9, #0 (x9 = -1)
    0xD2820001,                    # mov x1, #4096
    0x8B29C020,                    # add x0, x1, w9, sxtw #0
    bl_word(CODE_VA + 12, EXT_STUB_VA),
    0xD2801000,                    # mov x0, #128
    0x8B201020,                    # add x0, x1, w0, uxtb #4
    bl_word(CODE_VA + 24, EXT_STUB_VA + 12),
    0xD4001001,                    # svc #0x80
]
EXT_STUBS = [
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 1),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib", 1),
]
EXT_IPA = build_ipa(ARM64, EXT_CODE, build_macho_policy(EXT_CODE, EXT_STUBS, 0x480))

AVAIL_STUB_VA = TEXT_VMADDR + 0x480
AVAIL_CODE = [
    0xD1000000 | (16 << 10) | (31 << 5) | 31,         # sub sp, sp, #16
    0x52800040,                    # mov w0, #2 (platform iOS)
    0xB90003E0,                    # str w0, [sp, #0]
    (2 << 29) | (0x25 << 23) | (1 << 21) | (13 << 5),  # movz w0, #13, lsl #16
    0xB90007E0,                    # str w0, [sp, #4]
    0x52800040,                    # mov w0, #2
    0xB9000BE0,                    # str w0, [sp, #8]
    (2 << 29) | (0x25 << 23) | (1 << 21) | (99 << 5),  # movz w0, #99, lsl #16
    0xB9000FE0,                    # str w0, [sp, #12]
    0x52800040,                    # mov w0, #2 (count)
    0x910003E1,                    # mov x1, sp (add x1, sp, #0)
    bl_word(CODE_VA + 44, AVAIL_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    bl_word(CODE_VA + 52, AVAIL_STUB_VA + 12),
    0x52800040,                    # mov w0, #2
    0xB90003E0,                    # str w0, [sp, #0]
    (2 << 29) | (0x25 << 23) | (1 << 21) | (13 << 5),  # movz w0, #13, lsl #16
    0xB90007E0,                    # str w0, [sp, #4]
    0xB9000BFF,                    # str wzr, [sp, #8]
    0x52800020,                    # mov w0, #1 (count)
    0x910003E1,                    # mov x1, sp (add x1, sp, #0)
    bl_word(CODE_VA + 84, AVAIL_STUB_VA),
    bl_word(CODE_VA + 88, AVAIL_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
AVAIL_STUBS = [
    ("__availability_version_check", "/usr/lib/libSystem.B.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 1),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib", 1),
]
AVAIL_IPA = build_ipa(
    ARM64, AVAIL_CODE, build_macho_policy(AVAIL_CODE, AVAIL_STUBS, 0x480))

GETTYPE_MANGLED_VA = DATA_VMADDR + 0x3B0
GETTYPE_CODE = [
    adrp_word(CODE_VA, 0, GETTYPE_MANGLED_VA & ~0xFFF),
    _add_imm(0, 0, 0x3B0),
    0xD28004A1,                    # mov x1, #37
    0xD2800002,                    # mov x2, #0
    bl_word(CODE_VA + 16, OBJC_STUB_VA),
    0xAA0003E1,                    # mov x1, x0
    bl_word(CODE_VA + 24, OBJC_STUB_VA + 12),
    0xD4001001,                    # svc #0x80
]
GETTYPE_STUBS = [
    ("_swift_getTypeByMangledNameInContext", "/usr/lib/swift/libswiftCore.dylib"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
]
GETTYPE_IPA = build_ipa(
    ARM64, GETTYPE_CODE, build_macho_objc(GETTYPE_CODE, GETTYPE_STUBS))

GETTYPE2_CODE = [
    adrp_word(CODE_VA, 0, DATA_VMADDR & ~0xFFF),
    _add_imm(0, 0, 0x360),
    0xD2800541,                    # mov x1, #42
    0xD2800002,                    # mov x2, #0
    bl_word(CODE_VA + 16, OBJC_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    bl_word(CODE_VA + 24, OBJC_STUB_VA + 12),
    adrp_word(CODE_VA + 28, 0, DATA_VMADDR & ~0xFFF),
    _add_imm(0, 0, 0x360),
    0xD2800541,                    # mov x1, #42
    0xD2800002,                    # mov x2, #0
    bl_word(CODE_VA + 44, OBJC_STUB_VA),
    0xAA0003E1,                    # mov x1, x19
    bl_word(CODE_VA + 52, OBJC_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
GETTYPE2_STUBS = [
    ("_swift_getTypeByMangledNameInContext", "/usr/lib/swift/libswiftCore.dylib"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
]
GETTYPE2_IPA = build_ipa(
    ARM64, GETTYPE2_CODE, build_macho_objc(GETTYPE2_CODE, GETTYPE2_STUBS))

ALLOC_STUB_VA = TEXT_VMADDR + 0x480
ALLOC_CODE = [
    adrp_word(CODE_VA, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x100),
    0xD2800301,                    # mov x1, #24
    0xD28000E2,                    # mov x2, #7
    bl_word(CODE_VA + 16, ALLOC_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    0xD2800B40,                    # mov x0, #0x5a
    0xF9000A60,                    # str x0, [x19, #16]
    0xF9400A60,                    # ldr x0, [x19, #16]
    bl_word(CODE_VA + 36, ALLOC_STUB_VA + 12),
    0xD4001001,                    # svc #0x80
]
ALLOC_STUBS = [
    ("_swift_allocObject", "/usr/lib/swift/libswiftCore.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
]
ALLOC_IPA = build_ipa(
    ARM64, ALLOC_CODE, build_macho_policy(ALLOC_CODE, ALLOC_STUBS, 0x480))


def _csel_word(sf, op, rm, cond, bit10, rn, rd):
    return (sf << 31) | (op << 30) | (0xD4 << 21) | (rm << 16) | (cond << 12) | (bit10 << 10) | (rn << 5) | rd


CSEL_STUB_VA = TEXT_VMADDR + 0x480
CSEL_CODE = [
    0xD28000A0,                    # mov x0, #5
    (1 << 31) | (1 << 30) | (1 << 29) | (0x11 << 24) | (7 << 10) | (0 << 5) | 31,  # cmp x0, #7
    _csel_word(0, 0, 31, 10, 1, 31, 0),  # cset w0, lt
    bl_word(CODE_VA + 12, CSEL_STUB_VA),
    0xD2800120,                    # mov x0, #9
    (1 << 31) | (1 << 30) | (1 << 29) | (0x11 << 24) | (7 << 10) | (0 << 5) | 31,  # cmp x0, #7
    _csel_word(0, 0, 31, 10, 1, 31, 0),  # cset w0, lt
    bl_word(CODE_VA + 28, CSEL_STUB_VA + 12),
    0xD28000A0,                    # mov x0, #5
    0xD2800121,                    # mov x1, #9
    (1 << 31) | (1 << 30) | (1 << 29) | (0x0B << 24) | (1 << 16) | 31,  # cmp x0, x1
    _csel_word(1, 0, 1, 0, 0, 0, 0),     # csel x0, x0, x1, eq
    0xAA0003F3,                    # mov x19, x0
    bl_word(CODE_VA + 52, CSEL_STUB_VA + 24),
    0xAA1303E0,                    # mov x0, x19
    0xD2800061,                    # mov x1, #3
    (1 << 31) | (1 << 30) | (1 << 29) | (0x0B << 24) | (1 << 16) | 31,  # cmp x0, x1
    _csel_word(1, 1, 1, 11, 1, 0, 0),    # csneg x0, x0, x1, lt
    bl_word(CODE_VA + 72, CSEL_STUB_VA + 36),
    0xD4001001,                    # svc #0x80
]
CSEL_STUBS = [(f"_hello_after{i}" if i > 1 else "_hello_after",
               "/usr/lib/libSystem.B.dylib", 1) for i in range(1, 5)]
CSEL_IPA = build_ipa(
    ARM64, CSEL_CODE, build_macho_policy(CSEL_CODE, CSEL_STUBS, 0x480))


def _movi_vec(rd, imm8, cmode=0b1110, op=0, q=1):
    return ((q << 30) | (0x0F << 24) | (op << 23) | (cmode << 12) | (1 << 10)
            | (((imm8 >> 5) & 7) << 16) | ((imm8 & 31) << 5) | rd)


def _veclog(q, u, b2321, rm, rn, rd):
    return (q << 30) | (u << 29) | (0x0E << 24) | (b2321 << 21) | (rm << 16) | (7 << 10) | (rn << 5) | rd


SIMD_STUB_VA = TEXT_VMADDR + 0x480
SIMD_CODE = [
    _movi_vec(0, 0xAB),
    _movi_vec(1, 0xF0),
    _veclog(1, 0, 5, 1, 0, 0),     # orr v0.16b, v0.16b, v1.16b
    adrp_word(CODE_VA + 12, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x380),
    0xAA0003F3,                    # mov x19, x0
    (0x3D << 24) | (2 << 22) | (19 << 5),  # str q0, [x19, #0]
    0xF9400260,                    # ldr x0, [x19, #0]
    bl_word(CODE_VA + 32, SIMD_STUB_VA),
    _movi_vec(2, 0xFF),
    _veclog(1, 1, 1, 2, 0, 0),     # eor v0.16b, v0.16b, v2.16b
    (0x3D << 24) | (2 << 22) | (19 << 5),  # str q0, [x19, #0]
    0xF9400260,                    # ldr x0, [x19, #0]
    bl_word(CODE_VA + 52, SIMD_STUB_VA + 12),
    0xD4001001,                    # svc #0x80
]
SIMD_STUBS = [
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 1),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib", 1),
]
SIMD_IPA = build_ipa(
    ARM64, SIMD_CODE, build_macho_policy(SIMD_CODE, SIMD_STUBS, 0x480))

SYSCTL_STUB_VA = TEXT_VMADDR + 0x480
SYSCTL_CODE = [
    adrp_word(CODE_VA, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x3C0),
    0xD2800001,                    # mov x1, #0
    adrp_word(CODE_VA + 12, 2, GOT_VA & ~0xFFF),
    _add_imm(2, 2, 0x400),
    0xD2800003,                    # mov x3, #0
    0xD2800004,                    # mov x4, #0
    bl_word(CODE_VA + 28, SYSCTL_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    adrp_word(CODE_VA + 36, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x400),
    0xF9400000,                    # ldr x0, [x0, #0]
    bl_word(CODE_VA + 48, SYSCTL_STUB_VA + 12),
    adrp_word(CODE_VA + 52, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x3C0),
    adrp_word(CODE_VA + 60, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x420),
    adrp_word(CODE_VA + 60, 2, GOT_VA & ~0xFFF),
    _add_imm(2, 2, 0x400),
    0xD2800003,                    # mov x3, #0
    0xD2800004,                    # mov x4, #0
    bl_word(CODE_VA + 84, SYSCTL_STUB_VA),
    0xF9400020,                    # ldr x0, [x1, #0]
    bl_word(CODE_VA + 92, SYSCTL_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
SYSCTL_STUBS = [
    ("_sysctlbyname", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
]
SYSCTL_STUB_VA = TEXT_VMADDR + 0x480
SYSCTL_IPA = build_ipa(
    ARM64, SYSCTL_CODE, build_macho_objc(SYSCTL_CODE, SYSCTL_STUBS, 0x480))

ALLOCBUF_STUB_VA = TEXT_VMADDR + 0x480
ALLOCBUF_CODE = [
    adrp_word(CODE_VA, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x100),
    0xD28000D3,                    # mov x19, #6
    0xAA1303E0,                    # mov x0, x19
    bl_word(CODE_VA + 16, ALLOCBUF_STUB_VA),
    0xAA0003F5,                    # mov x21, x0
    0xF9000000 | (2 << 10) | (21 << 5) | 19,  # str x19, [x21, #16]
    0xF9400000 | (2 << 10) | (21 << 5) | 0,  # ldr x0, [x21, #16]
    bl_word(CODE_VA + 32, ALLOCBUF_STUB_VA + 12),
    0xD4001001,                    # svc #0x80
]
ALLOCBUF_STUBS = [
    ("_$sSa28_allocateBufferUninitialized15minimumCapacitys06_ArrayB0VyxGSi_tFZ",
     "/usr/lib/swift/libswiftCore.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
]
ALLOCBUF_IPA = build_ipa(
    ARM64, ALLOCBUF_CODE, build_macho_policy(ALLOCBUF_CODE, ALLOCBUF_STUBS, 0x480))

INITSTATIC_CODE = [
    adrp_word(CODE_VA, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x100),
    bl_word(CODE_VA + 8, TEXT_VMADDR + 0x480),
    0xAA0003F3,                    # mov x19, x0
    0xF9400000,                    # ldr x0, [x19, #0]
    bl_word(CODE_VA + 20, TEXT_VMADDR + 0x48C),
    0xD4001001,                    # svc #0x80
]
INITSTATIC_STUBS = [
    ("_swift_initStaticObject", "/usr/lib/swift/libswiftCore.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
]
INITSTATIC_IPA = build_ipa(
    ARM64, INITSTATIC_CODE, build_macho_policy(INITSTATIC_CODE, INITSTATIC_STUBS, 0x480))

HEAPOBJ_STUB_VA = TEXT_VMADDR + 0x480
HEAPOBJ_CODE = [
    adrp_word(CODE_VA, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x100),
    0xD2800301,                    # mov x1, #24
    0xD28000E2,                    # mov x2, #7
    bl_word(CODE_VA + 16, HEAPOBJ_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    0xF9400000 | (1 << 10) | (19 << 5),  # ldr x0, [x19, #8] (refcount word)
    bl_word(CODE_VA + 28, HEAPOBJ_STUB_VA + 12),
    0xF9400000 | (19 << 5),        # ldr x0, [x19, #0] (metadata slot)
    bl_word(CODE_VA + 36, HEAPOBJ_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
HEAPOBJ_STUBS = [
    ("_swift_allocObject", "/usr/lib/swift/libswiftCore.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib", 2),
]
HEAPOBJ_IPA = build_ipa(
    ARM64, HEAPOBJ_CODE, build_macho_policy(HEAPOBJ_CODE, HEAPOBJ_STUBS, 0x480))

EMPTYARRAY_STUB_VA = TEXT_VMADDR + 0x480
EMPTYARRAY_CODE = [
    adrp_word(CODE_VA, 1, GOT_VA & ~0xFFF),
    0xF9400021,                    # ldr x1, [x1, #0] (__swiftEmptyArrayStorage slot)
    0xF9400C20,                    # ldr x0, [x1, #24] (bridged capacity word)
    bl_word(CODE_VA + 12, EMPTYARRAY_STUB_VA + 12),
    0xD4001001,                    # svc #0x80
]
EMPTYARRAY_IPA = build_ipa(
    ARM64, EMPTYARRAY_CODE,
    build_macho_policy(EMPTYARRAY_CODE, [
        ("__swiftEmptyArrayStorage", "/usr/lib/swift/libswiftCore.dylib", 1),
        ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
    ], 0x480))

RUNLOOP_STUB_VA = TEXT_VMADDR + 0x480
RUNLOOP_CODE = [
    bl_word(CODE_VA + 0, RUNLOOP_STUB_VA),
    0xAA0003F3,                    # mov x19, x0
    0xAA1303E0,                    # mov x0, x19
    0x52824681,                    # mov w1, #0x1234
    0xAA1F03E2,                    # mov x2, xzr
    bl_word(CODE_VA + 20, RUNLOOP_STUB_VA + 12),
    0xAA1303E0,                    # mov x0, x19
    bl_word(CODE_VA + 28, RUNLOOP_STUB_VA + 24),
    0xAA1303E0,                    # mov x0, x19
    0xD2800021,                    # mov x1, #1
    bl_word(CODE_VA + 40, RUNLOOP_STUB_VA + 36),
    bl_word(CODE_VA + 44, RUNLOOP_STUB_VA + 48),
    0xD4001001,                    # svc #0x80
]
RUNLOOP_IPA = build_ipa(
    ARM64, RUNLOOP_CODE,
    build_macho_policy(RUNLOOP_CODE, [
        ("_CFRunLoopGetMain",
         "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", 1),
        ("_CFRunLoopAddSource",
         "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", 1),
        ("_CFRunLoopStop",
         "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", 1),
        ("_CFRunLoopRunInMode",
         "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", 1),
        ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
    ], 0x480))


def _logimm(sf, opc, n, immr, imms, rn, rd):
    return (sf << 31) | (opc << 29) | (0x24 << 23) | (n << 22) | (immr << 16) | (imms << 10) | (rn << 5) | rd


LOGIMM_STUB_VA = TEXT_VMADDR + 0x480
LOGIMM_CODE = [
    0x92800000,                    # movn x0, #0
    _logimm(1, 0, 1, 61, 53, 0, 0),  # and x0, x0, #0x1fffffffffffff8
    bl_word(CODE_VA + 8, LOGIMM_STUB_VA),
    0xD29FE000,                    # mov x0, #0xff00
    _logimm(1, 1, 1, 0, 7, 0, 0),  # orr x0, x0, #0xff
    bl_word(CODE_VA + 20, LOGIMM_STUB_VA + 12),
    0xD2801FE0,                    # mov x0, #0xff
    _logimm(1, 2, 1, 0, 7, 0, 0),  # eor x0, x0, #0xff
    bl_word(CODE_VA + 32, LOGIMM_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
LOGIMM_STUBS = [(f"_hello_after{i}" if i > 1 else "_hello_after",
                 "/usr/lib/libSystem.B.dylib", 1) for i in range(1, 4)]
LOGIMM_IPA = build_ipa(
    ARM64, LOGIMM_CODE, build_macho_policy(LOGIMM_CODE, LOGIMM_STUBS, 0x480))

FP_CODE = [
    adrp_word(CODE_VA, 0, DATA_VMADDR & ~0xFFF),
    _add_imm(0, 0, 0x360),
    0x3DC00000,                    # ldr q0, [x0, #0]
    adrp_word(CODE_VA + 12, 1, DATA_VMADDR & ~0xFFF),
    _add_imm(1, 1, 0x380),
    0x3D800020,                    # str q0, [x1, #0]
    0xF9400020,                    # ldr x0, [x1, #0]
    bl_word(CODE_VA + 28, OBJC_STUB_VA),
    0xD4001001,                    # svc #0x80
]
FP_STUBS = [("_hello_after", "/usr/lib/libSystem.B.dylib")]
FP_IPA = build_ipa(ARM64, FP_CODE, build_macho_objc(FP_CODE, FP_STUBS))

DATABIND_CODE = [
    adrp_word(CODE_VA, 16, GOT_VA & ~0xFFF),
    0xF9400210,                    # ldr x16, [x16, #0] (data bind slot)
    0xAA1003F3,                    # mov x19, x16
    0xF9400260,                    # ldr x0, [x19, #0]
    0xAA1303E1,                    # mov x1, x19
    bl_word(CODE_VA + 20, TEXT_VMADDR + 0x48C),
    0xD4001001,                    # svc #0x80
]
DATABIND_STUBS = [
    ("_$sScSendableP", "/usr/lib/swift/libswiftCore.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
]
DATABIND_IPA = build_ipa(
    ARM64, DATABIND_CODE, build_macho_policy(DATABIND_CODE, DATABIND_STUBS, 0x480))

WIT_STUB_VA = TEXT_VMADDR + 0x480
WIT_CODE = [
    adrp_word(CODE_VA, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x100),
    adrp_word(CODE_VA + 8, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x200),
    bl_word(CODE_VA + 16, WIT_STUB_VA),
    0xAA0003E1,                    # mov x1, x0
    bl_word(CODE_VA + 24, WIT_STUB_VA + 12),
    adrp_word(CODE_VA + 28, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x100),
    adrp_word(CODE_VA + 36, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x200),
    bl_word(CODE_VA + 44, WIT_STUB_VA),
    0xAA0003E1,                    # mov x1, x0
    bl_word(CODE_VA + 52, WIT_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
WIT_STUBS = [
    ("_swift_getWitnessTable", "/usr/lib/swift/libswiftCore.dylib", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib", 2),
]
WIT_IPA = build_ipa(ARM64, WIT_CODE, build_macho_policy(WIT_CODE, WIT_STUBS, 0x480))

UI_STUBS = [
    ("_objc_opt_self", "/usr/lib/libobjc.A.dylib"),
    (UIAPPLICATIONMAIN, "/usr/lib/swift/libswiftUIKit.dylib"),
    ("_hello_after", "/usr/lib/libSystem.B.dylib"),
    ("_hello_after2", "/usr/lib/libSystem.B.dylib"),
]
UI_CODE = [
    adrp_word(CODE_VA, 0, OBJC_CLASS_VA & ~0xFFF),
    _add_imm(0, 0, 0x100),
    bl_word(CODE_VA + 8, OBJC_STUB_VA),
    adrp_word(CODE_VA + 12, 4, OBJC_NAME_VA & ~0xFFF),
    _add_imm(4, 4, 0x280),
    0xD2800225,                    # mov x5, #17
    bl_word(CODE_VA + 24, OBJC_STUB_VA + 12),
    0xAA0003F3,                    # mov x19, x0
    bl_word(CODE_VA + 32, OBJC_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
]
UI_IPA = build_ipa(
    ARM64, UI_CODE, build_macho_objc(UI_CODE, UI_STUBS, OBJC_STUB_OFF, place_imp=True))
UI_IMP_VA = TEXT_VMADDR + 0x480
UI_SEL_VA = DATA_VMADDR + 0x360


def write_case(name, args, code, stdout=None, stderr=None, inputs=None):
    d = CASES / name
    d.mkdir(parents=True, exist_ok=True)
    arg_lines = "".join(f'  "{a}",\n' for a in args)
    toml = (
        'bin.name = "ipa-simulator"\n'
        f"args = [\n{arg_lines}]\n"
        f"status.code = {code}\n"
        "fs.sandbox = true\n"
    )
    (d.with_suffix(".toml")).write_bytes(toml.encode())
    if stdout is not None:
        d.with_suffix(".stdout").write_bytes(stdout.encode())
    elif (d.with_suffix(".stdout")).exists():
        d.with_suffix(".stdout").unlink()
    if stderr is not None:
        d.with_suffix(".stderr").write_bytes(stderr.encode())
    elif (d.with_suffix(".stderr")).exists():
        d.with_suffix(".stderr").unlink()
    indir = Path(str(d) + ".in")
    if inputs:
        indir.mkdir(parents=True, exist_ok=True)
        for fname, data in inputs.items():
            target = indir / fname
            target.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(data, Path):
                shutil.copyfile(data, target)
            else:
                target.write_bytes(data)


def hexs(v: int) -> str:
    return f"0x{v:x}"


def stremio_inspect_json() -> str:
    z = zipfile.ZipFile(STREMIO_IPA)
    info = plistlib.loads(z.read("Payload/Stremio.app/Info.plist"))
    binary = z.read("Payload/Stremio.app/Stremio")
    ncmds = struct.unpack("<I", binary[16:20])[0]
    linked = []
    entryoff = None
    cryptid = None
    off = 32
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack("<II", binary[off:off + 8])
        if cmd in (0xC, 0x80000018, 0x8000001F, 0x20, 0x80000023):
            noff = struct.unpack("<I", binary[off + 8:off + 12])[0]
            end = binary.find(b"\0", off + noff)
            linked.append(binary[off + noff:end].decode())
        elif cmd == 0x2C:
            cryptid = struct.unpack("<I", binary[off + 16:off + 20])[0]
        elif cmd == 0x80000028:
            entryoff = struct.unpack("<Q", binary[off + 8:off + 16])[0]
        off += cmdsize
    frameworks = []
    for n in z.namelist():
        parts = n.split("/")
        if (len(parts) == 5 and parts[0] == "Payload" and parts[2] == "Frameworks"
                and parts[3].endswith(".framework") and parts[4] == parts[3][:-len(".framework")]):
            frameworks.append({"name": parts[4], "size": z.getinfo(n).file_size})
    frameworks.sort(key=lambda f: f["name"])
    obj = {
        "bundle_id": info["CFBundleIdentifier"],
        "executable": info["CFBundleExecutable"],
        "version": info["CFBundleShortVersionString"],
        "build": info["CFBundleVersion"],
        "minimum_os": info["MinimumOSVersion"],
        "arch": "arm64",
        "entry_point": hexs(0x100000000 + entryoff),
        "crypt_id": cryptid,
        "linked_libraries": linked,
        "embedded_frameworks": frameworks,
    }
    return json.dumps(obj, indent=2) + "\n"


INSPECT_HELLO_TEXT = (
    "bundle: com.example.hello\n"
    "executable: Hello\n"
    "version: 1.0 (1)\n"
    "minimum_os: 15.0\n"
    "arch: arm64\n"
    f"entry_point: {hexs(CODE_VA)}\n"
    "crypt_id: 0\n"
    "linked_libraries:\n"
    "  /usr/lib/libSystem.B.dylib\n"
    "embedded_frameworks: (none)\n"
)

INSPECT_HELLO_JSON = json.dumps({
    "bundle_id": "com.example.hello",
    "executable": "Hello",
    "version": "1.0",
    "build": "1",
    "minimum_os": "15.0",
    "arch": "arm64",
    "entry_point": hexs(CODE_VA),
    "crypt_id": 0,
    "linked_libraries": ["/usr/lib/libSystem.B.dylib"],
    "embedded_frameworks": [],
}, indent=2) + "\n"

RUN_HELLO_STUB_TEXT = (
    "first_external_call:\n"
    "  kind: stub-import\n"
    "  symbol: _hello_external\n"
    "  library: /usr/lib/libSystem.B.dylib\n"
    f"  stub: {hexs(STUB_VA)}\n"
    f"  pc: {hexs(CODE_VA + 8)}\n"
    "  instructions_executed: 3\n"
    "  x0: 0x2a\n"
    "  x1: 0x7\n"
    "  x2: 0x0\n"
    "  x3: 0x0\n"
    "  x4: 0x0\n"
    "  x5: 0x0\n"
    "  x6: 0x0\n"
    "  x7: 0x0\n"
    f"  sp: {hexs(STACK_TOP)}\n"
    f"  lr: {hexs(CODE_VA + 12)}\n"
)

RUN_HELLO_STUB_JSON = json.dumps({
    "kind": "stub-import",
    "symbol": "_hello_external",
    "library": "/usr/lib/libSystem.B.dylib",
    "stub": hexs(STUB_VA),
    "pc": hexs(CODE_VA + 8),
    "instructions_executed": 3,
    "registers": {"x0": "0x2a", "x1": "0x7", "x2": "0x0", "x3": "0x0",
                  "x4": "0x0", "x5": "0x0", "x6": "0x0", "x7": "0x0"},
    "sp": hexs(STACK_TOP),
    "lr": hexs(CODE_VA + 12),
}, indent=2) + "\n"

RUN_HELLO_SVC_TEXT = (
    "first_external_call:\n"
    "  kind: svc\n"
    "  immediate: 0x80\n"
    f"  pc: {hexs(CODE_VA + 4)}\n"
    "  instructions_executed: 1\n"
    "  x0: 0x3\n"
    "  x1: 0x0\n"
    "  x2: 0x0\n"
    "  x3: 0x0\n"
    "  x4: 0x0\n"
    "  x5: 0x0\n"
    "  x6: 0x0\n"
    "  x7: 0x0\n"
    f"  sp: {hexs(STACK_TOP)}\n"
    "  lr: 0x0\n"
)

RUN_STREMIO_TEXT = (
    "first_external_call:\n"
    "  kind: stub-import\n"
    "  symbol: _objc_opt_self\n"
    "  library: /usr/lib/libobjc.A.dylib\n"
    "  stub: 0x100b941f4\n"
    "  pc: 0x1001d8810\n"
    "  instructions_executed: 8\n"
    "  x0: 0x100f03620\n"
    "  x1: 0x0\n"
    "  x2: 0x0\n"
    "  x3: 0x0\n"
    "  x4: 0x0\n"
    "  x5: 0x0\n"
    "  x6: 0x0\n"
    "  x7: 0x0\n"
    "  sp: 0x101213fe0\n"
    "  lr: 0x1001d8814\n"
)

write_case("inspect-hello-text", ["inspect", "hello.ipa"], 0,
           stdout=INSPECT_HELLO_TEXT, inputs={"hello.ipa": HELLO_IPA})
write_case("inspect-hello-json", ["inspect", "--json", "hello.ipa"], 0,
           stdout=INSPECT_HELLO_JSON, inputs={"hello.ipa": HELLO_IPA})
write_case("run-hello-stub-text", ["run", "hello.ipa"], 0,
           stdout=RUN_HELLO_STUB_TEXT, inputs={"hello.ipa": HELLO_IPA})
write_case("run-hello-stub-json", ["run", "--json", "hello.ipa"], 0,
           stdout=RUN_HELLO_STUB_JSON, inputs={"hello.ipa": HELLO_IPA})
write_case("run-hello-svc-text", ["run", "svc.ipa"], 0,
           stdout=RUN_HELLO_SVC_TEXT, inputs={"svc.ipa": SVC_IPA})
write_case("run-hello-unsupported", ["run", "unsupported.ipa"], 5,
           stdout="", stderr=f"ipa-simulator: unsupported instruction 0xffffffff at pc {hexs(CODE_VA)}\n",
           inputs={"unsupported.ipa": BADINSN_IPA})
write_case("run-hello-loop-limit", ["run", "loop.ipa"], 5,
           stdout="", stderr=f"ipa-simulator: instruction limit exceeded (10000000) at pc {hexs(CODE_VA)}\n",
           inputs={"loop.ipa": LOOP_IPA})
write_case("inspect-missing", ["inspect", "missing.ipa"], 2,
           stdout="", stderr="ipa-simulator: missing.ipa: No such file or directory (os error 2)\n")
write_case("inspect-encrypted", ["inspect", "bad.ipa"], 3,
           stdout="", stderr="ipa-simulator: bad.ipa: not a readable IPA package (corrupt ZIP or encrypted variant)\n",
           inputs={"bad.ipa": b"this is not a zip archive\n"})
write_case("inspect-wrong-arch", ["inspect", "badarch.ipa"], 4,
           stdout="", stderr="ipa-simulator: Hello: unsupported CPU type 0x01000007 (expected arm64)\n",
           inputs={"badarch.ipa": BADARCH_IPA})
write_case("usage-no-args", [], 2,
           stdout="", stderr="usage: ipa-simulator <inspect|run> [--json] [--trace] [--max-calls <n>] [--gui] [--window-smoke] <ipa>\n")
write_case("inspect-stremio-json", ["inspect", "--json", "Stremio-2.1.4-29-plain.ipa"], 0,
           stdout=stremio_inspect_json(), inputs={"Stremio-2.1.4-29-plain.ipa": STREMIO_IPA})
write_case("run-stremio-text", ["run", "Stremio-2.1.4-29-plain.ipa"], 0,
           stdout=RUN_STREMIO_TEXT, inputs={"Stremio-2.1.4-29-plain.ipa": STREMIO_IPA})

def _trace_regs(x0: int, x1: int, sp: int, lr: int) -> str:
    vals = [x0, x1, 0, 0, 0, 0, 0, 0]
    lines = "".join(f"     x{i}: {hexs(v)}\n" for i, v in enumerate(vals))
    return lines + f"     sp: {hexs(sp)}\n     lr: {hexs(lr)}\n"


TRACE_CALL1 = (
    "  1. stub-import _hello_external (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    f"     stub: {hexs(STUB_VA)}\n"
    f"     pc: {hexs(CODE_VA + 4)}\n"
    + _trace_regs(0x2A, 0, STACK_TOP, CODE_VA + 8)
)
TRACE_CALL2 = (
    "  2. stub-import _hello_second (/usr/lib/libobjc.A.dylib)\n"
    "     return_policy: zero\n"
    f"     stub: {hexs(STUB2_VA)}\n"
    f"     pc: {hexs(CODE_VA + 16)}\n"
    + _trace_regs(0x63, 0x7, STACK_TOP, CODE_VA + 20)
)
TRACE_SVC = (
    "  3. svc 0x80\n"
    f"     pc: {hexs(CODE_VA + 24)}\n"
    + _trace_regs(0x3, 0x7, STACK_TOP, CODE_VA + 20)
)
RUN_HELLO_TRACE_TEXT = (
    "trace:\n" + TRACE_CALL1 + TRACE_CALL2 + TRACE_SVC
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 6\n"
)
RUN_HELLO_TRACE_MAXCALLS_TEXT = (
    "trace:\n" + TRACE_CALL1
    + "stop_reason: max-calls\ncalls: 1\ninstructions_executed: 2\n"
)
TRACE_CALL1_BAD = (
    "  1. stub-import _hello_external (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    f"     stub: {hexs(STUB_VA)}\n"
    f"     pc: {hexs(CODE_VA + 4)}\n"
    + _trace_regs(0x1, 0, STACK_TOP, CODE_VA + 8)
)
RUN_HELLO_TRACE_UNSUPPORTED_TEXT = (
    "trace:\n" + TRACE_CALL1_BAD
    + "stop_reason: unsupported-instruction\ncalls: 1\ninstructions_executed: 2\n"
)
RUN_HELLO_TRACE_JSON = json.dumps({
    "calls": [
        {"index": 1, "kind": "stub-import", "symbol": "_hello_external",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero", "stub": hexs(STUB_VA),
         "pc": hexs(CODE_VA + 4),
         "registers": {"x0": "0x2a", "x1": "0x0", "x2": "0x0", "x3": "0x0",
                       "x4": "0x0", "x5": "0x0", "x6": "0x0", "x7": "0x0"},
         "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 8)},
        {"index": 2, "kind": "stub-import", "symbol": "_hello_second",
         "library": "/usr/lib/libobjc.A.dylib", "return_policy": "zero", "stub": hexs(STUB2_VA),
         "pc": hexs(CODE_VA + 16),
         "registers": {"x0": "0x63", "x1": "0x7", "x2": "0x0", "x3": "0x0",
                       "x4": "0x0", "x5": "0x0", "x6": "0x0", "x7": "0x0"},
         "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 20)},
        {"index": 3, "kind": "svc", "immediate": "0x80",
         "pc": hexs(CODE_VA + 24),
         "registers": {"x0": "0x3", "x1": "0x7", "x2": "0x0", "x3": "0x0",
                       "x4": "0x0", "x5": "0x0", "x6": "0x0", "x7": "0x0"},
         "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 20)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 6,
}, indent=2) + "\n"

RUN_STREMIO_TRACE_TEXT = (
    "trace:\n"
    "  1. stub-import _objc_opt_self (/usr/lib/libobjc.A.dylib)\n"
    "     return_policy: implemented\n"
    "     stub: 0x100b941f4\n"
    "     pc: 0x1001d8810\n"
    + _trace_regs(0x100F03620, 0, 0x101213FE0, 0x1001D8814)
    + "  2. stub-import _objc_opt_self (/usr/lib/libobjc.A.dylib)\n"
    "     return_policy: implemented\n"
    "     stub: 0x100b941f4\n"
    "     pc: 0x1001d8810\n"
    + _trace_regs(0x100F03620, 0, 0x101213FA0, 0x1001D8814)
    + "  3. stub-import _$ss11CommandLineO10unsafeArgvSpySpys4Int8VGSgGvgZ (/usr/lib/swift/libswiftCore.dylib)\n"
    "     return_policy: implemented\n"
    "     stub: 0x100b92ab4\n"
    "     pc: 0x1001d8708\n"
    + _trace_regs(0x100F03620, 0, 0x101213FB0, 0x1001D870C)
    + "stop_reason: max-calls\ncalls: 3\ninstructions_executed: 28\n"
)

write_case("run-hello-trace-text", ["run", "--trace", "hello-trace.ipa"], 0,
           stdout=RUN_HELLO_TRACE_TEXT, inputs={"hello-trace.ipa": TRACE_IPA})
write_case("run-hello-trace-json", ["run", "--trace", "--json", "hello-trace.ipa"], 0,
           stdout=RUN_HELLO_TRACE_JSON, inputs={"hello-trace.ipa": TRACE_IPA})
write_case("run-hello-trace-max-calls", ["run", "--trace", "--max-calls", "1", "hello-trace.ipa"], 0,
           stdout=RUN_HELLO_TRACE_MAXCALLS_TEXT, inputs={"hello-trace.ipa": TRACE_IPA})
write_case("run-hello-trace-unsupported", ["run", "--trace", "hello-trace-bad.ipa"], 5,
           stdout=RUN_HELLO_TRACE_UNSUPPORTED_TEXT,
           stderr=f"ipa-simulator: unsupported instruction 0xffffffff at pc {hexs(CODE_VA + 8)}\n",
           inputs={"hello-trace-bad.ipa": TRACE_BAD_IPA})
write_case("run-trace-invalid-max-calls", ["run", "--trace", "--max-calls", "0", "hello.ipa"], 2,
           stdout="", stderr="usage: ipa-simulator <inspect|run> [--json] [--trace] [--max-calls <n>] [--gui] [--window-smoke] <ipa>\n",
           inputs={"hello.ipa": HELLO_IPA})
write_case("run-stremio-trace-text", ["run", "--trace", "--max-calls", "3", "Stremio-2.1.4-29-plain.ipa"], 0,
           stdout=RUN_STREMIO_TRACE_TEXT, inputs={"Stremio-2.1.4-29-plain.ipa": STREMIO_IPA})

def _policy_call(num, symbol, library, policy, stub, pc, x0, lr):
    return (
        f"  {num}. stub-import {symbol} ({library})\n"
        f"     return_policy: {policy}\n"
        f"     stub: {hexs(stub)}\n"
        f"     pc: {hexs(pc)}\n"
        + _trace_regs(x0, 0, STACK_TOP, lr)
    )


RUN_HELLO_TRACE_POLICY_TEXT = (
    "trace:\n"
    + _policy_call(1, "_objc_retain", "/usr/lib/libobjc.A.dylib", "identity",
                   POLICY_STUBS[0], CODE_VA + 4, 0x2A, CODE_VA + 8)
    + _policy_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                   POLICY_STUBS[1], CODE_VA + 8, 0x2A, CODE_VA + 12)
    + _policy_call(3, "_objc_release", "/usr/lib/libobjc.A.dylib", "zero",
                   POLICY_STUBS[2], CODE_VA + 16, 0x7, CODE_VA + 20)
    + _policy_call(4, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                   POLICY_STUBS[3], CODE_VA + 20, 0, CODE_VA + 24)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 24)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 24)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 6\n"
)

_policy_regs = lambda x0: {"x0": hexs(x0), "x1": "0x0", "x2": "0x0", "x3": "0x0",
                           "x4": "0x0", "x5": "0x0", "x6": "0x0", "x7": "0x0"}
RUN_HELLO_TRACE_POLICY_JSON = json.dumps({
    "calls": [
        {"index": 1, "kind": "stub-import", "symbol": "_objc_retain",
         "library": "/usr/lib/libobjc.A.dylib", "return_policy": "identity",
         "stub": hexs(POLICY_STUBS[0]), "pc": hexs(CODE_VA + 4),
         "registers": _policy_regs(0x2A), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 8)},
        {"index": 2, "kind": "stub-import", "symbol": "_hello_after",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(POLICY_STUBS[1]), "pc": hexs(CODE_VA + 8),
         "registers": _policy_regs(0x2A), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 12)},
        {"index": 3, "kind": "stub-import", "symbol": "_objc_release",
         "library": "/usr/lib/libobjc.A.dylib", "return_policy": "zero",
         "stub": hexs(POLICY_STUBS[2]), "pc": hexs(CODE_VA + 16),
         "registers": _policy_regs(0x7), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 20)},
        {"index": 4, "kind": "stub-import", "symbol": "_hello_after2",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(POLICY_STUBS[3]), "pc": hexs(CODE_VA + 20),
         "registers": _policy_regs(0), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 24)},
        {"index": 5, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 24),
         "registers": _policy_regs(0), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 24)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 6,
}, indent=2) + "\n"

_swift_core = "/usr/lib/swift/libswiftCore.dylib"
_stremio_policy_entries = [
    (1, "_objc_opt_self (/usr/lib/libobjc.A.dylib)", "implemented", "0x100b941f4", "0x1001d8810", 0x101213FE0, 0x1001D8814, 0x100F03620),
    (2, "_objc_opt_self (/usr/lib/libobjc.A.dylib)", "implemented", "0x100b941f4", "0x1001d8810", 0x101213FA0, 0x1001D8814, 0x100F03620),
    (3, f"_$ss11CommandLineO10unsafeArgvSpySpys4Int8VGSgGvgZ ({_swift_core})", "implemented", "0x100b92ab4", "0x1001d8708", 0x101213FB0, 0x1001D870C, 0x100F03620),
    (4, f"_$ss11CommandLineO4argcs5Int32VvgZ ({_swift_core})", "implemented", "0x100b92ac0", "0x1001d8710", 0x101213FB0, 0x1001D8714, 0x101214118),
    (5, f"_$ss11CommandLineO4argcs5Int32VvgZ ({_swift_core})", "implemented", "0x100b92ac0", "0x1001d8714", 0x101213FB0, 0x1001D8718, 1),
    (6, f"_swift_getObjCClassFromMetadata ({_swift_core})", "implemented", "0x100b94824", "0x1001d8720", 0x101213FB0, 0x1001D8724, 0x100F03620),
    (7, "_NSStringFromClass (/System/Library/Frameworks/Foundation.framework/Foundation)", "implemented", "0x100b937c8", "0x1001d8724", 0x101213FB0, 0x1001D8728, 0x100F03620),
    (8, "_objc_retainAutoreleasedReturnValue (/usr/lib/libobjc.A.dylib)", "identity", "0x100b94230", "0x1001d872c", 0x101213FB0, 0x1001D8730, 0x101214218),
    (9, "_$sSS10FoundationE36_unconditionallyBridgeFromObjectiveCySSSo8NSStringCSgFZ (/usr/lib/swift/libswiftFoundation.dylib)", "implemented", "0x100b91b9c", "0x1001d8734", 0x101213FB0, 0x1001D8738, 0x101214218),
]
RUN_STREMIO_TRACE_POLICY_TEXT = "trace:\n" + "".join(
    f"  {n}. stub-import {symlib}\n"
    f"     return_policy: {policy}\n"
    f"     stub: {stub}\n"
    f"     pc: {pc}\n"
    + _trace_regs(x0, 0, sp, lr)
    for (n, symlib, policy, stub, pc, sp, lr, x0) in _stremio_policy_entries
) + "stop_reason: max-calls\ncalls: 9\ninstructions_executed: 39\n"

write_case("run-hello-trace-policy-text", ["run", "--trace", "hello-policy.ipa"], 0,
           stdout=RUN_HELLO_TRACE_POLICY_TEXT, inputs={"hello-policy.ipa": POLICY_IPA})
write_case("run-hello-trace-policy-json", ["run", "--trace", "--json", "hello-policy.ipa"], 0,
           stdout=RUN_HELLO_TRACE_POLICY_JSON, inputs={"hello-policy.ipa": POLICY_IPA})
write_case("run-stremio-trace-policy-text", ["run", "--trace", "--max-calls", "9", "Stremio-2.1.4-29-plain.ipa"], 0,
           stdout=RUN_STREMIO_TRACE_POLICY_TEXT, inputs={"Stremio-2.1.4-29-plain.ipa": STREMIO_IPA})

RUN_HELLO_EXIT_TEXT = (
    "trace:\n"
    + _policy_call(1, "_objc_retain", "/usr/lib/libobjc.A.dylib", "identity",
                   STUB_VA, CODE_VA + 4, 0x12C, CODE_VA + 8)
    + _policy_call(2, "_exit", "/usr/lib/libSystem.B.dylib", "never-return",
                   STUB_VA + 12, CODE_VA + 8, 0x12C, CODE_VA + 12)
    + "stop_reason: exit\ncalls: 2\ninstructions_executed: 3\n"
)
RUN_HELLO_EXIT_JSON = json.dumps({
    "calls": [
        {"index": 1, "kind": "stub-import", "symbol": "_objc_retain",
         "library": "/usr/lib/libobjc.A.dylib", "return_policy": "identity",
         "stub": hexs(STUB_VA), "pc": hexs(CODE_VA + 4),
         "registers": _policy_regs(0x12C), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 8)},
        {"index": 2, "kind": "stub-import", "symbol": "_exit",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "never-return",
         "stub": hexs(STUB_VA + 12), "pc": hexs(CODE_VA + 8),
         "registers": _policy_regs(0x12C), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 12)},
    ],
    "stop_reason": "exit",
    "instructions_executed": 3,
}, indent=2) + "\n"
RUN_HELLO_EXIT_FIRST_TEXT = (
    "trace:\n"
    + _policy_call(1, "_exit", "/usr/lib/libSystem.B.dylib", "never-return",
                   STUB_VA + 12, CODE_VA + 4, 0x12C, CODE_VA + 8)
    + "stop_reason: exit\ncalls: 1\ninstructions_executed: 2\n"
)

def _regs8_line(vals, sp, lr):
    return "".join(
        f"     x{i}: {hexs(v)}\n" for i, v in enumerate(vals)
    ) + f"     sp: {hexs(sp)}\n     lr: {hexs(lr)}\n"


_stremio_exit_extra = [
    (10, "_objc_release (/usr/lib/libobjc.A.dylib)", "zero", "0x100b94200", "0x100022050", 0x101213FB0, 0x1001D8744, 0x101214218),
    (11, "_$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF (/usr/lib/swift/libswiftUIKit.dylib)", "zero", "0x100b915cc", "0x1001d875c", 0x101213FB0, 0x1001D8760, 1),
    (12, "_swift_bridgeObjectRelease (/usr/lib/swift/libswiftCore.dylib)", "zero", "0x100b9465c", "0x1001d8768", 0x101213FB0, 0x1001D876C, 11),
    (13, "_exit (/usr/lib/libSystem.B.dylib)", "never-return", "0x100b93dec", "0x1001d8770", 0x101213FB0, 0x1001D8774, 0),
]
def _join_policy_entries(entries):
    return "".join(
        f"  {n}. stub-import {symlib}\n"
        f"     return_policy: {policy}\n"
        f"     stub: {stub}\n"
        f"     pc: {pc}\n"
        + _trace_regs(x0, 0, sp, lr)
        for (n, symlib, policy, stub, pc, sp, lr, x0) in entries
    )


def _join_extra(entries, gui=False):
    return "".join(
        f"  {n}. stub-import {symlib}\n"
        f"     return_policy: {'host-window' if gui and n == 11 else policy}\n"
        f"     stub: {stub}\n"
        f"     pc: {pc}\n"
        + _regs8_line(
            [x0, 0x101214118 if n >= 11 else 11, 0, 0,
             0x101214238 if n >= 11 else 0, 11 if n >= 11 else 0, 0, 0],
            sp, lr)
        for (n, symlib, policy, stub, pc, sp, lr, x0) in entries
    )


RUN_STREMIO_EXIT_TEXT = (
    "trace:\n"
    + _join_policy_entries(_stremio_policy_entries)
    + _join_extra(_stremio_exit_extra)
    + "stop_reason: exit\ncalls: 13\ninstructions_executed: 56\n"
)

write_case("run-hello-exit-text", ["run", "--trace", "hello-exit.ipa"], 44,
           stdout=RUN_HELLO_EXIT_TEXT, inputs={"hello-exit.ipa": EXIT_IPA})
write_case("run-hello-exit-json", ["run", "--trace", "--json", "hello-exit.ipa"], 44,
           stdout=RUN_HELLO_EXIT_JSON, inputs={"hello-exit.ipa": EXIT_IPA})
write_case("run-hello-exit-max-calls", ["run", "--trace", "--max-calls", "1", "hello-exit-first.ipa"], 44,
           stdout=RUN_HELLO_EXIT_FIRST_TEXT, inputs={"hello-exit-first.ipa": EXIT_FIRST_IPA})
write_case("run-stremio-exit-text", ["run", "--trace", "Stremio-2.1.4-29-plain.ipa"], 0,
           stdout=RUN_STREMIO_EXIT_TEXT, inputs={"Stremio-2.1.4-29-plain.ipa": STREMIO_IPA})

RUN_HELLO_GUI_TEXT = (
    "trace:\n"
    + _policy_call(1, UIAPPLICATIONMAIN, "/usr/lib/swift/libswiftUIKit.dylib",
                   "host-window", STUB_VA, CODE_VA + 4, 0xB, CODE_VA + 8)
    + _policy_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                   STUB_VA + 12, CODE_VA + 8, 0, CODE_VA + 12)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 12)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 12)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 3\n"
)
# Stops at the UIApplicationMain record (--max-calls 11): the delegate IMP
# jump itself is proven by the synthetic UI cases; Stremio's IMP currently
# faults on a bind-encoded function pointer (next phase).
RUN_STREMIO_GUI_TEXT = (
    "trace:\n"
    + _join_policy_entries(_stremio_policy_entries)
    + _join_extra(_stremio_exit_extra[:2], gui=True)
    + "stop_reason: max-calls\ncalls: 11\ninstructions_executed: 51\n"
)

write_case("run-hello-gui-smoke-text", ["run", "--trace", "--gui", "--window-smoke", "hello-gui.ipa"], 0,
           stdout=RUN_HELLO_GUI_TEXT, inputs={"hello-gui.ipa": GUI_IPA})
write_case("run-stremio-gui-smoke-text", ["run", "--trace", "--gui", "--window-smoke", "--max-calls", "11", "Stremio-2.1.4-29-plain.ipa"], 0,
           stdout=RUN_STREMIO_GUI_TEXT, inputs={"Stremio-2.1.4-29-plain.ipa": STREMIO_IPA})
write_case("run-gui-without-trace", ["run", "--gui", "hello.ipa"], 2,
           stdout="", stderr="usage: ipa-simulator <inspect|run> [--json] [--trace] [--max-calls <n>] [--gui] [--window-smoke] <ipa>\n",
           inputs={"hello.ipa": HELLO_IPA})
write_case("run-window-smoke-without-gui", ["run", "--trace", "--window-smoke", "hello-trace.ipa"], 2,
           stdout="", stderr="usage: ipa-simulator <inspect|run> [--json] [--trace] [--max-calls <n>] [--gui] [--window-smoke] <ipa>\n",
           inputs={"hello-trace.ipa": TRACE_IPA})

OBJC_SUPER_VA = STACK_TOP + 200
RUN_OBJC_TEXT = (
    "trace:\n"
    + _policy_call(1, "_objc_opt_self", "/usr/lib/libobjc.A.dylib", "implemented",
                   OBJC_STUB_VA, CODE_VA + 8, OBJC_CLASS_VA, CODE_VA + 12)
    + "  2. stub-import _hello_after (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(OBJC_STUB_VA + 12)}\n"
    + f"     pc: {hexs(CODE_VA + 16)}\n"
    + _trace_regs(OBJC_CLASS_VA, OBJC_CLASS_VA, STACK_TOP, CODE_VA + 20)
    + "  3. stub-import _hello_after2 (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(OBJC_STUB_VA + 24)}\n"
    + f"     pc: {hexs(CODE_VA + 28)}\n"
    + _trace_regs(OBJC_SUPER_VA, OBJC_CLASS_VA, STACK_TOP, CODE_VA + 32)
    + "  4. stub-import _hello_after3 (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(OBJC_STUB_VA + 36)}\n"
    + f"     pc: {hexs(CODE_VA + 40)}\n"
    + _trace_regs(STACK_TOP, OBJC_CLASS_VA, STACK_TOP, CODE_VA + 44)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 44)}\n"
    + _trace_regs(0, OBJC_CLASS_VA, STACK_TOP, CODE_VA + 44)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 11\n"
)


def _r2(x0, x1):
    return {"x0": hexs(x0), "x1": hexs(x1), "x2": "0x0", "x3": "0x0",
            "x4": "0x0", "x5": "0x0", "x6": "0x0", "x7": "0x0"}


RUN_OBJC_JSON = json.dumps({
    "calls": [
        {"index": 1, "kind": "stub-import", "symbol": "_objc_opt_self",
         "library": "/usr/lib/libobjc.A.dylib", "return_policy": "implemented",
         "stub": hexs(OBJC_STUB_VA), "pc": hexs(CODE_VA + 8),
         "registers": _r2(OBJC_CLASS_VA, 0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 12)},
        {"index": 2, "kind": "stub-import", "symbol": "_hello_after",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(OBJC_STUB_VA + 12), "pc": hexs(CODE_VA + 16),
         "registers": _r2(OBJC_CLASS_VA, OBJC_CLASS_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 20)},
        {"index": 3, "kind": "stub-import", "symbol": "_hello_after2",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(OBJC_STUB_VA + 24), "pc": hexs(CODE_VA + 28),
         "registers": _r2(OBJC_SUPER_VA, OBJC_CLASS_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 32)},
        {"index": 4, "kind": "stub-import", "symbol": "_hello_after3",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(OBJC_STUB_VA + 36), "pc": hexs(CODE_VA + 40),
         "registers": _r2(STACK_TOP, OBJC_CLASS_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 44)},
        {"index": 5, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 44),
         "registers": _r2(0, OBJC_CLASS_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 44)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 11,
}, indent=2) + "\n"

write_case("run-hello-objc-opt-self-text", ["run", "--trace", "hello-objc.ipa"], 0,
           stdout=RUN_OBJC_TEXT, inputs={"hello-objc.ipa": OBJC_IPA})
write_case("run-hello-objc-opt-self-json", ["run", "--trace", "--json", "hello-objc.ipa"], 0,
           stdout=RUN_OBJC_JSON, inputs={"hello-objc.ipa": OBJC_IPA})

SWIFT_ARGV_VA = STACK_TOP + 8
SWIFT_OBJECT_VA = STACK_TOP + 264
RUN_SWIFT_TEXT = (
    "trace:\n"
    + _policy_call(1, SWIFT_UNSAFE_ARGV, SWIFT_CORE_LIB, "implemented",
                   SWIFT_STUB_VA, CODE_VA + 8, OBJC_CLASS_VA, CODE_VA + 12)
    + "  2. stub-import _hello_after (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(SWIFT_STUB_VA + 48)}\n"
    + f"     pc: {hexs(CODE_VA + 20)}\n"
    + _trace_regs(STACK_TOP, 0, STACK_TOP, CODE_VA + 24)
    + _policy_call(3, SWIFT_ARGC, SWIFT_CORE_LIB, "implemented",
                   SWIFT_STUB_VA + 12, CODE_VA + 24, 0, CODE_VA + 28)
    + "  4. stub-import _hello_after2 (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(SWIFT_STUB_VA + 60)}\n"
    + f"     pc: {hexs(CODE_VA + 28)}\n"
    + _trace_regs(1, 0, STACK_TOP, CODE_VA + 32)
    + _policy_call(5, "_swift_getObjCClassFromMetadata", SWIFT_CORE_LIB,
                   "implemented", SWIFT_STUB_VA + 24, CODE_VA + 40,
                   OBJC_CLASS_VA, CODE_VA + 44)
    + "  6. stub-import _hello_after3 (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(SWIFT_STUB_VA + 72)}\n"
    + f"     pc: {hexs(CODE_VA + 48)}\n"
    + _trace_regs(OBJC_CLASS_VA, OBJC_CLASS_VA, STACK_TOP, CODE_VA + 52)
    + "  7. stub-import _NSStringFromClass (/System/Library/Frameworks/Foundation.framework/Foundation)\n"
    "     return_policy: implemented\n"
    + f"     stub: {hexs(SWIFT_STUB_VA + 36)}\n"
    + f"     pc: {hexs(CODE_VA + 56)}\n"
    + _trace_regs(OBJC_CLASS_VA, OBJC_CLASS_VA, STACK_TOP, CODE_VA + 60)
    + "  8. stub-import _hello_after4 (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(SWIFT_STUB_VA + 84)}\n"
    + f"     pc: {hexs(CODE_VA + 68)}\n"
    + _trace_regs(OBJC_NAME_VA, SWIFT_OBJECT_VA, STACK_TOP, CODE_VA + 72)
    + "  9. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 72)}\n"
    + _trace_regs(0, SWIFT_OBJECT_VA, STACK_TOP, CODE_VA + 72)
    + "stop_reason: svc\ncalls: 9\ninstructions_executed: 18\n"
)

RUN_SWIFT_JSON = json.dumps({
    "calls": [
        {"index": 1, "kind": "stub-import", "symbol": SWIFT_UNSAFE_ARGV,
         "library": SWIFT_CORE_LIB, "return_policy": "implemented",
         "stub": hexs(SWIFT_STUB_VA), "pc": hexs(CODE_VA + 8),
         "registers": _r2(OBJC_CLASS_VA, 0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 12)},
        {"index": 2, "kind": "stub-import", "symbol": "_hello_after",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(SWIFT_STUB_VA + 48), "pc": hexs(CODE_VA + 20),
         "registers": _r2(STACK_TOP, 0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 24)},
        {"index": 3, "kind": "stub-import", "symbol": SWIFT_ARGC,
         "library": SWIFT_CORE_LIB, "return_policy": "implemented",
         "stub": hexs(SWIFT_STUB_VA + 12), "pc": hexs(CODE_VA + 24),
         "registers": _r2(0, 0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 28)},
        {"index": 4, "kind": "stub-import", "symbol": "_hello_after2",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(SWIFT_STUB_VA + 60), "pc": hexs(CODE_VA + 28),
         "registers": _r2(1, 0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 32)},
        {"index": 5, "kind": "stub-import", "symbol": "_swift_getObjCClassFromMetadata",
         "library": SWIFT_CORE_LIB, "return_policy": "implemented",
         "stub": hexs(SWIFT_STUB_VA + 24), "pc": hexs(CODE_VA + 40),
         "registers": _r2(OBJC_CLASS_VA, 0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 44)},
        {"index": 6, "kind": "stub-import", "symbol": "_hello_after3",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(SWIFT_STUB_VA + 72), "pc": hexs(CODE_VA + 48),
         "registers": _r2(OBJC_CLASS_VA, OBJC_CLASS_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 52)},
        {"index": 7, "kind": "stub-import", "symbol": "_NSStringFromClass",
         "library": "/System/Library/Frameworks/Foundation.framework/Foundation",
         "return_policy": "implemented",
         "stub": hexs(SWIFT_STUB_VA + 36), "pc": hexs(CODE_VA + 56),
         "registers": _r2(OBJC_CLASS_VA, OBJC_CLASS_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 60)},
        {"index": 8, "kind": "stub-import", "symbol": "_hello_after4",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(SWIFT_STUB_VA + 84), "pc": hexs(CODE_VA + 68),
         "registers": _r2(OBJC_NAME_VA, SWIFT_OBJECT_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 72)},
        {"index": 9, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 72),
         "registers": _r2(0, SWIFT_OBJECT_VA), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 72)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 18,
}, indent=2) + "\n"

write_case("run-hello-swift-bridges-text", ["run", "--trace", "hello-swift.ipa"], 0,
           stdout=RUN_SWIFT_TEXT, inputs={"hello-swift.ipa": SWIFT_IPA})
write_case("run-hello-swift-bridges-json", ["run", "--trace", "--json", "hello-swift.ipa"], 0,
           stdout=RUN_SWIFT_JSON, inputs={"hello-swift.ipa": SWIFT_IPA})

RUN_BRIDGE_TEXT = (
    "trace:\n"
    + _policy_call(1, BRIDGE_SYMBOL, "/usr/lib/swift/libswiftFoundation.dylib",
                   "implemented", OBJC_STUB_VA, CODE_VA + 8,
                   BRIDGE_OBJECT_VA, CODE_VA + 12)
    + "  2. stub-import _hello_after (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(OBJC_STUB_VA + 12)}\n"
    + f"     pc: {hexs(CODE_VA + 24)}\n"
    + _trace_regs(0x53, 0x11, STACK_TOP, CODE_VA + 28)
    + "  3. stub-import _hello_after2 (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(OBJC_STUB_VA + 24)}\n"
    + f"     pc: {hexs(CODE_VA + 32)}\n"
    + _trace_regs(0x11, 0x11, STACK_TOP, CODE_VA + 36)
    + "  4. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _trace_regs(0, 0x11, STACK_TOP, CODE_VA + 36)
    + "stop_reason: svc\ncalls: 4\ninstructions_executed: 9\n"
)

RUN_BRIDGE_JSON = json.dumps({
    "calls": [
        {"index": 1, "kind": "stub-import", "symbol": BRIDGE_SYMBOL,
         "library": "/usr/lib/swift/libswiftFoundation.dylib",
         "return_policy": "implemented",
         "stub": hexs(OBJC_STUB_VA), "pc": hexs(CODE_VA + 8),
         "registers": _r2(BRIDGE_OBJECT_VA, 0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 12)},
        {"index": 2, "kind": "stub-import", "symbol": "_hello_after",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(OBJC_STUB_VA + 12), "pc": hexs(CODE_VA + 24),
         "registers": _r2(0x53, 0x11), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 28)},
        {"index": 3, "kind": "stub-import", "symbol": "_hello_after2",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(OBJC_STUB_VA + 24), "pc": hexs(CODE_VA + 32),
         "registers": _r2(0x11, 0x11), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 36)},
        {"index": 4, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 36),
         "registers": _r2(0, 0x11), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 36)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 9,
}, indent=2) + "\n"

write_case("run-hello-bridge-text", ["run", "--trace", "hello-bridge.ipa"], 0,
           stdout=RUN_BRIDGE_TEXT, inputs={"hello-bridge.ipa": BRIDGE_IPA})
write_case("run-hello-bridge-json", ["run", "--trace", "--json", "hello-bridge.ipa"], 0,
           stdout=RUN_BRIDGE_JSON, inputs={"hello-bridge.ipa": BRIDGE_IPA})

def _msg_call(num, symbol, library, policy, stub, pc, x0, x1, lr, sp=None):
    return (
        f"  {num}. stub-import {symbol} ({library})\n"
        f"     return_policy: {policy}\n"
        f"     stub: {hexs(stub)}\n"
        f"     pc: {hexs(pc)}\n"
        + _trace_regs(x0, x1, STACK_TOP if sp is None else sp, lr)
    )


_MSG_LIB = "/usr/lib/libobjc.A.dylib"
_MSG_SYS = "/usr/lib/libSystem.B.dylib"
RUN_MSG_TEXT = (
    "trace:\n"
    + _msg_call(1, "_objc_msgSend", _MSG_LIB, "implemented", MSG_STUB_VA,
                CODE_VA + 16, OBJC_CLASS_VA, SEL_ALLOC, CODE_VA + 20)
    + _msg_call(2, "_objc_msgSend", _MSG_LIB, "implemented", MSG_STUB_VA,
                CODE_VA + 36, STACK_TOP, SEL_INIT, CODE_VA + 40)
    + _msg_call(3, "_hello_after", _MSG_SYS, "zero", MSG_STUB_VA + 24,
                CODE_VA + 48, OBJC_CLASS_VA, SEL_INIT, CODE_VA + 52)
    + _msg_call(4, "_objc_msgSend", _MSG_LIB, "implemented", MSG_STUB_VA,
                CODE_VA + 64, STACK_TOP, SEL_CLASS, CODE_VA + 68)
    + _msg_call(5, "_hello_after2", _MSG_SYS, "zero", MSG_STUB_VA + 36,
                CODE_VA + 68, OBJC_CLASS_VA, SEL_CLASS, CODE_VA + 72)
    + _msg_call(6, "_objc_msgSendSuper2", _MSG_LIB, "implemented",
                MSG_STUB_VA + 12, CODE_VA + 88, SUPER_VA, SEL_INIT, CODE_VA + 92)
    + _msg_call(7, "_hello_after3", _MSG_SYS, "zero", MSG_STUB_VA + 48,
                CODE_VA + 92, STACK_TOP, SEL_INIT, CODE_VA + 96)
    + _msg_call(8, "_objc_msgSend", _MSG_LIB, "implemented", MSG_STUB_VA,
                CODE_VA + 100, 0, SEL_INIT, CODE_VA + 104)
    + _msg_call(9, "_hello_after4", _MSG_SYS, "zero", MSG_STUB_VA + 60,
                CODE_VA + 104, 0, SEL_INIT, CODE_VA + 108)
    + "  10. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 108)}\n"
    + _trace_regs(0, SEL_INIT, STACK_TOP, CODE_VA + 108)
    + "stop_reason: svc\ncalls: 10\ninstructions_executed: 27\n"
)


def _msg_json_call(num, symbol, stub, pc, x0, x1, lr):
    return {"index": num, "kind": "stub-import", "symbol": symbol,
            "library": _MSG_LIB if "msgSend" in symbol else _MSG_SYS,
            "return_policy": "implemented" if "msgSend" in symbol else "zero",
            "stub": hexs(stub), "pc": hexs(pc),
            "registers": _r2(x0, x1), "sp": hexs(STACK_TOP), "lr": hexs(lr)}


RUN_MSG_JSON = json.dumps({
    "calls": [
        _msg_json_call(1, "_objc_msgSend", MSG_STUB_VA, CODE_VA + 16,
                       OBJC_CLASS_VA, SEL_ALLOC, CODE_VA + 20),
        _msg_json_call(2, "_objc_msgSend", MSG_STUB_VA, CODE_VA + 36,
                       STACK_TOP, SEL_INIT, CODE_VA + 40),
        _msg_json_call(3, "_hello_after", MSG_STUB_VA + 24, CODE_VA + 48,
                       OBJC_CLASS_VA, SEL_INIT, CODE_VA + 52),
        _msg_json_call(4, "_objc_msgSend", MSG_STUB_VA, CODE_VA + 64,
                       STACK_TOP, SEL_CLASS, CODE_VA + 68),
        _msg_json_call(5, "_hello_after2", MSG_STUB_VA + 36, CODE_VA + 68,
                       OBJC_CLASS_VA, SEL_CLASS, CODE_VA + 72),
        _msg_json_call(6, "_objc_msgSendSuper2", MSG_STUB_VA + 12, CODE_VA + 88,
                       SUPER_VA, SEL_INIT, CODE_VA + 92),
        _msg_json_call(7, "_hello_after3", MSG_STUB_VA + 48, CODE_VA + 92,
                       STACK_TOP, SEL_INIT, CODE_VA + 96),
        _msg_json_call(8, "_objc_msgSend", MSG_STUB_VA, CODE_VA + 100,
                       0, SEL_INIT, CODE_VA + 104),
        _msg_json_call(9, "_hello_after4", MSG_STUB_VA + 60, CODE_VA + 104,
                       0, SEL_INIT, CODE_VA + 108),
        {"index": 10, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 108),
         "registers": _r2(0, SEL_INIT), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 108)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 27,
}, indent=2) + "\n"

write_case("run-hello-msg-send-text", ["run", "--trace", "hello-msg.ipa"], 0,
           stdout=RUN_MSG_TEXT, inputs={"hello-msg.ipa": MSG_IPA})
write_case("run-hello-msg-send-json", ["run", "--trace", "--json", "hello-msg.ipa"], 0,
           stdout=RUN_MSG_JSON, inputs={"hello-msg.ipa": MSG_IPA})

def _ui_call(num, symbol, library, policy, stub, pc, vals, lr, sp=None):
    return (
        f"  {num}. stub-import {symbol} ({library})\n"
        f"     return_policy: {policy}\n"
        f"     stub: {hexs(stub)}\n"
        f"     pc: {hexs(pc)}\n"
        + _regs8_line(vals, STACK_TOP if sp is None else sp, lr)
    )


UI_APP_VA = STACK_TOP + 512
UI_CLASS_VA = STACK_TOP + 472
RUN_UI_TEXT = (
    "trace:\n"
    + _ui_call(1, "_objc_opt_self", "/usr/lib/libobjc.A.dylib", "implemented",
               OBJC_STUB_VA, CODE_VA + 8,
               [OBJC_CLASS_VA, 0, 0, 0, 0, 0, 0, 0], CODE_VA + 12)
    + _ui_call(2, UIAPPLICATIONMAIN, "/usr/lib/swift/libswiftUIKit.dylib",
               "host-window", OBJC_STUB_VA + 12, CODE_VA + 24,
               [OBJC_CLASS_VA, 0, 0, 0, OBJC_NAME_VA, 17, 0, 0], CODE_VA + 28)
    + _ui_call(3, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
               OBJC_STUB_VA + 24, UI_IMP_VA + 16,
               [OBJC_CLASS_VA, UI_SEL_VA, UI_APP_VA, 0, OBJC_NAME_VA, 17, 0, 0],
               UI_IMP_VA + 20, sp=STACK_TOP - 16)
    + _ui_call(4, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
               OBJC_STUB_VA + 36, UI_IMP_VA + 28,
               [UI_CLASS_VA, UI_SEL_VA, UI_APP_VA, 0, OBJC_NAME_VA, 17, 0, 0],
               UI_IMP_VA + 32, sp=STACK_TOP - 16)
    + _ui_call(5, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
               OBJC_STUB_VA + 24, CODE_VA + 32,
               [0, 0, 0, 0, OBJC_NAME_VA, 17, 0, 0], CODE_VA + 36)
    + "  6. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _regs8_line([0, 0, 0, 0, OBJC_NAME_VA, 17, 0, 0], STACK_TOP, CODE_VA + 36)
    + "stop_reason: svc\ncalls: 6\ninstructions_executed: 20\n"
)


def _r8(vals):
    return {f"x{i}": hexs(v) for i, v in enumerate(vals)}


def _ui_json_call(num, symbol, stub, pc, vals, lr, sp=None):
    return {"index": num, "kind": "stub-import", "symbol": symbol,
            "library": "/usr/lib/libobjc.A.dylib" if num == 1 else
                       "/usr/lib/swift/libswiftUIKit.dylib" if num == 2 else
                       "/usr/lib/libSystem.B.dylib",
            "return_policy": "implemented" if num == 1 else
                             "host-window" if num == 2 else "zero",
            "stub": hexs(stub), "pc": hexs(pc), "registers": _r8(vals),
            "sp": hexs(STACK_TOP if sp is None else sp), "lr": hexs(lr)}


RUN_UI_JSON = json.dumps({
    "calls": [
        _ui_json_call(1, "_objc_opt_self", OBJC_STUB_VA, CODE_VA + 8,
                      [OBJC_CLASS_VA, 0, 0, 0, 0, 0, 0, 0], CODE_VA + 12),
        _ui_json_call(2, UIAPPLICATIONMAIN, OBJC_STUB_VA + 12, CODE_VA + 24,
                      [OBJC_CLASS_VA, 0, 0, 0, OBJC_NAME_VA, 17, 0, 0],
                      CODE_VA + 28),
        _ui_json_call(3, "_hello_after", OBJC_STUB_VA + 24, UI_IMP_VA + 16,
                      [OBJC_CLASS_VA, UI_SEL_VA, UI_APP_VA, 0, OBJC_NAME_VA, 17, 0, 0],
                      UI_IMP_VA + 20, sp=STACK_TOP - 16),
        _ui_json_call(4, "_hello_after2", OBJC_STUB_VA + 36, UI_IMP_VA + 28,
                      [UI_CLASS_VA, UI_SEL_VA, UI_APP_VA, 0, OBJC_NAME_VA, 17, 0, 0],
                      UI_IMP_VA + 32, sp=STACK_TOP - 16),
        _ui_json_call(5, "_hello_after", OBJC_STUB_VA + 24, CODE_VA + 32,
                      [0, 0, 0, 0, OBJC_NAME_VA, 17, 0, 0], CODE_VA + 36),
        {"index": 6, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 36),
         "registers": _r8([0, 0, 0, 0, OBJC_NAME_VA, 17, 0, 0]),
         "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 36)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 20,
}, indent=2) + "\n"

write_case("run-hello-ui-main-text", ["run", "--trace", "--gui", "--window-smoke", "hello-ui.ipa"], 0,
           stdout=RUN_UI_TEXT, inputs={"hello-ui.ipa": UI_IPA})
write_case("run-hello-ui-main-json", ["run", "--trace", "--gui", "--window-smoke", "--json", "hello-ui.ipa"], 0,
           stdout=RUN_UI_JSON, inputs={"hello-ui.ipa": UI_IPA})

RUN_TRAMP_TEXT = (
    "trace:\n"
    + _policy_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                   TRAMP_ISLAND_VA, CODE_VA + 12, 0x2A, CODE_VA + 16)
    + _policy_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                   TRAMP_ISLAND_VA, CODE_VA + 20, 0x7, CODE_VA + 24)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 24)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 24)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 6\n"
)

RUN_TRAMP_JSON = json.dumps({
    "calls": [
        {"index": 1, "kind": "stub-import", "symbol": "_hello_after",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(TRAMP_ISLAND_VA), "pc": hexs(CODE_VA + 12),
         "registers": _policy_regs(0x2A), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 16)},
        {"index": 2, "kind": "stub-import", "symbol": "_hello_after",
         "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
         "stub": hexs(TRAMP_ISLAND_VA), "pc": hexs(CODE_VA + 20),
         "registers": _policy_regs(0x7), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 24)},
        {"index": 3, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 24),
         "registers": _policy_regs(0), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 24)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 6,
}, indent=2) + "\n"

write_case("run-hello-trampoline-text", ["run", "--trace", "hello-tramp.ipa"], 0,
           stdout=RUN_TRAMP_TEXT, inputs={"hello-tramp.ipa": TRAMP_IPA})
write_case("run-hello-trampoline-json", ["run", "--trace", "--json", "hello-tramp.ipa"], 0,
           stdout=RUN_TRAMP_JSON, inputs={"hello-tramp.ipa": TRAMP_IPA})

RUN_ATOM_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                ATOM_STUB_VA, CODE_VA + 20, 0x2A, 0, CODE_VA + 24)
    + _msg_call(2, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                ATOM_STUB_VA + 12, CODE_VA + 36, 0x2A, 0x2A, CODE_VA + 40)
    + _msg_call(3, "_hello_after3", "/usr/lib/libSystem.B.dylib", "zero",
                ATOM_STUB_VA + 24, CODE_VA + 44, 0x63, 0x2A, CODE_VA + 48)
    + _msg_call(4, "_hello_after4", "/usr/lib/libSystem.B.dylib", "zero",
                ATOM_STUB_VA + 36, CODE_VA + 56, 0x7, 0, CODE_VA + 60)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 60)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 60)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 15\n"
)

RUN_FMT1_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                FMT1_STUB_VA, CODE_VA + 16, 0x5A, 0, CODE_VA + 20)
    + _msg_call(2, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                TRAMP_ISLAND_VA + 16, CODE_VA + 32, TRAMP_ISLAND_VA + 16,
                GOT_VA + 0x20, CODE_VA + 36)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _trace_regs(0, GOT_VA + 0x20, STACK_TOP, CODE_VA + 36)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 9\n"
)


def _simple_json_call(num, symbol, stub, pc, x0, x1, lr):
    return {"index": num, "kind": "stub-import", "symbol": symbol,
            "library": "/usr/lib/libSystem.B.dylib", "return_policy": "zero",
            "stub": hexs(stub), "pc": hexs(pc), "registers": _r2(x0, x1),
            "sp": hexs(STACK_TOP), "lr": hexs(lr)}


RUN_ATOM_JSON = json.dumps({
    "calls": [
        _simple_json_call(1, "_hello_after", ATOM_STUB_VA, CODE_VA + 20, 0x2A, 0, CODE_VA + 24),
        _simple_json_call(2, "_hello_after2", ATOM_STUB_VA + 12, CODE_VA + 36, 0x2A, 0x2A, CODE_VA + 40),
        _simple_json_call(3, "_hello_after3", ATOM_STUB_VA + 24, CODE_VA + 44, 0x63, 0x2A, CODE_VA + 48),
        _simple_json_call(4, "_hello_after4", ATOM_STUB_VA + 36, CODE_VA + 56, 0x7, 0, CODE_VA + 60),
        {"index": 5, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 60),
         "registers": _r2(0, 0), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 60)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 15,
}, indent=2) + "\n"

RUN_FMT1_JSON = json.dumps({
    "calls": [
        _simple_json_call(1, "_hello_after", FMT1_STUB_VA, CODE_VA + 16, 0x5A, 0, CODE_VA + 20),
        _simple_json_call(2, "_hello_after2", TRAMP_ISLAND_VA + 16, CODE_VA + 32,
                          TRAMP_ISLAND_VA + 16, GOT_VA + 0x20, CODE_VA + 36),
        {"index": 3, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 36),
         "registers": _r2(0, GOT_VA + 0x20), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 36)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 9,
}, indent=2) + "\n"

write_case("run-hello-atomics-text", ["run", "--trace", "hello-atom.ipa"], 0,
           stdout=RUN_ATOM_TEXT, inputs={"hello-atom.ipa": ATOM_IPA})
write_case("run-hello-atomics-json", ["run", "--trace", "--json", "hello-atom.ipa"], 0,
           stdout=RUN_ATOM_JSON, inputs={"hello-atom.ipa": ATOM_IPA})
write_case("run-hello-format1-text", ["run", "--trace", "hello-fmt1.ipa"], 0,
           stdout=RUN_FMT1_TEXT, inputs={"hello-fmt1.ipa": FMT1_IPA})
write_case("run-hello-format1-json", ["run", "--trace", "--json", "hello-fmt1.ipa"], 0,
           stdout=RUN_FMT1_JSON, inputs={"hello-fmt1.ipa": FMT1_IPA})

RUN_BIT_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                BIT_STUB_VA, CODE_VA + 8, 0xFFFFFFFFFFFFFFFC, 0, CODE_VA + 12)
    + _msg_call(2, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                BIT_STUB_VA + 12, CODE_VA + 20, 0x10000000000, 0, CODE_VA + 24)
    + _msg_call(3, "_hello_after3", "/usr/lib/libSystem.B.dylib", "zero",
                BIT_STUB_VA + 24, CODE_VA + 36, 0xFFFFFFFFFFFFFF80, 0, CODE_VA + 40)
    + _msg_call(4, "_hello_after4", "/usr/lib/libSystem.B.dylib", "zero",
                BIT_STUB_VA + 36, CODE_VA + 44, 0x80FFFFFFFFFFFFFF, 0, CODE_VA + 48)
    + _msg_call(5, "_hello_after5", "/usr/lib/libSystem.B.dylib", "zero",
                BIT_STUB_VA + 48, CODE_VA + 60, 0xFF, 0xFF00, CODE_VA + 64)
    + "  6. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 64)}\n"
    + _trace_regs(0, 0xFF00, STACK_TOP, CODE_VA + 64)
    + "stop_reason: svc\ncalls: 6\ninstructions_executed: 16\n"
)

RUN_BIT_JSON = json.dumps({
    "calls": [
        _simple_json_call(1, "_hello_after", BIT_STUB_VA, CODE_VA + 8,
                          0xFFFFFFFFFFFFFFFC, 0, CODE_VA + 12),
        _simple_json_call(2, "_hello_after2", BIT_STUB_VA + 12, CODE_VA + 20,
                          0x10000000000, 0, CODE_VA + 24),
        _simple_json_call(3, "_hello_after3", BIT_STUB_VA + 24, CODE_VA + 36,
                          0xFFFFFFFFFFFFFF80, 0, CODE_VA + 40),
        _simple_json_call(4, "_hello_after4", BIT_STUB_VA + 36, CODE_VA + 44,
                          0x80FFFFFFFFFFFFFF, 0, CODE_VA + 48),
        _simple_json_call(5, "_hello_after5", BIT_STUB_VA + 48, CODE_VA + 60,
                          0xFF, 0xFF00, CODE_VA + 64),
        {"index": 6, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 64),
         "registers": _r2(0, 0xFF00), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 64)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 16,
}, indent=2) + "\n"


def _once_call(num, symbol, policy, stub, pc, vals, lr, sp=None):
    return (
        f"  {num}. stub-import {symbol} (/usr/lib/libSystem.B.dylib)\n"
        f"     return_policy: {policy}\n"
        f"     stub: {hexs(stub)}\n"
        f"     pc: {hexs(pc)}\n"
        + _regs8_line(vals, STACK_TOP if sp is None else sp, lr)
    )


RUN_ONCE_TEXT = (
    "trace:\n"
    + _once_call(1, "_dispatch_once_f", "implemented", ONCE_STUB_VA, CODE_VA + 24,
                 [ONCE_TOKEN_VA, OBJC_CLASS_VA, ONCE_WORK_VA, 0, 0, 0, 0, 0],
                 CODE_VA + 28)
    + _once_call(2, "_hello_after", "zero", ONCE_STUB_VA + 12, ONCE_WORK_VA + 16,
                 [OBJC_META_VA, OBJC_CLASS_VA, ONCE_WORK_VA, 0, 0, 0, 0, 0],
                 ONCE_WORK_VA + 20, sp=STACK_TOP - 16)
    + _once_call(3, "_hello_after2", "zero", ONCE_STUB_VA + 24, ONCE_WORK_VA + 28,
                 [0xAA0003F3A9BF7BFD, OBJC_CLASS_VA, ONCE_WORK_VA, 0, 0, 0, 0, 0],
                 ONCE_WORK_VA + 32, sp=STACK_TOP - 16)
    + _once_call(4, "_hello_after", "zero", ONCE_STUB_VA + 12, CODE_VA + 40,
                 [0xFFFFFFFFFFFFFFFF, OBJC_CLASS_VA, ONCE_WORK_VA, 0, 0, 0, 0, 0],
                 CODE_VA + 44)
    + _once_call(5, "_dispatch_once_f", "implemented", ONCE_STUB_VA, CODE_VA + 68,
                 [ONCE_TOKEN_VA, OBJC_CLASS_VA, ONCE_WORK_VA, 0, 0, 0, 0, 0],
                 CODE_VA + 72)
    + _once_call(6, "_hello_after2", "zero", ONCE_STUB_VA + 24, CODE_VA + 84,
                 [0xFFFFFFFFFFFFFFFF, OBJC_CLASS_VA, ONCE_WORK_VA, 0, 0, 0, 0, 0],
                 CODE_VA + 88)
    + "  7. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 88)}\n"
    + _regs8_line([0, OBJC_CLASS_VA, ONCE_WORK_VA, 0, 0, 0, 0, 0],
                  STACK_TOP, CODE_VA + 88)
    + "stop_reason: svc\ncalls: 7\ninstructions_executed: 33\n"
)

write_case("run-hello-bitfield-text", ["run", "--trace", "hello-bit.ipa"], 0,
           stdout=RUN_BIT_TEXT, inputs={"hello-bit.ipa": BIT_IPA})
write_case("run-hello-bitfield-json", ["run", "--trace", "--json", "hello-bit.ipa"], 0,
           stdout=RUN_BIT_JSON, inputs={"hello-bit.ipa": BIT_IPA})
write_case("run-hello-dispatch-once-text", ["run", "--trace", "hello-once.ipa"], 0,
           stdout=RUN_ONCE_TEXT, inputs={"hello-once.ipa": ONCE_IPA})

RUN_EXT_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                EXT_STUB_VA, CODE_VA + 12, 0xFFF, 0x1000, CODE_VA + 16)
    + _msg_call(2, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                EXT_STUB_VA + 12, CODE_VA + 24, 0x1800, 0x1000, CODE_VA + 28)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 28)}\n"
    + _trace_regs(0, 0x1000, STACK_TOP, CODE_VA + 28)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 7\n"
)

RUN_EXT_JSON = json.dumps({
    "calls": [
        _simple_json_call(1, "_hello_after", EXT_STUB_VA, CODE_VA + 12,
                          0xFFF, 0x1000, CODE_VA + 16),
        _simple_json_call(2, "_hello_after2", EXT_STUB_VA + 12, CODE_VA + 24,
                          0x1800, 0x1000, CODE_VA + 28),
        {"index": 3, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 28),
         "registers": _r2(0, 0x1000), "sp": hexs(STACK_TOP),
         "lr": hexs(CODE_VA + 28)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 7,
}, indent=2) + "\n"

write_case("run-hello-extended-reg-text", ["run", "--trace", "hello-ext.ipa"], 0,
           stdout=RUN_EXT_TEXT, inputs={"hello-ext.ipa": EXT_IPA})
write_case("run-hello-extended-reg-json", ["run", "--trace", "--json", "hello-ext.ipa"], 0,
           stdout=RUN_EXT_JSON, inputs={"hello-ext.ipa": EXT_IPA})

RUN_AVAIL_TEXT = (
    "trace:\n"
    + _msg_call(1, "__availability_version_check", "/usr/lib/libSystem.B.dylib",
                "implemented", AVAIL_STUB_VA, CODE_VA + 44, 2, STACK_TOP - 16,
                CODE_VA + 48, sp=STACK_TOP - 16)
    + _msg_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                AVAIL_STUB_VA + 12, CODE_VA + 52, 0, STACK_TOP - 16, CODE_VA + 56,
                sp=STACK_TOP - 16)
    + _msg_call(3, "__availability_version_check", "/usr/lib/libSystem.B.dylib",
                "implemented", AVAIL_STUB_VA, CODE_VA + 84, 1, STACK_TOP - 16,
                CODE_VA + 88, sp=STACK_TOP - 16)
    + _msg_call(4, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                AVAIL_STUB_VA + 24, CODE_VA + 88, 1, STACK_TOP - 16, CODE_VA + 92,
                sp=STACK_TOP - 16)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 92)}\n"
    + _trace_regs(0, STACK_TOP - 16, STACK_TOP - 16, CODE_VA + 92)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 23\n"
)

GETTYPE_CLASS_VA = STACK_TOP + 216
RUN_GETTYPE_TEXT = (
    "trace:\n"
    + _msg_call(1, "_swift_getTypeByMangledNameInContext", SWIFT_CORE_LIB,
                "implemented", OBJC_STUB_VA, CODE_VA + 16, GETTYPE_MANGLED_VA,
                37, CODE_VA + 20)
    + _msg_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                OBJC_STUB_VA + 12, CODE_VA + 24, GETTYPE_CLASS_VA,
                GETTYPE_CLASS_VA, CODE_VA + 28)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 28)}\n"
    + _trace_regs(0, GETTYPE_CLASS_VA, STACK_TOP, CODE_VA + 28)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 7\n"
)

write_case("run-hello-availability-text", ["run", "--trace", "hello-avail.ipa"], 0,
           stdout=RUN_AVAIL_TEXT, inputs={"hello-avail.ipa": AVAIL_IPA})
write_case("run-hello-get-type-text", ["run", "--trace", "hello-gettype.ipa"], 0,
           stdout=RUN_GETTYPE_TEXT, inputs={"hello-gettype.ipa": GETTYPE_IPA})

RUN_LOGIMM_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                LOGIMM_STUB_VA, CODE_VA + 8, 0x1FFFFFFFFFFFFF8, 0, CODE_VA + 12)
    + _msg_call(2, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                LOGIMM_STUB_VA + 12, CODE_VA + 20, 0xFFFF, 0, CODE_VA + 24)
    + _msg_call(3, "_hello_after3", "/usr/lib/libSystem.B.dylib", "zero",
                LOGIMM_STUB_VA + 24, CODE_VA + 32, 0, 0, CODE_VA + 36)
    + "  4. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 36)
    + "stop_reason: svc\ncalls: 4\ninstructions_executed: 9\n"
)

RUN_LOGIMM_JSON = json.dumps({
    "calls": [
        _simple_json_call(1, "_hello_after", LOGIMM_STUB_VA, CODE_VA + 8,
                          0x1FFFFFFFFFFFFF8, 0, CODE_VA + 12),
        _simple_json_call(2, "_hello_after2", LOGIMM_STUB_VA + 12, CODE_VA + 20,
                          0xFFFF, 0, CODE_VA + 24),
        _simple_json_call(3, "_hello_after3", LOGIMM_STUB_VA + 24, CODE_VA + 32,
                          0, 0, CODE_VA + 36),
        {"index": 4, "kind": "svc", "immediate": "0x80", "pc": hexs(CODE_VA + 36),
         "registers": _r2(0, 0), "sp": hexs(STACK_TOP), "lr": hexs(CODE_VA + 36)},
    ],
    "stop_reason": "svc",
    "instructions_executed": 9,
}, indent=2) + "\n"

FP_FIRST8 = struct.unpack("<Q", b"applicat")[0]
RUN_FP_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                OBJC_STUB_VA, CODE_VA + 28, FP_FIRST8, DATA_VMADDR + 0x380,
                CODE_VA + 32)
    + "  2. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 32)}\n"
    + _trace_regs(0, DATA_VMADDR + 0x380, STACK_TOP, CODE_VA + 32)
    + "stop_reason: svc\ncalls: 2\ninstructions_executed: 8\n"
)

write_case("run-hello-logimm-text", ["run", "--trace", "hello-logimm.ipa"], 0,
           stdout=RUN_LOGIMM_TEXT, inputs={"hello-logimm.ipa": LOGIMM_IPA})
write_case("run-hello-logimm-json", ["run", "--trace", "--json", "hello-logimm.ipa"], 0,
           stdout=RUN_LOGIMM_JSON, inputs={"hello-logimm.ipa": LOGIMM_IPA})
write_case("run-hello-fp-loadstore-text", ["run", "--trace", "hello-fp.ipa"], 0,
           stdout=RUN_FP_TEXT, inputs={"hello-fp.ipa": FP_IPA})

RUN_DATABIND_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                TEXT_VMADDR + 0x48C, CODE_VA + 20, 0, STACK_TOP, CODE_VA + 24)
    + "  2. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 24)}\n"
    + _trace_regs(0, STACK_TOP, STACK_TOP, CODE_VA + 24)
    + "stop_reason: svc\ncalls: 2\ninstructions_executed: 6\n"
)

RUN_WIT_TEXT = (
    "trace:\n"
    + _msg_call(1, "_swift_getWitnessTable", "/usr/lib/swift/libswiftCore.dylib",
                "implemented", WIT_STUB_VA, CODE_VA + 16, GOT_VA + 0x100,
                GOT_VA + 0x200, CODE_VA + 20)
    + _msg_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                WIT_STUB_VA + 12, CODE_VA + 24, STACK_TOP, STACK_TOP, CODE_VA + 28)
    + _msg_call(3, "_swift_getWitnessTable", "/usr/lib/swift/libswiftCore.dylib",
                "implemented", WIT_STUB_VA, CODE_VA + 44, GOT_VA + 0x100,
                GOT_VA + 0x200, CODE_VA + 48)
    + _msg_call(4, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                WIT_STUB_VA + 24, CODE_VA + 52, STACK_TOP, STACK_TOP, CODE_VA + 56)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 56)}\n"
    + _trace_regs(0, STACK_TOP, STACK_TOP, CODE_VA + 56)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 14\n"
)

write_case("run-hello-data-bind-text", ["run", "--trace", "hello-databind.ipa"], 0,
           stdout=RUN_DATABIND_TEXT, inputs={"hello-databind.ipa": DATABIND_IPA})
write_case("run-hello-witness-text", ["run", "--trace", "hello-witness.ipa"], 0,
           stdout=RUN_WIT_TEXT, inputs={"hello-witness.ipa": WIT_IPA})

RUN_GETTYPE2_TEXT = (
    "trace:\n"
    + _msg_call(1, "_swift_getTypeByMangledNameInContext", SWIFT_CORE_LIB,
                "implemented", OBJC_STUB_VA, CODE_VA + 16, DATA_VMADDR + 0x360,
                42, CODE_VA + 20)
    + _msg_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                OBJC_STUB_VA + 12, CODE_VA + 24, STACK_TOP + 24, 42, CODE_VA + 28)
    + _msg_call(3, "_swift_getTypeByMangledNameInContext", SWIFT_CORE_LIB,
                "implemented", OBJC_STUB_VA, CODE_VA + 44, DATA_VMADDR + 0x360,
                42, CODE_VA + 48)
    + _msg_call(4, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                OBJC_STUB_VA + 24, CODE_VA + 52, STACK_TOP + 24, STACK_TOP + 24,
                CODE_VA + 56)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 56)}\n"
    + _trace_regs(0, STACK_TOP + 24, STACK_TOP, CODE_VA + 56)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 14\n"
)

write_case("run-hello-get-type-swift-text", ["run", "--trace", "hello-gettype2.ipa"], 0,
           stdout=RUN_GETTYPE2_TEXT, inputs={"hello-gettype2.ipa": GETTYPE2_IPA})

RUN_ALLOC_TEXT = (
    "trace:\n"
    + "  1. stub-import _swift_allocObject (/usr/lib/swift/libswiftCore.dylib)\n"
    "     return_policy: implemented\n"
    + f"     stub: {hexs(ALLOC_STUB_VA)}\n"
    + f"     pc: {hexs(CODE_VA + 16)}\n"
    + _regs8_line([GOT_VA + 0x100, 24, 7, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 20)
    + "  2. stub-import _hello_after (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(ALLOC_STUB_VA + 12)}\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _regs8_line([0x5A, 24, 7, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 40)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 40)}\n"
    + _regs8_line([0, 24, 7, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 40)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 10\n"
)

write_case("run-hello-alloc-object-text", ["run", "--trace", "hello-alloc.ipa"], 0,
           stdout=RUN_ALLOC_TEXT, inputs={"hello-alloc.ipa": ALLOC_IPA})

RUN_CSEL_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                CSEL_STUB_VA, CODE_VA + 12, 1, 0, CODE_VA + 16)
    + _msg_call(2, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                CSEL_STUB_VA + 12, CODE_VA + 28, 0, 0, CODE_VA + 32)
    + _msg_call(3, "_hello_after3", "/usr/lib/libSystem.B.dylib", "zero",
                CSEL_STUB_VA + 24, CODE_VA + 52, 9, 9, CODE_VA + 56)
    + _msg_call(4, "_hello_after4", "/usr/lib/libSystem.B.dylib", "zero",
                CSEL_STUB_VA + 36, CODE_VA + 72, 0xFFFFFFFFFFFFFFFD, 3,
                CODE_VA + 76)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 76)}\n"
    + _trace_regs(0, 3, STACK_TOP, CODE_VA + 76)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 19\n"
)

write_case("run-hello-condsel-text", ["run", "--trace", "hello-csel.ipa"], 0,
           stdout=RUN_CSEL_TEXT, inputs={"hello-csel.ipa": CSEL_IPA})

RUN_SIMD_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                SIMD_STUB_VA, CODE_VA + 32, 0xFBFBFBFBFBFBFBFB, 0, CODE_VA + 36)
    + _msg_call(2, "_hello_after2", "/usr/lib/libSystem.B.dylib", "zero",
                SIMD_STUB_VA + 12, CODE_VA + 52, 0x0404040404040404, 0,
                CODE_VA + 56)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 56)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 56)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 14\n"
)

SYSCTL_NAME_VA = GOT_VA + 0x3C0
SYSCTL_SLOT_VA = GOT_VA + 0x400
SYSCTL_BUF_VA = GOT_VA + 0x420
ARM64_U64 = struct.unpack("<Q", b"arm64\0\0\0")[0]


def _sysctl_call(num, symbol, policy, stub, pc, vals, lr):
    return (
        f"  {num}. stub-import {symbol} (/usr/lib/libSystem.B.dylib)\n"
        f"     return_policy: {policy}\n"
        f"     stub: {hexs(stub)}\n"
        f"     pc: {hexs(pc)}\n"
        + _regs8_line(vals, STACK_TOP, lr)
    )


RUN_SYSCTL_TEXT = (
    "trace:\n"
    + _sysctl_call(1, "_sysctlbyname", "implemented", SYSCTL_STUB_VA, CODE_VA + 28,
                   [SYSCTL_NAME_VA, 0, SYSCTL_SLOT_VA, 0, 0, 0, 0, 0], CODE_VA + 32)
    + _sysctl_call(2, "_hello_after", "zero", SYSCTL_STUB_VA + 12, CODE_VA + 48,
                   [6, 0, SYSCTL_SLOT_VA, 0, 0, 0, 0, 0], CODE_VA + 52)
    + _sysctl_call(3, "_sysctlbyname", "implemented", SYSCTL_STUB_VA, CODE_VA + 84,
                   [SYSCTL_NAME_VA, SYSCTL_BUF_VA, SYSCTL_SLOT_VA, 0, 0, 0, 0, 0],
                   CODE_VA + 88)
    + _sysctl_call(4, "_hello_after2", "zero", SYSCTL_STUB_VA + 24, CODE_VA + 92,
                   [ARM64_U64, SYSCTL_BUF_VA, SYSCTL_SLOT_VA, 0, 0, 0, 0, 0],
                   CODE_VA + 96)
    + "  5. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 96)}\n"
    + _regs8_line([0, SYSCTL_BUF_VA, SYSCTL_SLOT_VA, 0, 0, 0, 0, 0],
                  STACK_TOP, CODE_VA + 96)
    + "stop_reason: svc\ncalls: 5\ninstructions_executed: 24\n"
)

write_case("run-hello-simd-text", ["run", "--trace", "hello-simd.ipa"], 0,
           stdout=RUN_SIMD_TEXT, inputs={"hello-simd.ipa": SIMD_IPA})
write_case("run-hello-sysctl-text", ["run", "--trace", "hello-sysctl.ipa"], 0,
           stdout=RUN_SYSCTL_TEXT, inputs={"hello-sysctl.ipa": SYSCTL_IPA})

RUN_ALLOCBUF_TEXT = (
    "trace:\n"
    + _msg_call(1, "_$sSa28_allocateBufferUninitialized15minimumCapacitys06_ArrayB0VyxGSi_tFZ",
                "/usr/lib/swift/libswiftCore.dylib", "implemented",
                ALLOCBUF_STUB_VA, CODE_VA + 16, 6, GOT_VA + 0x100, CODE_VA + 20)
    + _msg_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                ALLOCBUF_STUB_VA + 12, CODE_VA + 32, 6, GOT_VA + 0x100, CODE_VA + 36)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _trace_regs(0, GOT_VA + 0x100, STACK_TOP, CODE_VA + 36)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 9\n"
)

write_case("run-hello-alloc-buffer-text", ["run", "--trace", "hello-allocbuf.ipa"], 0,
           stdout=RUN_ALLOCBUF_TEXT, inputs={"hello-allocbuf.ipa": ALLOCBUF_IPA})

RUN_INITSTATIC_TEXT = (
    "trace:\n"
    + _msg_call(1, "_swift_initStaticObject", "/usr/lib/swift/libswiftCore.dylib",
                "implemented", TEXT_VMADDR + 0x480, CODE_VA + 8, GOT_VA + 0x100,
                0, CODE_VA + 12)
    + _msg_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                TEXT_VMADDR + 0x48C, CODE_VA + 20, 0, 0, CODE_VA + 24)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 24)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 24)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 6\n"
)

write_case("run-hello-init-static-text", ["run", "--trace", "hello-initstatic.ipa"], 0,
           stdout=RUN_INITSTATIC_TEXT, inputs={"hello-initstatic.ipa": INITSTATIC_IPA})

RUN_HEAPOBJ_TEXT = (
    "trace:\n"
    + "  1. stub-import _swift_allocObject (/usr/lib/swift/libswiftCore.dylib)\n"
    "     return_policy: implemented\n"
    + f"     stub: {hexs(HEAPOBJ_STUB_VA)}\n"
    + f"     pc: {hexs(CODE_VA + 16)}\n"
    + _regs8_line([GOT_VA + 0x100, 24, 7, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 20)
    + "  2. stub-import _hello_after (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(HEAPOBJ_STUB_VA + 12)}\n"
    + f"     pc: {hexs(CODE_VA + 28)}\n"
    + _regs8_line([3, 24, 7, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 32)
    + "  3. stub-import _hello_after2 (/usr/lib/libSystem.B.dylib)\n"
    "     return_policy: zero\n"
    + f"     stub: {hexs(HEAPOBJ_STUB_VA + 24)}\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _regs8_line([GOT_VA + 0x100, 24, 7, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 40)
    + "  4. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 40)}\n"
    + _regs8_line([0, 24, 7, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 40)
    + "stop_reason: svc\ncalls: 4\ninstructions_executed: 10\n"
)

write_case("run-hello-heap-object-text", ["run", "--trace", "hello-heapobj.ipa"], 0,
           stdout=RUN_HEAPOBJ_TEXT, inputs={"hello-heapobj.ipa": HEAPOBJ_IPA})

RUN_EMPTYARRAY_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                EMPTYARRAY_STUB_VA + 12, CODE_VA + 12, 1, STACK_TOP, CODE_VA + 16)
    + "  2. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 16)}\n"
    + _trace_regs(0, STACK_TOP, STACK_TOP, CODE_VA + 16)
    + "stop_reason: svc\ncalls: 2\ninstructions_executed: 4\n"
)

write_case("run-hello-empty-array-text", ["run", "--trace", "hello-emptyarray.ipa"], 0,
           stdout=RUN_EMPTYARRAY_TEXT, inputs={"hello-emptyarray.ipa": EMPTYARRAY_IPA})

_CF_LIB = "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation"
RUN_RUNLOOP_TEXT = (
    "trace:\n"
    + _msg_call(1, "_CFRunLoopGetMain", _CF_LIB, "implemented",
                RUNLOOP_STUB_VA, CODE_VA + 0, 0, 0, CODE_VA + 4)
    + _msg_call(2, "_CFRunLoopAddSource", _CF_LIB, "implemented",
                RUNLOOP_STUB_VA + 12, CODE_VA + 20, STACK_TOP, 0x1234, CODE_VA + 24)
    + _msg_call(3, "_CFRunLoopStop", _CF_LIB, "implemented",
                RUNLOOP_STUB_VA + 24, CODE_VA + 28, STACK_TOP, 0x1234, CODE_VA + 32)
    + _msg_call(4, "_CFRunLoopRunInMode", _CF_LIB, "implemented",
                RUNLOOP_STUB_VA + 36, CODE_VA + 40, STACK_TOP, 1, CODE_VA + 44)
    + _msg_call(5, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                RUNLOOP_STUB_VA + 48, CODE_VA + 44, 2, 1, CODE_VA + 48)
    + "  6. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 48)}\n"
    + _trace_regs(0, 1, STACK_TOP, CODE_VA + 48)
    + "stop_reason: svc\ncalls: 6\ninstructions_executed: 12\n"
)

write_case("run-hello-runloop-text", ["run", "--trace", "hello-runloop.ipa"], 0,
           stdout=RUN_RUNLOOP_TEXT, inputs={"hello-runloop.ipa": RUNLOOP_IPA})

UTF8R_STUB_VA = TEXT_VMADDR + 0x480
UTF8R_CODE = [
    adrp_word(CODE_VA, 0, GOT_VA & ~0xFFF),
    _add_imm(0, 0, 0x300),
    0xD28DCCA1,                    # movz x1, #0x6e65
    0xF2AAA5A1,                    # movk x1, #0x552d, lsl #16
    0xF2C00A61,                    # movk x1, #0x53, lsl #32
    0xF9000001,                    # str x1, [x0]
    0xD28000A1,                    # movz x1, #5
    bl_word(CODE_VA + 28, UTF8R_STUB_VA),
    bl_word(CODE_VA + 32, UTF8R_STUB_VA + 12),
    0xD4001001,                    # svc #0x80
]
UTF8R_IPA = build_ipa(
    ARM64, UTF8R_CODE,
    build_macho_policy(UTF8R_CODE, [
        ("_$sSS18_fromUTF8RepairingySS6result_Sb11repairsMadetSRys5UInt8VGFZ",
         "/usr/lib/swift/libswiftCore.dylib", 1),
        ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
    ], 0x480))

RUN_UTF8R_TEXT = (
    "trace:\n"
    + _msg_call(1, "_$sSS18_fromUTF8RepairingySS6result_Sb11repairsMadetSRys5UInt8VGFZ",
                "/usr/lib/swift/libswiftCore.dylib", "implemented",
                UTF8R_STUB_VA, CODE_VA + 28, GOT_VA + 0x300, 5, CODE_VA + 32)
    + _msg_call(2, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                UTF8R_STUB_VA + 12, CODE_VA + 32, STACK_TOP, 5, CODE_VA + 36)
    + "  3. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 36)}\n"
    + _trace_regs(0, 5, STACK_TOP, CODE_VA + 36)
    + "stop_reason: svc\ncalls: 3\ninstructions_executed: 9\n"
)

write_case("run-hello-utf8-repair-text", ["run", "--trace", "hello-utf8r.ipa"], 0,
           stdout=RUN_UTF8R_TEXT, inputs={"hello-utf8r.ipa": UTF8R_IPA})

def _movz(rd, imm, ls=0):
    return 0xD2800000 | (ls << 21) | (imm << 5) | rd

def _fmov_d(dd, rn):
    return 0x9E670000 | (rn << 5) | dd

_CA_STUB_VA = TEXT_VMADDR + 0x4C0
_CA_SEL_ALLOC = GOT_VA + 0x400
_CA_SEL_FRAME = GOT_VA + 0x406
_CA_SEL_BG = GOT_VA + 0x410
_CA_CODE = [
    _movz(0, 0x3FF0, 3), _fmov_d(0, 0), _fmov_d(1, 31), _fmov_d(2, 31),
    _movz(0, 0x3FF0, 3), _fmov_d(3, 0),
    bl_word(CODE_VA + 24, _CA_STUB_VA),
    0xAA0003F3,                    # mov x19, x0 (color)
    0xF9400260,                    # ldr x0, [x19, #0] (CGColor isa = class token)
    adrp_word(CODE_VA + 36, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x400),
    bl_word(CODE_VA + 44, _CA_STUB_VA + 12),
    0xAA0003F4,                    # mov x20, x0 (layer)
    0xAA1403E0,                    # mov x0, x20
    adrp_word(CODE_VA + 56, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x406),
    _movz(2, 0x4024, 3), _fmov_d(0, 2),
    _movz(2, 0x4034, 3), _fmov_d(1, 2),
    _movz(2, 0x4059, 3), _fmov_d(2, 2),
    _movz(2, 0x4049, 3), _fmov_d(3, 2),
    bl_word(CODE_VA + 96, _CA_STUB_VA + 12),
    0xAA1403E0,                    # mov x0, x20
    adrp_word(CODE_VA + 104, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x410),
    0xAA1303E2,                    # mov x2, x19
    bl_word(CODE_VA + 116, _CA_STUB_VA + 12),
    bl_word(CODE_VA + 120, _CA_STUB_VA + 24),
    bl_word(CODE_VA + 124, _CA_STUB_VA + 36),
    0xD4001001,                    # svc #0x80
]
_ca_macho = bytearray(build_macho_policy(_CA_CODE, [
    ("_CGColorCreateDeviceRGB",
     "/System/Library/Frameworks/QuartzCore.framework/QuartzCore", 1),
    ("_objc_msgSend", "/usr/lib/libobjc.A.dylib", 2),
    ("_CATransactionCommit",
     "/System/Library/Frameworks/QuartzCore.framework/QuartzCore", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 3),
], 0x4C0))
_sel_off = TEXT_SIZE + 0x400
_sel_bytes = b"alloc\0setFrame:\0setBackgroundColor:\0"
_ca_macho[_sel_off:_sel_off + len(_sel_bytes)] = _sel_bytes
CA_IPA = build_ipa(ARM64, _CA_CODE, bytes(_ca_macho))

_CA_COLOR = STACK_TOP + 232
_CA_LAYER = STACK_TOP + 264
_CA_CLASS = STACK_TOP + 192
_CA_QC = "/System/Library/Frameworks/QuartzCore.framework/QuartzCore"
RUN_CA_TEXT = (
    "trace:\n"
    + _ui_call(1, "_CGColorCreateDeviceRGB", _CA_QC, "implemented",
               _CA_STUB_VA, CODE_VA + 24,
               [0x3FF0000000000000, 0, 0, 0, 0, 0, 0, 0], CODE_VA + 28)
    + _ui_call(2, "_objc_msgSend", "/usr/lib/libobjc.A.dylib", "implemented",
               _CA_STUB_VA + 12, CODE_VA + 44,
               [_CA_CLASS, _CA_SEL_ALLOC, 0, 0, 0, 0, 0, 0], CODE_VA + 48)
    + _ui_call(3, "_objc_msgSend", "/usr/lib/libobjc.A.dylib", "implemented",
               _CA_STUB_VA + 12, CODE_VA + 96,
               [_CA_LAYER, _CA_SEL_FRAME, 0x4049000000000000, 0, 0, 0, 0, 0],
               CODE_VA + 100)
    + _ui_call(4, "_objc_msgSend", "/usr/lib/libobjc.A.dylib", "implemented",
               _CA_STUB_VA + 12, CODE_VA + 116,
               [_CA_LAYER, _CA_SEL_BG, _CA_COLOR, 0, 0, 0, 0, 0], CODE_VA + 120)
    + _ui_call(5, "_CATransactionCommit", _CA_QC, "implemented",
               _CA_STUB_VA + 24, CODE_VA + 120,
               [_CA_LAYER, _CA_SEL_BG, _CA_COLOR, 0, 0, 0, 0, 0], CODE_VA + 124)
    + _ui_call(6, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
               _CA_STUB_VA + 36, CODE_VA + 124,
               [0, _CA_SEL_BG, _CA_COLOR, 0, 0, 0, 0, 0], CODE_VA + 128)
    + "  7. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 128)}\n"
    + _regs8_line([0, _CA_SEL_BG, _CA_COLOR, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 128)
    + "stop_reason: svc\ncalls: 7\ninstructions_executed: 32\n"
)

write_case("run-hello-ca-layer-text", ["run", "--trace", "hello-ca.ipa"], 0,
           stdout=RUN_CA_TEXT, inputs={"hello-ca.ipa": CA_IPA})

_CG_STUB_VA = TEXT_VMADDR + 0x560
_CG_SEL_ALLOC = GOT_VA + 0x400
_CG_SEL_FRAME = GOT_VA + 0x406
_CG_SEL_CONTS = GOT_VA + 0x410
_CG_HI = GOT_VA + 0x420
_CG_CODE = [
    0xD2800C81,                    # movz x1, #100
    0xD2800642,                    # movz x2, #50
    0xD2800103,                    # movz x3, #8
    0xD2800404,                    # movz x4, #32
    0xAA1F03E0,                    # mov x0, xzr
    0xAA1F03E5,                    # mov x5, xzr
    0xAA1F03E6,                    # mov x6, xzr
    bl_word(CODE_VA + 28, _CG_STUB_VA),
    0xAA0003F3,                    # mov x19, x0 (ctx)
    0xAA1303E0,                    # mov x0, x19
    _movz(1, 0x3FF0, 3), _fmov_d(0, 1), _fmov_d(1, 31), _fmov_d(2, 31),
    _movz(1, 0x3FF0, 3), _fmov_d(3, 1),
    bl_word(CODE_VA + 64, _CG_STUB_VA + 12),
    _fmov_d(0, 31), _fmov_d(1, 31),
    _movz(1, 0x4059, 3), _fmov_d(2, 1),
    _movz(1, 0x4049, 3), _fmov_d(3, 1),
    0xAA1303E0,                    # mov x0, x19
    bl_word(CODE_VA + 96, _CG_STUB_VA + 24),
    adrp_word(CODE_VA + 100, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x420),
    0xAA1F03E0,                    # mov x0, xzr
    0xAA1F03E2,                    # mov x2, xzr
    bl_word(CODE_VA + 116, _CG_STUB_VA + 48),
    0xAA0003F4,                    # mov x20, x0 (cfstring)
    0xAA1F03E0,                    # mov x0, xzr
    0xAA1403E1,                    # mov x1, x20
    0xAA1F03E2,                    # mov x2, xzr
    bl_word(CODE_VA + 136, _CG_STUB_VA + 60),
    0xAA0003F5,                    # mov x21, x0 (attrstring)
    0xAA1503E0,                    # mov x0, x21
    bl_word(CODE_VA + 148, _CG_STUB_VA + 72),
    0xAA0003F6,                    # mov x22, x0 (line)
    0xAA1603E0,                    # mov x0, x22
    0xAA1303E1,                    # mov x1, x19
    bl_word(CODE_VA + 164, _CG_STUB_VA + 84),
    0xAA1303E0,                    # mov x0, x19
    bl_word(CODE_VA + 172, _CG_STUB_VA + 36),
    0xAA0003F7,                    # mov x23, x0 (image)
    0xF94002E0,                    # ldr x0, [x23, #0] (CGImage class)
    adrp_word(CODE_VA + 184, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x400),
    bl_word(CODE_VA + 192, _CG_STUB_VA + 96),
    0xAA0003F8,                    # mov x24, x0 (layer)
    0xAA1803E0,                    # mov x0, x24
    adrp_word(CODE_VA + 204, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x410),
    0xAA1703E2,                    # mov x2, x23
    bl_word(CODE_VA + 216, _CG_STUB_VA + 96),
    0xAA1803E0,                    # mov x0, x24
    adrp_word(CODE_VA + 224, 1, GOT_VA & ~0xFFF),
    _add_imm(1, 1, 0x406),
    _fmov_d(0, 31), _fmov_d(1, 31),
    _movz(2, 0x4059, 3), _fmov_d(2, 2),
    _movz(2, 0x4049, 3), _fmov_d(3, 2),
    bl_word(CODE_VA + 256, _CG_STUB_VA + 96),
    bl_word(CODE_VA + 260, _CG_STUB_VA + 108),
    bl_word(CODE_VA + 264, _CG_STUB_VA + 120),
    0xD4001001,                    # svc #0x80
]
_cg_macho = bytearray(build_macho_policy(_CG_CODE, [
    ("_CGBitmapContextCreate",
     "/System/Library/Frameworks/QuartzCore.framework/QuartzCore", 1),
    ("_CGContextSetRGBFillColor",
     "/System/Library/Frameworks/QuartzCore.framework/QuartzCore", 1),
    ("_CGContextFillRect",
     "/System/Library/Frameworks/QuartzCore.framework/QuartzCore", 1),
    ("_CGBitmapContextCreateImage",
     "/System/Library/Frameworks/QuartzCore.framework/QuartzCore", 1),
    ("_CFStringCreateWithCString",
     "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", 2),
    ("_CFAttributedStringCreate",
     "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation", 2),
    ("_CTLineCreateWithAttributedString",
     "/System/Library/Frameworks/CoreText.framework/CoreText", 3),
    ("_CTLineDraw",
     "/System/Library/Frameworks/CoreText.framework/CoreText", 3),
    ("_objc_msgSend", "/usr/lib/libobjc.A.dylib", 4),
    ("_CATransactionCommit",
     "/System/Library/Frameworks/QuartzCore.framework/QuartzCore", 1),
    ("_hello_after", "/usr/lib/libSystem.B.dylib", 5),
], 0x560))
_cg_sel_off = TEXT_SIZE + 0x400
_cg_sel_bytes = b"alloc\0setFrame:\0setContents:\0Hi\0"
_cg_macho[_cg_sel_off:_cg_sel_off + len(_cg_sel_bytes)] = _cg_sel_bytes
CG_IPA = build_ipa(ARM64, _CG_CODE, bytes(_cg_macho))

_CG_CTX = STACK_TOP + 240
_CG_CFSTR = STACK_TOP + 496
_CG_ATTR = STACK_TOP + 760
_CG_LINE = STACK_TOP + 1008
_CG_IMAGE = STACK_TOP + 1256
_CG_IMCLASS = STACK_TOP + 1216
_CG_LAYER = STACK_TOP + 1272
RUN_CG_TEXT = (
    "trace:\n"
    + _ui_call(1, "_CGBitmapContextCreate", _CA_QC, "implemented",
               _CG_STUB_VA, CODE_VA + 28, [0, 100, 50, 8, 32, 0, 0, 0], CODE_VA + 32)
    + _ui_call(2, "_CGContextSetRGBFillColor", _CA_QC, "implemented",
               _CG_STUB_VA + 12, CODE_VA + 64,
               [_CG_CTX, 0x3FF0000000000000, 50, 8, 32, 0, 0, 0], CODE_VA + 68)
    + _ui_call(3, "_CGContextFillRect", _CA_QC, "implemented",
               _CG_STUB_VA + 24, CODE_VA + 96,
               [_CG_CTX, 0x4049000000000000, 50, 8, 32, 0, 0, 0], CODE_VA + 100)
    + _ui_call(4, "_CFStringCreateWithCString", _CF_LIB, "implemented",
               _CG_STUB_VA + 48, CODE_VA + 116, [0, _CG_HI, 0, 8, 32, 0, 0, 0], CODE_VA + 120)
    + _ui_call(5, "_CFAttributedStringCreate", _CF_LIB, "implemented",
               _CG_STUB_VA + 60, CODE_VA + 136, [0, _CG_CFSTR, 0, 8, 32, 0, 0, 0], CODE_VA + 140)
    + _ui_call(6, "_CTLineCreateWithAttributedString",
               "/System/Library/Frameworks/CoreText.framework/CoreText", "implemented",
               _CG_STUB_VA + 72, CODE_VA + 148, [_CG_ATTR, _CG_CFSTR, 0, 8, 32, 0, 0, 0], CODE_VA + 152)
    + _ui_call(7, "_CTLineDraw",
               "/System/Library/Frameworks/CoreText.framework/CoreText", "implemented",
               _CG_STUB_VA + 84, CODE_VA + 164, [_CG_LINE, _CG_CTX, 0, 8, 32, 0, 0, 0], CODE_VA + 168)
    + _ui_call(8, "_CGBitmapContextCreateImage", _CA_QC, "implemented",
               _CG_STUB_VA + 36, CODE_VA + 172, [_CG_CTX, _CG_CTX, 0, 8, 32, 0, 0, 0], CODE_VA + 176)
    + _ui_call(9, "_objc_msgSend", "/usr/lib/libobjc.A.dylib", "implemented",
               _CG_STUB_VA + 96, CODE_VA + 192, [_CG_IMCLASS, _CG_SEL_ALLOC, 0, 8, 32, 0, 0, 0], CODE_VA + 196)
    + _ui_call(10, "_objc_msgSend", "/usr/lib/libobjc.A.dylib", "implemented",
               _CG_STUB_VA + 96, CODE_VA + 216, [_CG_LAYER, _CG_SEL_CONTS, _CG_IMAGE, 8, 32, 0, 0, 0], CODE_VA + 220)
    + _ui_call(11, "_objc_msgSend", "/usr/lib/libobjc.A.dylib", "implemented",
               _CG_STUB_VA + 96, CODE_VA + 256, [_CG_LAYER, _CG_SEL_FRAME, 0x4049000000000000, 8, 32, 0, 0, 0], CODE_VA + 260)
    + _ui_call(12, "_CATransactionCommit", _CA_QC, "implemented",
               _CG_STUB_VA + 108, CODE_VA + 260, [_CG_LAYER, _CG_SEL_FRAME, 0x4049000000000000, 8, 32, 0, 0, 0], CODE_VA + 264)
    + _ui_call(13, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
               _CG_STUB_VA + 120, CODE_VA + 264, [0, _CG_SEL_FRAME, 0x4049000000000000, 8, 32, 0, 0, 0], CODE_VA + 268)
    + "  14. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 268)}\n"
    + _regs8_line([0, _CG_SEL_FRAME, 0x4049000000000000, 8, 32, 0, 0, 0], STACK_TOP, CODE_VA + 268)
    + "stop_reason: svc\ncalls: 14\ninstructions_executed: 67\n"
)

write_case("run-hello-cg-image-text", ["run", "--trace", "hello-cg.ipa"], 0,
           stdout=RUN_CG_TEXT, inputs={"hello-cg.ipa": CG_IPA})

_TIMER_STUB_VA = TEXT_VMADDR + 0x480
_TIMER_CB = CODE_VA + 84
_TIMER_CODE = [
    bl_word(CODE_VA + 0, _TIMER_STUB_VA),
    0xAA0003F3,                    # mov x19, x0 (runloop)
    0xAA1F03E0,                    # mov x0, xzr
    _fmov_d(0, 31), _fmov_d(1, 31),
    0xAA1F03E1,                    # mov x1, xzr
    0xAA1F03E2,                    # mov x2, xzr
    adrp_word(CODE_VA + 28, 3, CODE_VA & ~0xFFF),
    _add_imm(3, 3, 0x454),
    0xD2800EE4,                    # movz x4, #0x77
    bl_word(CODE_VA + 40, _TIMER_STUB_VA + 12),
    0xAA0003F4,                    # mov x20, x0 (timer)
    0xAA1303E0,                    # mov x0, x19
    0xAA1403E1,                    # mov x1, x20
    0xAA1F03E2,                    # mov x2, xzr
    bl_word(CODE_VA + 60, _TIMER_STUB_VA + 24),
    0xAA1F03E0,                    # mov x0, xzr
    0xD2800021,                    # mov x1, #1
    bl_word(CODE_VA + 72, _TIMER_STUB_VA + 36),
    bl_word(CODE_VA + 76, _TIMER_STUB_VA + 48),
    0xD4001001,                    # svc #0x80
    0x91000400,                    # cb: add x0, x0, #1
    0xD65F03C0,                    # ret
]
_TIMER_IPA = build_ipa(
    ARM64, _TIMER_CODE,
    build_macho_policy(_TIMER_CODE, [
        ("_CFRunLoopGetMain", _CF_LIB, 1),
        ("_CFRunLoopTimerCreate", _CF_LIB, 1),
        ("_CFRunLoopAddTimer", _CF_LIB, 1),
        ("_CFRunLoopRunInMode", _CF_LIB, 1),
        ("_hello_after", "/usr/lib/libSystem.B.dylib", 2),
    ], 0x480))

_TIMER_RL = STACK_TOP
_TIMER_OBJ = STACK_TOP + 360
RUN_TIMER_TEXT = (
    "trace:\n"
    + _ui_call(1, "_CFRunLoopGetMain", _CF_LIB, "implemented",
               _TIMER_STUB_VA, CODE_VA + 0, [0, 0, 0, 0, 0, 0, 0, 0], CODE_VA + 4)
    + _ui_call(2, "_CFRunLoopTimerCreate", _CF_LIB, "implemented",
               _TIMER_STUB_VA + 12, CODE_VA + 40,
               [0, 0, 0, _TIMER_CB, 0x77, 0, 0, 0], CODE_VA + 44)
    + _ui_call(3, "_CFRunLoopAddTimer", _CF_LIB, "implemented",
               _TIMER_STUB_VA + 24, CODE_VA + 60,
               [_TIMER_RL, _TIMER_OBJ, 0, _TIMER_CB, 0x77, 0, 0, 0], CODE_VA + 64)
    + _ui_call(4, "_CFRunLoopRunInMode", _CF_LIB, "implemented",
               _TIMER_STUB_VA + 36, CODE_VA + 72,
               [0, 1, 0, _TIMER_CB, 0x77, 0, 0, 0], CODE_VA + 76)
    + _ui_call(5, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
               _TIMER_STUB_VA + 48, CODE_VA + 76,
               [4, 1, 0, _TIMER_CB, 0x77, 0, 0, 0], CODE_VA + 80)
    + "  6. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 80)}\n"
    + _regs8_line([0, 1, 0, _TIMER_CB, 0x77, 0, 0, 0], STACK_TOP, CODE_VA + 80)
    + "stop_reason: svc\ncalls: 6\ninstructions_executed: 22\n"
)

write_case("run-hello-timer-text", ["run", "--trace", "hello-timer.ipa"], 0,
           stdout=RUN_TIMER_TEXT, inputs={"hello-timer.ipa": _TIMER_IPA})

_DISP_STUB_VA = TEXT_VMADDR + 0x480
_DISP_CB = CODE_VA + 36
_DISP_CODE = [
    0xD2800000,                    # movz x0, #0
    0xD2800001,                    # movz x1, #0
    bl_word(CODE_VA + 8, _DISP_STUB_VA),
    0xAA0003F3,                    # mov x19, x0 (global queue)
    adrp_word(CODE_VA + 16, 0, CODE_VA & ~0xFFF),
    _add_imm(0, 0, 0x430),
    0xF9000BE0,                    # str x0, [sp, #16] (block invoke)
    0xAA1303E0,                    # mov x0, x19
    0x910003E1,                    # mov x1, sp
    bl_word(CODE_VA + 36, _DISP_STUB_VA + 12),
    bl_word(CODE_VA + 40, _DISP_STUB_VA + 24),
    0xD4001001,                    # svc #0x80
    0x91000400,                    # cb: add x0, x0, #1
    0xD65F03C0,                    # ret
]
_DISP_Q = STACK_TOP + 248
_DISP_IPA = build_ipa(
    ARM64, _DISP_CODE,
    build_macho_policy(_DISP_CODE, [
        ("_dispatch_get_global_queue", "/usr/lib/libSystem.B.dylib", 1),
        ("_dispatch_async", "/usr/lib/libSystem.B.dylib", 1),
        ("_hello_after", "/usr/lib/libSystem.B.dylib", 1),
    ], 0x480))

RUN_DISP_TEXT = (
    "trace:\n"
    + _ui_call(1, "_dispatch_get_global_queue", "/usr/lib/libSystem.B.dylib",
               "implemented", _DISP_STUB_VA, CODE_VA + 8,
               [0, 0, 0, 0, 0, 0, 0, 0], CODE_VA + 12)
    + _ui_call(2, "_dispatch_async", "/usr/lib/libSystem.B.dylib", "implemented",
               _DISP_STUB_VA + 12, CODE_VA + 36,
               [_DISP_Q, STACK_TOP, 0, 0, 0, 0, 0, 0], CODE_VA + 40)
    + _ui_call(3, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
               _DISP_STUB_VA + 24, CODE_VA + 40,
               [_DISP_Q, STACK_TOP, 0, 0, 0, 0, 0, 0], CODE_VA + 44)
    + "  4. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 44)}\n"
    + _regs8_line([0, STACK_TOP, 0, 0, 0, 0, 0, 0], STACK_TOP, CODE_VA + 44)
    + "stop_reason: svc\ncalls: 4\ninstructions_executed: 13\n"
)

write_case("run-hello-dispatch-text", ["run", "--trace", "hello-dispatch.ipa"], 0,
           stdout=RUN_DISP_TEXT, inputs={"hello-dispatch.ipa": _DISP_IPA})

_fw_cursor = (STACK_TOP + 16 * 1024 * 1024 + 1024 * 1024 + 0xFFFFF) & ~0xFFFFF
_FW_ENTRY_VA = _fw_cursor + CODE_OFF
_FW_MACHO = build_macho_policy(
    [0xD2800540, 0xD65F03C0],
    [("_hello_after", "/usr/lib/libSystem.B.dylib", 1)], 0x480)
_FWMAIN_CODE = [
    bl_word(CODE_VA + 0, _FW_ENTRY_VA),
    bl_word(CODE_VA + 4, TEXT_VMADDR + 0x480),
    0xD4001001,
]
_FW_IPA = build_ipa(
    ARM64, _FWMAIN_CODE,
    build_macho_policy(_FWMAIN_CODE,
                       [("_hello_after", "/usr/lib/libSystem.B.dylib", 1)], 0x480),
    extra_files=[("Payload/Hello.app/Frameworks/Foo.framework/Foo", _FW_MACHO)])

RUN_FW_TEXT = (
    "trace:\n"
    + _msg_call(1, "_hello_after", "/usr/lib/libSystem.B.dylib", "zero",
                TEXT_VMADDR + 0x480, CODE_VA + 4, 42, 0, CODE_VA + 8)
    + "  2. svc 0x80\n"
    + f"     pc: {hexs(CODE_VA + 8)}\n"
    + _trace_regs(0, 0, STACK_TOP, CODE_VA + 8)
    + "stop_reason: svc\ncalls: 2\ninstructions_executed: 4\n"
)

write_case("run-hello-framework-text", ["run", "--trace", "hello-fw.ipa"], 0,
           stdout=RUN_FW_TEXT, inputs={"hello-fw.ipa": _FW_IPA})

print(f"wrote cases to {CASES}")
print(f"STACK_TOP={hexs(STACK_TOP)} STUB_VA={hexs(STUB_VA)} CODE_VA={hexs(CODE_VA)}")
