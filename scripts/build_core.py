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
}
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
    args = ["rustup", "toolchain", "install", META["rust_toolchain"], "--profile", "minimal",
            "--component", "rustfmt", "--component", "clippy"]
    if platform:
        args += ["--target", TARGETS[platform][0]]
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
    toolchains = {"rustc": run("rustc", "--version", "--verbose", capture=True)}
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
    run("cargo", "build", "--manifest-path", "rust/Cargo.toml", "--release", "--locked", "--target", target, env=env)
    source = ROOT / "rust/target" / target / "release" / library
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


def assemble():
    validate()
    commit = run("git", "rev-parse", "HEAD", capture=True)
    out = ROOT / "release-assets"
    out.mkdir(exist_ok=False)
    artifacts = []
    for platform in TARGETS:
        folder = ROOT / "incoming" / f"core-{platform}"
        item = json.loads((folder / "metadata.json").read_text(encoding="utf-8"))
        source = folder / filename(platform)
        if (item["platform"], item["target"], item["file"], item["core_commit"],
            item["app_version"], item["rust_tree"], item["sha256"], item["bytes"]) != (
                platform, TARGETS[platform][0], source.name, commit, VERSION,
                META["rust_tree"], digest(source), source.stat().st_size):
            raise ValueError(f"Artifact identity or checksum mismatch: {platform}")
        shutil.copyfile(source, out / source.name)
        artifacts.append(item)
    manifest = {"schema": 1, **META, "core_commit": commit, "tag": TAG,
                "workflow_run_id": os.environ["GITHUB_RUN_ID"], "artifacts": artifacts}
    write_json(out / "manifest.json", manifest)
    (out / "SHA256SUMS").write_text("".join(f"{item['sha256']}  {item['file']}\n" for item in artifacts), encoding="utf-8")


def publish():
    validate()
    if os.environ.get("GITHUB_REF_TYPE") != "tag":
        raise ValueError("Publishing is restricted to exact version tags")
    repo = os.environ["GITHUB_REPOSITORY"]
    details = json.loads(run("gh", "api", f"repos/{repo}", capture=True))
    if repo != "ch6vip/novel-core" or not details["private"]:
        raise ValueError("Release destination must be the private novel-core repository")
    existing = json.loads(run("gh", "api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100", capture=True))
    if any(item["tag_name"] == TAG for page in existing for item in page):
        raise ValueError("Refusing to overwrite an existing Release")
    run("gh", "release", "create", TAG, "--repo", repo, "--verify-tag", "--draft", "--latest=false",
        "--title", f"Core for App {VERSION}", "--notes", f"Private native core for App {VERSION}. Source and checksums: manifest.json and SHA256SUMS.")
    for asset in sorted((ROOT / "release-assets").iterdir()):
        run("gh", "release", "upload", TAG, asset, "--repo", repo)
    run("gh", "release", "edit", TAG, "--repo", repo, "--draft=false", "--latest=false")


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("command", choices=["validate", "setup", "checks", "build", "assemble", "publish"])
parser.add_argument("--platform", choices=TARGETS)
args = parser.parse_args()
if args.command in ("setup", "build"):
    if args.command == "build" and not args.platform:
        parser.error("build requires --platform")
    globals()[args.command](args.platform)
else:
    globals()[args.command]()
