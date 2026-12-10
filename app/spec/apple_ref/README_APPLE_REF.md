# Apple reference packs — index for the main (Rust) agent

## ⚠️ Read this first — versions actually fetched & the pure-Rust rule

| Item | Actual version fetched (verified on 2026-12-10) |
|---|---|
| **iOS SDK** | **iPhoneOS 27.2** (`CanonicalName: iphoneos27.2`, `Version: 27.2` in `sdk_headers/SDKSettings.json`) — the highest of the 49 `iPhoneOS*.sdk` folders in `xybp888/iOS-SDKs` `master` @ commit **`4a48e5409f8ea6ac422c44d91b86fa0f8ae010ff`** (committer date 2026-10-30). Only this one SDK folder was fetched (sparse/blobless). |
| **Swift runtime ABI** | `swiftlang/swift` **`main`** @ commit **`a1e7ab7c3ae281c0205836b9301f53201f4015b3`** (re-verified as current `main` via GitHub API before writing this index). |
| Stremio sample | `Stremio-2.1.4-29-plain.ipa` — bundle `com.stremio.pal`, version 2.1.4 (29), MinOS 15.0, built with Xcode 27.1 / `iphoneos27.1` SDK per its Info.plist (headers here are the newer 27.2; treat 27.2 as spec-latest). |
| Font | **Official Apple SF fonts** extracted from Apple DMGs: SF Pro (47 files), SF Arabic (2 files), SF Mono (12 files) — 61 total under `fonts/official/`, mapped in `fonts/fonts_manifest.json` (see §4). The previous temporary Inter font was removed. |

**Old SDKs are gone on purpose:** the earlier partial `theos/sdks`
(iPhoneOS 16.5) clone in `_src/` was deleted at the owner's request and is
**not** present anywhere under `apple_ref/`. Do not re-add older SDK folders;
if you need a refresh, re-fetch 27.2 (or a newer `iPhoneOS*.sdk` if upstream
adds one) with the commands in §6.

> **SPEC-ONLY REFERENCE — IMPLEMENT IN 100% PURE RUST.**
> Everything in this directory (Apple SDK headers/.tbd stubs, Swift ABI
> headers, symbols extracted from the Stremio binary) is *specification
> reference only*: it describes layouts, constants, names and signatures
> that the simulator must reproduce. **Do not link, FFI to, embed, or ship
> any C/C++/ObjC/Swift code or any Apple/system library** (no
> CoreGraphics/CoreText/QuartzCore/Foundation/UIKit/libswiftCore, no
> `extern "C"` calls into working-system frameworks). Every behavior —
> heap objects, metadata, ObjC dispatch, text layout, drawing into
> IOSurface-like buffers — must be reimplemented in pure Rust in the main
> codebase. Treat .tbd files as symbol-name lists only, never as link inputs.

## 1. Directory map

| Path | Contents |
|---|---|
| `sdk_headers/` | iPhoneOS 27.2 headers + .tbd for 7 frameworks (below), `SDKSettings.json`, `SDK_VERSION.json` (manifest with per-framework counts + .tbd SHA-256s), `ct_cg_constants.json` + its generator `extract_ct_cg_constants.py` |
| `swift_abi/` | Swift `main` ABI headers (upstream paths preserved) + `SWIFT_ABI_REF.md` (ARM64 offset tables — start there for layouts) |
| `stremio_bundle/` | `Info.plist.json`, `bundle_inventory.json`, `stremio_symbols_map.json`, generator `extract_stremio_bundle.py` |
| `fonts/official/` + `fonts/fonts_manifest.json` | Official Apple SF fonts (.otf/.ttf) extracted from the SF-Pro / SF-Arabic / SF-Mono DMGs, plus the CoreText/UIFont internal-name → file map (weights + SHA-256). Generator: `fonts/build_fonts_manifest.py` |
| `_src/copy_sdk_272.py` | The exact copy step used to build `sdk_headers/` from the sparse upstream checkout (see §6 to re-fetch) |

### `sdk_headers/` per framework (27.2)

Layout: `sdk_headers/<Framework>.framework/Headers/*.h` plus
`sdk_headers/<Framework>.framework/<Framework>.tbd`. Totals: **681 `.h`
(~6.1 MB) + 7 `.tbd` (~11.7 MB)**.

| Framework | `.h` | `.tbd` bytes | Notes |
|---|---:|---:|---|
| CoreGraphics | 38 | 296,653 | Full Headers/ |
| CoreText | 21 | 46,669 | Full Headers/ |
| QuartzCore | 30 | 52,616 | Full Headers/ |
| IOSurface | 4 | 27,635 | `IOSurface{Base,ObjC,Ref,Types}.h` |
| Foundation | 129 | 6,947,228 | Full Headers/ |
| UIKit | 457 | 2,974,246 | Full Headers/ |
| SwiftUI | 2 | 1,938,358 | Only `SwiftUI.h` + `SwiftUI_Metal.h` exist as C headers; real API is in `Modules/*.swiftinterface` upstream (not copied — task scope was .h/.tbd) |

Excluded everywhere (by design): `*.apinotes`, `Modules/**`
(modulemaps/swiftinterfaces) and every other framework/SDK version.

`ct_cg_constants.json` (generated, heuristic parser — verify in headers):
CoreGraphics {defines 8, enum types 28, enumerators 213, functions 552},
CoreText {41, 124, 985, 206}, IOSurface {8, 10, 47, 45}. Function
signatures are name+parameters with a heuristic return-type hint;
enumerator values are source text (`null` = implicit). Regenerate with
`python sdk_headers/extract_ct_cg_constants.py`.

## 2. `swift_abi/` — where the layouts are

Start with **`swift_abi/SWIFT_ABI_REF.md`** (all offsets computed for
ARM64, each row cited to header file:line). Cheat sheet:

- Pure-Swift heap object: `metadata@+0`, `InlineRefCounts@+8`, header 16 B;
  new object refcount word = `3`; immortal = `(1<<63)|(2<<33)|0xFFFFFFFF`.
- ObjC-backed objects: only the 8-byte metadata/isa word.
- Canonical metadata pointer P: heap-metadata prefix `layoutString@P-24`,
  `destroy@P-16`, `ValueWitnesses@P-8`, `Kind/ISA@P+0`.
- Class metadata: Superclass@+8, CacheData@+16/+24, Data@+32
  (bit 1 = is-Swift on Apple), Flags@+40, InstanceAddressPoint@+44,
  InstanceSize@+48, Description@+64, IVarDestroyer@+72.
- Context descriptors (`__swift5_types`): Flags@+0 (kind = low 5 bits),
  Parent@+4, Name@+8 — all relative int32.
- Existential (opaque): Buffer@+0 (24 B), Type@+24, witnesses@+32.

Naming caveats (documented in SWIFT_ABI_REF.md): there is no
`swift/ABI/Existential.h` upstream (`SILOptimizer/Utils/Existential.h`
is an optimizer utility; runtime layouts are in `ABI/Metadata.h` +
`Runtime/ExistentialContainer.h`), and `AST/ProtocolConformance.h` is
compiler AST — the runtime conformance descriptor is in `ABI/Metadata.h`.
Extra support headers fetched because the requested ones `#include` them:
shims `HeapObject.h`/`RefCount.h`/`SwiftStddef.h`/`System.h`,
`ABI/System.h`, `Runtime/Config.h`, `Runtime/Metadata.h`.

## 3. `stremio_bundle/` — sample-app ground truth

Source (read-only): `samples/Stremio-2.1.4-29-plain.ipa`
(342 files in `Stremio.app`, ~179 MB uncompressed).

- **`Info.plist.json`** — app plist as JSON: `com.stremio.pal`,
  2.1.4 (29), `MinimumOSVersion 15.0`, `UIRequiredDeviceCapabilities:
  [arm64]`, fonts `PlusJakartaSans-{Regular,Medium,Bold}.ttf`,
  `UIBackgroundModes: [audio]`, dark style, landscape orientations, etc.
- **`bundle_inventory.json`** — every entry under `Stremio.app/` with
  size/compressed size/category, plus embedded frameworks:
  `KSPlayer.framework` (41,471,336 B binary),
  `MobileVLCKit.framework` (33,376,488 B),
  `NodeMobile.framework` (44,624,608 B),
  `StremioServer.framework` (6,020,448 B); main executable `Stremio`
  (16,992,648 B), `Assets.car`, `server.js`, localizations, bundles.
- **`stremio_symbols_map.json`** — from the **main binary only**
  (framework binaries are inventoried, not symbol-dumped):
  - ObjC: `__objc_classlist` **467 classes, all named** (73 internal
    superclasses resolved by name, 394 external import superclasses);
    per class: superclass, instance size/start, ro flags, method names
    (3,542 total, 100% present in `__objc_methname`), ivars (1,963 with
    name/offset/size/alignment — 6 offsets unresolvable→null; ivar type
    strings are genuinely empty for Swift classes in this binary),
    protocol count; full `__objc_methname` vocabulary (**6,232**
    strings), `__objc_classname` strings (605), `__objc_protolist`
    protocols (127 named).
  - Swift: `__swift5_types` **1,043 entries, all named**
    (295 Class / 575 Struct / 173 Enum descriptors with addresses,
    kinds and flags) + section inventory for all objc/swift sections.
  - Parsing notes in `_meta`: DYLD_CHAINED_FIXUPS resolution (LIEF
    rebase + bindings), `class.data & ~7`, class_ro_t offsets
    (name@+24, methods@+32, protocols@+40, ivars@+48), relative method
    lists via `__objc_selrefs` slots.
  - Regenerate (needs `lief`): `python stremio_bundle/extract_stremio_bundle.py`

## 4. `fonts/` — official Apple SF fonts

Official Apple fonts extracted from the three DMGs published at
`https://developer.apple.com/fonts/`:

- `SF-Pro.dmg` (`https://devimages-cdn.apple.com/design/resources/download/SF-Pro.dmg`)
- `SF-Arabic.dmg` (`https://devimages-cdn.apple.com/design/resources/download/SF-Arabic.dmg`)
- `SF-Mono.dmg` (`https://devimages-cdn.apple.com/design/resources/download/SF-Mono.dmg`)

Extraction chain (pure-Python, `_src/apple_fonts_extract.py`): DMG/UDIF
(koly → mish chunks; zlib/LZFSE/raw) → HFS+ catalog B-tree
(SF-Arabic/SF-Mono) or GPT+APFS partition scan for a contiguous,
fully-validated XAR package (SF-Pro) → XAR → Payload (gzip) → cpio
(old-ASCII `070707`) → `.otf`/`.ttf` under `fonts/official/<DMG>/Library/Fonts/`.
The DMG/PKG/Payload temporaries were deleted after extraction; DMG and
PKG SHA-256s are recorded in `fonts/fonts_manifest.json` (`_meta.source_dmgs`)
and `_src/apple_fonts_provenance.json`. The previous temporary Inter
`default.ttf` was deleted — do not use it.

Contents (61 fonts, all validated with fontTools: `name`/`cmap`/`head`/
`maxp`/`OS/2` present, cmap non-empty):

| Package | Files | Formats |
|---|---:|---|
| SF Pro | 47 | 45 static `.otf` (CFF outlines: Display 18, Text 18, Rounded 9) + 2 variable `.ttf` (`SF-Pro.ttf`, `SF-Pro-Italic.ttf`; `glyf`+`fvar`) |
| SF Arabic | 2 | variable `.ttf` (`SF-Arabic.ttf`, `SF-Arabic-Rounded.ttf`; `glyf`+`fvar`) |
| SF Mono | 12 | static `.otf` (CFF; 6 weights × Regular/Italic) |

`fonts/fonts_manifest.json` maps iOS CoreText/UIFont internal names to
files (paths relative to `fonts/`), with `weight` (OS/2 usWeightClass)
and SHA-256 per entry, plus a full per-font index (PostScript/full
names, glyph counts, outline format, source DMG/Payload path):

| Requested name | Resolves to | How |
|---|---|---|
| `.SFUI-Regular` / `.SFUI-Medium` / `.SFUI-Semibold` / `.SFUI-Bold` | `SF-Pro-Text-{Regular,Medium,Semibold,Bold}.otf` | fallback (iOS SFUI = SF Pro Text optical size) |
| `.SFUIText` | `SF-Pro-Text-Regular.otf` | fallback |
| `.SFUIDisplay` | `SF-Pro-Display-Regular.otf` | fallback |
| `SFPro-Regular` | `SF-Pro.ttf` (variable, default instance) | exact PostScript name |
| `SFProArabic-Regular` | `SF-Arabic.ttf` (variable; PS name `SFArabic-Regular`) | fallback |
| `SFMono-Regular` | `SF-Mono-Regular.otf` | exact PostScript name |

> **Pure Rust only:** read and render these fonts with your own Rust
> font engine (parse `cmap`/`glyf` or `CFF ` outlines, `hmtx`, `GSUB`/`GPOS`
> as needed). Do not link CoreText, FreeType, fontconfig or any C/C++
> font library — the files here are data/specification reference only,
> exactly like the SDK headers in §1.

## 5. Suggested reading order for the Rust agent

1. `swift_abi/SWIFT_ABI_REF.md` — object/metadata memory layouts first.
2. `stremio_bundle/stremio_symbols_map.json` `_meta` + a few class
   entries — what real Stremio classes/ivars/methods look like.
3. `sdk_headers/ct_cg_constants.json` — CG/CT/IOSurface constants and
   signatures worth implementing first (CGContext creation/drawing,
   CTFont/CTLine/CTRun layout, IOSurfaceCreate/Lock/GetBaseAddress).
4. `sdk_headers/<FW>.framework/Headers/*.h` — authoritative text for
   anything the extractor summarized imperfectly.
5. `stremio_bundle/Info.plist.json` + `bundle_inventory.json` — bundle
   semantics your loader must accept.
6. `fonts/fonts_manifest.json` — resolve `.SFUI*`/`SFPro*`/`SFMono*`
   names to the official files in `fonts/official/` (pure-Rust rendering).

## 6. How these packs were fetched (reproduce / refresh)

SDK (one sparse fetch; blobless clone, no full-repo download, no
`ls-tree -l` blob-size walks):

```powershell
git clone --depth 1 --single-branch --branch master --filter=blob:none --no-checkout `
  https://github.com/xybp888/iOS-SDKs.git app/spec/apple_ref/_src/xybp-ios-sdks
# in clone: git sparse-checkout init --no-cone
# patterns: /iPhoneOS27.2.sdk/SDKSettings.json and, per framework F in
#   CoreGraphics CoreText QuartzCore IOSurface Foundation UIKit SwiftUI:
#   /iPhoneOS27.2.sdk/System/Library/Frameworks/F.framework/Headers/**
#   /iPhoneOS27.2.sdk/System/Library/Frameworks/F.framework/F.tbd
git checkout -f HEAD
python app/spec/apple_ref/_src/copy_sdk_272.py   # -> sdk_headers/ + SDK_VERSION.json
python app/spec/apple_ref/sdk_headers/extract_ct_cg_constants.py
```

Commit recorded: `4a48e5409f8ea6ac422c44d91b86fa0f8ae010ff`. The sparse
clone itself is intentionally **not** kept under `apple_ref/` (clean
packs, no duplicate SDKs); delete/recreate via `_src/` as above.

Swift: raw files from
`https://raw.githubusercontent.com/swiftlang/swift/main/<upstream-path>`
for every path listed in the §2 table of `SWIFT_ABI_REF.md`, at commit
`a1e7ab7c3ae281c0205836b9301f53201f4015b3`.

Stremio: `python stremio_bundle/extract_stremio_bundle.py` (see §3).

Fonts: download the three DMGs from §4 into `fonts/_tmp_raw/`, then
`python _src/apple_fonts_extract.py` (→ `fonts/official/` +
`_src/apple_fonts_provenance.json`; needs the `lzfse` Python module for
SF-Pro's LZFSE chunks) and `python fonts/build_fonts_manifest.py`
(→ `fonts/fonts_manifest.json`, needs `fontTools`). Delete `_tmp_raw/`
(DMG/PKG/Payload temporaries) afterwards, as done for this transition.

## 7. Validation performed

- SDK: highest-folder selection recomputed from GitHub API root listing
  (49 folders → max `iPhoneOS27.2.sdk`); clone HEAD == API master SHA;
  copied `.h` name lists and `.tbd` SHA-256s re-verified against
  `SDK_VERSION.json` after copying; old theos clone deletion confirmed
  with `Test-Path == False`.
- Swift: `main` SHA via API == tree SHA at fetch time.
- Constants: spot-checked `CGBlendMode`, `IOSurfaceLockOptions`,
  `CTFontCreateWithName`, `IOSurfaceCreate` against headers; zero
  parameters polluted by `API_AVAILABLE`.
- Stremio: 467/467 classes named, 3,542/3,542 method names present in
  `__objc_methname`, 1,963/1,963 ivar names present, 1,043/1,043 Swift
  types named; Info.plist round-trips via `plistlib`.
- Fonts: all 61 extracted .otf/.ttf load in fontTools with valid
  `name`/`cmap`/`head`/`maxp`/`OS/2` (0 errors in the manifest);
  DMG sizes match Apple's Content-Length, XAR TOCs decompress, Payload
  gzip streams complete, cpio entries parse to the right byte counts;
  Inter `default.ttf` and all DMG/PKG temporaries confirmed deleted
  (`Test-Path == False`).

*All files above live strictly under `app/spec/apple_ref/`. Nothing
outside that directory was modified.*
