#!/usr/bin/env python3
"""Build and publish this repository's versioned native core libraries."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import tomllib

from core_repository import require_core_repository

ROOT = Path(__file__).resolve().parents[1]
os.chdir(ROOT)
META = json.loads((ROOT / "release.json").read_text(encoding="utf-8"))
VERSION = META["app_version"]
TAG = f"core-v{VERSION}"
TARGETS = {
    "android-arm64": ("aarch64-linux-android", "libfqapi_core.so", ".so"),
    "android-armv7": ("armv7-linux-androideabi", "libfqapi_core.so", ".so"),
    "windows-x64": ("x86_64-pc-windows-msvc", "fqapi_core.dll", ".dll"),
    "linux-x86_64": ("x86_64-unknown-linux-gnu", "libfqapi_core.so", ".so"),
    "macos-arm64": ("aarch64-apple-darwin", "libfqapi_core.dylib", ".dylib"),
    "macos-x86_64": ("x86_64-apple-darwin", "libfqapi_core.dylib", ".dylib"),
    "ios-arm64": ("aarch64-apple-ios", "libfqapi_core.a", ".a"),
    "ios-sim-arm64": ("aarch64-apple-ios-sim", "libfqapi_core.a", ".a"),
    "ios-sim-x86_64": ("x86_64-apple-ios", "libfqapi_core.a", ".a"),
}
IOS_SYMBOLS = (
    "frb_get_rust_content_hash", "store_dart_post_cobject", "frb_init_frb_dart_api_dl",
    "frb_create_shutdown_callback", "frb_pde_ffi_dispatcher_primary",
    "frb_pde_ffi_dispatcher_sync", "frb_dart_fn_deliver_output",
    "frb_rust_vec_u8_new", "frb_rust_vec_u8_resize", "frb_rust_vec_u8_free",
    "frb_free_wire_sync_rust2dart_sse", "frb_free_wire_sync_rust2dart_dco",
    "frb_dart_opaque_dart2rust_encode", "frb_dart_opaque_rust2dart_decode",
    "frb_dart_opaque_drop_thread_box_persistent_handle",
    "fq_desktop_media_open", "fq_desktop_media_close", "fq_desktop_media_free",
)
IOS_BINDINGS = {"api.dart", "frb_generated.dart", "frb_generated.io.dart"}
IOS_ARCH = {
    "ios-arm64": "arm64",
    "ios-sim-arm64": "arm64",
    "ios-sim-x86_64": "x86_64",
}
LINUX_GLIBC = "2.28"
os.environ["RUSTUP_TOOLCHAIN"] = META["rust_toolchain"]


def run(*args, capture=False, env=None):
    print("+ " + " ".join(map(str, args)), flush=True)
    result = subprocess.run(list(map(str, args)), check=True, text=True,
                            stdout=subprocess.PIPE if capture else None, env=env)
    return result.stdout.strip() if capture else None


def write_json(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def filename(platform):
    return f"fqapi_core-{VERSION}-{platform}{TARGETS[platform][2]}"


def host_platform():
    if sys.platform == "darwin":
        return "darwin"
    if sys.platform.startswith("linux"):
        return "linux"
    if sys.platform == "win32":
        return "windows"
    return sys.platform


def cargo_build_command(platform, host=None):
    target, _, _ = TARGETS[platform]
    host = host or host_platform()
    cargo_args = [
        "--manifest-path", "rust/Cargo.toml", "--release", "--locked", "--target",
    ]
    if platform.startswith("ios-"):
        command = ["cargo", "rustc", *cargo_args, target, "--lib", "--crate-type", "staticlib"]
        return command, target
    if host == "darwin" and platform == "linux-x86_64":
        cross_target = f"{target}.{LINUX_GLIBC}"
        return ["cargo", "zigbuild", *cargo_args, cross_target], cross_target
    if host == "darwin" and platform == "windows-x64":
        return ["cargo", "xwin", "build", *cargo_args, target], target
    return ["cargo", "build", *cargo_args, target], target


def ndk_tools_dir(ndk, host=None):
    host = host or host_platform()
    root = ndk / "toolchains" / "llvm" / "prebuilt"
    preferred = {
        "darwin": ("darwin-arm64", "darwin-x86_64"),
        "linux": ("linux-x86_64",),
        "windows": ("windows-x86_64",),
    }.get(host, ())
    for name in preferred:
        tools = root / name / "bin"
        if tools.is_dir():
            return tools, name
    raise ValueError(f"Android NDK has no {host} LLVM toolchain under {root}")


def build_output_candidates(platform, host=None):
    target, library, _ = TARGETS[platform]
    host = host or host_platform()
    targets = [target]
    if host == "darwin" and platform == "linux-x86_64":
        targets.append(f"{target}.{LINUX_GLIBC}")
    return [
        ROOT / "rust" / "target" / target_name / "release" / library
        for target_name in targets
    ]


def validate_binary_identity(source, platform):
    source = Path(source)
    if platform in {"android-arm64", "android-armv7", "linux-x86_64"}:
        expected = {
            "android-arm64": (64, "little", "aarch64", 183),
            "android-armv7": (32, "little", "arm", 40),
            "linux-x86_64": (64, "little", "x86_64", 62),
        }[platform]
        with source.open("rb") as binary:
            header = binary.read(64)
            if len(header) < 52 or header[:4] != b"\x7fELF":
                raise ValueError(f"Unexpected ELF header: {platform}")
            bits = {1: 32, 2: 64}.get(header[4])
            endian = {1: "<", 2: ">"}.get(header[5])
            if bits is None or endian is None:
                raise ValueError(f"Unsupported ELF class/endianness: {platform}")
            endian_name = "little" if endian == "<" else "big"
            elf_type, machine = struct.unpack_from(endian + "HH", header, 16)
            machines = {40: "arm", 62: "x86_64", 183: "aarch64"}
            if elf_type != 3 or machines.get(machine) != expected[2]:
                raise ValueError(f"Unexpected ELF target: {platform}")
            if (bits, endian_name, machines[machine], machine) != expected:
                raise ValueError(f"Unexpected ELF architecture: {platform}")
            if bits == 64:
                phoff = struct.unpack_from(endian + "Q", header, 32)[0]
                phentsize, phnum = struct.unpack_from(endian + "HH", header, 54)
                minimum_entry = 56
                align_offset = 48
            else:
                phoff = struct.unpack_from(endian + "I", header, 28)[0]
                phentsize, phnum = struct.unpack_from(endian + "HH", header, 42)
                minimum_entry = 32
                align_offset = 28
            if phentsize < minimum_entry or phnum == 0:
                raise ValueError(f"ELF has no usable program headers: {platform}")
            alignments = []
            binary.seek(phoff)
            for _ in range(phnum):
                entry = binary.read(phentsize)
                if len(entry) != phentsize:
                    raise ValueError(f"Truncated ELF program header: {platform}")
                segment_type = struct.unpack_from(endian + "I", entry, 0)[0]
                if segment_type == 1:
                    alignments.append(
                        struct.unpack_from(endian + "Q" if bits == 64 else endian + "I",
                                           entry, align_offset)[0]
                    )
            if not alignments:
                raise ValueError(f"ELF has no loadable segments: {platform}")
            return {
                "format": "elf",
                "bits": bits,
                "endian": endian_name,
                "machine": expected[2],
                "type": "shared-object",
                "load_alignments": alignments,
            }
    if platform == "windows-x64":
        with source.open("rb") as binary:
            data = binary.read(64)
            if len(data) != 64 or data[:2] != b"MZ":
                raise ValueError("Unexpected Windows PE header")
            pe_offset = struct.unpack_from("<I", data, 0x3C)[0]
            binary.seek(pe_offset)
            pe_header = binary.read(26)
            if len(pe_header) != 26 or pe_header[:4] != b"PE\0\0":
                raise ValueError("Unexpected Windows PE signature")
            (
                machine,
                _sections,
                _timestamp,
                _symbols,
                _symbol_count,
                _optional_size,
                characteristics,
            ) = struct.unpack_from("<HHIIIHH", pe_header, 4)
            optional_magic = struct.unpack_from("<H", pe_header, 24)[0]
            if machine != 0x8664 or optional_magic != 0x20B or not characteristics & 0x2000:
                raise ValueError("Windows artifact is not an AMD64 DLL")
            return {
                "format": "pe",
                "bits": 64,
                "machine": "x86_64",
                "type": "dll",
                "optional_header": "PE32+",
            }
    if platform in {"macos-arm64", "macos-x86_64"}:
        expected_machine = 0x0100000C if platform == "macos-arm64" else 0x01000007
        expected_name = "arm64" if platform == "macos-arm64" else "x86_64"
        with source.open("rb") as binary:
            header = binary.read(32)
            if len(header) < 32 or header[:4] != b"\xcf\xfa\xed\xfe":
                raise ValueError(f"Unexpected Mach-O header: {platform}")
            machine, _, file_type = struct.unpack_from("<III", header, 4)
            if machine != expected_machine or file_type != 6:
                raise ValueError(f"Unexpected Mach-O target: {platform}")
            return {
                "format": "macho",
                "bits": 64,
                "machine": expected_name,
                "type": "dylib",
            }
    if platform.startswith("ios-"):
        with source.open("rb") as archive:
            magic = archive.read(8)
        if magic != b"!<arch>\n":
            raise ValueError(f"Unexpected static archive: {platform}")
        return {
            "format": "archive",
            "machine": IOS_ARCH[platform],
            "type": "static-library",
        }
    raise ValueError(f"Unsupported binary platform: {platform}")


def require_apple_host():
    if sys.platform != "darwin" or not shutil.which("xcrun"):
        raise ValueError("iOS requires a macOS host with Xcode and the iOS SDK; no artifact was verified")


def ios_macho_tool(name):
    sysroot = Path(run("rustc", "--print", "sysroot", capture=True))
    host = re.search(r"^host: (.+)$", run("rustc", "--version", "--verbose", capture=True), re.M)[1]
    tool = sysroot / "lib/rustlib" / host / "bin" / name
    if not tool.is_file():
        raise ValueError(f"Rust llvm-tools-preview does not provide {name}")
    return tool


def validate():
    if not re.fullmatch(r"\d+\.\d+\.\d+\+\d+", VERSION):
        raise ValueError("App version must include its build number")
    if run("git", "rev-parse", "HEAD:rust", capture=True) != META["rust_tree"]:
        raise ValueError("Rust source differs from the recorded App source tree")
    cargo = tomllib.loads((ROOT / "rust/Cargo.toml").read_text(encoding="utf-8"))
    if cargo["dependencies"]["flutter_rust_bridge"] != "=" + META["frb_version"]:
        raise ValueError("FRB version differs from release metadata")
    if os.environ.get("GITHUB_REF_TYPE") == "tag" and os.environ["GITHUB_REF_NAME"] != TAG:
        raise ValueError(f"Only the exact current App tag {TAG} may publish")


def cached_linux_toolchain_ready():
    if os.environ.get("CORE_TOOLCHAIN_CACHE_HIT") != "true":
        return False
    # Avoid a network sync only when rustup recognizes the complete pinned host toolchain.
    try:
        installed = run("rustup", "component", "list", "--installed", "--toolchain",
                        META["rust_toolchain"], capture=True).splitlines()
    except subprocess.CalledProcessError:
        return False
    host = TARGETS["linux-x86_64"][0]
    return all(f"{name}-{host}" in installed for name in ("cargo", "rustc", "rust-std", "rustfmt", "clippy"))


def setup(platform):
    validate()
    if platform and platform.startswith("ios-"):
        require_apple_host()
    args = ["rustup", "toolchain", "install", META["rust_toolchain"], "--profile", "minimal",
            "--component", "rustfmt", "--component", "clippy"]
    if platform:
        args += ["--target", TARGETS[platform][0]]
    if platform and platform.startswith("ios-"):
        args += ["--component", "llvm-tools-preview"]
    if platform or not cached_linux_toolchain_ready():
        run(*args)
    run("rustc", "--version", "--verbose")


def check_format():
    tracked = run("git", "ls-files", "-z", "--", "rust/", capture=True).split("\0")
    files = [path for path in tracked if path.endswith(".rs")
             and not re.search(r"(?:^|/)(?:third_party|build|target|node_modules)/", path)
             and not re.search(r"(?:^|/)frb_generated[^/]*\.rs$", path)]
    if not files:
        raise ValueError("No tracked handwritten Rust files found")
    # Match the App's formatter boundary without traversing generated FRB modules.
    run("rustfmt", "--config-path", "rustfmt.toml", "--config", "skip_children=true", "--check", *files)


def custom_test_runner():
    if "CARGO_BUILD_TARGET" in os.environ or any(
        re.fullmatch(r"CARGO_TARGET_.*_RUNNER", key) for key in os.environ
    ):
        return True
    # Cargo searches from the invocation directory, not the manifest directory.
    home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    for directory in [*(path / ".cargo" for path in (ROOT, *ROOT.parents)), home]:
        for name in ("config", "config.toml"):
            path = directory / name
            if not path.is_file():
                continue
            config = tomllib.loads(path.read_text(encoding="utf-8"))
            if "include" in config or "target" in config.get("build", {}) or any(
                "runner" in target for target in config.get("target", {}).values()
            ):
                return True
    return False


def parallel_test_plan():
    """Only share a Cargo runner across ordinary tests of one library package."""
    metadata = json.loads(run(
        "cargo", "metadata", "--manifest-path", "rust/Cargo.toml", "--locked",
        "--no-deps", "--format-version", "1", capture=True,
    ))
    if len(metadata["packages"]) != 1 or custom_test_runner():
        return None
    targets = metadata["packages"][0]["targets"]
    # Binaries, build scripts and feature selection can require additional outputs
    # or cause Cargo to skip targets listed by metadata.
    if any(set(t["kind"]) - {"lib", "rlib", "staticlib", "cdylib", "test"} for t in targets):
        return None
    tests = [t for t in targets if t["test"]]
    integration = next((t for t in tests if t["kind"] == ["test"]), None)
    if not integration or any(t.get("required-features") for t in tests):
        return None
    return integration["name"], sorted(t["name"].replace("-", "_") for t in tests)


CARGO_TEST = ("cargo", "test", "--manifest-path", "rust/Cargo.toml", "--locked")


def test_cache_key():
    if parallel_test_plan() is None:
        print("Using native cargo test without executable caching")
        return
    # Python and workflow changes run on every check. Cache the compiled
    # harnesses by their source tree, Cargo command and build environment.
    paths = (".cargo", ".gitattributes", "assets", "rust", "release.json")
    if subprocess.check_output(["git", "status", "--porcelain", "--untracked-files=normal",
                                "--", *paths], cwd=ROOT):
        print("Test inputs differ from HEAD. Building without executable caching.")
        return
    tree = subprocess.check_output(["git", "ls-tree", "-r", "HEAD", "--", *paths], cwd=ROOT)
    if not tree or not os.environ.get("ImageOS") or not os.environ.get("ImageVersion"):
        raise ValueError("Missing test cache inputs or runner image version")
    image = f"{os.environ['ImageOS']} {os.environ['ImageVersion']}\n"
    # Cargo accepts compiler and profile overrides outside the checked-in tree.
    compiler_env = {
        name: value for name, value in os.environ.items()
        if name in {"RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS",
                    "CARGO_INCREMENTAL", "CARGO_BUILD_INCREMENTAL"}
        or name.startswith("CARGO_PROFILE_")
        or re.fullmatch(r"(CARGO_BUILD_)?RUSTC(_WRAPPER|_WORKSPACE_WRAPPER)?", name)
        or re.fullmatch(r"CARGO_TARGET_.*_(RUSTFLAGS|LINKER)", name)
    }
    # Tests using env!("CARGO_MANIFEST_DIR") embed the absolute checkout path.
    inputs = tree + image.encode() + os.fsencode(ROOT) + b"\0"
    inputs += json.dumps([CARGO_TEST, compiler_env], sort_keys=True).encode()
    key = hashlib.sha256(inputs).hexdigest()
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        output.write(f"key={key}\n")


def verify_test_targets(binaries, expected):
    actual = sorted(Path(binary).name.rsplit("-", 1)[0] for binary in binaries)
    if not expected or actual != expected:
        raise ValueError(f"Test executable mismatch: expected {expected}, found {actual}")


def test_binaries(test, expected):
    """Return the complete set of runnable harnesses."""
    cache = ROOT / ".ci-state/core-tests"
    manifest = cache / "binaries.json"
    mode = os.environ.get("CORE_TEST_CACHE")
    if mode == "restore":
        if cache.parent.is_symlink() or cache.is_symlink() or manifest.is_symlink():
            raise ValueError("Unexpected symlink in the test cache")
        records = json.loads(manifest.read_text(encoding="utf-8"))
        if not isinstance(records, dict):
            raise ValueError("Invalid test cache manifest")
        binaries = []
        for name, checksum in records.items():
            binary = cache / name
            if (Path(name).name != name or binary.is_symlink() or not binary.is_file()
                    or not os.access(binary, os.X_OK) or digest(binary) != checksum):
                raise ValueError(f"Invalid cached test executable: {name}")
            binaries.append(str(binary))
        verify_test_targets(binaries, expected)
        return binaries

    messages = run(*test, "--no-run", "--message-format=json-render-diagnostics", capture=True)
    binaries = []
    for line in messages.splitlines():
        item = json.loads(line)
        if item["reason"] == "compiler-artifact" and item["profile"]["test"] and item["executable"]:
            binaries.append(item["executable"])
    verify_test_targets(binaries, expected)
    if mode == "save":
        # A failed cache extraction can leave partial binaries and an old manifest.
        if cache.parent.is_symlink():
            raise ValueError(f"Refusing to clear test cache through a symlink: {cache.parent}")
        if cache.is_symlink() or cache.is_file():
            cache.unlink()
        elif cache.is_dir():
            shutil.rmtree(cache)
        cache.mkdir(parents=True)
        records = {}
        for binary in binaries:
            name = Path(binary).name
            if name in records:
                raise ValueError(f"Duplicate test binary: {name}")
            os.link(binary, cache / name)
            records[name] = digest(Path(binary))
        write_json(manifest, records)
    return binaries


def parallel_tests():
    """Run the harnesses under Cargo so they inherit its working directory and environment."""
    test = CARGO_TEST
    plan = parallel_test_plan()
    if plan is None:
        clippy()
        run(*test)
        return
    integration, expected = plan
    try:
        binaries = test_binaries(test, expected)
    except (OSError, ValueError) as error:
        if os.environ.get("CORE_TEST_CACHE") != "restore":
            raise
        # No cached harness has run. Use Cargo's complete suite, including doctests.
        print(f"Ignoring invalid test cache ({error}). Running cargo test.", file=sys.stderr)
        clippy()
        run(*test)
        return
    with tempfile.TemporaryDirectory() as tmp, ThreadPoolExecutor(max_workers=1) as pool:
        manifest = Path(tmp) / "tests.json"
        write_json(manifest, binaries)
        runner = [sys.executable, str(Path(__file__).with_name("run_core_tests.py")), str(manifest)]
        # Both test commands need the same library. Let Cargo share that build,
        # then lint while the harnesses run with the build lock released.
        harnesses = pool.submit(
            run, *test, "--test", integration, "--config",
            "target.'cfg(all())'.runner=" + json.dumps(runner, ensure_ascii=False),
        )
        run(*test, "--doc")
        clippy()
        harnesses.result()
        if os.environ.get("CORE_TEST_CACHE") == "restore" and manifest.with_suffix(".stale").is_file():
            # No harness ran. Let Cargo rebuild and run all test targets, excluding
            # the doctests already run above.
            run(*test, "--tests")
            return
        if not manifest.with_suffix(".done").is_file():
            raise ValueError("Cargo did not complete the parallel test runner")


def clippy():
    run("cargo", "clippy", "--manifest-path", "rust/Cargo.toml", "--locked",
        "--all-targets", "--", "-D", "warnings")


def checks(parallel=False):
    validate()
    check_format()
    if parallel:
        parallel_tests()
    else:
        clippy()
        run("cargo", "test", "--manifest-path", "rust/Cargo.toml", "--locked")


def build(platform):
    validate()
    target, library, _ = TARGETS[platform]
    host = host_platform()
    env = os.environ.copy()
    ios = platform.startswith("ios-")
    if ios:
        require_apple_host()
        env["IPHONEOS_DEPLOYMENT_TARGET"] = META["ios_deployment_target"]
    toolchains = {"rustc": run("rustc", "--version", "--verbose", capture=True)}
    if ios:
        sdk = "iphonesimulator" if platform.startswith("ios-sim-") else "iphoneos"
        toolchains.update({
            "xcode": run("xcodebuild", "-version", capture=True),
            "sdk": sdk,
            "sdk_version": run("xcrun", "--sdk", sdk, "--show-sdk-version", capture=True),
            "deployment_target": META["ios_deployment_target"],
        })
    if platform.startswith("android-"):
        sdk_value = env.get("ANDROID_HOME") or env.get("ANDROID_SDK_ROOT")
        if not sdk_value:
            raise ValueError("ANDROID_HOME or ANDROID_SDK_ROOT is required for Android builds")
        sdk = Path(sdk_value)
        ndk = sdk / "ndk" / META["ndk_version"]
        properties_path = ndk / "source.properties"
        properties = properties_path.read_text(encoding="utf-8") if properties_path.is_file() else ""
        expected_revision = re.compile(
            r"^Pkg.Revision\s*=\s*" + re.escape(META["ndk_version"]) + r"\s*$", re.M
        )
        if not expected_revision.search(properties):
            sdkmanager = sdk / "cmdline-tools/latest/bin/sdkmanager"
            if not sdkmanager.is_file():
                raise ValueError(f"Android NDK sdkmanager not found: {sdkmanager}")
            run(sdkmanager, f"ndk;{META['ndk_version']}")
            properties = properties_path.read_text(encoding="utf-8")
        if not expected_revision.search(properties):
            raise ValueError("Unexpected Android NDK revision")
        tools, ndk_host = ndk_tools_dir(ndk, host)
        prefix = "aarch64-linux-android" if platform == "android-arm64" else "armv7a-linux-androideabi"
        clang = tools / f"{prefix}{META['android_api']}-clang"
        env[f"CARGO_TARGET_{target.upper().replace('-', '_')}_LINKER"] = str(clang)
        env[f"CC_{target.replace('-', '_')}"] = str(clang)
        env[f"AR_{target.replace('-', '_')}"] = str(tools / "llvm-ar")
        toolchains["ndk"] = properties.strip()
        toolchains["ndk_host"] = ndk_host
        toolchains["clang"] = run(clang, "--version", capture=True)
    if host == "darwin" and platform == "linux-x86_64":
        toolchains.update({
            "cross_compiler": "cargo-zigbuild",
            "cargo_zigbuild": run("cargo-zigbuild", "--version", capture=True),
            "zig": run("zig", "version", capture=True),
            "glibc_min": LINUX_GLIBC,
        })
    elif host == "darwin" and platform == "windows-x64":
        env["XWIN_ARCH"] = "x86_64"
        env["XWIN_VERSION"] = "17"
        toolchains.update({
            "cross_compiler": "cargo-xwin",
            "cargo_xwin": run("cargo-xwin", "--version", capture=True),
            "clang_cl": run("clang-cl", "--version", capture=True),
            "xwin_arch": "x86_64",
            "xwin_version": "17",
        })
    command, _build_target = cargo_build_command(platform, host)
    run(*command, env=env)
    sources = [path for path in build_output_candidates(platform, host) if path.is_file()]
    if len(sources) != 1:
        raise ValueError(f"Expected one {platform} output, found {len(sources)}")
    source = sources[0]
    binary = validate_binary_identity(source, platform)
    toolchains["binary"] = binary
    if ios:
        arch = "x86_64" if platform == "ios-sim-x86_64" else "arm64"
        if run("xcrun", "lipo", "-archs", source, capture=True) != arch:
            raise ValueError(f"Unexpected iOS archive architecture: {platform}")
        # Match rustc's LLVM when inspecting compiler_builtins archive members;
        # Xcode's nm cannot parse newer LLVM bitcode even with Rust LTO disabled.
        nm = ios_macho_tool("llvm-nm")
        symbols = {line.split()[-1] for line in run(nm, "--extern-only", "--defined-only", source, capture=True).splitlines() if line.split()}
        toolchains["llvm_nm"] = run(nm, "--version", capture=True)
        missing = [symbol for symbol in IOS_SYMBOLS if "_" + symbol not in symbols]
        if missing:
            raise ValueError(f"Missing iOS FFI symbols: {missing}")
        headers = run("xcrun", "otool", "-l", source, capture=True)
        platforms = set(re.findall(r"^\s*platform\s+(\S+)\s*$", headers, re.M))
        allowed = {"7", "IOSSIMULATOR"} if platform.startswith("ios-sim-") else {"2", "IOS"}
        if not platforms or not platforms <= allowed:
            raise ValueError(f"Unexpected Mach-O platform in {platform}: {platforms}")
        toolchains["macho_platforms"] = sorted(platforms)
        toolchains["archive_arch"] = arch
        toolchains["ffi_symbols"] = list(IOS_SYMBOLS)
    if platform.startswith("android-"):
        alignments = binary["load_alignments"]
        if not alignments or any(value < 16384 for value in alignments):
            raise ValueError(f"Android PT_LOAD alignment below 16 KiB: {alignments}")
        toolchains["load_alignments"] = alignments
    out = ROOT / "dist" / platform
    out.mkdir(parents=True, exist_ok=False)
    asset = out / filename(platform)
    shutil.copyfile(source, asset)
    write_json(out / "metadata.json", {
        "platform": platform, "target": target, "file": asset.name,
        "sha256": digest(asset), "bytes": asset.stat().st_size,
        "core_commit": run("git", "rev-parse", "HEAD", capture=True),
        "app_version": VERSION, "rust_tree": META["rust_tree"], "toolchains": toolchains,
    })


def artifact_metadata(folder, platform):
    item = json.loads((folder / "metadata.json").read_text(encoding="utf-8"))
    source = folder / filename(platform)
    if (item["platform"], item["target"], item["file"], item["core_commit"],
        item["app_version"], item["rust_tree"], item["sha256"], item["bytes"]) != (
            platform, TARGETS[platform][0], source.name, run("git", "rev-parse", "HEAD", capture=True),
            VERSION, META["rust_tree"], digest(source), source.stat().st_size):
        raise ValueError(f"Artifact identity or checksum mismatch: {platform}")
    if item.get("toolchains", {}).get("binary") != validate_binary_identity(source, platform):
        raise ValueError(f"Artifact binary format evidence mismatch: {platform}")
    return item


def verify_ios_static(platform, shell):
    validate()
    require_apple_host()
    from verify_ios_static import verify
    folder = ROOT / "dist" / platform
    item = artifact_metadata(folder, platform)
    item.pop("ios_static_validation", None)
    log = folder / "ios-static-validation.log"
    if log.exists():
        log.unlink()
    write_json(folder / "metadata.json", item)
    with tempfile.TemporaryDirectory(prefix="novel-core-ios-static-") as temporary:
        item["ios_static_validation"] = verify(
            ROOT, META, folder / filename(platform), platform, IOS_SYMBOLS, shell,
            log, ios_macho_tool("llvm-nm"), Path(temporary),
        )
    if digest(folder / filename(platform)) != item["sha256"]:
        raise ValueError("iOS archive changed during static verification")
    require_ios_static(item, platform, folder)
    write_json(folder / "metadata.json", item)


def verify_ios(platform, shell, device, team):
    validate()
    require_apple_host()
    # Import lazily so ordinary core builds need neither Flutter nor the shell.
    from verify_ios import verify
    folder = ROOT / "dist" / platform
    item = artifact_metadata(folder, platform)
    require_ios_static(item, platform, folder)
    item.pop("ios_validation", None)
    write_json(folder / "metadata.json", item)
    with tempfile.TemporaryDirectory(prefix="novel-core-ios-") as temporary:
        item["ios_validation"] = verify(
            ROOT, META, folder / filename(platform), platform, Path(shell).resolve(), device,
            Path(temporary), IOS_SYMBOLS, folder / "ios-validation.log", team,
        )
    require_ios_runtime(item, platform, folder)
    if digest(folder / filename(platform)) != item["sha256"]:
        raise ValueError("iOS archive changed during host verification")
    write_json(folder / "metadata.json", item)


def system_version(value):
    if not isinstance(value, str) or not re.fullmatch(r"\d+(?:\.\d+){0,2}", value):
        raise ValueError(f"Invalid iOS system version: {value}")
    parts = [int(part) for part in value.split(".")]
    return tuple(parts + [0] * (3 - len(parts)))


def require_ios_static(item, platform, folder):
    if not platform.startswith("ios-"):
        return
    toolchains = item["toolchains"]
    arch = IOS_ARCH[platform]
    expected_platform = "IOS" if platform == "ios-arm64" else "IOSSIMULATOR"
    toolchain_platforms = {
        "IOS" if value in {"2", "IOS"} else
        "IOSSIMULATOR" if value in {"7", "IOSSIMULATOR"} else value
        for value in toolchains.get("macho_platforms", [])
    }
    if (toolchains.get("archive_arch") != arch
            or set(toolchains.get("ffi_symbols", [])) != set(IOS_SYMBOLS)
            or toolchain_platforms != {expected_platform}
            or toolchains.get("deployment_target") != META["ios_deployment_target"]):
        raise ValueError(f"iOS archive checks missing or incompatible: {platform}")
    evidence = item.get("ios_static_validation")
    if not isinstance(evidence, dict):
        raise ValueError(f"iOS static SDK/link verification missing: {platform}; Release blocked")
    link = evidence.get("link")
    dependencies = link.get("dependencies", []) if isinstance(link, dict) else []
    generated = (ROOT / "rust/src/frb_generated.rs").read_text(encoding="utf-8")
    expected_hash = int(re.search(r"FLUTTER_RUST_BRIDGE_CODEGEN_CONTENT_HASH: i32 = (-?\d+);", generated)[1])
    expected_target = (
        f"{arch}-apple-ios{META['ios_deployment_target']}"
        + ("" if platform == "ios-arm64" else "-simulator")
    )
    expected_sdk = "iphoneos" if platform == "ios-arm64" else "iphonesimulator"
    binding_hashes = evidence.get("shell_binding_sha256", {})
    log = Path(folder) / "ios-static-validation.log"
    versions_valid = (
        isinstance(evidence.get("minimum_member_minimum_os"), str)
        and isinstance(evidence.get("maximum_member_minimum_os"), str)
    )
    minimum_member = maximum_member = None
    if versions_valid:
        try:
            minimum_member = system_version(evidence["minimum_member_minimum_os"])
            maximum_member = system_version(evidence["maximum_member_minimum_os"])
        except ValueError:
            versions_valid = False
    if (evidence.get("method") != "static-macho-sdk-link"
            or evidence.get("platform") != platform
            or evidence.get("sha256") != item["sha256"]
            or evidence.get("arch") != arch
            or evidence.get("archive_architectures") != [arch]
            or evidence.get("macho_platforms") != [expected_platform]
            or not isinstance(evidence.get("version_load_commands"), int)
            or evidence.get("version_load_commands", 0) < 1
            or not versions_valid
            or minimum_member is None
            or maximum_member is None
            or minimum_member > maximum_member
            or maximum_member > system_version(META["ios_deployment_target"])
            or not isinstance(evidence.get("ffi_symbols"), list)
            or set(evidence.get("ffi_symbols", [])) != set(IOS_SYMBOLS)
            or evidence.get("shell_commit") != META["app_commit"]
            or evidence.get("frb_codegen_version") != META["frb_version"]
            or evidence.get("frb_content_hash") != expected_hash
            or set(binding_hashes) != IOS_BINDINGS
            or any(not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value)
                   for value in binding_hashes.values())
            or not isinstance(link, dict)
            or link.get("arch") != arch
            or link.get("target") != expected_target
            or link.get("platform") != expected_platform
            or link.get("deployment_target") != META["ios_deployment_target"]
            or not isinstance(link.get("minimum_os"), str)
            or system_version(link["minimum_os"]) != system_version(META["ios_deployment_target"])
            or link.get("sdk") != expected_sdk
            or link.get("sdk_version") != toolchains.get("sdk_version")
            or not isinstance(link.get("linked_sdk_version"), str)
            or system_version(link["linked_sdk_version"]) != system_version(toolchains.get("sdk_version", ""))
            or not isinstance(dependencies, list) or not dependencies
            or dependencies != sorted(set(dependencies))
            or any(not isinstance(value, str)
                   or not value.startswith(("/usr/lib/", "/System/Library/Frameworks/"))
                   for value in dependencies)
            or not log.is_file() or evidence.get("log_sha256") != digest(log)):
        raise ValueError(f"iOS static SDK/link verification missing or stale: {platform}; Release blocked")
    return evidence


def require_ios_runtime(item, platform, folder):
    verification = item.get("ios_validation")
    if not isinstance(verification, dict):
        raise ValueError(f"iOS host load/version verification missing or stale: {platform}; Release blocked")
    generated = (ROOT / "rust/src/frb_generated.rs").read_text(encoding="utf-8")
    expected_hash = int(re.search(r"FLUTTER_RUST_BRIDGE_CODEGEN_CONTENT_HASH: i32 = (-?\d+);", generated)[1])
    cargo = tomllib.loads((ROOT / "rust/Cargo.toml").read_text(encoding="utf-8"))
    result = verification.get("result", {})
    device = verification.get("device", {})
    if (verification.get("sha256") != item["sha256"]
            or verification.get("platform") != platform
            or verification.get("method") != "flutter-process-frb-version"
            or result.get("ok") is not True
            or result.get("hash") != expected_hash
            or result.get("version") != f"fqapi_core {cargo['package']['version']}"
            or result.get("arch") != IOS_ARCH[platform]
            or device.get("targetPlatform") != "ios"
            or device.get("emulator") != platform.startswith("ios-sim-")
            or not device.get("id")):
        raise ValueError(f"iOS host load/version verification missing or stale: {platform}; Release blocked")
    bindings = verification.get("shell_binding_sha256", {})
    log = Path(folder) / "ios-validation.log"
    if (verification.get("shell_commit") != META["app_commit"]
            or verification.get("flutter", {}).get("frameworkVersion") != META["ios_smoke_flutter_version"]
            or set(bindings) != IOS_BINDINGS
            or any(not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value)
                   for value in bindings.values())
            or not log.is_file() or verification.get("log_sha256") != digest(log)):
        raise ValueError(f"iOS host provenance or log checksum missing or mismatched: {platform}; Release blocked")
    return verification


def require_ios_group(items, require_runtime=False):
    ios = ("ios-arm64", "ios-sim-arm64", "ios-sim-x86_64")
    static = {
        platform: require_ios_static(
            items[platform], platform, ROOT / "incoming" / f"core-{platform}"
        )
        for platform in ios
    }
    source = {key: items["ios-arm64"][key] for key in ("core_commit", "rust_tree", "app_version")}
    for platform in ios:
        if any(items[platform][key] != value for key, value in source.items()):
            raise ValueError(f"iOS archive is not from the same source: {platform}")
    runtime = {}
    for platform in ios:
        present = "ios_validation" in items[platform]
        if require_runtime and platform.startswith("ios-sim-") and not present:
            raise ValueError(f"Manual iOS simulator runtime verification is missing: {platform}")
        if present:
            runtime[platform] = require_ios_runtime(
                items[platform], platform, ROOT / "incoming" / f"core-{platform}"
            )
    simulators = []
    for platform in ("ios-sim-arm64", "ios-sim-x86_64"):
        entry = {
            "platform": platform,
            "file": items[platform]["file"],
            "sha256": items[platform]["sha256"],
            "static_verified": True,
            "runtime_verified": platform in runtime,
        }
        if platform in runtime:
            entry["runtime_validation"] = runtime[platform]
        simulators.append(entry)
    return {
        "ios-arm64": {
            "method": "static-macho-sdk-link",
            "physical_device_runtime_verified": "ios-arm64" in runtime,
            "static_validation": static["ios-arm64"],
            "simulators": simulators,
        },
        **{
            platform: {
                **static[platform],
                "runtime_verified": platform in runtime,
                **({"runtime_validation": runtime[platform]} if platform in runtime else {}),
            }
            for platform in ("ios-sim-arm64", "ios-sim-x86_64")
        },
    }


def incoming_metadata(require_runtime=False):
    items = {platform: artifact_metadata(ROOT / "incoming" / f"core-{platform}", platform)
             for platform in TARGETS}
    require_ios_group(items, require_runtime)
    return items


def assemble(require_runtime=False):
    validate()
    items = incoming_metadata(require_runtime)
    out = ROOT / "release-assets"
    out.mkdir(exist_ok=False)
    for platform in TARGETS:
        source = ROOT / "incoming" / f"core-{platform}" / filename(platform)
        shutil.copyfile(source, out / source.name)
    write_json(ROOT / "assembly-metadata.json", {
        "core_commit": run("git", "rev-parse", "HEAD", capture=True), "app_version": VERSION,
        "libraries": [{"platform": platform, "file": item["file"], "sha256": item["sha256"],
                       "bytes": item["bytes"]} for platform, item in items.items()],
        "ios_validation": require_ios_group(items, require_runtime),
    })


def publish():
    validate()
    if os.environ.get("GITHUB_REF_TYPE") != "tag":
        raise ValueError("Publishing is restricted to exact version tags")
    items = incoming_metadata()
    assets = [ROOT / "release-assets" / filename(platform) for platform in TARGETS]
    for platform, asset in zip(TARGETS, assets):
        if not asset.is_file():
            raise ValueError(f"Missing Release library: {asset.name}")
        item = items[platform]
        if digest(asset) != item["sha256"]:
            raise ValueError(f"Release library changed after assembly: {asset.name}")
    repo = require_core_repository()
    existing = json.loads(run("gh", "api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100", capture=True))
    if any(item["tag_name"] == TAG for page in existing for item in page):
        raise ValueError("Refusing to overwrite an existing Release")
    run("gh", "release", "create", TAG, "--repo", repo, "--verify-tag", "--draft", "--latest=false",
        f"--prerelease={str(META.get('prerelease', False)).lower()}",
        "--title", f"Core for App {VERSION}", "--notes", f"Private native core for App {VERSION}.")
    for asset in assets:
        run("gh", "release", "upload", TAG, asset, "--repo", repo)
    run("gh", "release", "edit", TAG, "--repo", repo, "--draft=false", "--latest=false")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command",
        choices=[
            "validate", "setup", "checks", "test-cache-key", "build", "verify-ios-static",
            "verify-ios", "assemble", "publish",
        ],
    )
    parser.add_argument("--platform", choices=TARGETS)
    parser.add_argument("--parallel-tests", action="store_true", help="Run core test binaries concurrently")
    parser.add_argument("--shell", help="Read-only novel-sound source tree supplying the real FRB Dart bindings")
    parser.add_argument("--device", help="iOS device ID, or auto to boot an existing matching simulator")
    parser.add_argument("--team", help="Apple development team ID for signing the physical-device host")
    parser.add_argument(
        "--require-ios-runtime", action="store_true",
        help="Require simulator runtime handshake evidence while assembling",
    )
    args = parser.parse_args(argv)
    if args.command in ("verify-ios-static", "verify-ios"):
        if not args.platform or not args.platform.startswith("ios-") or not args.shell:
            parser.error(f"{args.command} requires an iOS --platform and --shell")
        if args.command == "verify-ios" and not args.device:
            parser.error("verify-ios requires --device")
        if args.command == "verify-ios-static":
            verify_ios_static(args.platform, args.shell)
        else:
            verify_ios(args.platform, args.shell, args.device, args.team)
    elif args.command in ("setup", "build"):
        if args.command == "build" and not args.platform:
            parser.error("build requires --platform")
        globals()[args.command](args.platform)
    elif args.command == "checks":
        checks(parallel=args.parallel_tests)
    elif args.command == "test-cache-key":
        test_cache_key()
    elif args.command == "assemble":
        assemble(args.require_ios_runtime)
    else:
        globals()[args.command]()


if __name__ == "__main__":
    main()
