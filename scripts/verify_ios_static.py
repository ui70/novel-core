"""Statically verify an exact iOS archive against the pinned SDK and bindings."""

import hashlib
import json
from pathlib import Path
import re
import subprocess
import tomllib


ARCH = {
    "ios-arm64": "arm64",
    "ios-sim-arm64": "arm64",
    "ios-sim-x86_64": "x86_64",
}
LINK_TARGET = {
    "ios-arm64": "iphoneos",
    "ios-sim-arm64": "iphonesimulator",
    "ios-sim-x86_64": "iphonesimulator",
}
PLATFORM = {
    "iphoneos": "IOS",
    "iphonesimulator": "IOSSIMULATOR",
}
PLATFORM_ALIASES = {
    "2": "IOS",
    "IOS": "IOS",
    "7": "IOSSIMULATOR",
    "IOSSIMULATOR": "IOSSIMULATOR",
}
DEPENDENCY_PREFIXES = ("/usr/lib/", "/System/Library/Frameworks/")
BINDING_NAMES = ("api.dart", "frb_generated.dart", "frb_generated.io.dart")


def run(*args, cwd=None):
    print("+ " + " ".join(map(str, args)), flush=True)
    return subprocess.check_output(
        list(map(str, args)), text=True, cwd=cwd
    ).strip()


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def version_tuple(value):
    if not re.fullmatch(r"\d+(?:\.\d+){0,2}", value):
        raise ValueError(f"Invalid system version: {value}")
    parts = [int(part) for part in value.split(".")]
    return tuple(parts + [0] * (3 - len(parts)))


def canonical_version(value):
    parts = [int(part) for part in value.split(".")]
    return ".".join(str(part) for part in parts + [0] * (3 - len(parts)))


def normalize_platform(value):
    key = value.strip().upper()
    if key not in PLATFORM_ALIASES:
        raise ValueError(f"Unexpected Mach-O platform: {value}")
    return PLATFORM_ALIASES[key]


def parse_macho_versions(output, legacy_platform):
    starts = list(re.finditer(r"(?m)^\s*Load command \d+\s*$", output))
    records = []
    for index, match in enumerate(starts):
        end = starts[index + 1].start() if index + 1 < len(starts) else len(output)
        block = output[match.end():end]
        command = re.search(r"(?m)^\s*cmd\s+(LC_[A-Z0-9_]+)\s*$", block)
        if not command:
            raise ValueError("Malformed Mach-O load command")
        name = command[1]
        if name == "LC_BUILD_VERSION":
            platform = re.search(r"(?m)^\s*platform\s+(\S+)\s*$", block)
            minimum = re.search(r"(?m)^\s*minos\s+(\d+(?:\.\d+){0,2})\s*$", block)
            sdk = re.search(r"(?m)^\s*sdk\s+(\d+(?:\.\d+){0,2})\s*$", block)
            if not platform or not minimum:
                raise ValueError("LC_BUILD_VERSION is missing platform or minos")
            records.append({
                "command": name,
                "platform": normalize_platform(platform[1]),
                "minimum_os": canonical_version(minimum[1]),
                "sdk": canonical_version(sdk[1]) if sdk else None,
            })
        elif name == "LC_VERSION_MIN_IPHONEOS":
            minimum = re.search(r"(?m)^\s*version\s+(\d+(?:\.\d+){0,2})\s*$", block)
            sdk = re.search(r"(?m)^\s*sdk\s+(\d+(?:\.\d+){0,2})\s*$", block)
            if not minimum:
                raise ValueError("LC_VERSION_MIN_IPHONEOS is missing version")
            records.append({
                "command": name,
                "platform": legacy_platform,
                "minimum_os": canonical_version(minimum[1]),
                "sdk": canonical_version(sdk[1]) if sdk else None,
            })
        elif name.startswith("LC_VERSION_MIN_") or name == "LC_MIN_VERSION":
            raise ValueError(f"Unexpected Mach-O minimum-version command: {name}")
    if not records:
        raise ValueError("No Mach-O minimum-version load commands found")
    return records


def parse_dependencies(output):
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    if not lines or not lines[0].endswith(":"):
        raise ValueError("Unexpected otool -L output")
    dependencies = []
    for line in lines[1:]:
        path = line.split(" (compatibility version", 1)[0].strip()
        if not path or not path.startswith(DEPENDENCY_PREFIXES):
            raise ValueError(f"Unexpected linked dependency: {path or line}")
        dependencies.append(path)
    if not dependencies:
        raise ValueError("Static link probe produced no linked dependencies")
    return sorted(set(dependencies))


def validate_archive_versions(records, expected_platform, deployment_target, platform):
    if any(record["platform"] != expected_platform for record in records):
        raise ValueError(
            f"Unexpected Mach-O platform in {platform}: "
            f"{sorted({record['platform'] for record in records})}"
        )
    target = version_tuple(deployment_target)
    newer = [
        record for record in records
        if version_tuple(record["minimum_os"]) > target
    ]
    if newer:
        raise ValueError(
            f"{platform} contains members with minimum OS above "
            f"{deployment_target}: {newer}"
        )
    return sorted(
        {record["minimum_os"] for record in records},
        key=version_tuple,
    )


def validate_link_versions(records, expected_platform, deployment_target, sdk_version):
    expected = version_tuple(deployment_target)
    if any(
        record["platform"] != expected_platform
        or version_tuple(record["minimum_os"]) != expected
        for record in records
    ):
        raise ValueError(f"Static link probe has unexpected iOS build metadata: {records}")
    record = records[-1]
    if record["sdk"] is not None and version_tuple(record["sdk"]) != version_tuple(sdk_version):
        raise ValueError(
            f"Static link probe used SDK {record['sdk']}, expected {sdk_version}"
        )
    return record


def inspect_bindings(root, meta, shell):
    shell = Path(shell).resolve()
    shell_commit = run("git", "-C", shell, "rev-parse", "HEAD")
    if shell_commit != meta["app_commit"]:
        raise ValueError("Shell bindings must come from release.json.app_commit")
    bindings = shell / "lib/src/rust"
    dart = (bindings / "frb_generated.dart").read_text(encoding="utf-8")
    rust = (Path(root) / "rust/src/frb_generated.rs").read_text(encoding="utf-8")
    cargo = tomllib.loads((Path(root) / "rust/Cargo.toml").read_text(encoding="utf-8"))
    codegen_version = re.search(r"String get codegenVersion => '([^']+)';", dart)
    dart_hash = re.search(r"int get rustContentHash => (-?\d+);", dart)
    rust_version = re.search(
        r'FLUTTER_RUST_BRIDGE_CODEGEN_VERSION: &str = "([^"]+)";', rust
    )
    rust_hash = re.search(
        r"FLUTTER_RUST_BRIDGE_CODEGEN_CONTENT_HASH: i32 = (-?\d+);", rust
    )
    if not all((codegen_version, dart_hash, rust_version, rust_hash)):
        raise ValueError("Unable to read FRB codegen version or content hash")
    versions = (
        codegen_version[1],
        rust_version[1],
        meta["frb_version"],
        cargo["dependencies"]["flutter_rust_bridge"].removeprefix("="),
    )
    if len(set(versions)) != 1:
        raise ValueError(f"FRB codegen versions disagree: {versions}")
    if dart_hash[1] != rust_hash[1]:
        raise ValueError(
            f"FRB content hash differs between shell and Rust: {dart_hash[1]} != {rust_hash[1]}"
        )
    binding_hashes = {}
    for name in BINDING_NAMES:
        source = bindings / name
        if not source.is_file():
            raise ValueError(f"Pinned shell is missing FRB binding: {name}")
        binding_hashes[name] = sha256(source)
    return {
        "shell_commit": shell_commit,
        "shell_binding_sha256": binding_hashes,
        "frb_codegen_version": codegen_version[1],
        "frb_content_hash": int(dart_hash[1]),
    }


def require_symbols(llvm_nm, binary, symbols):
    defined = {
        line.split()[-1]
        for line in run(
            llvm_nm, "--extern-only", "--defined-only", binary
        ).splitlines()
        if line.split()
    }
    missing = [symbol for symbol in symbols if "_" + symbol not in defined]
    if missing:
        raise ValueError(f"Missing iOS FFI symbols: {missing}")
    return list(symbols)


def require_architecture(archive, arch):
    architectures = run("xcrun", "lipo", "-archs", archive).split()
    if architectures != [arch]:
        raise ValueError(
            f"Unexpected archive architecture: {architectures}; expected [{arch}]"
        )
    return architectures


def link_probe(archive, platform, meta, temporary):
    sdk = LINK_TARGET[platform]
    target = (
        f"{ARCH[platform]}-apple-ios{meta['ios_deployment_target']}"
        + ("" if sdk == "iphoneos" else "-simulator")
    )
    sdk_path = run("xcrun", "--sdk", sdk, "--show-sdk-path")
    sdk_version = run("xcrun", "--sdk", sdk, "--show-sdk-version")
    source = temporary / "static_link_probe.c"
    output = temporary / "static_link_probe"
    source.write_text("int main(void) { return 0; }\n", encoding="utf-8")
    run(
        "xcrun", "--sdk", sdk, "clang",
        f"--target={target}", "-isysroot", sdk_path,
        source, "-o", output,
        "-Xlinker", "-force_load", "-Xlinker", archive,
        "-Xlinker", "-export_dynamic",
        "-Xlinker", "-undefined", "-Xlinker", "error",
        "-framework", "Security", "-framework", "CoreFoundation",
        "-liconv", "-lz",
    )
    require_architecture(output, ARCH[platform])
    records = parse_macho_versions(
        run("xcrun", "otool", "-l", output), PLATFORM[sdk]
    )
    record = validate_link_versions(
        records, PLATFORM[sdk], meta["ios_deployment_target"], sdk_version
    )
    return output, {
        "arch": ARCH[platform],
        "target": target,
        "platform": PLATFORM[sdk],
        "deployment_target": meta["ios_deployment_target"],
        "minimum_os": record["minimum_os"],
        "sdk": sdk,
        "sdk_version": sdk_version,
        "linked_sdk_version": record["sdk"],
        "dependencies": parse_dependencies(
            run("xcrun", "otool", "-L", output)
        ),
    }


def verify(
    root, meta, archive, platform, symbols, shell, log, llvm_nm, temporary
):
    archive = Path(archive).resolve()
    log = Path(log)
    arch = ARCH[platform]
    expected_platform = PLATFORM[LINK_TARGET[platform]]
    before = sha256(archive)
    architectures = require_architecture(archive, arch)
    records = parse_macho_versions(
        run("xcrun", "otool", "-l", archive), expected_platform
    )
    versions = validate_archive_versions(
        records, expected_platform, meta["ios_deployment_target"], platform
    )
    require_symbols(llvm_nm, archive, symbols)
    bindings = inspect_bindings(root, meta, shell)
    probe, link = link_probe(archive, platform, meta, temporary)
    require_symbols(llvm_nm, probe, symbols)
    if sha256(archive) != before:
        raise ValueError("iOS archive changed during static verification")
    evidence = {
        "method": "static-macho-sdk-link",
        "platform": platform,
        "sha256": before,
        "arch": arch,
        "archive_architectures": architectures,
        "macho_platforms": [expected_platform],
        "version_load_commands": len(records),
        "minimum_member_minimum_os": versions[0],
        "maximum_member_minimum_os": versions[-1],
        "ffi_symbols": list(symbols),
        "link": link,
        **bindings,
    }
    log.write_text(json.dumps(evidence, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    evidence["log_sha256"] = sha256(log)
    return evidence
