#!/usr/bin/env python3
"""Copy .h/.tbd for the 7 requested frameworks from the sparse xybp888
iPhoneOS27.2 checkout (_src/xybp-ios-sdks) into sdk_headers/, preserving
<Framework>.framework/{Headers/*.h,<Framework>.tbd} layout.
Also writes sdk_headers/SDK_VERSION.json. Run from repo root after the
sparse checkout described in README_APPLE_REF.md.
"""
import collections
import hashlib
import json
import pathlib
import shutil

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent
SRC_SDK = HERE / "xybp-ios-sdks" / "iPhoneOS27.2.sdk"
DST = ROOT / "sdk_headers"
FRAMEWORKS = ["CoreGraphics", "CoreText", "QuartzCore", "IOSurface",
              "Foundation", "UIKit", "SwiftUI"]
COMMIT = "4a48e5409f8ea6ac422c44d91b86fa0f8ae010ff"


def sha256(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def main():
    settings = json.loads((SRC_SDK / "SDKSettings.json").read_text(encoding="utf-8"))
    info = {
        "sdk_folder": "iPhoneOS27.2.sdk",
        "source_repo": "https://github.com/xybp888/iOS-SDKs",
        "source_branch": "master",
        "source_commit": COMMIT,
        "sdk_settings": settings,
        "selection_rule": "Highest iPhoneOS*.sdk folder in xybp888/iOS-SDKs master (49 SDK folders checked via GitHub API); fetched sparse/blobless, only the 7 frameworks below. Older SDKs (theos/sdks iPhoneOS16.5 etc.) were deleted, not kept.",
        "frameworks": {},
    }
    src_fw_root = SRC_SDK / "System" / "Library" / "Frameworks"
    for fw in FRAMEWORKS:
        src = src_fw_root / f"{fw}.framework"
        dst_fw = DST / f"{fw}.framework"
        headers = sorted((src / "Headers").glob("*.h"))
        dst_headers = dst_fw / "Headers"
        dst_headers.mkdir(parents=True, exist_ok=True)
        for h in headers:
            shutil.copy2(h, dst_headers / h.name)
        tbd_src = src / f"{fw}.tbd"
        tbd_info = None
        if tbd_src.exists():
            shutil.copy2(tbd_src, dst_fw / tbd_src.name)
            tbd_info = {"file": tbd_src.name, "bytes": tbd_src.stat().st_size,
                        "sha256": sha256(tbd_src)}
        info["frameworks"][fw] = {
            "header_count": len(headers),
            "header_bytes": sum(h.stat().st_size for h in headers),
            "headers": [h.name for h in headers],
            "tbd": tbd_info,
            "excluded": "Headers/*.apinotes and Modules/** (swiftinterface/modulemaps) not copied: task scope is .h/.tbd only. SwiftUI API surface lives mainly in Modules/SwiftUI.swiftmodule/*.swiftinterface upstream.",
        }
        print(fw, len(headers), "headers,", tbd_info)
    shutil.copy2(SRC_SDK / "SDKSettings.json", DST / "SDKSettings.json")
    (DST / "SDK_VERSION.json").write_text(
        json.dumps(info, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print("wrote sdk_headers/SDK_VERSION.json")


if __name__ == "__main__":
    main()
