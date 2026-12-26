"""Check the pinned iDroid archives before and after the real +224 App build."""

import json
import re
import subprocess
import sys
import zipfile
from pathlib import Path

from ios_candidate import CANDIDATE, RECEIPT, digest

APP = Path("app")
EVIDENCE = Path("evidence")


def prepare(build_target):
    source = json.loads(RECEIPT.read_text())
    if digest(CANDIDATE.read_bytes()) != source["zip_sha256"]:
        raise ValueError("Core ZIP changed after verification")
    script = APP / "scripts/prepare_ios_core.sh"
    checks = script.read_text(encoding="utf-8")
    staged = {}
    with zipfile.ZipFile(CANDIDATE) as z:
        for target, sha in source["verified_inputs"].items():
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


REQUIRED = {"_frb_get_rust_content_hash", "_frb_init_frb_dart_api_dl", "_fq_desktop_media_open"}


def exported_symbols(binary):
    output = subprocess.check_output(["xcrun", "nm", "-arch", "arm64", "-gU", binary], text=True)
    entries = re.findall(r"(?m)^([0-9a-fA-F]+)[ \t]+\S[ \t]+(\S+)$", output)
    return {name: int(address, 16) for address, name in entries if name in REQUIRED}


def inspect_link_map(lines, archive, bundle, exports):
    """Associate each live ld symbol with its archive member and the matching nm output."""
    # Flutter copies Debug-iphonesimulator/Runner.app to iphonesimulator/Runner.app
    # (similarly for Release-iphoneos), preserving binary contents and addresses.
    sdk = bundle.parent.name
    mode = "Release" if sdk == "iphoneos" else "Debug"
    product = bundle.parent.parent / f"{mode}-{sdk}" / bundle.name
    headers = [line for line in lines if line.startswith(("# Path:", "# Arch:"))]
    paths = [Path(line.split(":", 1)[1].strip()) for line in headers if line.startswith("# Path:")]
    samples = [line.strip() for line in lines if archive.name in line][:2]
    info = {"headers": headers, "sample": samples, "owners": {}}
    arches = [line.split(":", 1)[1].strip() for line in headers if line.startswith("# Arch:")]
    if len(paths) != 1 or arches != ["arm64"]:
        return info
    output = paths[0].resolve()
    if output.parent not in (bundle.resolve(), product.resolve()) or output.name not in exports:
        return info
    info["binary"] = output.name
    section = ""
    members = {}
    archive = archive.resolve()
    for line in lines:
        if line.startswith("#"):
            # The column caption "# Address Size File Name" is part of # Symbols.
            if line.rstrip().endswith(":"):
                section = line.strip()
        elif section == "# Object files:" and archive.name in line:
            # Apple ld uses archive.a(member.o) or archive.a[index](member.o).
            match = re.fullmatch(r"\s*\[\s*(\d+)\]\s+(.+\.a)(?:\[\d+\])?\(.+\)\s*", line)
            if match and Path(match[2]).resolve() == archive:
                members[int(match[1])] = line.strip()
        elif section == "# Symbols:":
            match = re.fullmatch(r"\s*(0x[\da-fA-F]+)\s+0x[\da-fA-F]+\s+\[\s*(\d+)\]\s+(\S+)\s*", line)
            if not match:
                continue
            address, index, name = match.groups()
            if int(index) in members and exports[output.name].get(name) == int(address, 16):
                info["owners"][name] = members[int(index)]
    return info


def verify(target):
    source = json.loads(RECEIPT.read_text())
    archives = source["verified_inputs"]
    sdk = {"device": "iphoneos", "simulator": "iphonesimulator"}[target]
    # Check the exact inputs staged by Xcode, including both simulator slices.
    frameworks = APP / "ios/Frameworks"
    device = frameworks / "iphoneos/libfqapi_core.a"
    if digest(device.read_bytes()) != archives["ios-arm64"]:
        raise ValueError("Device archive changed")
    for arch in ("arm64", "x86_64"):
        thin = Path(f"thin-{arch}.a")
        subprocess.run(["xcrun", "lipo", frameworks / "iphonesimulator/libfqapi_core.a",
                        "-thin", arch, "-output", thin], check=True)
        if digest(thin.read_bytes()) != archives[f"ios-sim-{arch}"]:
            raise ValueError(f"Simulator slice {arch} changed")

    bundle = APP / "build/ios" / sdk / "Runner.app"
    binaries = [bundle / "Runner"]
    if (bundle / "Runner.debug.dylib").exists():
        binaries.append(bundle / "Runner.debug.dylib")
    exports = {binary.name: exported_symbols(binary) for binary in binaries}
    archive = frameworks / sdk / "libfqapi_core.a"
    maps = {
        path.name: inspect_link_map(path.read_text(errors="replace").splitlines(), archive, bundle, exports)
        for path in EVIDENCE.glob("*.map")
    }
    details = json.dumps({"symbols": exports, "maps": maps}, indent=2)
    print(details, flush=True)
    (EVIDENCE / f"{target}-diagnostics.json").write_text(details + "\n")
    linked = [info for info in maps.values() if info["owners"].keys() == REQUIRED]
    if len(linked) != 1:
        raise ValueError("Expected one arm64 App link map tying every required export to the verified archive")
    link = linked[0]
    result = {
        "sdk": sdk, "arch": "arm64", **source,
        "app_commit": subprocess.check_output(["git", "-C", APP, "rev-parse", "HEAD"], text=True).strip(),
        "core_link_example": next(iter(link["owners"].values())),
        "linked_binary": link["binary"], "symbol_owners": link["owners"],
        "exported": sorted(REQUIRED),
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
