#!/usr/bin/env python3
"""Publish a private core Release as a reviewable novel-sound pull request."""

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from urllib.parse import quote


ROOT = Path(__file__).resolve().parents[1]
CORE_REPOSITORY = "ch6vip/novel-core"
TARGET_BRANCH = "master"
PLATFORM_EXTENSIONS = {
    "android-arm64": "so",
    "android-armv7": "so",
    "windows-x64": "dll",
    "linux-x86_64": "so",
    "macos-arm64": "dylib",
    "macos-x86_64": "dylib",
    "ios-arm64": "a",
    "ios-sim-arm64": "a",
    "ios-sim-x86_64": "a",
}
VERSION_PART = r"(?:0|[1-9]\d*)"
VERSION_RE = re.compile(
    rf"^({VERSION_PART})\.({VERSION_PART})\.({VERSION_PART})\+({VERSION_PART})$"
)
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
PR_TITLE_PREFIX = "build(core): sync fqapi_core "


class SyncError(RuntimeError):
    pass


@dataclass(frozen=True)
class ReleaseInfo:
    tag: str
    version: str
    body: str
    assets: dict


def run(args, cwd=None, env=None, capture=True):
    result = subprocess.run(
        [str(arg) for arg in args],
        cwd=cwd,
        env=env,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
        check=False,
    )
    if result.returncode:
        detail = (result.stderr or result.stdout or "").strip()
        raise SyncError(f"{' '.join(map(str, args[:3]))} failed: {detail}")
    return result.stdout.strip() if capture else ""


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def version_tuple(version):
    match = VERSION_RE.fullmatch(version)
    if not match:
        raise SyncError(f"Unsupported App/core version: {version!r}")
    return tuple(int(part) for part in match.groups())


def version_name(version):
    major, minor, patch, _build = version_tuple(version)
    return f"{major}.{minor}.{patch}"


def version_label(version):
    major, minor, patch, build = version_tuple(version)
    return f"{major}.{minor}.{patch} ({build})"


def version_slug(version):
    major, minor, patch, build = version_tuple(version)
    return f"{major}.{minor}.{patch}-build-{build}"


def parse_tag(tag):
    if not tag.startswith("core-v"):
        raise SyncError(f"Expected a core-v* Release tag, got {tag!r}")
    version = tag.removeprefix("core-v")
    version_tuple(version)
    return version


def asset_filename(version, platform):
    return f"fqapi_core-{version}-{platform}.{PLATFORM_EXTENSIONS[platform]}"


def expected_asset_names(version):
    return {
        asset_filename(version, platform): platform
        for platform in PLATFORM_EXTENSIONS
    }


def validate_release_payload(payload, expected_tag):
    if not isinstance(payload, dict):
        raise SyncError("Release metadata is not a JSON object")
    version = parse_tag(expected_tag)
    if payload.get("tag_name") != expected_tag:
        raise SyncError(
            f"Release tag mismatch: expected {expected_tag}, got {payload.get('tag_name')!r}"
        )
    if payload.get("draft") is not False or not payload.get("published_at"):
        raise SyncError("Only a published, non-draft core Release can be synchronized")
    expected = expected_asset_names(version)
    entries = payload.get("assets")
    if not isinstance(entries, list):
        raise SyncError("Release metadata does not contain an asset list")
    assets = {}
    for entry in entries:
        if not isinstance(entry, dict):
            raise SyncError("Release asset metadata is malformed")
        name = entry.get("name")
        if name in assets:
            raise SyncError(f"Duplicate Release asset: {name}")
        assets[name] = entry
    if set(assets) != set(expected):
        missing = sorted(set(expected) - set(assets))
        extra = sorted(set(assets) - set(expected))
        raise SyncError(
            f"Release asset set mismatch: missing={missing}, unexpected={extra}"
        )
    normalized = {}
    for name in expected:
        entry = assets[name]
        size = entry.get("size")
        digest = entry.get("digest")
        state = entry.get("state")
        if not isinstance(size, int) or size <= 0:
            raise SyncError(f"Release asset has no valid size: {name}")
        if not isinstance(digest, str) or not digest.startswith("sha256:"):
            raise SyncError(f"Release asset has no GitHub SHA-256 digest: {name}")
        expected_digest = digest.removeprefix("sha256:")
        if not SHA256_RE.fullmatch(expected_digest):
            raise SyncError(f"Release asset has an invalid SHA-256 digest: {name}")
        if state is not None and state != "uploaded":
            raise SyncError(f"Release asset is not uploaded: {name} ({state})")
        normalized[name] = {
            "name": name,
            "size": size,
            "digest": digest,
            "expected_sha256": expected_digest,
        }
    body = payload.get("body")
    if not isinstance(body, str):
        body = ""
    return ReleaseInfo(expected_tag, version, body, normalized)


def validate_downloaded_assets(release, assets_dir):
    assets_dir = Path(assets_dir)
    entries = list(assets_dir.iterdir())
    if any(path.is_symlink() or not path.is_file() for path in entries):
        raise SyncError("Downloaded assets directory contains a non-file entry")
    actual = {path.name for path in entries}
    expected = set(release.assets)
    if actual != expected:
        raise SyncError(
            f"Downloaded asset set mismatch: missing={sorted(expected - actual)}, "
            f"unexpected={sorted(actual - expected)}"
        )
    result = {}
    for name in sorted(expected):
        path = assets_dir / name
        metadata = release.assets[name]
        actual_size = path.stat().st_size
        actual_sha = sha256(path)
        if actual_size != metadata["size"]:
            raise SyncError(
                f"Downloaded size mismatch for {name}: {actual_size} != {metadata['size']}"
            )
        if actual_sha != metadata["expected_sha256"]:
            raise SyncError(f"Downloaded SHA-256 mismatch for {name}")
        result[name] = path
    return result


def load_bundle(metadata_path, assets_dir, expected_tag):
    payload = json.loads(Path(metadata_path).read_text(encoding="utf-8"))
    release = validate_release_payload(payload, expected_tag)
    return release, validate_downloaded_assets(release, assets_dir)


def fetch_release(tag, output_dir, release_repo=CORE_REPOSITORY):
    parse_tag(tag)
    output_dir = Path(output_dir)
    if output_dir.exists() and any(output_dir.iterdir()):
        raise SyncError(f"Fetch output directory must be empty: {output_dir}")
    payload = json.loads(
        run(
            [
                "gh",
                "api",
                f"repos/{release_repo}/releases/tags/{quote(tag, safe='')}",
            ]
        )
    )
    release = validate_release_payload(payload, tag)
    output_dir.mkdir(parents=True, exist_ok=True)
    assets_dir = output_dir / "assets"
    assets_dir.mkdir()
    run(
        [
            "gh",
            "release",
            "download",
            tag,
            "--repo",
            release_repo,
            "--dir",
            assets_dir,
        ]
    )
    validate_downloaded_assets(release, assets_dir)
    metadata_path = output_dir / "release-metadata.json"
    metadata_path.write_text(
        json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    print(f"Fetched and verified {len(release.assets)} assets for {tag}.")
    return metadata_path


def read_text(path):
    with Path(path).open("r", encoding="utf-8", newline="") as source:
        return source.read()


def write_text(path, text):
    with Path(path).open("w", encoding="utf-8", newline="") as target:
        target.write(text)


def with_line_endings(raw, transform):
    crlf = "\r\n" in raw
    normalized = raw.replace("\r\n", "\n")
    transformed = transform(normalized)
    return transformed.replace("\n", "\r\n") if crlf else transformed


def parse_app_version(root):
    pubspec = read_text(Path(root) / "pubspec.yaml").replace("\r\n", "\n")
    values = re.findall(r"(?m)^version:[ \t]*(\S+)[ \t]*$", pubspec)
    if len(values) != 1:
        raise SyncError("pubspec.yaml must contain exactly one App version")
    version_tuple(values[0])
    return values[0]


def patch_pubspec(raw, version):
    count = 0

    def replace(match):
        nonlocal count
        count += 1
        return f"version: {version}"

    result = with_line_endings(
        raw,
        lambda text: re.sub(r"(?m)^version:[ \t]*\S+[ \t]*$", replace, text),
    )
    if count != 1:
        raise SyncError("Could not locate exactly one pubspec.yaml version line")
    return result


def patch_app_build_info(raw, version):
    count = 0
    expected = f"static const version = '{version_label(version)}';"

    def replace(match):
        nonlocal count
        count += 1
        return f"{match.group(1)}{expected}"

    result = with_line_endings(
        raw,
        lambda text: re.sub(
            r"(?m)^([ \t]*)static const version = '[^']+';$",
            replace,
            text,
        ),
    )
    if count != 1:
        raise SyncError("Could not locate AppBuildInfo.version exactly once")
    return result


def ios_checksums(version, assets):
    return [
        (assets[asset_filename(version, platform)]["expected_sha256"], asset_filename(version, platform))
        for platform in ("ios-arm64", "ios-sim-arm64", "ios-sim-x86_64")
    ]


def patch_ios_prepare(raw, version, assets, tag, commit, update_provenance=True):
    checksum_text = "\n".join(
        f"{digest}  {name}" for digest, name in ios_checksums(version, assets)
    )

    def transform(text):
        guard, guard_count = re.subn(
            r"if \[\[ \"\$version\" != '[^']+' \]\]; then",
            f"if [[ \"$version\" != '{version}' ]]; then",
            text,
        )
        sums, sums_count = re.subn(
            r"(shasum -a 256 -c <<'SUMS'\n).*?(\nSUMS\n\))",
            lambda match: f"{match.group(1)}{checksum_text}{match.group(2)}",
            guard,
            flags=re.DOTALL,
        )
        if update_provenance:
            provenance, provenance_count = re.subn(
                r"(?m)^# SHA256 .+$",
                f"# SHA256 pinned for {tag} at {commit}; verified from novel-core Release metadata.",
                sums,
                count=1,
            )
        else:
            provenance, provenance_count = sums, 1
        if (guard_count, sums_count, provenance_count) != (1, 1, 1):
            raise SyncError(
                "public scripts/prepare_ios_core.sh no longer has the expected "
                "single version, checksum, and provenance blocks"
            )
        return provenance

    return with_line_endings(raw, transform)


def managed_core_name(name):
    platform_alternation = "|".join(
        f"{re.escape(platform)}\\.{re.escape(extension)}"
        for platform, extension in PLATFORM_EXTENSIONS.items()
    )
    return re.fullmatch(
        rf"fqapi_core-\d+\.\d+\.\d+\+\d+-(?:{platform_alternation})", name
    ) is not None


def managed_core_files(core_dir):
    return {
        path.name
        for path in Path(core_dir).iterdir()
        if path.is_file() and managed_core_name(path.name)
    }


def target_metadata_matches(root, release, core_commit):
    root = Path(root)
    try:
        return (
            parse_app_version(root) == release.version
            and read_text(root / "lib/services/app_build_info.dart").replace("\r\n", "\n")
            == patch_app_build_info(
                read_text(root / "lib/services/app_build_info.dart"), release.version
            ).replace("\r\n", "\n")
            and read_text(root / "scripts/prepare_ios_core.sh")
            == patch_ios_prepare(
                read_text(root / "scripts/prepare_ios_core.sh"),
                release.version,
                release.assets,
                release.tag,
                core_commit,
                update_provenance=False,
            )
        )
    except (OSError, SyncError):
        return False


def validate_target_version(root, release, asset_paths):
    current = parse_app_version(root)
    current_key = version_tuple(current)
    release_key = version_tuple(release.version)
    core_dir = Path(root) / "prebuilt/core"
    expected = {
        asset_filename(release.version, platform)
        for platform in PLATFORM_EXTENSIONS
    }
    present_expected = {
        name
        for name in managed_core_files(core_dir)
        if name in expected
    }
    hash_mismatch = []
    if release_key == current_key:
        for name in present_expected:
            if sha256(core_dir / name) != sha256(asset_paths[name]):
                hash_mismatch.append(name)
        if hash_mismatch:
            raise SyncError(
                "public master already contains different core libraries for "
                f"{release.version}: {sorted(hash_mismatch)}; bump the App/core "
                "version instead of overwriting released bytes"
            )
    return current, current_key, release_key, present_expected


def clone_target(target_repo, destination):
    run(
        [
            "git",
            "clone",
            "--depth",
            "1",
            "--branch",
            TARGET_BRANCH,
            "--no-tags",
            f"https://github.com/{target_repo}.git",
            destination,
        ]
    )


def validate_core_checkout(core_root, tag, version, target_repo):
    core_root = Path(core_root)
    release_meta = json.loads(read_text(core_root / "release.json"))
    if release_meta.get("app_version") != version:
        raise SyncError(
            f"release.json app_version {release_meta.get('app_version')!r} "
            f"does not match {tag}"
        )
    if release_meta.get("app_repository") != target_repo:
        raise SyncError(
            f"release.json app_repository is {release_meta.get('app_repository')!r}, "
            f"expected {target_repo!r}"
        )
    if not COMMIT_RE.fullmatch(str(release_meta.get("app_commit", ""))):
        raise SyncError("release.json has no valid app_commit")
    if not re.fullmatch(r"\d+\.\d+\.\d+", str(release_meta.get("frb_version", ""))):
        raise SyncError("release.json has no valid FRB version")
    tag_commit = run(["git", "-C", core_root, "rev-parse", f"{tag}^{{commit}}"])
    head_commit = run(["git", "-C", core_root, "rev-parse", "HEAD"])
    if tag_commit != head_commit:
        raise SyncError(
            f"Core HEAD {head_commit} is not the Release tag commit {tag_commit}"
        )
    return release_meta, tag_commit


def validate_frb_compatibility(root, release_meta):
    root = Path(root)
    app_commit = release_meta["app_commit"]
    head = run(["git", "-C", root, "rev-parse", "HEAD"])
    if head != app_commit:
        run(
            [
                "git",
                "-C",
                root,
                "fetch",
                "--depth",
                "1",
                "origin",
                app_commit,
            ]
        )
    target_tree = run(["git", "-C", root, "rev-parse", "HEAD:lib/src/rust"])
    release_tree = run(
        ["git", "-C", root, "rev-parse", f"{app_commit}:lib/src/rust"]
    )
    if target_tree != release_tree:
        raise SyncError(
            "public master lib/src/rust differs from the binding tree recorded by "
            f"release.json app_commit {app_commit}; merge compatible bindings before syncing"
        )
    pubspec = read_text(root / "pubspec.yaml").replace("\r\n", "\n")
    frb_values = re.findall(
        r"(?m)^[ \t]+flutter_rust_bridge:[ \t]*([0-9.]+)[ \t]*$", pubspec
    )
    generated = read_text(root / "lib/src/rust/frb_generated.dart")
    codegen = re.findall(
        r"String get codegenVersion => '([0-9.]+)'", generated
    )
    expected = release_meta["frb_version"]
    if frb_values != [expected] or codegen != [expected]:
        raise SyncError(
            f"public FRB pins {frb_values}/{codegen} do not match core FRB {expected}"
        )


def validate_public_version_floor(root, release):
    raw = run(
        [
            "git",
            "-C",
            root,
            "ls-remote",
            "--tags",
            "--refs",
            "origin",
            "refs/tags/v*",
        ]
    )
    versions = []
    current = tuple(int(part) for part in version_name(release.version).split("."))
    for line in raw.splitlines():
        ref = line.split("\t", 1)[-1]
        name = ref.removeprefix("refs/tags/v")
        match = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(.*)", name)
        if not match:
            raise SyncError(
                f"public repository has an unparseable release tag: {ref}"
            )
        parsed = tuple(int(part) for part in match.groups()[:3])
        suffix = match.group(4)
        if suffix:
            if parsed >= current:
                raise SyncError(
                    f"public repository has a non-standard release tag at or "
                    f"above {release.version}: {ref}; verify it before syncing"
                )
            continue
        versions.append(parsed)
    if versions:
        highest = max(versions)
        if current < highest:
            raise SyncError(
                f"core version {release.version} is below public tag "
                f"v{'.'.join(map(str, highest))}"
            )


def branch_name(version):
    return f"automation/core-sync-{version_slug(version)}"


def pr_title(version):
    return f"{PR_TITLE_PREFIX}{version}"


def gh_json(args):
    output = run(["gh", *args])
    try:
        return json.loads(output) if output else []
    except json.JSONDecodeError as error:
        raise SyncError(f"gh returned invalid JSON: {error}") from error


def existing_pr_guard(target_repo, release):
    branch = branch_name(release.version)
    same = gh_json(
        [
            "pr",
            "list",
            "--repo",
            target_repo,
            "--state",
            "all",
            "--head",
            branch,
            "--limit",
            "20",
            "--json",
            "number,state,title,url,headRefName,baseRefName,body",
        ]
    )
    if same:
        return same[0]
    version_marker = f"core-release-sync:{version_slug(release.version)}"
    searched = gh_json(
        [
            "pr",
            "list",
            "--repo",
            target_repo,
            "--state",
            "all",
            "--search",
            f'"{version_marker}"',
            "--limit",
            "20",
            "--json",
            "number,state,title,url,headRefName,baseRefName,body",
        ]
    )
    for candidate in searched:
        if version_marker in (candidate.get("body") or ""):
            return candidate
    title_searched = gh_json(
        [
            "pr",
            "list",
            "--repo",
            target_repo,
            "--state",
            "all",
            "--search",
            f'"{pr_title(release.version)}" in:title',
            "--limit",
            "20",
            "--json",
            "number,state,title,url,headRefName,baseRefName,body",
        ]
    )
    for candidate in title_searched:
        if candidate.get("title") == pr_title(release.version):
            return candidate
    other = gh_json(
        [
            "pr",
            "list",
            "--repo",
            target_repo,
            "--state",
            "open",
            "--search",
            "fqapi_core in:title",
            "--limit",
            "100",
            "--json",
            "number,state,title,url",
        ]
    )
    pending = [
        item
        for item in other
        if (item.get("title") or "").startswith(PR_TITLE_PREFIX)
        and item.get("title") != pr_title(release.version)
    ]
    if pending:
        raise SyncError(
            "another core-sync PR is still open; merge or close it before opening "
            f"{pr_title(release.version)}: {pending[0]['url']}"
        )
    return None


def collect_changes(core_root, release, previous_version):
    notes = Path(core_root) / "docs/releases" / f"{release.version}.md"
    if notes.is_file() and not notes.is_symlink():
        summary = notes.read_text(encoding="utf-8").strip()
        if summary:
            return summary
    return (f"将九份核心成品从 `{previous_version}` 更新至 `{release.version}`，"
            "同步 App 版本和三份 iOS 静态库的 SHA-256，保留现有 FRB 绑定。")


def pr_body(release, release_meta, core_commit, changes):
    rows = []
    for platform in PLATFORM_EXTENSIONS:
        name = asset_filename(release.version, platform)
        asset = release.assets[name]
        rows.append(
            f"| `{platform}` | `{name}` | {asset['size']} | `{asset['expected_sha256']}` |"
        )
    review = ("预发布验收，请勿合并。" if release_meta.get("prerelease")
              else "等待公开仓 CI 全绿后由维护者合并。")
    return f"""## 核心版本

- 核心/App 版本：`{release.version}`
- 核心 Release：`{release.tag}`（`{core_commit}`）
- FRB 版本：`{release_meta['frb_version']}`
- 公开绑定基线：`{release_meta['app_commit']}`

## 变更

{changes}

## 成品清单

| 平台 | 文件 | 字节数 | SHA-256 |
| --- | --- | ---: | --- |
{chr(10).join(rows)}

## 同步边界

- 只同步九份预编译核心成品，以及 `pubspec.yaml`、App 关于页版本和公开仓现有 iOS 校验 pin。
- 不携带 `rust/`、`native/` 核心源码或 FRB Dart 绑定源码。
- 本 PR 不自动合并；{review}

核心同步标记：`core-release-sync:{version_slug(release.version)}`
"""


def validate_changed_paths(root):
    tracked = run(
        ["git", "-C", root, "diff", "--name-only", "--diff-filter=ACDMRTUXB"]
    )
    untracked = run(
        [
            "git",
            "-C",
            root,
            "ls-files",
            "--others",
            "--exclude-standard",
        ]
    )
    changed = {
        line for line in (tracked.splitlines() + untracked.splitlines()) if line
    }
    allowed_fixed = {
        "pubspec.yaml",
        "lib/services/app_build_info.dart",
        "scripts/prepare_ios_core.sh",
    }
    disallowed = []
    for path in changed:
        if path in allowed_fixed:
            continue
        if path.startswith("prebuilt/core/") and managed_core_name(
            Path(path).name
        ):
            continue
        disallowed.append(path)
    if disallowed:
        raise SyncError(f"Sync attempt touched disallowed paths: {sorted(disallowed)}")
    return changed


def apply_sync(root, release, asset_paths, core_commit):
    root = Path(root)
    core_dir = root / "prebuilt/core"
    core_dir.mkdir(parents=True, exist_ok=True)
    expected_names = set(release.assets)
    for current in list(core_dir.iterdir()):
        if current.is_symlink():
            raise SyncError(f"Refusing symlink in prebuilt/core: {current.name}")
        if current.is_file() and managed_core_name(current.name):
            if current.name not in expected_names:
                current.unlink()
    pubspec_path = root / "pubspec.yaml"
    write_text(pubspec_path, patch_pubspec(read_text(pubspec_path), release.version))
    build_info_path = root / "lib/services/app_build_info.dart"
    write_text(
        build_info_path,
        patch_app_build_info(read_text(build_info_path), release.version),
    )
    ios_prepare_path = root / "scripts/prepare_ios_core.sh"
    write_text(
        ios_prepare_path,
        patch_ios_prepare(
            read_text(ios_prepare_path),
            release.version,
            release.assets,
            release.tag,
            core_commit,
        ),
    )
    for name in expected_names:
        destination = core_dir / name
        shutil.copyfile(asset_paths[name], destination)
        destination.chmod(0o644)
    if managed_core_files(core_dir) != expected_names:
        raise SyncError("prebuilt/core does not contain exactly the nine Release files")
    if parse_app_version(root) != release.version:
        raise SyncError("pubspec.yaml version did not update")
    if not target_metadata_matches(root, release, core_commit):
        raise SyncError("public version or iOS checksum pins did not update consistently")
    changed = validate_changed_paths(root)
    if not changed:
        return changed
    return changed


def write_step_summary(message):
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8", newline="\n") as target:
            target.write(message.rstrip() + "\n")


def sync_release(tag, metadata_path, assets_dir, core_root, dry_run=False):
    release, asset_paths = load_bundle(metadata_path, assets_dir, tag)
    core_root = Path(core_root).resolve()
    target_repo = json.loads(read_text(core_root / "release.json")).get("app_repository")
    if target_repo != "ch6vip/novel-sound":
        raise SyncError(
            f"release.json app_repository must be ch6vip/novel-sound, got {target_repo!r}"
        )
    release_meta, core_commit = validate_core_checkout(
        core_root, tag, release.version, target_repo
    )
    if not dry_run and not os.environ.get("GH_TOKEN"):
        raise SyncError("GH_TOKEN is required for push and pull-request creation")
    with tempfile.TemporaryDirectory(prefix="novel-sound-core-sync-") as temporary:
        target_root = Path(temporary) / "novel-sound"
        clone_target(target_repo, target_root)
        current, current_key, release_key, present_expected = validate_target_version(
            target_root, release, asset_paths
        )
        if release_key < current_key:
            message = (
                f"No sync needed: public master is already at newer version "
                f"{current} (core Release is {release.version})."
            )
            print(message)
            write_step_summary(message)
            return {"status": "skipped", "reason": "target_newer"}
        expected_names = set(release.assets)
        present_hashes_match = all(
            sha256(target_root / "prebuilt/core" / name) == sha256(asset_paths[name])
            for name in present_expected
        )
        if (
            release_key == current_key
            and managed_core_files(target_root / "prebuilt/core") == expected_names
            and present_hashes_match
            and target_metadata_matches(target_root, release, core_commit)
        ):
            message = (
                f"No sync needed: public master already matches core "
                f"{release.version} byte-for-byte and has no stale core files."
            )
            print(message)
            write_step_summary(message)
            return {"status": "skipped", "reason": "target_matches"}
        existing = existing_pr_guard(target_repo, release)
        if existing:
            message = (
                f"No duplicate PR: {release.tag} already has "
                f"{existing['state'].lower()} PR {existing['url']}."
            )
            print(message)
            write_step_summary(message)
            return {"status": "skipped", "reason": "pr_exists", "url": existing["url"]}
        if release_key > current_key:
            validate_public_version_floor(target_root, release)
        validate_frb_compatibility(target_root, release_meta)
        changes = collect_changes(core_root, release, current)
        body = pr_body(release, release_meta, core_commit, changes)
        changed = apply_sync(target_root, release, asset_paths, core_commit)
        if not changed:
            message = f"No sync needed: no diff for core {release.version}."
            print(message)
            write_step_summary(message)
            return {"status": "skipped", "reason": "empty_diff"}
        if dry_run:
            message = (
                f"Dry run passed for {release.version}; would change "
                f"{len(changed)} paths and open a PR."
            )
            print(message)
            print("\n".join(sorted(changed)))
            print(pr_title(release.version))
            print(body)
            return {"status": "dry-run", "changed": sorted(changed)}
        branch = branch_name(release.version)
        run(["git", "-C", target_root, "switch", "-c", branch])
        run(
            [
                "git",
                "-C",
                target_root,
                "add",
                "--",
                "prebuilt/core",
                "pubspec.yaml",
                "lib/services/app_build_info.dart",
                "scripts/prepare_ios_core.sh",
            ]
        )
        staged = run(
            ["git", "-C", target_root, "diff", "--cached", "--no-renames", "--name-only"]
        ).splitlines()
        if not staged:
            raise SyncError("git add produced no staged changes")
        staged_set = set(staged)
        if staged_set != changed:
            raise SyncError(
                f"Staged paths differ from validated paths: {sorted(staged_set ^ changed)}"
            )
        commit_message = (
            f"{pr_title(release.version)}\n\n"
            f"Source: {CORE_REPOSITORY} {release.tag} ({core_commit})"
        )
        run(
            [
                "git",
                "-C",
                target_root,
                "-c",
                "user.name=Core Release Sync",
                "-c",
                "user.email=core-release-sync@localhost",
                "commit",
                "-m",
                commit_message,
            ]
        )
        remote = run(
            [
                "git",
                "-C",
                target_root,
                "ls-remote",
                "--heads",
                "origin",
                f"refs/heads/{branch}",
            ]
        )
        if remote:
            run(["git", "-C", target_root, "fetch", "--depth=2", "origin", f"refs/heads/{branch}"])
            for revision in ("^{tree}", "^@"):
                actual = run(["git", "-C", target_root, "rev-parse", "FETCH_HEAD" + revision])
                expected = run(["git", "-C", target_root, "rev-parse", "HEAD" + revision])
                if actual != expected:
                    raise SyncError(f"Refusing to overwrite existing public branch {branch}")
        else:
            run(["git", "-C", target_root, "-c", "credential.helper=",
                 "-c", "credential.https://github.com.helper=!gh auth git-credential",
                 "push", "origin", f"HEAD:refs/heads/{branch}"])
        body_path = Path(temporary) / "pr-body.md"
        write_text(body_path, body)
        url = run(
            [
                "gh",
                "pr",
                "create",
                "--repo",
                target_repo,
                "--base",
                TARGET_BRANCH,
                "--head",
                branch,
                "--title",
                pr_title(release.version),
                "--body-file",
                body_path,
            ],
            cwd=target_root,
        ).splitlines()[-1]
        message = (
            f"Opened core sync PR for {release.version}: {url}\n\n"
            f"Changed paths: {len(changed)}; no auto-merge was requested."
        )
        print(message)
        write_step_summary(message)
        return {"status": "opened", "url": url, "changed": sorted(changed)}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    fetch = commands.add_parser("fetch", help="verify and download a private Release")
    fetch.add_argument("--tag", required=True)
    fetch.add_argument("--output", required=True)
    fetch.add_argument("--release-repo", default=CORE_REPOSITORY)
    sync = commands.add_parser("sync", help="prepare and open the public sync PR")
    sync.add_argument("--tag", required=True)
    sync.add_argument("--metadata", required=True)
    sync.add_argument("--assets", required=True)
    sync.add_argument("--core-root", default=str(ROOT))
    sync.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    try:
        if args.command == "fetch":
            fetch_release(args.tag, args.output, args.release_repo)
        else:
            sync_release(
                args.tag,
                args.metadata,
                args.assets,
                args.core_root,
                args.dry_run,
            )
        return 0
    except (SyncError, OSError, json.JSONDecodeError) as error:
        print(f"core release sync failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
