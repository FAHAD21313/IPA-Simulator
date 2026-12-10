#!/usr/bin/env python3
"""Extract Stremio.app reference data from the plain IPA (read-only input).

Outputs (next to this script):
  - Info.plist.json          main app Info.plist (binary plist -> JSON)
  - bundle_inventory.json    every file/resource/embedded framework in Stremio.app
  - stremio_symbols_map.json Mach-O sections of interest, ObjC classes/methods/ivars,
                             __objc_methname strings, __objc_classname strings,
                             protocols, and Swift __swift5_types nominal types.

Requires: Python stdlib + LIEF (`pip install lief`, already present in this env).
The IPA is only read; nothing outside this directory is written.
The main binary uses DYLD_CHAINED_FIXUPS: internal pointers are resolved through
LIEF rebase relocations and external pointers through chained bindings.
Usage: python extract_stremio_bundle.py [path-to-ipa]
"""
import hashlib
import io
import json
import pathlib
import plistlib
import struct
import sys
import zipfile

HERE = pathlib.Path(__file__).resolve().parent
IPAS = [
    HERE.parents[3] / "samples" / "Stremio-2.1.4-29-plain.ipa",
]
APP_PREFIX = "Payload/Stremio.app/"
SWIFT_KIND_NAMES = {
    0: "Module", 1: "Extension", 2: "Anonymous", 3: "Protocol",
    4: "OpaqueType", 16: "Class", 17: "Struct", 18: "Enum",
}


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def jsonable(v):
    if isinstance(v, bytes):
        return {"__bytes_hex__": v.hex()}
    if isinstance(v, plistlib.UID):
        return {"__uid__": int(v.data)}
    if hasattr(v, "isoformat") and not isinstance(v, (str, int, float, bool)):
        return v.isoformat()
    if isinstance(v, dict):
        return {str(k): jsonable(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [jsonable(x) for x in v]
    return v


def classify(rel):
    parts = rel.split("/")
    if rel.endswith(".framework") or ".framework/" in rel + "/":
        fw = parts[1] if len(parts) > 1 else ""
        if len(parts) == 3 and parts[2] == fw.removesuffix(".framework"):
            return "embedded_framework_binary"
        return "embedded_framework_file"
    if rel.endswith("Info.plist"):
        return "plist"
    if ".lproj/" in rel:
        return "localization"
    if rel.endswith((".ttf", ".otf")):
        return "font"
    if rel.endswith((".png", ".jpg", ".jpeg", ".car", ".webp")):
        return "image_or_asset"
    if rel.endswith(".js"):
        return "javascript"
    if rel.endswith((".m4a", ".mp3", ".mp4", ".mov")):
        return "media"
    if rel.endswith(".json"):
        return "json_data"
    if ".bundle/" in rel:
        return "resource_bundle_file"
    if "/" not in rel:
        return "app_root_file"
    return "other"


def main():
    ipa_path = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else next(p for p in IPAS if p.exists())
    z = zipfile.ZipFile(ipa_path)
    info = plistlib.loads(z.read(APP_PREFIX + "Info.plist"))
    (HERE / "Info.plist.json").write_text(
        json.dumps(jsonable(info), indent=2, ensure_ascii=False, sort_keys=True) + "\n",
        encoding="utf-8")

    # ---- bundle inventory -------------------------------------------------
    files = []
    for entry in z.infolist():
        if not entry.filename.startswith(APP_PREFIX):
            continue
        rel = entry.filename[len(APP_PREFIX):]
        if not rel:
            continue
        files.append({
            "path": rel,
            "size": entry.file_size,
            "compressed_size": entry.compress_size,
            "is_directory": entry.is_dir(),
            "category": classify(rel.rstrip("/")),
        })
    files.sort(key=lambda f: f["path"])
    frameworks = {}
    for f in files:
        parts = f["path"].split("/")
        if len(parts) >= 3 and parts[0] == "Frameworks" and parts[1].endswith(".framework"):
            fw = frameworks.setdefault(parts[1], {
                "framework": parts[1],
                "binary_path": None, "binary_size": None, "file_count": 0, "files": []})
            fw["file_count"] += 1
            fw["files"].append({"path": f["path"], "size": f["size"]})
            if len(parts) == 3 and parts[2] == parts[1].removesuffix(".framework"):
                fw["binary_path"], fw["binary_size"] = f["path"], f["size"]
    by_category, by_top = {}, {}
    for f in files:
        by_category[f["category"]] = by_category.get(f["category"], 0) + 1
        top = f["path"].split("/")[0]
        by_top[top] = by_top.get(top, 0) + 1
    inventory = {
        "_meta": {
            "source_ipa": ipa_path.name,
            "source_ipa_bytes": ipa_path.stat().st_size,
            "source_ipa_sha256": sha256_file(ipa_path),
            "app_bundle": "Stremio.app",
            "total_entries_in_app": len(files),
            "total_uncompressed_bytes_in_app": sum(f["size"] for f in files),
            "note": "Paths are relative to Stremio.app/. Main executable and embedded framework binaries are listed, not copied.",
        },
        "summary": {"by_category": by_category, "by_top_level_entry": by_top},
        "embedded_frameworks": sorted(frameworks.values(), key=lambda x: x["framework"]),
        "files": files,
    }
    (HERE / "bundle_inventory.json").write_text(
        json.dumps(inventory, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    # ---- Mach-O / symbols ---------------------------------------------------
    import lief
    data = z.read(APP_PREFIX + "Stremio")
    fat = lief.MachO.parse(io.BytesIO(data))
    slices = [fat.at(i) for i in range(len(fat))] if isinstance(fat, lief.MachO.FatBinary) else [fat]
    b = slices[0]
    fat_off = b.fat_offset or 0
    rebase = {}
    for r in b.relocations:
        if not r.has_symbol:
            rebase[r.address] = r.target
    bindmap = {}
    try:
        for binding in b.dyld_chained_fixups.bindings:
            if binding.has_symbol and binding.symbol:
                bindmap[binding.address] = binding.symbol.name
    except Exception:
        pass
    segs = [(s.virtual_address, s.virtual_address + s.file_size, s.file_offset)
            for s in b.segments if s.file_size and s.name != "__PAGEZERO"]

    def va_to_off(va):
        for lo, hi, off in segs:
            if lo <= va < hi:
                return off + (va - lo)
        return None

    def read_at(va, n):
        o = va_to_off(va)
        return data[fat_off + o: fat_off + o + n] if o is not None else None

    def u32(va):
        raw = read_at(va, 4)
        return struct.unpack("<I", raw)[0] if raw and len(raw) == 4 else None

    def i32(va):
        raw = read_at(va, 4)
        return struct.unpack("<i", raw)[0] if raw and len(raw) == 4 else None

    def resolved_u64(va):
        """Pointer stored at va: rebase target, else raw value."""
        if va in rebase:
            return rebase[va]
        raw = read_at(va, 8)
        return struct.unpack("<Q", raw)[0] if raw and len(raw) == 8 else None

    def cstr(va):
        if va is None:
            return None
        o = va_to_off(va)
        if o is None:
            return None
        buf = data[fat_off + o: fat_off + o + 8192]
        end = buf.find(b"\x00")
        if end < 0:
            return None
        return buf[:end].decode("utf-8", "replace")

    def section(name):
        try:
            return b.get_section(name)
        except Exception:
            return None

    def strings_from_section(sec):
        if sec is None:
            return []
        raw = bytes(sec.content)
        return [s.decode("utf-8", "replace") for s in raw.split(b"\x00") if s]

    diag = {"method_list_formats": {}, "class_name_failures": 0}
    class_name_cache = {}

    def class_ro_name(cls_va):
        if cls_va in class_name_cache:
            return class_name_cache[cls_va]
        result = None
        data_ptr = resolved_u64(cls_va + 32)
        if data_ptr:
            ro = data_ptr & ~0x7  # low 3 bits are flags (FAST_DATA etc.)
            result = cstr(resolved_u64(ro + 24))
        class_name_cache[cls_va] = result
        return result

    def parse_methods(ro):
        names = []
        ml = resolved_u64(ro + 32)
        if not ml:
            return names, 0
        entsize, count = u32(ml), u32(ml + 4)
        if entsize is None or count is None or count > 100000:
            return names, 0
        relative = bool(entsize & 0x80000000)
        entry_size = (entsize & 0xFFFF) if relative else entsize
        diag["method_list_formats"][f"entsize=0x{entsize:08x}"] = \
            diag["method_list_formats"].get(f"entsize=0x{entsize:08x}", 0) + 1
        if entry_size <= 0:
            return names, count
        for i in range(count):
            entry = ml + 8 + i * entry_size
            if relative:
                # small_method_t: nameOffset is relative to the entry and points
                # at a __objc_selrefs slot; dereference that slot (rebase fixup)
                # to reach the selector string in __objc_methname.
                off = i32(entry)
                slot_va = entry + off if off is not None else None
                sel_va = resolved_u64(slot_va) if slot_va is not None else None
                names.append(cstr(sel_va) if sel_va else None)
            else:
                names.append(cstr(resolved_u64(entry)))
        return names, count

    def parse_ivars(ro):
        out = []
        iv = resolved_u64(ro + 48)
        if not iv:
            return out
        entsize, count = u32(iv), u32(iv + 4)
        if not entsize or not count or count > 100000:
            return out
        for i in range(count):
            entry = iv + 8 + i * entsize
            offset_slot = resolved_u64(entry)
            out.append({"name": cstr(resolved_u64(entry + 8)),
                        "type": cstr(resolved_u64(entry + 16)),
                        "offset": i32(offset_slot) if offset_slot else None,
                        "alignment_log2": u32(entry + 24),
                        "size": u32(entry + 28)})
        return out

    def protocol_count(ro):
        pl = resolved_u64(ro + 40)
        if not pl:
            return 0
        count = u32(pl + 8)  # protocol_list_t: reserved u64, count u32...
        return count if count is not None and count < 100000 else 0

    classes = []
    cl_sec = section("__objc_classlist")
    n_classes = (cl_sec.size // 8) if cl_sec else 0
    for idx in range(n_classes):
        entry_va = cl_sec.virtual_address + idx * 8
        cls_va = rebase.get(entry_va, resolved_u64(entry_va))
        name = class_ro_name(cls_va) if cls_va else None
        if not name:
            diag["class_name_failures"] += 1
        super_va = cls_va + 8
        if super_va in rebase:
            sup_va = rebase[super_va]
            superclass = {"kind": "internal", "address": hex(sup_va),
                          "name": class_ro_name(sup_va)}
        elif super_va in bindmap:
            sym = bindmap[super_va]
            for pfx in ("_OBJC_CLASS_$_", "_OBJC_METACLASS_$_"):
                if sym.startswith(pfx):
                    sym = sym[len(pfx):]
                    break
            superclass = {"kind": "external_import", "symbol": bindmap[super_va], "name": sym}
        elif resolved_u64(super_va) == 0:
            superclass = {"kind": "root", "name": None}
        else:
            superclass = {"kind": "unresolved", "raw_hex": hex(resolved_u64(super_va) or 0)}
        data_ptr = resolved_u64(cls_va + 32) if cls_va else 0
        ro = (data_ptr & ~0x7) if data_ptr else 0
        methods, mcount = parse_methods(ro) if ro else ([], 0)
        classes.append({
            "index": idx,
            "class_address": hex(cls_va) if cls_va else None,
            "name": name,
            "superclass": superclass,
            "instance_size": u32(ro + 8) if ro else None,
            "instance_start": u32(ro + 4) if ro else None,
            "ro_flags_hex": hex(u32(ro) or 0) if ro else None,
            "method_count": mcount,
            "methods": methods,
            "ivars": parse_ivars(ro) if ro else [],
            "protocol_count": protocol_count(ro) if ro else 0,
        })

    protocols = []
    proto_sec = section("__objc_protolist")
    if proto_sec:
        for idx in range(proto_sec.size // 8):
            entry_va = proto_sec.virtual_address + idx * 8
            pva = rebase.get(entry_va, resolved_u64(entry_va))
            protocols.append({"index": idx, "address": hex(pva) if pva else None,
                              "name": cstr(resolved_u64(pva + 8)) if pva else None})

    # Swift __swift5_types: array of RelativeDirectPointer (int32) to descriptors.
    swift_types = []
    sw_sec = section("__swift5_types")
    if sw_sec:
        raw = bytes(sw_sec.content)
        for idx in range(len(raw) // 4):
            entry_off = idx * 4
            rel = struct.unpack("<i", raw[entry_off:entry_off + 4])[0]
            desc_va = sw_sec.virtual_address + entry_off + rel
            flags = u32(desc_va)
            if flags is None:
                swift_types.append({"index": idx, "descriptor_address": hex(desc_va),
                                    "kind": None, "kind_name": None, "name": None})
                continue
            kind = flags & 0x1F
            name = None
            if kind in (0, 3) or 16 <= kind <= 31:  # Module/Protocol/Type descriptors: Name at +8
                name_rel = i32(desc_va + 8)
                candidate = cstr(desc_va + 8 + name_rel) if name_rel is not None else None
                if candidate and all(32 <= ord(c) < 127 or c in "$_. " for c in candidate):
                    name = candidate
            swift_types.append({
                "index": idx, "descriptor_address": hex(desc_va),
                "kind": kind, "kind_name": SWIFT_KIND_NAMES.get(kind, f"TypeKind{kind}"),
                "flags_hex": hex(flags), "name": name,
            })

    sections_info = [{
        "segment": s.segment_name, "name": s.name,
        "address": hex(s.virtual_address), "size": s.size, "file_offset": s.offset,
    } for s in b.sections]
    relevant = [s for s in sections_info
                if "objc" in s["name"] or "swift" in s["name"]]

    symbols = {
        "_meta": {
            "source_ipa": ipa_path.name,
            "main_binary": "Stremio.app/Stremio",
            "main_binary_bytes": len(data),
            "main_binary_sha256": hashlib.sha256(data).hexdigest(),
            "cpu_type": str(b.header.cpu_type),
            "fat_slices": len(slices),
            "imagebase": hex(b.imagebase),
            "lief_version": lief.__version__,
            "linked_library_count": len(b.libraries),
            "linked_libraries": [lib.name for lib in b.libraries],
            "pointer_resolution": "DYLD_CHAINED_FIXUPS: internal pointers via LIEF rebase relocations (address->target), external via chained bindings (address->import symbol). class.data masked with ~0x7 (low flag bits), then class_ro_t: name@+24, baseMethods@+32, baseProtocols@+40, ivars@+48. Relative method lists (entsize 0x8000000c): nameOffset is relative to the entry and points at a __objc_selrefs slot, which is dereferenced (rebase) to the selector string in __objc_methname; typeOffset is relative to entry+4 (__objc_methtype).",
            "diagnostics": diag,
            "counts": {
                "objc_classes_classlist": n_classes,
                "objc_classes_named": sum(1 for c in classes if c["name"]),
                "objc_methname_strings": len(strings_from_section(section("__objc_methname"))),
                "objc_classname_strings": len(strings_from_section(section("__objc_classname"))),
                "objc_protocols_protolist": len(protocols),
                "swift5_types_entries": len(swift_types),
                "swift5_types_named": sum(1 for t in swift_types if t["name"]),
            },
            "note": "Methods are per-class decoded selector names (relative or absolute method lists); the full selector vocabulary is objc.methname below. Superclass 'external_import' names are import symbols with _OBJC_CLASS_$_ prefix stripped in 'name'. Ivar 'type' strings are empty in this binary (Swift-generated ObjC ivars carry no type encoding; all point at one empty string in __objc_methtype) - 'offset' is the int32 stored at the ivar offset slot.",
        },
        "sections_of_interest": relevant,
        "all_sections": sections_info,
        "objc": {
            "classlist_section": {"address": hex(cl_sec.virtual_address), "size": cl_sec.size,
                                  "entry_size": 8, "count": n_classes} if cl_sec else None,
            "classes": classes,
            "methname": {
                "section": {"address": hex(section("__objc_methname").virtual_address),
                            "size": section("__objc_methname").size},
                "names": strings_from_section(section("__objc_methname")),
            },
            "classname": {"names": strings_from_section(section("__objc_classname"))},
            "protocols": protocols,
            "catlist_entry_count": (section("__objc_catlist").size // 8) if section("__objc_catlist") else 0,
        },
        "swift": {
            "types_section": {"address": hex(sw_sec.virtual_address), "size": sw_sec.size,
                              "entry_size": 4, "count": len(swift_types)} if sw_sec else None,
            "types": swift_types,
        },
    }
    (HERE / "stremio_symbols_map.json").write_text(
        json.dumps(symbols, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print("counts:", json.dumps(symbols["_meta"]["counts"]))
    print("diagnostics:", json.dumps(diag))
    print("wrote Info.plist.json, bundle_inventory.json, stremio_symbols_map.json")


if __name__ == "__main__":
    main()
