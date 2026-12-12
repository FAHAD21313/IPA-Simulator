use crate::error::{AppError, AppResult};

const CPU_TYPE_ARM64: u32 = 0x0100_000C;
const LC_SEGMENT_64: u32 = 0x19;
const LC_LOAD_DYLIB: u32 = 0xC;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
const LC_REEXPORT_DYLIB: u32 = 0x8000_001F;
const LC_LAZY_LOAD_DYLIB: u32 = 0x20;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x8000_0023;
const LC_ENCRYPTION_INFO_64: u32 = 0x2C;
const LC_DYLD_INFO: u32 = 0x22;
const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
const LC_MAIN: u32 = 0x8000_0028;
const LC_DYLD_CHAINED_FIXUPS: u32 = 0x8000_0034;
const LC_SYMTAB: u32 = 0x2;

#[derive(Debug, Clone)]
pub struct Section {
    pub name: String,
    pub addr: u64,
    pub size: u64,
    pub reserved2: u32,
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub name: String,
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub initprot: u32,
    pub maxprot: u32,
    pub sections: Vec<Section>,
}

#[derive(Debug, Clone, Copy)]
pub struct LinkeditRange {
    pub off: u32,
    pub size: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct DyldInfo {
    pub rebase: LinkeditRange,
    pub bind: LinkeditRange,
    pub weak_bind: LinkeditRange,
    pub lazy_bind: LinkeditRange,
}

#[derive(Debug)]
pub struct MachO {
    pub data: Vec<u8>,
    pub segments: Vec<Segment>,
    pub linked_libraries: Vec<String>,
    pub entryoff: u64,
    pub cryptid: u32,
    pub image_base: u64,
    pub dyld_info: Option<DyldInfo>,
    pub chained_fixups: Option<LinkeditRange>,
    /// Symbols defined in this image (LC_SYMTAB entries with
    /// N_SECT/N_ABS type): (name as stored, preferred VA). Used to
    /// resolve dyld binds to same-image definitions (vague-linkage
    /// local statics and weak definitions) to their real VAs.
    pub defined_symbols: Vec<(String, u64)>,
}

fn malformed(exe: &str) -> AppError {
    AppError::unsupported_binary(format!("{exe}: malformed Mach-O binary"))
}

fn wrong_cpu(exe: &str, cputype: u32) -> AppError {
    AppError::unsupported_binary(format!(
        "{exe}: unsupported CPU type 0x{cputype:08x} (expected arm64)"
    ))
}

fn u32le(data: &[u8], off: usize, exe: &str) -> AppResult<u32> {
    let b = data.get(off..off + 4).ok_or_else(|| malformed(exe))?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u32be(data: &[u8], off: usize, exe: &str) -> AppResult<u32> {
    let b = data.get(off..off + 4).ok_or_else(|| malformed(exe))?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64le(data: &[u8], off: usize, exe: &str) -> AppResult<u64> {
    let b = data.get(off..off + 8).ok_or_else(|| malformed(exe))?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn u64be(data: &[u8], off: usize, exe: &str) -> AppResult<u64> {
    let b = data.get(off..off + 8).ok_or_else(|| malformed(exe))?;
    Ok(u64::from_be_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn fixed_str(data: &[u8], off: usize, len: usize) -> String {
    let Some(bytes) = data.get(off..off + len) else {
        return String::new();
    };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn cstring(data: &[u8], start: usize, limit: usize) -> String {
    let Some(bytes) = data.get(start..limit) else {
        return String::new();
    };
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

impl MachO {
    /// Parse a (possibly fat) Mach-O, selecting the arm64 slice.
    pub fn parse(all: Vec<u8>, exe: &str) -> AppResult<MachO> {
        if all.len() < 4 {
            return Err(AppError::unsupported_binary(format!(
                "{exe}: not a Mach-O binary"
            )));
        }
        let magic_be = u32::from_be_bytes([all[0], all[1], all[2], all[3]]);
        let data: Vec<u8> = match magic_be {
            // FAT_MAGIC / FAT_MAGIC_64
            0xCAFE_BABE | 0xCAFE_BABF => {
                let fat64 = magic_be == 0xCAFE_BABF;
                let nfat = u32be(&all, 4, exe)? as usize;
                let stride = if fat64 { 32 } else { 20 };
                let mut first_cpu: Option<u32> = None;
                let mut selected: Option<Vec<u8>> = None;
                for i in 0..nfat {
                    let base = 8 + i * stride;
                    let cputype = u32be(&all, base, exe)?;
                    if first_cpu.is_none() {
                        first_cpu = Some(cputype);
                    }
                    let (offset, size) = if fat64 {
                        (u64be(&all, base + 8, exe)?, u64be(&all, base + 16, exe)?)
                    } else {
                        (
                            u64::from(u32be(&all, base + 8, exe)?),
                            u64::from(u32be(&all, base + 12, exe)?),
                        )
                    };
                    if cputype == CPU_TYPE_ARM64 {
                        let (s, e) = (offset as usize, (offset + size) as usize);
                        let slice = all.get(s..e).ok_or_else(|| malformed(exe))?.to_vec();
                        selected = Some(slice);
                        break;
                    }
                }
                match selected {
                    Some(slice) => slice,
                    None => {
                        return Err(wrong_cpu(exe, first_cpu.unwrap_or(0)));
                    }
                }
            }
            _ => all,
        };

        // Thin header. Only little-endian 64-bit Mach-O is supported.
        if data.len() < 32 {
            return Err(AppError::unsupported_binary(format!(
                "{exe}: not a Mach-O binary"
            )));
        }
        let magic = u32le(&data, 0, exe)?;
        let cputype = u32le(&data, 4, exe)?;
        const MH_MAGIC_64: u32 = 0xFEED_FACF;
        if magic != MH_MAGIC_64 {
            // Other Mach-O magics (32-bit or byte-swapped) have a readable CPU
            // type and are simply the wrong architecture for this loader;
            // anything else is not a Mach-O file at all.
            match magic {
                0xFEED_FACE | 0xCEFA_EDFE | 0xCFFA_EDFE => {
                    return Err(wrong_cpu(exe, cputype));
                }
                _ => {
                    return Err(AppError::unsupported_binary(format!(
                        "{exe}: not a Mach-O binary"
                    )));
                }
            }
        }
        if cputype != CPU_TYPE_ARM64 {
            return Err(wrong_cpu(exe, cputype));
        }

        let ncmds = u32le(&data, 16, exe)? as usize;
        let sizeofcmds = u32le(&data, 20, exe)? as usize;
        let cmds_end = 32usize
            .checked_add(sizeofcmds)
            .ok_or_else(|| malformed(exe))?;
        if cmds_end > data.len() {
            return Err(malformed(exe));
        }

        let mut segments: Vec<Segment> = Vec::new();
        let mut linked_libraries: Vec<String> = Vec::new();
        let mut entryoff: u64 = 0;
        let mut cryptid: u32 = 0;
        let mut dyld_info: Option<DyldInfo> = None;
        let mut chained_fixups: Option<LinkeditRange> = None;
        let mut symtab: Option<(u32, u32, u32, u32)> = None; // symoff, nsyms, stroff, strsize

        let mut off = 32usize;
        for _ in 0..ncmds {
            if off + 8 > cmds_end {
                return Err(malformed(exe));
            }
            let cmd = u32le(&data, off, exe)?;
            let cmdsize = u32le(&data, off + 4, exe)? as usize;
            if cmdsize < 8 || off + cmdsize > cmds_end {
                return Err(malformed(exe));
            }
            match cmd {
                LC_SEGMENT_64 => {
                    if cmdsize < 72 {
                        return Err(malformed(exe));
                    }
                    let name = fixed_str(&data, off + 8, 16);
                    let vmaddr = u64le(&data, off + 24, exe)?;
                    let vmsize = u64le(&data, off + 32, exe)?;
                    let fileoff = u64le(&data, off + 40, exe)?;
                    let filesize = u64le(&data, off + 48, exe)?;
                    let maxprot = u32le(&data, off + 56, exe)?;
                    let initprot = u32le(&data, off + 60, exe)?;
                    let nsects = u32le(&data, off + 64, exe)? as usize;
                    let mut sections = Vec::new();
                    for s in 0..nsects {
                        let so = off + 72 + s * 80;
                        if so + 80 > off + cmdsize {
                            return Err(malformed(exe));
                        }
                        sections.push(Section {
                            name: fixed_str(&data, so, 16),
                            addr: u64le(&data, so + 32, exe)?,
                            size: u64le(&data, so + 40, exe)?,
                            reserved2: u32le(&data, so + 72, exe)?,
                        });
                    }
                    segments.push(Segment {
                        name,
                        vmaddr,
                        vmsize,
                        fileoff,
                        filesize,
                        initprot,
                        maxprot,
                        sections,
                    });
                }
                LC_LOAD_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB | LC_LAZY_LOAD_DYLIB
                | LC_LOAD_UPWARD_DYLIB => {
                    if cmdsize < 24 {
                        return Err(malformed(exe));
                    }
                    let nameoff = u32le(&data, off + 8, exe)? as usize;
                    if nameoff >= cmdsize {
                        return Err(malformed(exe));
                    }
                    linked_libraries.push(cstring(&data, off + nameoff, off + cmdsize));
                }
                LC_ENCRYPTION_INFO_64 => {
                    if cmdsize < 20 {
                        return Err(malformed(exe));
                    }
                    cryptid = u32le(&data, off + 16, exe)?;
                }
                LC_MAIN => {
                    if cmdsize < 16 {
                        return Err(malformed(exe));
                    }
                    entryoff = u64le(&data, off + 8, exe)?;
                }
                LC_DYLD_INFO | LC_DYLD_INFO_ONLY => {
                    if cmdsize < 48 {
                        return Err(malformed(exe));
                    }
                    let range = |rel: usize| -> AppResult<LinkeditRange> {
                        Ok(LinkeditRange {
                            off: u32le(&data, off + rel, exe)?,
                            size: u32le(&data, off + rel + 4, exe)?,
                        })
                    };
                    dyld_info = Some(DyldInfo {
                        rebase: range(8)?,
                        bind: range(16)?,
                        weak_bind: range(24)?,
                        lazy_bind: range(32)?,
                    });
                }
                LC_DYLD_CHAINED_FIXUPS => {
                    if cmdsize < 16 {
                        return Err(malformed(exe));
                    }
                    chained_fixups = Some(LinkeditRange {
                        off: u32le(&data, off + 8, exe)?,
                        size: u32le(&data, off + 12, exe)?,
                    });
                }
                LC_SYMTAB => {
                    if cmdsize < 24 {
                        return Err(malformed(exe));
                    }
                    symtab = Some((
                        u32le(&data, off + 8, exe)?,
                        u32le(&data, off + 12, exe)?,
                        u32le(&data, off + 16, exe)?,
                        u32le(&data, off + 20, exe)?,
                    ));
                }
                _ => {}
            }
            off += cmdsize;
        }

        if cryptid != 0 {
            return Err(AppError::unsupported_binary(format!(
                "{exe}: encrypted Mach-O (cryptid {cryptid}) is not supported"
            )));
        }

        // Defined symbols from LC_SYMTAB (N_SECT/N_ABS entries only).
        let mut defined_symbols: Vec<(String, u64)> = Vec::new();
        if let Some((symoff, nsyms, stroff, strsize)) = symtab {
            let (symoff, nsyms, stroff, strsize) = (
                symoff as usize,
                nsyms as usize,
                stroff as usize,
                strsize as usize,
            );
            let str_end = stroff.saturating_add(strsize).min(data.len());
            for i in 0..nsyms {
                let eo = symoff + i * 16;
                let Some(entry) = data.get(eo..eo + 16) else {
                    break;
                };
                let n_strx = u32::from_le_bytes(entry[0..4].try_into().unwrap()) as usize;
                let n_type = entry[4];
                if n_strx == 0 || !(n_type & 0x0E == 0x0E || n_type & 0x0E == 0x02) {
                    continue;
                }
                let n_value = u64::from_le_bytes(entry[8..16].try_into().unwrap());
                if n_value == 0 {
                    continue;
                }
                let name = cstring(&data, stroff + n_strx, str_end);
                if !name.is_empty() {
                    defined_symbols.push((name, n_value));
                }
            }
        }

        let image_base = segments.iter().find(|s| s.name == "__TEXT").map_or_else(
            || {
                segments
                    .iter()
                    .find(|s| s.name != "__PAGEZERO")
                    .map_or(0, |s| s.vmaddr)
            },
            |s| s.vmaddr,
        );

        Ok(MachO {
            data,
            segments,
            linked_libraries,
            entryoff,
            cryptid,
            image_base,
            dyld_info,
            chained_fixups,
            defined_symbols,
        })
    }

    /// Initializer entry points at preferred VAs, in stored order:
    /// `__init_offsets` (u32 offsets from the image base) when the
    /// section is present and non-empty, otherwise
    /// `__mod_init_func` (absolute function pointers).
    pub fn initializers(&self) -> Vec<u64> {
        let mut offsets = Vec::new();
        for seg in &self.segments {
            for sect in &seg.sections {
                if sect.name == "__init_offsets" && sect.addr >= seg.vmaddr {
                    let start = (sect.addr - seg.vmaddr + seg.fileoff) as usize;
                    let count = (sect.size / 4) as usize;
                    if let Some(bytes) = self.data.get(start..start + count * 4) {
                        for chunk in bytes.as_chunks::<4>().0 {
                            let v = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                            offsets.push(self.image_base + u64::from(v));
                        }
                    }
                }
            }
        }
        if !offsets.is_empty() {
            return offsets;
        }
        let mut funcs = Vec::new();
        for seg in &self.segments {
            for sect in &seg.sections {
                if sect.name == "__mod_init_func" && sect.addr >= seg.vmaddr {
                    let start = (sect.addr - seg.vmaddr + seg.fileoff) as usize;
                    let count = (sect.size / 8) as usize;
                    if let Some(bytes) = self.data.get(start..start + count * 8) {
                        for chunk in bytes.as_chunks::<8>().0 {
                            let mut b = [0u8; 8];
                            b.copy_from_slice(chunk);
                            funcs.push(u64::from_le_bytes(b));
                        }
                    }
                }
            }
        }
        funcs
    }

    /// The `__stubs` section as `(start, end, stub_size)`, when present.
    pub fn stub_range(&self) -> Option<(u64, u64, u64)> {
        for seg in &self.segments {
            for sect in &seg.sections {
                if sect.name == "__stubs" {
                    let stub_size = if sect.reserved2 == 0 {
                        12
                    } else {
                        u64::from(sect.reserved2)
                    };
                    return Some((sect.addr, sect.addr + sect.size, stub_size));
                }
            }
        }
        None
    }

    pub fn entry_point(&self) -> u64 {
        self.image_base + self.entryoff
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_str_stops_at_nul() {
        let data = b"__TEXT\0junkjunkjunk";
        assert_eq!(fixed_str(data, 0, 16), "__TEXT");
    }
}
