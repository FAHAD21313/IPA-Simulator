#!/usr/bin/env python3
"""Extract key #defines, enums and C function signatures for CoreGraphics,
CoreText and IOSurface from the headers in this directory -> ct_cg_constants.json.

Heuristic, stdlib-only parser (comments stripped, line numbers preserved):
 - defines:  ^#define NAME value   (include guards skipped, line continuations joined)
 - enums:    typedef enum / CF_ENUM / NS_ENUM / CF_OPTIONS / NS_OPTIONS { ... } Name;
             enumerator values are kept as text (implicit enumerators get null)
 - functions: declarations whose name starts with CG/CT/IOSurface and that end
             with `);` at top level; return type is the token run before the name.
This is a reference index for a Rust reimplementation, not a C parser: check
the original header for exact annotations (API_AVAILABLE, CF_EXTERN_C_BEGIN...).
Run: python extract_ct_cg_constants.py
"""
import json
import pathlib
import re

HERE = pathlib.Path(__file__).resolve().parent
FRAMEWORKS = ["CoreGraphics", "CoreText", "IOSurface"]
FN_PREFIXES = ("CG", "CT", "IOSurface")


def strip_comments(text):
    out = []
    i, n = 0, len(text)
    while i < n:
        if text.startswith("/*", i):
            j = text.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append("".join("\n" if c == "\n" else " " for c in text[i:j]))
            i = j
        elif text.startswith("//", i):
            j = text.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
        else:
            out.append(text[i])
            i += 1
    return "".join(out)


def line_of(text, pos):
    return text.count("\n", 0, pos) + 1


def parse_defines(raw_lines, fname):
    defines = []
    i = 0
    while i < len(raw_lines):
        line = raw_lines[i]
        m = re.match(r"\s*#define\s+([A-Za-z_][A-Za-z0-9_]*)(\()?(\s+.*)?$", line)
        if m:
            name, paren, rest = m.group(1), m.group(2), (m.group(3) or "").strip()
            # skip include guards: #define FOO_H / FOO_H_ with no value
            is_guard = (not paren and not rest and
                        (name.endswith(("_H", "_H_")) or
                         name.upper().replace("-", "_") in
                         {pathlib.Path(fname).stem.upper(), pathlib.Path(fname).stem.upper() + "_H"}))
            if not is_guard:
                start_line = i + 1
                value = rest
                while value.rstrip().endswith("\\") and i + 1 < len(raw_lines):
                    value = value.rstrip()[:-1] + " " + raw_lines[i + 1].strip()
                    i += 1
                defines.append({
                    "name": name,
                    "function_like_macro": paren == "(",
                    "value": " ".join(value.split())[:300] if value else "",
                    "file": fname, "line": start_line,
                })
        i += 1
    return defines


def matching_brace(text, open_pos):
    depth = 0
    for i in range(open_pos, len(text)):
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
            if depth == 0:
                return i
    return -1


def split_top_level(s, sep=","):
    parts, depth, cur = [], 0, []
    for ch in s:
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        if ch == sep and depth == 0:
            parts.append("".join(cur))
            cur = []
        else:
            cur.append(ch)
    if cur:
        parts.append("".join(cur))
    return parts


PRIMITIVE_TYPES = {
    "uint8_t", "uint16_t", "uint32_t", "uint64_t", "int8_t", "int16_t",
    "int32_t", "int64_t", "NSInteger", "NSUInteger", "CGFloat", "CFIndex",
    "size_t", "int", "unsigned", "long",
}


def _enum_name_from_tokens(text):
    text = re.sub(r"\([^)]*\)", " ", text)  # drop attribute argument lists
    for tok in re.findall(r"[A-Za-z_][A-Za-z0-9_]*", text):
        if tok in PRIMITIVE_TYPES or tok in ("enum", "typedef", "struct"):
            continue
        if tok.isupper() and "_" in tok:  # annotation macros e.g. IOSFC_SWIFT_SENDABLE
            continue
        if tok[0].isupper():
            return tok
    return None


def parse_enums(clean, fname):
    enums = []
    pat = re.compile(
        r"(?:typedef\s+)?(?P<macro>(?:CF_ENUM|NS_ENUM|CF_OPTIONS|NS_OPTIONS)\s*\((?P<args>[^)]*)\))"
        r"|(?:typedef\s+)?enum\b(?P<mid>[^{};]*?)(?=\{)")
    for m in pat.finditer(clean):
        open_pos = clean.find("{", m.end())
        if open_pos < 0 or open_pos - m.end() > 300:
            continue
        close_pos = matching_brace(clean, open_pos)
        if close_pos < 0:
            continue
        body = clean[open_pos + 1:close_pos]
        after = clean[close_pos + 1:close_pos + 240]
        if m.group("macro"):
            ename = _enum_name_from_tokens(m.group("args"))
        else:
            ename = _enum_name_from_tokens(m.group("mid") or "")
        if not ename:
            ename = _enum_name_from_tokens(re.split(r"[;\n]", after, maxsplit=1)[0])
        enumerators = []
        for chunk in split_top_level(body):
            chunk = " ".join(chunk.split())
            if not chunk:
                continue
            em = re.match(r"([A-Za-z_][A-Za-z0-9_]*)\s*(?:=\s*(.+))?$", chunk)
            if em:
                enumerators.append({
                    "name": em.group(1),
                    "value": em.group(2).strip() if em.group(2) else None,
                })
        if enumerators:
            enums.append({
                "name": ename,
                "file": fname,
                "line": line_of(clean, m.start()),
                "enumerators": enumerators,
            })
    return enums


def parse_functions(clean, fname):
    fns = []
    pat = re.compile(r"\b((?:CG|CT|IOSurface)[A-Za-z0-9]*)\s*\(")
    for m in pat.finditer(clean):
        name = m.group(1)
        if "_" in name:  # excludes CT_AVAILABLE and similar annotation macros
            continue
        start = m.start(1)
        if start > 0 and clean[start - 1] in ".>":
            continue  # member call/access, not a declaration
        open_pos = clean.find("(", start)
        # balanced-paren scan for the parameter list
        depth, i, close_pos = 0, open_pos, -1
        while i < len(clean) and i < open_pos + 4000:
            if clean[i] == "(":
                depth += 1
            elif clean[i] == ")":
                depth -= 1
                if depth == 0:
                    close_pos = i
                    break
            i += 1
        if close_pos < 0:
            continue
        semi = clean.find(";", close_pos)
        if semi < 0 or semi - close_pos > 600:
            continue
        between = clean[close_pos + 1:semi]
        if "{" in between or "}" in between:
            continue  # a call/definition, not a declaration ending at ';'
        before = clean[max(0, start - 600):start]
        seg_start = max(before.rfind(";"), before.rfind("}"), before.rfind("{"))
        segment = " ".join(before[seg_start + 1:].split())
        if "typedef" in segment or "=" in segment or "return" in segment:
            continue  # function-pointer typedefs / initializers / calls in bodies
        ret_tokens = [t for t in segment.split()
                      if not t.startswith("#")
                      and t not in ("CG_EXPORT", "CG_EXTERN", "CF_EXTERN_C", "CF_EXTERN_C_BEGIN",
                                    "CT_EXPORT", "IOS_EXPORT", "extern", "CG_INLINE", "CG_PURE")]
        ret = " ".join(ret_tokens[-3:]) if ret_tokens else None
        params = " ".join(clean[open_pos + 1:close_pos].split())
        fns.append({
            "name": name,
            "return_type_hint": ret,
            "parameters": params,
            "signature": f"{name}({params})",
            "file": fname,
            "line": line_of(clean, start),
        })
    seen, uniq = set(), []
    for f in fns:
        k = (f["name"], f["file"], f["line"])
        if k not in seen:
            seen.add(k)
            uniq.append(f)
    return uniq


def main():
    result = {
        "_meta": {
            "generated_by": "sdk_headers/extract_ct_cg_constants.py",
            "source_sdk": "iPhoneOS27.2.sdk (xybp888/iOS-SDKs master 4a48e5409f8ea6ac422c44d91b86fa0f8ae010ff), see SDK_VERSION.json",
            "parsing_notes": "Heuristic stdlib parser: comments stripped with line numbers preserved; #define values kept as text (line continuations joined, truncated at 300 chars); enum enumerator values kept as text or null if implicit; function return_type_hint is a heuristic token run before the function name (attributes like API_AVAILABLE are dropped). Verify exact declarations in the .h files.",
            "counts": {},
        },
        "frameworks": {},
    }
    for fw in FRAMEWORKS:
        fw_dir = HERE / f"{fw}.framework" / "Headers"
        defines, enums, fns = [], [], []
        for hf in sorted(fw_dir.glob("*.h")):
            raw = hf.read_text(encoding="utf-8", errors="replace")
            clean = strip_comments(raw)
            defines += parse_defines(raw.splitlines(), hf.name)
            enums += parse_enums(clean, hf.name)
            fns += parse_functions(clean, hf.name)
        defines.sort(key=lambda d: (d["name"], d["file"], d["line"] or 0))
        result["frameworks"][fw] = {
            "defines": defines, "enums": enums, "functions": fns,
        }
        result["_meta"]["counts"][fw] = {
            "defines": len(defines),
            "enum_types": len(enums),
            "enumerators": sum(len(e["enumerators"]) for e in enums),
            "functions": len(fns),
        }
        print(fw, result["_meta"]["counts"][fw])
    out = HERE / "ct_cg_constants.json"
    out.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote", out)


if __name__ == "__main__":
    main()
