#!/usr/bin/env python3
"""Build, validate, publish, and sync novel-core from Codemagic."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from urllib.parse import quote


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import build_core
import sync_core_release
from core_repository import CORE_REPOSITORY, CORE_REPOSITORY_ALIASES, CORE_REPOSITORY_ID


CODEMAGIC_DIR = ROOT / ".ci-state"
STATE_PATH = CODEMAGIC_DIR / "state.json"
REPORT_PATH = ROOT / "codemagic-report.json"
TOOLS_ROOT = Path.home() / ".codemagic-tools"
VENV = TOOLS_ROOT / "venv"
LLVM_BIN = Path("/opt/homebrew/opt/llvm@20/bin")
LLD_BIN = Path("/opt/homebrew/opt/lld@20/bin")
RUSTUP_INIT_URL = (
    "https://static.rust-lang.org/rustup/archive/1.29.3/"
    "aarch64-apple-darwin/rustup-init"
)
RUSTUP_INIT_SHA256 = "63752a1919a3a4793173ec70f8f212621a7ce38ba6a246095984482f4de20f9f"
PYTHON_TOOLS = {
    "cargo-xwin": "0.25.0",
    "cargo-zigbuild": "0.25.0",
    "ziglang": "0.17.1",
}
CORE_TOKEN_ENV = "NOVEL_CORE_RELEASE_TOKEN"
SYNC_TOKEN_ENV = "NOVEL_SOUND_SYNC_TOKEN"
CAPTURED_TOKENS = {}
PLATFORMS = (
    "linux-x86_64",
    "windows-x64",
    "android-arm64",
    "android-armv7",
    "macos-arm64",
    "macos-x86_64",
    "ios-arm64",
    "ios-sim-arm64",
    "ios-sim-x86_64",
)


def utc_now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def tool_env(extra=None):
    env = os.environ.copy()
    paths = [
        str(Path.home() / ".cargo" / "bin"),
        str(VENV / "bin"),
        str(LLD_BIN),
        str(LLVM_BIN),
        "/opt/homebrew/bin",
    ]
    existing = env.get("PATH", "")
    env["PATH"] = os.pathsep.join(paths + ([existing] if existing else []))
    env.setdefault("RUSTUP_HOME", str(Path.home() / ".rustup"))
    env.setdefault("CARGO_HOME", str(Path.home() / ".cargo"))
    if extra:
        env.update(extra)
    return env


def run(args, *, env=None, cwd=None, capture=False):
    arguments = [str(arg) for arg in args]
    print("+ " + " ".join(arguments), flush=True)
    completed = subprocess.run(
        arguments,
        cwd=cwd,
        env=env,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
        check=False,
    )
    if completed.returncode:
        detail = "\n".join(
            value.strip()
            for value in (completed.stdout, completed.stderr)
            if value and value.strip()
        )
        raise RuntimeError(
            f"command failed ({completed.returncode}): {' '.join(arguments[:4])}"
            + (f"\n{detail}" if detail else "")
        )
    return completed.stdout.strip() if capture else ""


def run_python(script, *args, env=None):
    return run([sys.executable, str(ROOT / script), *args], env=env, cwd=ROOT)


def load_state():
    if not STATE_PATH.is_file():
        return {"stages": []}
    return json.loads(STATE_PATH.read_text(encoding="utf-8"))


def write_json(path, payload):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
        newline="\n",
    )


def run_stage(name, action):
    state = load_state()
    started_at = utc_now()
    started = time.monotonic()
    try:
        result = action()
    except Exception as error:
        state.setdefault("stages", []).append({
            "name": name,
            "started_at": started_at,
            "duration_seconds": round(time.monotonic() - started, 3),
            "status": "failed",
            "error": str(error).splitlines()[0] if str(error) else type(error).__name__,
        })
        write_json(STATE_PATH, state)
        raise
    duration = round(time.monotonic() - started, 3)
    state.setdefault("stages", []).append({
        "name": name,
        "started_at": started_at,
        "duration_seconds": duration,
        "status": "passed",
    })
    if isinstance(result, dict):
        state.setdefault("details", {}).update(result)
    write_json(STATE_PATH, state)


def assert_free_machine():
    if sys.platform != "darwin" or platform.machine() != "arm64":
        raise ValueError("novel-core Codemagic builds require an Apple Silicon macOS runner")
    brand = run(["sysctl", "-n", "machdep.cpu.brand_string"], capture=True)
    if not brand.startswith("Apple M2"):
        raise ValueError(
            "free-minute policy requires Codemagic mac_mini_m2; "
            f"refusing to continue on {brand!r}"
        )
    return brand


def verify_checkout_context():
    assert_free_machine()
    slug = os.environ.get("CM_REPO_SLUG", "")
    if slug not in CORE_REPOSITORY_ALIASES:
        raise ValueError(f"Codemagic app must build {CORE_REPOSITORY}, got {slug!r}")
    head = run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture=True)
    cm_commit = os.environ.get("CM_COMMIT")
    if cm_commit and cm_commit != head:
        raise ValueError(f"Codemagic commit {cm_commit} differs from local HEAD {head}")
    build_core.validate()
    return {
        "commit": head,
        "repository": CORE_REPOSITORY,
        "branch": os.environ.get("CM_BRANCH") or None,
    }


def capture_token_env():
    captured = {}
    for name in (CORE_TOKEN_ENV, SYNC_TOKEN_ENV):
        value = os.environ.pop(name, None)
        if value:
            captured[name] = value
    CAPTURED_TOKENS.clear()
    CAPTURED_TOKENS.update(captured)


def captured_token(name):
    value = CAPTURED_TOKENS.get(name)
    if value is None:
        value = os.environ.get(name)
    return value


def core_github_env():
    token = captured_token(CORE_TOKEN_ENV)
    if not token:
        raise ValueError(f"{CORE_TOKEN_ENV} must be configured as a Codemagic secret")
    return tool_env({"GH_TOKEN": token})


def sync_github_env():
    token = captured_token(SYNC_TOKEN_ENV)
    if not token:
        raise ValueError(f"{SYNC_TOKEN_ENV} must be configured as a Codemagic secret")
    return tool_env({"GH_TOKEN": token})


def gh_json(args, env):
    output = run(["gh", *args], env=env, capture=True)
    try:
        return json.loads(output) if output else []
    except json.JSONDecodeError as error:
        raise ValueError(f"gh returned invalid JSON for {args[:2]}: {error}") from error


def verify_core_identity(env):
    details = gh_json(["api", f"repos/{CORE_REPOSITORY}"], env)
    if (
        details.get("id") != CORE_REPOSITORY_ID
        or details.get("full_name") not in CORE_REPOSITORY_ALIASES
    ):
        raise ValueError(
            f"Unexpected GitHub repository identity for {CORE_REPOSITORY}: "
            f"{details.get('full_name')!r}/{details.get('id')!r}"
        )
    return details


def remote_tag_commit(tag, env):
    encoded = quote(tag, safe="")
    ref = gh_json(
        ["api", f"repos/{CORE_REPOSITORY}/git/ref/tags/{encoded}"],
        env,
    )
    target = ref.get("object", {})
    for _ in range(5):
        object_type = target.get("type")
        object_sha = target.get("sha")
        if object_type == "commit" and isinstance(object_sha, str):
            return object_sha
        if object_type != "tag" or not isinstance(object_sha, str):
            raise ValueError(f"Tag {tag} does not resolve to a commit")
        target = gh_json(
            ["api", f"repos/{CORE_REPOSITORY}/git/tags/{object_sha}"],
            env,
        ).get("object", {})
    raise ValueError(f"Tag {tag} has an overlong tag-object chain")


def release_exists(tag, env):
    completed = subprocess.run(
        [
            "gh",
            "api",
            f"repos/{CORE_REPOSITORY}/releases/tags/{quote(tag, safe='')}",
        ],
        env=env,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if completed.returncode == 0:
        return True
    detail = (completed.stderr or completed.stdout).lower()
    if "http 404" in detail or "not found" in detail:
        return False
    raise RuntimeError(
        f"Could not check existing Release {tag}: {detail.strip()}"
    )


def ensure_local_tag(tag, expected_commit, env):
    local = subprocess.run(
        ["git", "-C", str(ROOT), "rev-parse", "-q", "--verify", f"refs/tags/{tag}^{{commit}}"],
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if local.returncode == 0:
        if local.stdout.strip() != expected_commit:
            raise ValueError(f"Local tag {tag} disagrees with GitHub")
        return
    run(
        [
            "git",
            "-C",
            str(ROOT),
            "-c",
            "credential.helper=",
            "-c",
            "credential.https://github.com.helper=!gh auth git-credential",
            "fetch",
            "--depth=1",
            f"https://github.com/{CORE_REPOSITORY}.git",
            f"+refs/tags/{tag}:refs/tags/{tag}",
        ],
        env=env,
    )
    actual = run(
        ["git", "-C", str(ROOT), "rev-parse", f"refs/tags/{tag}^{{commit}}"],
        capture=True,
    )
    if actual != expected_commit:
        raise ValueError(f"Fetched tag {tag} does not point to {expected_commit}")


def validate_release_request(tag):
    if not tag:
        raise ValueError("release_tag input is required for release builds")
    if tag != build_core.TAG:
        raise ValueError(
            f"release_tag {tag!r} must exactly match release.json tag {build_core.TAG!r}"
        )
    core_env = core_github_env()
    verify_core_identity(core_env)
    head = run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture=True)
    tag_commit = remote_tag_commit(tag, core_env)
    if tag_commit != head:
        raise ValueError(
            f"GitHub tag {tag} points to {tag_commit}, but Codemagic built {head}"
        )
    ensure_local_tag(tag, tag_commit, core_env)
    if release_exists(tag, core_env):
        raise ValueError(f"Release {tag} already exists; refusing to rebuild or overwrite it")
    return {
        "release_tag": tag,
        "tag_commit": tag_commit,
        "core_credentials_ready": True,
    }


def validate_sync_target(sync_env):
    sound = gh_json(["api", "repos/ch6vip/novel-sound"], sync_env)
    if sound.get("full_name") != "ch6vip/novel-sound":
        raise ValueError("NOVEL_SOUND_SYNC_TOKEN cannot access ch6vip/novel-sound")


def download_rustup():
    rustup = Path.home() / ".cargo" / "bin" / "rustup"
    if rustup.is_file():
        return rustup
    destination = Path.home() / ".cache" / "novel-core" / "rustup-init"
    destination.parent.mkdir(parents=True, exist_ok=True)
    run(
        [
            "curl",
            "--fail",
            "--location",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--silent",
            "--show-error",
            "--output",
            str(destination),
            RUSTUP_INIT_URL,
        ],
        env=tool_env(),
    )
    if sha256(destination) != RUSTUP_INIT_SHA256:
        destination.unlink()
        raise ValueError("rustup-init checksum mismatch")
    destination.chmod(0o755)
    run(
        [
            destination,
            "-y",
            "--profile",
            "minimal",
            "--default-toolchain",
            "none",
            "--no-modify-path",
        ],
        env=tool_env({"RUSTUP_INIT_SKIP_PATH_CHECK": "yes"}),
    )
    if not rustup.is_file():
        raise ValueError("rustup installation did not create ~/.cargo/bin/rustup")
    return rustup


def ensure_llvm():
    brew = shutil.which("brew") or "/opt/homebrew/bin/brew"
    if not Path(brew).is_file():
        raise ValueError("Homebrew is required to install llvm@20 and lld@20")
    env = tool_env({
        "HOMEBREW_NO_AUTO_UPDATE": "1",
        "HOMEBREW_NO_INSTALL_CLEANUP": "1",
        "HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK": "1",
    })
    for formula in ("llvm@20", "lld@20"):
        listed = subprocess.run(
            [brew, "list", "--versions", formula],
            env=env,
            text=True,
            encoding="utf-8",
            errors="replace",
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        if listed.returncode != 0 or not listed.stdout.strip():
            run([brew, "install", formula], env=env)
    for formula, tools_dir, tools in (
        ("llvm@20", LLVM_BIN, ("clang-cl", "llvm-lib")),
        ("lld@20", LLD_BIN, ("lld-link",)),
    ):
        for tool in tools:
            if not (tools_dir / tool).is_file():
                raise ValueError(
                    f"{formula} did not provide {tools_dir / tool}"
                )


def ensure_python_tools():
    if not (VENV / "bin" / "python").is_file():
        run([sys.executable, "-m", "venv", str(VENV)])
    script = (
        "import importlib.metadata as m, json; "
        "names=('cargo-xwin','cargo-zigbuild','ziglang'); "
        "print(json.dumps({n: m.version(n) for n in names}))"
    )
    installed = {}
    check = subprocess.run(
        [str(VENV / "bin" / "python"), "-c", script],
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if check.returncode == 0:
        installed = json.loads(check.stdout)
    if installed != PYTHON_TOOLS:
        run(
            [
                str(VENV / "bin" / "python"),
                "-m",
                "pip",
                "install",
                "--disable-pip-version-check",
                "--no-input",
                "--progress-bar",
                "off",
                *[f"{name}=={version}" for name, version in PYTHON_TOOLS.items()],
            ],
            env=tool_env(),
        )


def bootstrap():
    machine = assert_free_machine()
    download_rustup()
    ensure_llvm()
    ensure_python_tools()
    env = tool_env()
    tools = {
        "rustup": run(["rustup", "--version"], env=env, capture=True),
        "cargo_xwin": run(["cargo-xwin", "--version"], env=env, capture=True),
        "cargo_zigbuild": run(["cargo-zigbuild", "--version"], env=env, capture=True),
        "zig": run(["zig", "version"], env=env, capture=True),
        "clang_cl": run(["clang-cl", "--version"], env=env, capture=True),
        "lld_link": run(["lld-link", "--version"], env=env, capture=True),
    }
    targets = [target for target, _, _ in build_core.TARGETS.values()]
    run(
        [
            "rustup",
            "toolchain",
            "install",
            build_core.META["rust_toolchain"],
            "--profile",
            "minimal",
            "--component",
            "rustfmt",
            "--component",
            "clippy",
            "--component",
            "llvm-tools-preview",
            *[value for target in targets for value in ("--target", target)],
        ],
        env=env,
    )
    tools["rustc"] = run(["rustc", "--version", "--verbose"], env=env, capture=True)
    return {"machine": machine, "tools": tools}


def fetch_ios_shell():
    app_repository = build_core.META["app_repository"]
    app_commit = build_core.META["app_commit"]
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", app_repository):
        raise ValueError("release.json app_repository is invalid")
    if not re.fullmatch(r"[0-9a-f]{40}", app_commit):
        raise ValueError("release.json app_commit is invalid")
    shell = ROOT / ".ios-shell"
    if shell.exists():
        head = run(["git", "-C", str(shell), "rev-parse", "HEAD"], capture=True)
        if head != app_commit:
            raise ValueError(f".ios-shell is at {head}, expected {app_commit}")
        return {"ios_shell_commit": head}
    temporary = Path(tempfile.mkdtemp(prefix="novel-core-ios-shell-"))
    repository = f"https://github.com/{app_repository}.git"
    try:
        run(["git", "clone", "--filter=blob:none", "--no-checkout", "--depth", "1",
             repository, temporary], env=tool_env())
        run(["git", "-C", temporary, "fetch", "--depth", "1", "origin", app_commit],
            env=tool_env())
        run(["git", "-C", temporary, "sparse-checkout", "init", "--cone"])
        run(["git", "-C", temporary, "sparse-checkout", "set", "lib/src/rust"])
        run(["git", "-C", temporary, "switch", "--detach", "FETCH_HEAD"])
        actual = run(["git", "-C", temporary, "rev-parse", "HEAD"], capture=True)
        if actual != app_commit:
            raise ValueError(f"Pinned shell commit resolved to {actual}, expected {app_commit}")
        shutil.move(str(temporary), shell)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)
    return {"ios_shell_commit": app_commit}


def checks():
    env = tool_env()
    run_python("scripts/test_build_core.py", env=env)
    run_python("scripts/test_codemagic.py", env=env)
    run_python("scripts/test_sync_core_release.py", env=env)
    run_python("scripts/build_core.py", "checks", env=env)
    return {}


def build_all():
    assert_free_machine()
    env = tool_env()
    built = []
    for platform_key in PLATFORMS:
        started = time.monotonic()
        run_python(
            "scripts/build_core.py", "setup", "--platform", platform_key, env=env
        )
        run_python(
            "scripts/build_core.py", "build", "--platform", platform_key, env=env
        )
        if platform_key.startswith("ios-"):
            run_python(
                "scripts/build_core.py",
                "verify-ios-static",
                "--platform",
                platform_key,
                "--shell",
                ".ios-shell",
                env=env,
            )
        metadata = json.loads(
            (ROOT / "dist" / platform_key / "metadata.json").read_text(encoding="utf-8")
        )
        built.append({
            "platform": platform_key,
            "duration_seconds": round(time.monotonic() - started, 3),
            "sdk_version": metadata.get("toolchains", {}).get("sdk_version"),
            "binary": metadata.get("toolchains", {}).get("binary"),
        })
    incoming = ROOT / "incoming"
    incoming.mkdir(exist_ok=False)
    for platform_key in PLATFORMS:
        shutil.copytree(
            ROOT / "dist" / platform_key,
            incoming / f"core-{platform_key}",
        )
    run_python("scripts/build_core.py", "assemble", env=env)
    return {"platforms": built}


def publish_release(tag):
    verify_checkout_context()
    details = validate_release_request(tag)
    core_env = core_github_env()
    sync_env = sync_github_env()
    validate_sync_target(sync_env)
    old = {
        key: os.environ.get(key)
        for key in (
            "GH_TOKEN",
            "GITHUB_REPOSITORY",
            "GITHUB_REF_TYPE",
            "GITHUB_REF_NAME",
        )
    }
    try:
        os.environ["GH_TOKEN"] = core_env["GH_TOKEN"]
        os.environ["GITHUB_REPOSITORY"] = CORE_REPOSITORY
        os.environ["GITHUB_REF_TYPE"] = "tag"
        os.environ["GITHUB_REF_NAME"] = tag
        build_core.publish()
        metadata = sync_core_release.fetch_release(
            tag, ROOT / "incoming-sync"
        )
        os.environ["GH_TOKEN"] = sync_env["GH_TOKEN"]
        result = sync_core_release.sync_release(
            tag,
            metadata,
            ROOT / "incoming-sync" / "assets",
            ROOT,
        )
    finally:
        for key, value in old.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
    result = {
        "tag_commit": details["tag_commit"],
        "sync": result,
    }
    return result


def summarize():
    state = load_state()
    assets = []
    for platform_key in PLATFORMS:
        folder = ROOT / "incoming" / f"core-{platform_key}"
        metadata = json.loads((folder / "metadata.json").read_text(encoding="utf-8"))
        asset = ROOT / "release-assets" / metadata["file"]
        assets.append({
            "platform": platform_key,
            "file": metadata["file"],
            "bytes": metadata["bytes"],
            "sha256": metadata["sha256"],
            "matched": asset.is_file() and sha256(asset) == metadata["sha256"],
        })
    if any(not asset["matched"] for asset in assets):
        raise ValueError("assembled release assets do not match incoming metadata")
    report = {
        "provider": "".join(("code", "magic")),
        "build_id": os.environ.get("CM_BUILD_ID"),
        "workflow": os.environ.get("CORE_CODEMAGIC_WORKFLOW"),
        "repository": CORE_REPOSITORY,
        "commit": run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture=True),
        "release_tag": state.get("details", {}).get("release_tag"),
        "sync": state.get("details", {}).get("sync"),
        "machine": state.get("details", {}).get("machine"),
        "tools": state.get("details", {}).get("tools", {}),
        "stages": state.get("stages", []),
        "platforms": state.get("details", {}).get("platforms", []),
        "assets": assets,
        "assembly_metadata_sha256": sha256(ROOT / "assembly-metadata.json"),
    }
    write_json(REPORT_PATH, report)
    return {"report": str(REPORT_PATH), "assets": len(assets)}


def dispatch(args):
    if args.command == "preflight":
        if args.tag:
            run_stage("preflight", lambda: {
                **verify_checkout_context(),
                **validate_release_request(args.tag),
            })
        else:
            run_stage("preflight", verify_checkout_context)
    elif args.command == "bootstrap":
        run_stage("bootstrap", bootstrap)
    elif args.command == "fetch-shell":
        run_stage("fetch-shell", fetch_ios_shell)
    elif args.command == "checks":
        run_stage("checks", checks)
    elif args.command == "build":
        run_stage("build", build_all)
    elif args.command == "publish":
        if not args.tag:
            raise ValueError("publish requires --tag")
        run_stage("publish", lambda: publish_release(args.tag))
    elif args.command == "summarize":
        run_stage("summarize", summarize)


def main(argv=None):
    capture_token_env()
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    for command in (
        "bootstrap",
        "fetch-shell",
        "checks",
        "build",
        "summarize",
    ):
        subparsers.add_parser(command)
    preflight = subparsers.add_parser("preflight")
    preflight.add_argument("--tag")
    publish = subparsers.add_parser("publish")
    publish.add_argument("--tag", required=True)
    args = parser.parse_args(argv)
    dispatch(args)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
