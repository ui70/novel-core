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


def prepare(build_target):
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
    config = APP / "ios/Flutter/Core.xcconfig"
    map_path = "$(SRCROOT)/../../evidence/$(PLATFORM_NAME)-$(CURRENT_ARCH).map"
    if build_target == "simulator":
        # A Debug build may also link a launcher stub. Ask for the map on the
        # same linker command that force-loads the core, keeping the debug dylib.
        flags = config.read_text(encoding="utf-8")
        load_core = "-force_load $(FQAPI_CORE_LIBRARY)"
        if flags.count(load_core) != 1:
            raise ValueError("Expected a single App core linker input")
        config.write_text(flags.replace(load_core, f"{load_core} -Wl,-map,{map_path}"), encoding="utf-8")
    else:
        with config.open("a", encoding="utf-8") as output:
            output.write(f"\nLD_GENERATE_MAP_FILE = YES\nLD_MAP_FILE_PATH = {map_path}\n")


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

    bundle = APP / "build/ios" / sdk / "Runner.app"
    binaries = [bundle / "Runner"]
    if (bundle / "Runner.debug.dylib").exists():
        binaries.append(bundle / "Runner.debug.dylib")
    required = {"_frb_get_rust_content_hash", "_frb_init_frb_dart_api_dl", "_fq_desktop_media_open"}
    exports = {}
    for binary in binaries:
        output = subprocess.check_output(["xcrun", "nm", "-arch", "arm64", "-gU", binary], text=True)
        exports[binary.name] = sorted(required.intersection(output.split()))

    maps = {}
    linked = []
    for path in EVIDENCE.glob("*.map"):
        lines = path.read_text(errors="replace").splitlines()
        headers = [line for line in lines if line.startswith(("# Path:", "# Arch:"))]
        objects = [line.strip() for line in lines if "libfqapi_core.a" in line]
        maps[path.name] = {"headers": headers, "sample": objects[:2]}
        if "# Arch: arm64" in headers:
            linked.extend(line for line in objects if f"/{sdk}/libfqapi_core.a" in line)
    details = json.dumps({"symbols": exports, "maps": maps}, indent=2)
    print(details, flush=True)
    (EVIDENCE / f"{target}-diagnostics.json").write_text(details + "\n")
    if not linked:
        raise ValueError("No iDroid core objects in the arm64 App link map")
    if not any(set(symbols) == required for symbols in exports.values()):
        raise ValueError("No App binary exports all of the required core symbols")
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
        prepare(sys.argv[2])
    else:
        verify(sys.argv[1])
