#!/usr/bin/env python3
"""Build and publish this repository's versioned native core libraries."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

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


def require_apple_host():
    if sys.platform != "darwin" or not shutil.which("xcrun"):
        raise ValueError("iOS requires a macOS host with Xcode and the iOS SDK; no artifact was verified")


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


def checks():
    validate()
    check_format()
    run("cargo", "clippy", "--manifest-path", "rust/Cargo.toml", "--locked", "--all-targets", "--", "-D", "warnings")
    run("cargo", "test", "--manifest-path", "rust/Cargo.toml", "--locked")


def build(platform):
    validate()
    target, library, _ = TARGETS[platform]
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
        sdk = Path(env.get("ANDROID_HOME") or env["ANDROID_SDK_ROOT"])
        ndk = sdk / "ndk" / META["ndk_version"]
        run(sdk / "cmdline-tools/latest/bin/sdkmanager", f"ndk;{META['ndk_version']}")
        properties = (ndk / "source.properties").read_text(encoding="utf-8")
        if not re.search(r"^Pkg.Revision\s*=\s*" + re.escape(META["ndk_version"]) + r"\s*$", properties, re.M):
            raise ValueError("Unexpected Android NDK revision")
        tools = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin"
        prefix = "aarch64-linux-android" if platform == "android-arm64" else "armv7a-linux-androideabi"
        clang = tools / f"{prefix}{META['android_api']}-clang"
        env[f"CARGO_TARGET_{target.upper().replace('-', '_')}_LINKER"] = str(clang)
        env[f"CC_{target.replace('-', '_')}"] = str(clang)
        env[f"AR_{target.replace('-', '_')}"] = str(tools / "llvm-ar")
        toolchains["ndk"] = properties.strip()
        toolchains["clang"] = run(clang, "--version", capture=True)
    command = ["cargo", "rustc" if ios else "build", "--manifest-path", "rust/Cargo.toml",
               "--release", "--locked", "--target", target]
    if ios:
        command += ["--lib", "--crate-type", "staticlib"]
    run(*command, env=env)
    source = ROOT / "rust/target" / target / "release" / library
    if ios:
        arch = "x86_64" if platform == "ios-sim-x86_64" else "arm64"
        if run("xcrun", "lipo", "-archs", source, capture=True) != arch:
            raise ValueError(f"Unexpected iOS archive architecture: {platform}")
        # Match rustc's LLVM when inspecting compiler_builtins archive members;
        # Xcode's nm cannot parse newer LLVM bitcode even with Rust LTO disabled.
        sysroot = Path(run("rustc", "--print", "sysroot", capture=True))
        host = re.search(r"^host: (.+)$", toolchains["rustc"], re.M)[1]
        nm = sysroot / "lib/rustlib" / host / "bin/llvm-nm"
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
        headers = run(tools / "llvm-readelf", "-lW", source, capture=True)
        alignments = [int(line.split()[-1], 16) for line in headers.splitlines() if line.strip().startswith("LOAD ")]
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
    return item


def verify_ios(platform, shell, device, team):
    validate()
    require_apple_host()
    # Import lazily so ordinary core builds need neither Flutter nor the shell.
    from verify_ios import verify
    folder = ROOT / "dist" / platform
    item = artifact_metadata(folder, platform)
    item.pop("ios_validation", None)
    write_json(folder / "metadata.json", item)
    with tempfile.TemporaryDirectory(prefix="novel-core-ios-") as temporary:
        item["ios_validation"] = verify(
            ROOT, META, folder / filename(platform), platform, Path(shell).resolve(), device,
            Path(temporary), IOS_SYMBOLS, folder / "ios-validation.log", team,
        )
    if digest(folder / filename(platform)) != item["sha256"]:
        raise ValueError("iOS archive changed during host verification")
    write_json(folder / "metadata.json", item)


def require_ios_validation(item, platform, items):
    if not platform.startswith("ios-"):
        return
    toolchains = item["toolchains"]
    arch = "x86_64" if platform == "ios-sim-x86_64" else "arm64"
    allowed = {"2", "IOS"} if platform == "ios-arm64" else {"7", "IOSSIMULATOR"}
    if (toolchains.get("archive_arch") != arch
            or set(toolchains.get("ffi_symbols", [])) != set(IOS_SYMBOLS)
            or not toolchains.get("macho_platforms")
            or not set(toolchains["macho_platforms"]) <= allowed
            or toolchains.get("deployment_target") != META["ios_deployment_target"]):
        raise ValueError(f"iOS archive checks missing or incompatible: {platform}")
    if platform == "ios-arm64":
        simulators = []
        for simulator in ("ios-sim-arm64", "ios-sim-x86_64"):
            other = items[simulator]
            if any(other[key] != item[key] for key in ("core_commit", "rust_tree", "app_version")):
                raise ValueError(f"Simulator evidence is not from the device archive's source: {simulator}")
            require_ios_validation(other, simulator, items)
            simulators.append({"platform": simulator, "file": other["file"], "sha256": other["sha256"]})
        return {
            "method": "simulator-same-source", "physical_device_runtime_verified": False,
            "platform": platform, "sha256": item["sha256"],
            "core_commit": item["core_commit"], "rust_tree": item["rust_tree"], "simulators": simulators,
        }
    verification = item.get("ios_validation", {})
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
            or result.get("arch") != ("x86_64" if platform == "ios-sim-x86_64" else "arm64")
            or device.get("targetPlatform") != "ios"
            or device.get("emulator") != platform.startswith("ios-sim-")
            or not device.get("id")):
        raise ValueError(f"iOS host load/version verification missing or stale: {platform}; Release blocked")
    bindings = verification.get("shell_binding_sha256", {})
    log = ROOT / "incoming" / f"core-{platform}" / "ios-validation.log"
    if (verification.get("shell_commit") != META["app_commit"]
            or verification.get("flutter", {}).get("frameworkVersion") != META["ios_smoke_flutter_version"]
            or set(bindings) != {"api.dart", "frb_generated.dart", "frb_generated.io.dart"}
            or any(not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value)
                   for value in bindings.values())
            or not log.is_file() or verification.get("log_sha256") != digest(log)):
        raise ValueError(f"iOS host provenance or log checksum missing or mismatched: {platform}; Release blocked")
    return verification


def incoming_metadata():
    items = {platform: artifact_metadata(ROOT / "incoming" / f"core-{platform}", platform)
             for platform in TARGETS}
    for platform, item in items.items():
        require_ios_validation(item, platform, items)
    return items


def assemble():
    validate()
    items = incoming_metadata()
    out = ROOT / "release-assets"
    out.mkdir(exist_ok=False)
    for platform in TARGETS:
        source = ROOT / "incoming" / f"core-{platform}" / filename(platform)
        shutil.copyfile(source, out / source.name)
    write_json(ROOT / "assembly-metadata.json", {
        "core_commit": run("git", "rev-parse", "HEAD", capture=True), "app_version": VERSION,
        "libraries": [{"platform": platform, "file": item["file"], "sha256": item["sha256"],
                       "bytes": item["bytes"]} for platform, item in items.items()],
        "ios_validation": {platform: require_ios_validation(item, platform, items)
                           for platform, item in items.items() if platform.startswith("ios-")},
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
    repo = os.environ["GITHUB_REPOSITORY"]
    details = json.loads(run("gh", "api", f"repos/{repo}", capture=True))
    if repo != "ch6vip/novel-core" or not details["private"]:
        raise ValueError("Release destination must be the private novel-core repository")
    existing = json.loads(run("gh", "api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100", capture=True))
    if any(item["tag_name"] == TAG for page in existing for item in page):
        raise ValueError("Refusing to overwrite an existing Release")
    run("gh", "release", "create", TAG, "--repo", repo, "--verify-tag", "--draft", "--latest=false",
        f"--prerelease={str(META.get('prerelease', False)).lower()}",
        "--title", f"Core for App {VERSION}", "--notes", f"Private native core for App {VERSION}.")
    for asset in assets:
        run("gh", "release", "upload", TAG, asset, "--repo", repo)
    run("gh", "release", "edit", TAG, "--repo", repo, "--draft=false", "--latest=false")


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("command", choices=["validate", "setup", "checks", "build", "verify-ios", "assemble", "publish"])
parser.add_argument("--platform", choices=TARGETS)
parser.add_argument("--shell", help="Read-only novel-sound source tree supplying the real FRB Dart bindings")
parser.add_argument("--device", help="iOS device ID, or auto to boot an existing matching simulator")
parser.add_argument("--team", help="Apple development team ID for signing the physical-device host")
args = parser.parse_args()
if args.command == "verify-ios":
    if not args.platform or not args.platform.startswith("ios-") or not args.shell or not args.device:
        parser.error("verify-ios requires an iOS --platform, --shell and --device")
    verify_ios(args.platform, args.shell, args.device, args.team)
elif args.command in ("setup", "build"):
    if args.command == "build" and not args.platform:
        parser.error("build requires --platform")
    globals()[args.command](args.platform)
else:
    globals()[args.command]()
