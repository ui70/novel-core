#!/usr/bin/env python3
"""Check every iDroid archive member and public definition against a reviewed release."""

from collections import Counter
import argparse
import hashlib
import json
from pathlib import Path
import struct

import build_core


BASELINE = Path(__file__).with_name("ios-abi.json")
# Mach-O CPU type and LC_BUILD_VERSION platform (iOS or iOS Simulator).
TARGETS = {
    "ios-arm64": (0x0100000C, 2),
    "ios-sim-arm64": (0x0100000C, 7),
    "ios-sim-x86_64": (0x01000007, 7),
}


def members(blob):
    if blob[:8] != b"!<arch>\n":
        raise ValueError("Expected a static archive")
    pos = 8
    while pos < len(blob):
        header = blob[pos:pos + 60]
        if header[58:] != b"\x60\n":
            raise ValueError("Invalid ar member header")
        size = int(header[48:58])
        obj = blob[pos + 60:pos + 60 + size]
        pos += 60 + size + size % 2
        if size <= 0 or pos > len(blob):
            raise ValueError("Truncated ar member")
        name = header[:16].rstrip()
        if name.startswith(b"#1/"):
            length = int(name[3:])
            if not 0 < length < size:
                raise ValueError("Invalid extended ar name")
            name, obj = obj[:length].rstrip(b"\0"), obj[length:]
        if name not in (b"__.SYMDEF", b"__.SYMDEF SORTED", b"__.SYMDEF_64", b"__.SYMDEF_64 SORTED"):
            yield name.decode(), obj


def definitions(obj, offset):
    start, count, strings, size = struct.unpack_from("<4I", obj, offset + 8)
    if start + 16 * count > len(obj) or strings + size > len(obj):
        raise ValueError("Truncated Mach-O symbol or string table")
    table = obj[strings:strings + size]
    for i in range(count):
        index, flags, _, _, value = struct.unpack_from("<IBBHQ", obj, start + 16 * i)
        # Exclude debug, private external, local and undefined entries. Keep weak and common.
        if flags & 0xF0 or not flags & 1 or (flags & 0x0E == 0 and not value):
            continue
        yield table[index:table.index(b"\0", index)].decode()


def inspect(blob, target):
    cpu, platform = TARGETS[target]
    symbols = set()
    unversioned = []
    tagged = False
    for name, obj in members(blob):
        magic, arch, _, kind, count, size = struct.unpack_from("<6I", obj)
        if (magic, arch, kind) != (0xFEEDFACF, cpu, 1):
            raise ValueError(f"{target}({name}): wrong Mach-O architecture or file type")
        platforms = []
        offset = 32
        for _ in range(count):
            cmd, length = struct.unpack_from("<II", obj, offset)
            if length < 8 or offset + length > min(32 + size, len(obj)):
                raise ValueError(f"{target}({name}): invalid load command")
            if cmd == 0x32 and length >= 24:  # LC_BUILD_VERSION
                platforms.append(struct.unpack_from("<I", obj, offset + 8)[0])
            elif cmd == 0x25 and length == 16:  # LC_VERSION_MIN_IPHONEOS predates arm64 simulators.
                platforms.append(7 if arch == 0x01000007 else 2)
            elif cmd == 2 and length == 24:  # LC_SYMTAB
                symbols.update(definitions(obj, offset))
            elif cmd in (2, 0x32, 0x25, 0x24, 0x2F, 0x30):
                raise ValueError(f"{target}({name}): malformed or non-iOS load command")
            offset += length
        if offset != 32 + size:
            raise ValueError(f"{target}({name}): inconsistent load commands")
        if not platforms:
            unversioned.append((name, hashlib.sha256(obj).hexdigest()))
        elif platforms != [platform]:
            raise ValueError(f"{target}({name}): unexpected platforms {platforms}")
        else:
            tagged = True
    if not tagged or not symbols:
        raise ValueError(f"{target}: missing platform or public symbols")
    return symbols, sorted(unversioned)


def verify_exports(blob, target, baseline):
    symbols, unversioned = inspect(blob, target)
    reference = baseline["targets"][target]
    # Only byte-identical untagged members from this target, respecting multiplicity.
    extra = Counter(unversioned) - Counter(map(tuple, reference["unversioned"]))
    if extra:
        raise ValueError(f"{target}: objects without platform metadata: {extra}")
    expected = baseline["common_exports"] + reference["exports"]
    if sorted(symbols) != sorted(expected):
        raise ValueError(f"{target}: exports differ: missing {set(expected) - symbols}, extra {symbols - set(expected)}")
    return sorted(symbols)


def describe_release(folder, version):
    """Reproduce the manifest from three independently verified GitHub Release assets."""
    targets = {}
    exports = {}
    for target in TARGETS:
        blob = (folder / f"fqapi_core-{version}-{target}.a").read_bytes()
        exports[target], unversioned = inspect(blob, target)
        targets[target] = {"sha256": hashlib.sha256(blob).hexdigest(), "unversioned": unversioned}
    common = set.intersection(*exports.values())
    for target in TARGETS:
        targets[target]["exports"] = sorted(exports[target] - common)
    return {"release": f"core-v{version}", "common_exports": sorted(common), "targets": targets}


def main():
    build_core.validate()
    baseline = json.loads(BASELINE.read_text(encoding="utf-8"))
    for target in TARGETS:
        folder = build_core.ROOT / "dist" / target
        item = build_core.artifact_metadata(folder, target)
        evidence = build_core.require_ios_static(item, target, folder)
        blob = (folder / item["file"]).read_bytes()
        if hashlib.sha256(blob).hexdigest() != evidence["sha256"]:
            raise ValueError(f"{target}: archive changed after static validation")
        exports = verify_exports(blob, target, baseline)
        (folder / "exports.txt").write_bytes("".join(f"{s}\n" for s in exports).encode())
        print(f"{target}: {len(exports)} exports match {baseline['release']}, sha256={item['sha256']}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--describe-release", nargs=2, metavar=("DIR", "VERSION"),
                        help="Print a candidate ABI for review from downloaded release archives")
    args = parser.parse_args()
    if args.describe_release:
        folder, version = args.describe_release
        print(json.dumps(describe_release(Path(folder), version), indent=2))
    else:
        main()
