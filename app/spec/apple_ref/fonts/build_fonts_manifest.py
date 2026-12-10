#!/usr/bin/env python3
"""Build fonts/fonts_manifest.json from fonts/official/**.

Validates every .otf/.ttf with fontTools (name table, cmap, head/maxp,
OS/2 weight, glyf vs CFF outlines) and maps the CoreText/UIFont internal
names requested by iOS onto the extracted Apple files:
exact PostScript-name match first, otherwise the documented fallbacks
(.SFUI* are the iOS UI names for the SF Pro *Text* optical size;
SFProArabic-Regular is the iOS name for the desktop file whose
PostScript name is SFArabic-Regular).

Paths in the manifest are relative to app/spec/apple_ref/fonts/.
Provenance (DMG sha256, pkg/Payload paths) comes from
_src/apple_fonts_provenance.json written by _src/apple_fonts_extract.py.
"""
import hashlib
import json
import pathlib

from fontTools.ttLib import TTFont

HERE = pathlib.Path(__file__).resolve().parent
OFFICIAL = HERE / "official"
PROVENANCE = HERE.parent / "_src" / "apple_fonts_provenance.json"

# iOS internal name -> extracted file (used only when no exact PostScript match)
FALLBACKS = {
    ".SFUI-Regular": "official/SF-Pro/Library/Fonts/SF-Pro-Text-Regular.otf",
    ".SFUI-Medium": "official/SF-Pro/Library/Fonts/SF-Pro-Text-Medium.otf",
    ".SFUI-Semibold": "official/SF-Pro/Library/Fonts/SF-Pro-Text-Semibold.otf",
    ".SFUI-Bold": "official/SF-Pro/Library/Fonts/SF-Pro-Text-Bold.otf",
    ".SFUIText": "official/SF-Pro/Library/Fonts/SF-Pro-Text-Regular.otf",
    ".SFUIDisplay": "official/SF-Pro/Library/Fonts/SF-Pro-Display-Regular.otf",
    "SFPro-Regular": "official/SF-Pro/Library/Fonts/SF-Pro.ttf",
    "SFProArabic-Regular": "official/SF-Arabic/Library/Fonts/SF-Arabic.ttf",
    "SFMono-Regular": "official/SF-Mono/Library/Fonts/SF-Mono-Regular.otf",
}
REQUESTED = list(FALLBACKS.keys())


def sha256_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def name_str(name_table, nid):
    for platform, encoding, lang in ((3, 1, 0x409), (0, 3, 1), (1, 0, 0)):
        rec = name_table.getName(nid, platform, encoding, lang)
        if rec:
            return str(rec)
    return None


def inspect_font(path):
    font = TTFont(path, fontNumber=0, lazy=False)
    try:
        name = font["name"]
        cmap = font.getBestCmap()
        tables = sorted(t for t in font.keys() if t not in ("GlyphOrder",))
        outline = "glyf" if "glyf" in font else ("CFF2" if "CFF2" in font else ("CFF " if "CFF " in font else "none"))
        return {
            "family": name_str(name, 16) or name_str(name, 1),
            "subfamily": name_str(name, 17) or name_str(name, 2),
            "full_name": name_str(name, 4),
            "postscript_name": name_str(name, 6),
            "weight": font["OS/2"].usWeightClass,
            "italic": bool(font["OS/2"].fsSelection & 0x01),
            "units_per_em": font["head"].unitsPerEm,
            "num_glyphs": font["maxp"].numGlyphs,
            "cmap_codepoints": len(cmap) if cmap else 0,
            "outline_format": outline,
            "is_variable": "fvar" in font,
            "tables": tables,
        }
    finally:
        font.close()


def main():
    provenance = json.loads(PROVENANCE.read_text(encoding="utf-8")) if PROVENANCE.exists() else {"dmgs": []}
    source_by_output = {}
    dmg_records = []
    for rec in provenance.get("dmgs", []):
        dmg_records.append({
            "file": rec["file"], "bytes": rec["bytes"], "sha256": rec["sha256"],
            "extraction_method": rec.get("extraction_method"),
            "font_count": rec.get("font_count"),
        })
        for pkg in rec.get("pkgs", []):
            for payload in pkg.get("payloads", []):
                for f in payload.get("fonts", []):
                    source_by_output[f["output_relpath"].replace("\\", "/")] = {
                        "dmg": rec["file"], "pkg": pkg.get("pkg_path_in_dmg"),
                        "payload_kind": payload.get("kind"),
                        "payload_path": f.get("payload_path"),
                    }
    fonts = []
    errors = []
    by_ps = {}
    for path in sorted(OFFICIAL.rglob("*")):
        if path.suffix.lower() not in (".otf", ".ttf"):
            continue
        rel = path.relative_to(HERE).as_posix()
        try:
            info = inspect_font(path)
        except Exception as e:  # keep going, report at end
            errors.append({"file": rel, "error": repr(e)})
            continue
        if not info["postscript_name"] or not info["cmap_codepoints"] or "name" not in info["tables"] or "cmap" not in info["tables"]:
            errors.append({"file": rel, "error": f"validation failed: {info}"})
        entry = {
            "file": rel,
            "bytes": path.stat().st_size,
            "sha256": sha256_file(path),
            **info,
            "source": source_by_output.get(rel),
        }
        fonts.append(entry)
        if info["postscript_name"]:
            by_ps[info["postscript_name"]] = entry
    requested = {}
    for req in REQUESTED:
        if req in by_ps:
            entry, resolution = by_ps[req], "exact_postscript_name"
        else:
            rel = FALLBACKS[req]
            entry = next((f for f in fonts if f["file"] == rel), None)
            resolution = (f"fallback: no extracted PostScript name equals '{req}'; "
                          f"iOS internal name maps to this official file (see _meta)")
            assert entry, f"fallback file missing: {rel}"
        requested[req] = {
            "file": entry["file"],
            "weight": entry["weight"],
            "sha256": entry["sha256"],
            "postscript_name": entry["postscript_name"],
            "family": entry["family"],
            "full_name": entry["full_name"],
            "resolution": resolution,
        }
    manifest = {
        "_meta": {
            "generated_by": "fonts/build_fonts_manifest.py",
            "paths_relative_to": "app/spec/apple_ref/fonts/",
            "source_dmgs": dmg_records,
            "extraction": "_src/apple_fonts_extract.py (DMG/UDIF -> HFS+ catalog or APFS scan -> XAR -> Payload gzip -> cpio -> .otf/.ttf)",
            "validation": "Every file loaded with fontTools TTFont; name/cmap/head/maxp/OS-2 present, cmap non-empty. Failures (if any) in 'errors'.",
            "requested_name_resolution": "Exact PostScript-name match wins (SFPro-Regular -> SF-Pro.ttf variable font default instance; SFMono-Regular -> SF-Mono-Regular.otf). .SFUI* names have no desktop PostScript equivalent: they are iOS's names for the SF Pro Text optical size, mapped to SF-Pro-Text-*. SFProArabic-Regular maps to SF-Arabic.ttf whose PostScript name is SFArabic-Regular.",
            "pure_rust_note": "Reference only: parse/render these fonts with a pure-Rust font engine in the simulator; do not link CoreText/FreeType or any C/C++ library.",
            "counts": {
                "total_fonts": len(fonts),
                "by_dmg": {d["file"]: d["font_count"] for d in dmg_records},
                "otf": sum(1 for f in fonts if f["file"].lower().endswith(".otf")),
                "ttf": sum(1 for f in fonts if f["file"].lower().endswith(".ttf")),
                "errors": len(errors),
            },
        },
        "requested_names": requested,
        "fonts": fonts,
        "errors": errors,
    }
    out = HERE / "fonts_manifest.json"
    out.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"wrote {out}: {len(fonts)} fonts, {len(errors)} errors")
    for req, v in requested.items():
        print(f" {req} -> {v['file']} [{v['resolution'][:40]}...]")
    if errors:
        raise SystemExit(f"font validation errors: {errors}")


if __name__ == "__main__":
    main()
