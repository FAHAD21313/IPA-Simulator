#!/usr/bin/env python3
"""Extract official Apple SF fonts from Apple DMGs (stdlib only).

Chain: DMG/UDIF (koly -> mish chunks; zlib/LZFSE/raw/zero, ADC fallback)
     -> HFS+ catalog B-tree (SF-Arabic/SF-Mono) or APFS-partition scan for a
        contiguous, fully-validated XAR (SF-Pro, GPT+APFS+LZFSE DMG)
     -> .pkg (XAR) -> Payload -> gzip or pbzx
     -> cpio (old-ASCII 070707 and/or newc 070701)
     -> .otf/.ttf under fonts/official/<DMG-base>/<payload path>
LZFSE chunks require the installed `lzfse` Python module.

DMGs are read from fonts/_tmp_raw/ (downloaded separately, deleted after
extraction by the operator). Provenance (DMG sha256, pkg/Payload paths,
output paths) is written to _src/apple_fonts_provenance.json.
Nothing outside app/spec/apple_ref/ is written.
"""
import bz2
import collections
import gzip
import hashlib
import json
import lzma
import pathlib
import plistlib
import struct
import xml.etree.ElementTree as ET
import zlib

HERE = pathlib.Path(__file__).resolve().parent
FONTS = HERE.parent / "fonts"
TMP = FONTS / "_tmp_raw"
OFFICIAL = FONTS / "official"
DMGS = ["SF-Pro.dmg", "SF-Arabic.dmg", "SF-Mono.dmg"]


def sha256_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def adc_decompress(src, expected_len):
    """Best-effort Apple ADC (used only if a chunk is neither zlib/bz2/xz/raw)."""
    out = bytearray()
    i = 0
    while i < len(src) and len(out) < expected_len:
        code = src[i]; i += 1
        if code & 0x80:
            if code & 0x40:
                length = (code & 0x3F) + 4
                offset = (src[i] << 8) | src[i + 1]; i += 2
            else:
                length = ((code >> 3) & 0x07) + 4
                offset = ((code & 0x07) << 8) | src[i]; i += 1
            dist = offset + 1
            for _ in range(length):
                out.append(out[-dist])
        else:
            n = code + 1
            out += src[i:i + n]; i += n
    return bytes(out)


class Dmg:
    def __init__(self, path):
        self.path = pathlib.Path(path)
        self.data = self.path.read_bytes()
        trailer = self.data[-512:]
        assert trailer[:4] == b"koly", "bad koly trailer"
        xml_off, xml_len = struct.unpack(">QQ", trailer[216:232])
        plist = plistlib.loads(self.data[xml_off:xml_off + xml_len])
        self.chunks = []  # (raw_sector, sector_count, type, comp_off, comp_len)
        self.hfs_sector = None
        self.apfs = None  # (start_sector, sector_count)
        for blk in plist["resource-fork"]["blkx"]:
            blob = blk["Data"]
            mstart, _mcount = struct.unpack(">QQ", blob[8:24])
            if "Apple_HFS" in blk.get("Name", ""):
                self.hfs_sector = mstart
            if "APFS" in blk.get("Name", ""):
                self.apfs = (mstart, _mcount)
            for i in range((len(blob) - 204) // 40):
                typ, _res, sec, cnt, coff, clen = struct.unpack(
                    ">IIQQQQ", blob[204 + i * 40:244 + i * 40])
                if typ != 0xFFFFFFFF:
                    self.chunks.append((mstart + sec, cnt, typ, coff, clen))
        self.chunks.sort()
        self._cache = collections.OrderedDict()

    def _decode(self, ch):
        _sec, cnt, typ, coff, clen = ch
        if typ in (0x0, 0x2):
            return b"\x00" * (cnt * 512)
        comp = self.data[coff:coff + clen]
        if typ == 0x1:
            out = comp
        elif comp[:1] == b"\x78":
            out = zlib.decompress(comp)
        elif comp[:3] == b"BZh":
            out = bz2.decompress(comp)
        elif comp[:6] == b"\xfd7zXZ\x00":
            out = lzma.decompress(comp)
        elif comp[:4] in (b"bvxb", b"bvxn", b"bvx$") or typ == 0x80000007:
            import lzfse  # installed C-extension module (Apple LZFSE)
            out = lzfse.decompress(comp)
        else:
            out = adc_decompress(comp, cnt * 512)
        if len(out) != cnt * 512:
            raise RuntimeError(f"chunk@{_sec} decoded {len(out)} != {cnt * 512}")
        return out

    def read(self, offset, length):
        out = bytearray()
        while length > 0:
            sector = offset // 512
            ch = next((c for c in self.chunks if c[0] <= sector < c[0] + c[1]), None)
            if ch is None:
                raise RuntimeError(f"no DMG chunk covers raw offset {offset}")
            if ch[0] not in self._cache:
                if len(self._cache) >= 6:
                    self._cache.popitem(last=False)
                self._cache[ch[0]] = self._decode(ch)
            raw = self._cache[ch[0]]
            within = offset - ch[0] * 512
            take = min(length, len(raw) - within)
            out += raw[within:within + take]
            offset += take; length -= take
        return bytes(out)


def fork_data(buf, off):
    logical, clump, total = struct.unpack(">QII", buf[off:off + 16])
    extents = [struct.unpack(">II", buf[off + 16 + i * 8:off + 24 + i * 8]) for i in range(8)]
    return {"logical": logical, "clump": clump, "total_blocks": total, "extents": extents}


def hfs_files(dmg):
    """Return [(path, data_fork)] for all files in the HFS+ catalog."""
    base = dmg.hfs_sector * 512
    vh = dmg.read(base + 1024, 512)
    assert vh[:2] in (b"H+", b"HX"), f"not HFS+: {vh[:4]!r}"
    alloc = struct.unpack(">I", vh[40:44])[0]

    def read_fork(fork, offset, length):
        out = bytearray()
        while length > 0:
            blk, wb = offset // alloc, offset % alloc
            acc, ext = 0, None
            for s, c in fork["extents"]:
                if c and acc <= blk < acc + c:
                    ext = (s + (blk - acc), wb); break
                acc += c
            assert ext, f"extent miss blk={blk}"
            take = min(length, alloc - wb)
            out += dmg.read(base + ext[0] * alloc + ext[1], take)
            offset += take; length -= take
        return bytes(out)

    # Catalog fork: among VH forks (112 + 80k), the one whose B-tree header
    # has maxKeyLength == 516 is the catalog (extents file has 10).
    cat = None
    for off in (112, 192, 272, 352):
        f = fork_data(vh, off)
        if not f["logical"] or f["logical"] != f["total_blocks"] * alloc:
            continue
        h0 = read_fork(f, 0, 64)
        if h0[8] == 1 and struct.unpack(">H", h0[34:36])[0] == 516:
            cat = f; break
    assert cat, "catalog fork not found"

    hdr0 = read_fork(cat, 0, 4096)
    _depth, root_node = struct.unpack(">H", hdr0[14:16])[0], struct.unpack(">I", hdr0[16:20])[0]
    node_size = struct.unpack(">H", hdr0[32:34])[0] or 8192

    def node_records(n):
        node = read_fork(cat, n * node_size, node_size)
        kind = struct.unpack(">b", node[8:9])[0]
        nr = struct.unpack(">H", node[10:12])[0]
        slots = [struct.unpack(">H", node[node_size - 2 * (nr + 1) + 2 * i:
                                           node_size - 2 * (nr + 1) + 2 * i + 2])[0]
                 for i in range(nr + 1)]
        offs = sorted(slots)
        return kind, [node[offs[i]:offs[i + 1]] for i in range(nr)]

    files, folders, stack, seen = [], {2: (1, "")}, [root_node], set()
    while stack:
        n = stack.pop()
        if n in seen:
            continue
        seen.add(n)
        kind, recs = node_records(n)
        if kind == 0:
            for rec in recs:
                klen, = struct.unpack(">H", rec[:2])
                child, = struct.unpack(">I", rec[2 + klen:6 + klen])
                stack.append(child)
        elif kind == -1:
            for rec in recs:
                klen, parent, nlen = struct.unpack(">HIH", rec[:8])
                name = rec[8:8 + 2 * nlen].decode("utf-16-be", "replace")
                data = rec[2 + klen:]
                rtype, = struct.unpack(">h", data[:2])
                if rtype == 1:
                    fid, = struct.unpack(">I", data[2:6])
                    folders[fid] = (parent, name)
                elif rtype == 2:
                    fid, = struct.unpack(">I", data[2:6])
                    files.append((parent, name, fid, fork_data(data, 88)))
    def path_of(parent, name):
        parts, cur, guard = [name], parent, 0
        while cur != 1 and cur in folders and guard < 64:
            guard += 1
            par, nm = folders[cur]
            if nm:
                parts.append(nm)
            cur = par
        return "/".join(reversed(parts))
    return [(path_of(p, nm), fork) for (p, nm, _fid, fork) in files], read_fork


def xar_payloads(pkg_bytes):
    """Yield (entry_name_path, decompressed_bytes) for Payload* entries."""
    magic, hsize, _ver, toc_comp, _toc_uncomp, _alg = struct.unpack(">IHHQQI", pkg_bytes[:28])
    assert magic == 0x78617221, f"not xar: {pkg_bytes[:8]!r}"
    heap_off = hsize + toc_comp
    toc = zlib.decompress(pkg_bytes[hsize:heap_off])
    root = ET.fromstring(toc)

    def entries(elem, prefix=""):
        for f in elem.findall("file"):
            nm = f.findtext("name") or ""
            typ = f.findtext("type") or ""
            path = f"{prefix}{nm}"
            yield path, typ, f
            yield from entries(f, path + "/" if typ == "directory" else prefix)
    for path, typ, f in entries(root.find("toc")):
        if typ != "file" or not pathlib.PurePosixPath(path).name.startswith("Payload"):
            continue
        d = f.find("data")
        if d is None:
            continue
        off, size = int(d.findtext("offset")), int(d.findtext("size"))
        cs = d.findtext("compressed-size")
        clen = int(cs) if cs else size
        raw = pkg_bytes[heap_off + off:heap_off + off + clen]
        dec = zlib.decompress(raw) if cs and int(cs) != size else raw
        assert len(dec) == size, (path, len(dec), size)
        yield path, dec


def pbzx_decompress(data):
    """pbzx: 'pbzx' + u64 total, then chunks of (u64 decompLen, u64 compLen, u32 type)."""
    assert data[:4] == b"pbzx"
    total, = struct.unpack(">Q", data[4:12])
    out = bytearray()
    pos = 12
    while pos + 20 <= len(data) and len(out) < total:
        dlen, clen, typ = struct.unpack(">QQI", data[pos:pos + 20])
        pos += 20
        chunk = data[pos:pos + clen]; pos += clen
        if typ == 1:
            out += chunk
        elif chunk[:1] == b"\x78":
            out += zlib.decompress(chunk)
        elif chunk[:6] == b"\xfd7zXZ\x00":
            out += lzma.decompress(chunk)
        else:
            raise RuntimeError(f"pbzx chunk type {typ:#x} magic {chunk[:8]!r} unsupported")
    return bytes(out)


def cpio_entries(stream):
    """Yield (name, mode, data_bytes) from old-ASCII (070707) or newc (070701/2)."""
    pos = 0
    while pos + 76 <= len(stream):
        magic = stream[pos:pos + 6]
        if magic == b"070707":
            h = stream[pos:pos + 76].decode("ascii")
            mode = int(h[18:24], 8); namesize = int(h[59:65], 8); filesize = int(h[65:76], 8)
            name_start = pos + 76
            name = stream[name_start:name_start + namesize].split(b"\x00")[0].decode("utf-8", "replace")
            data_start = name_start + namesize
            data = stream[data_start:data_start + filesize]
            pos = data_start + filesize
        elif magic in (b"070701", b"070702"):
            h = stream[pos:pos + 110].decode("ascii")
            fields = [int(h[6 + i * 8:14 + i * 8], 16) for i in range(13)]
            mode, filesize, namesize = fields[1], fields[6], fields[11]
            name_start = pos + 110
            name = stream[name_start:name_start + namesize].split(b"\x00")[0].decode("utf-8", "replace")
            data_start = name_start + ((namesize + 3) & ~3) if False else name_start + namesize
            # newc pads (110 + namesize) to a 4-byte boundary from archive start
            pad = (4 - ((110 + namesize) % 4)) % 4
            data_start = name_start + namesize + pad
            data = stream[data_start:data_start + filesize]
            pos = data_start + filesize + ((4 - (filesize % 4)) % 4)
        else:
            raise RuntimeError(f"cpio: bad magic {magic!r} at {pos}")
        if name == "TRAILER!!!":
            break
        yield name, mode, data


def apfs_scan_pkgs(dmg):
    """Fallback for GPT+APFS DMGs (e.g. SF-Pro): scan the decompressed APFS
    partition for a contiguous XAR package. A candidate is accepted only if
    its TOC zlib-decompresses, its Payload gzip/pbzx-decodes, and the cpio
    yields fonts -- i.e. the file is stored contiguously. Returns
    [(label, pkg_bytes)] with pkg_bytes truncated to the exact XAR length
    implied by the TOC heap extents."""
    start_sector, sector_count = dmg.apfs
    base = start_sector * 512
    span = dmg.read(base, sector_count * 512)
    if span[32:36] != b"NXSB":
        print(f"  APFS superblock magic not NXSB at partition start ({span[32:36]!r}); scanning anyway")
    results = []
    idx = 0
    while True:
        idx = span.find(b"xar!", idx)
        if idx < 0:
            break
        cand = span[idx:]
        try:
            _magic, hsize, _ver, toc_comp, _tu, _alg = struct.unpack(">IHHQQI", cand[:28])
            heap_off = hsize + toc_comp
            toc = zlib.decompress(cand[hsize:heap_off])
            root = ET.fromstring(toc)
            maxend = 0
            for f in root.iter("file"):
                d = f.find("data")
                if d is not None and d.findtext("offset") is not None:
                    cs = d.findtext("compressed-size")
                    ln = int(cs) if cs else int(d.findtext("size") or 0)
                    maxend = max(maxend, int(d.findtext("offset")) + ln)
            total = heap_off + maxend
            if maxend == 0 or total > len(cand):
                raise RuntimeError(f"pkg span {total} exceeds partition remainder {len(cand)}")
            pkg_bytes = cand[:total]
            # validate: at least one Payload must decode to cpio containing a font
            ok = False
            for _path, payload in xar_payloads(pkg_bytes):
                stream = payload
                if payload[:2] == b"\x1f\x8b":
                    stream = gzip.decompress(payload)
                elif payload[:4] == b"pbzx":
                    stream = pbzx_decompress(payload)
                if any(nm.lower().endswith((".otf", ".ttf")) for nm, _m, _d in cpio_entries(stream)):
                    ok = True
                    break
            if not ok:
                raise RuntimeError("no Payload with fonts")
            label = f"(APFS scan, container block {idx // 4096} offset {idx % 4096})"
            print(f"  APFS scan: valid contiguous xar at rel={idx} ({label}), {total} bytes")
            results.append((label, pkg_bytes))
        except Exception as e:
            print(f"  APFS scan: candidate at rel={idx} rejected: {repr(e)[:160]}")
        idx += 1
    return results


def main():
    provenance = {"dmgs": []}
    for dmg_name in DMGS:
        dmg_path = TMP / dmg_name
        if not dmg_path.exists():
            print(f"skip missing {dmg_name}")
            continue
        base_name = dmg_name.removesuffix(".dmg")
        record = {"file": dmg_name, "bytes": dmg_path.stat().st_size,
                  "sha256": sha256_file(dmg_path), "pkgs": []}
        dmg = Dmg(dmg_path)
        if dmg.hfs_sector is not None:
            record["extraction_method"] = "HFS+ catalog B-tree"
            files, read_fork = hfs_files(dmg)
            pkgs = [(path, read_fork(fork, 0, fork["logical"]))
                    for path, fork in files if path.lower().endswith(".pkg")]
        else:
            record["extraction_method"] = "APFS partition scan for contiguous XAR (validated TOC+gzip+cpio)"
            pkgs = apfs_scan_pkgs(dmg)
        font_count = 0
        for path, pkg_bytes in pkgs:
            pkg_rec = {"pkg_path_in_dmg": path, "pkg_bytes": len(pkg_bytes),
                       "pkg_sha256": hashlib.sha256(pkg_bytes).hexdigest(), "payloads": []}
            for payload_path, payload in xar_payloads(pkg_bytes):
                if payload[:2] == b"\x1f\x8b":
                    kind = "gzip"
                    stream = gzip.decompress(payload)
                elif payload[:4] == b"pbzx":
                    kind = "pbzx"
                    stream = pbzx_decompress(payload)
                elif payload[:6] in (b"070701", b"070702", b"070707"):
                    kind = "raw-cpio"
                    stream = payload
                else:
                    raise RuntimeError(f"unknown Payload format {payload[:8]!r} in {path}")
                fonts = []
                for entry_name, mode, data in cpio_entries(stream):
                    if not entry_name.lower().endswith((".otf", ".ttf")):
                        continue
                    rel = entry_name[2:] if entry_name.startswith("./") else entry_name.lstrip("/")
                    out_path = OFFICIAL / base_name / rel
                    out_path.parent.mkdir(parents=True, exist_ok=True)
                    out_path.write_bytes(data)
                    fonts.append({"payload_path": entry_name,
                                  "output_relpath": out_path.relative_to(FONTS).as_posix(),
                                  "bytes": len(data),
                                  "sha256": hashlib.sha256(data).hexdigest()})
                    font_count += 1
                pkg_rec["payloads"].append({"xar_path": payload_path, "kind": kind,
                                             "payload_bytes": len(payload),
                                             "cpio_bytes": len(stream), "fonts": fonts})
                print(f"{dmg_name} <- {path} Payload({kind}): {len(fonts)} fonts")
            record["pkgs"].append(pkg_rec)
        record["font_count"] = font_count
        provenance["dmgs"].append(record)
        print(f"{dmg_name}: {font_count} fonts extracted")
    (HERE / "apple_fonts_provenance.json").write_text(
        json.dumps(provenance, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", HERE / "apple_fonts_provenance.json")


if __name__ == "__main__":
    main()
