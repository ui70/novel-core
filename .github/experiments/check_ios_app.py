"""Check the pinned iDroid archives before and after the real +224 App build."""

import hashlib
import json
import subprocess
import sys
import zipfile
from pathlib import Path

APP = Path("app")
EVIDENCE = Path("evidence")
ZIP_SHA = "c5a17a949b3953e890eb7fcfac1067b78a934911ee7a06adfae3b3d6b4595125"
ARCHIVES = {
    "ios-arm64": "016f5f5b2d83795bfce414668abffcbd0b810191388bec5031f35892d4fc5d28",
    "ios-sim-arm64": "8fb9afe34966d62c6e45820f1b5c078bd9b61e9b086332e1ae467ceaf3c626fb",
    "ios-sim-x86_64": "4d589858fc054e2e587ba76533c7e6ce38eefcd0940c95aee5691194670fea3b",
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def prepare():
    archive = Path("candidate.zip")
    if digest(archive.read_bytes()) != ZIP_SHA:
        raise ValueError("Expected the original artifact from run 51965960335")
    script = APP / "scripts/prepare_ios_core.sh"
    checks = script.read_text(encoding="utf-8")
    staged = {}
    with zipfile.ZipFile(archive) as z:
        for target, sha in ARCHIVES.items():
            path = APP / "prebuilt/core" / f"fqapi_core-1.0.208+224-{target}.a"
            original = digest(path.read_bytes())
            pin = f"{original}  {path.name}"
            data = z.read(f"source/dist/{target}/{path.name}")
            if checks.splitlines().count(pin) != 1 or digest(data) != sha:
                raise ValueError(f"Unexpected release or iDroid archive for {target}")
            checks = checks.replace(pin, f"{sha}  {path.name}")
            staged[path] = data
            print(f"{target}: release {original} -> iDroid {sha}")

    # Xcode invokes this same checksum gate again during the build.
    for path, data in staged.items():
        path.write_bytes(data)
    script.write_text(checks, encoding="utf-8")
    EVIDENCE.mkdir(exist_ok=True)
    with (APP / "ios/Flutter/Core.xcconfig").open("a", encoding="utf-8") as config:
        config.write("\nLD_GENERATE_MAP_FILE = YES\n")
        config.write("LD_MAP_FILE_PATH = $(SRCROOT)/../../evidence/$(PLATFORM_NAME)-$(CURRENT_ARCH).map\n")


def verify(target):
    sdk = {"device": "iphoneos", "simulator": "iphonesimulator"}[target]
    # Check the exact inputs staged by Xcode, including both simulator slices.
    frameworks = APP / "ios/Frameworks"
    device = frameworks / "iphoneos/libfqapi_core.a"
    if digest(device.read_bytes()) != ARCHIVES["ios-arm64"]:
        raise ValueError("Device archive changed")
    for arch in ("arm64", "x86_64"):
        thin = Path(f"thin-{arch}.a")
        subprocess.run(["xcrun", "lipo", frameworks / "iphonesimulator/libfqapi_core.a",
                        "-thin", arch, "-output", thin], check=True)
        if digest(thin.read_bytes()) != ARCHIVES[f"ios-sim-{arch}"]:
            raise ValueError(f"Simulator slice {arch} changed")

    link_map = (EVIDENCE / f"{sdk}-arm64.map").read_text(errors="replace")
    linked = [line.strip() for line in link_map.splitlines()
              if f"/{sdk}/libfqapi_core.a" in line]
    if not linked:
        raise ValueError("No iDroid core objects in the App link map")

    bundle = APP / "build/ios" / sdk / "Runner.app"
    binaries = [bundle / "Runner"]
    if (bundle / "Runner.debug.dylib").exists():
        binaries.append(bundle / "Runner.debug.dylib")
    required = {"_frb_get_rust_content_hash", "_frb_init_frb_dart_api_dl", "_fq_desktop_media_open"}
    output = subprocess.check_output(["xcrun", "nm", "-arch", "arm64", "-gU", *binaries], text=True)
    missing = required.difference(output.split())
    if missing:
        raise ValueError(f"Missing core symbols: {missing}")
    result = {
        "sdk": sdk, "arch": "arm64", "source_artifact": 17919527682,
        "app_commit": subprocess.check_output(["git", "-C", APP, "rev-parse", "HEAD"], text=True).strip(),
        "verified_inputs": ARCHIVES, "core_link_example": linked[0],
        "exported": sorted(required),
        "binary_sha256": {binary.name: digest(binary.read_bytes()) for binary in binaries},
    }
    summary = json.dumps(result, indent=2)
    print(summary)
    (EVIDENCE / f"{target}-link.json").write_text(summary + "\n")


if __name__ == "__main__":
    if sys.argv[1] == "prepare":
        prepare()
    else:
        verify(sys.argv[1])
