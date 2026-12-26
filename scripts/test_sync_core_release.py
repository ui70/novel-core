#!/usr/bin/env python3

import contextlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import core_repository
import sync_core_release as sync


def git(root, *args):
    result = subprocess.run(
        ["git", "-C", str(root), *args],
        text=True,
        encoding="utf-8",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode:
        raise AssertionError(f"git {' '.join(args)} failed: {result.stderr}")
    return result.stdout.strip()


def commit(root, message="fixture"):
    git(root, "add", "-A")
    git(
        root,
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "-m",
        message,
    )
    return git(root, "rev-parse", "HEAD")


def asset_bytes(version):
    return {
        platform: f"{version}:{platform}".encode("utf-8")
        for platform in sync.PLATFORM_EXTENSIONS
    }


def write_target(root, version, libraries, frb="2.13.0"):
    root = Path(root)
    for directory in (
        "prebuilt/core",
        "lib/services",
        "lib/src/rust",
        "scripts",
        "docs/releases",
    ):
        (root / directory).mkdir(parents=True, exist_ok=True)
    (root / "pubspec.yaml").write_text(
        f"name: fqapp\nversion: {version}\ndependencies:\n"
        f"  flutter_rust_bridge: {frb}\n",
        encoding="utf-8",
        newline="\n",
    )
    (root / "lib/services/app_build_info.dart").write_text(
        "abstract final class AppBuildInfo {\n"
        "  // Kept in sync with pubspec.yaml by test/about_version_test.dart.\n"
        f"  static const version = '{sync.version_label(version)}';\n"
        "}\n",
        encoding="utf-8",
        newline="\n",
    )
    (root / "lib/src/rust/frb_generated.dart").write_text(
        f"String get codegenVersion => '{frb}';\n",
        encoding="utf-8",
        newline="\n",
    )
    names = {
        name: data for name, data in (
            (sync.asset_filename(version, platform), data)
            for platform, data in libraries.items()
        )
    }
    for name, data in names.items():
        (root / "prebuilt/core" / name).write_bytes(data)
    ios_lines = "\n".join(
        f"{sync.hashlib.sha256(names[name]).hexdigest()}  {name}"
        for name in sorted(names)
        if "-ios-" in name
    )
    (root / "scripts/prepare_ios_core.sh").write_text(
        "#!/usr/bin/env bash\n"
        "set -euo pipefail\n"
        f"if [[ \"$version\" != '{version}' ]]; then\n"
        "  echo unsupported\n"
        "fi\n"
        "# SHA256 from novel-core run 123; validated locally by build_core.py assemble.\n"
        "(\n"
        "  cd \"$core\"\n"
        "  shasum -a 256 -c <<'SUMS'\n"
        f"{ios_lines}\n"
        "SUMS\n"
        ")\n",
        encoding="utf-8",
        newline="\n",
    )


def make_target(root, version, libraries, frb="2.13.0"):
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    git(root, "init")
    write_target(root, version, libraries, frb)
    return commit(root, f"public {version}")


def make_core(root, version, app_commit, frb="2.13.0"):
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    git(root, "init")
    (root / "release.json").write_text(
        json.dumps(
            {
                "app_version": version,
                "app_repository": "ch6vip/novel-sound",
                "app_commit": app_commit,
                "frb_version": frb,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
        newline="\n",
    )
    (root / "change.txt").write_text(f"change for {version}\n", encoding="utf-8")
    commit(root, f"fix(core): change for {version}")
    return git(root, "tag", f"core-v{version}")


def make_bundle(root, version, libraries, body="Private native core notes."):
    root = Path(root)
    assets_dir = root / "assets"
    assets_dir.mkdir(parents=True)
    assets = []
    for platform, data in libraries.items():
        name = sync.asset_filename(version, platform)
        (assets_dir / name).write_bytes(data)
        assets.append(
            {
                "name": name,
                "size": len(data),
                "digest": f"sha256:{sync.hashlib.sha256(data).hexdigest()}",
                "state": "uploaded",
            }
        )
    payload = {
        "tag_name": f"core-v{version}",
        "draft": False,
        "published_at": "2026-12-15T00:00:00Z",
        "body": body,
        "assets": assets,
    }
    metadata = root / "release-metadata.json"
    metadata.write_text(json.dumps(payload), encoding="utf-8")
    return metadata, assets_dir, payload


def copy_tree(source, destination):
    shutil.copytree(source, destination)


class ReleaseMetadataTests(unittest.TestCase):
    def test_version_and_asset_contract(self):
        version = "1.0.207+214"
        names = sync.expected_asset_names(version)
        self.assertEqual(len(names), 9)
        self.assertEqual(
            sync.asset_filename(version, "windows-x64"),
            "fqapi_core-1.0.207+214-windows-x64.dll",
        )
        self.assertEqual(sync.version_slug(version), "1.0.207-build-214")
        self.assertGreater(
            sync.version_tuple("1.0.207+214"), sync.version_tuple("1.0.207+213")
        )
        with self.assertRaises(sync.SyncError):
            sync.parse_tag("v1.0.207+214")
        with self.assertRaises(sync.SyncError):
            sync.version_tuple("1.0.207")
        with self.assertRaises(sync.SyncError):
            sync.version_tuple("1.0.207+0214")

    def test_release_rejects_missing_extra_duplicate_and_unsigned_assets(self):
        version = "1.0.207+214"
        libraries = asset_bytes(version)
        with tempfile.TemporaryDirectory() as temporary:
            _metadata, _assets_dir, payload = make_bundle(
                Path(temporary), version, libraries
            )
        release = sync.validate_release_payload(payload, f"core-v{version}")
        self.assertEqual(len(release.assets), 9)

        cases = []
        missing = json.loads(json.dumps(payload))
        missing["assets"].pop()
        cases.append(("missing", missing))
        extra = json.loads(json.dumps(payload))
        extra["assets"].append(
            {"name": "manifest.json", "size": 1, "digest": "sha256:" + "a" * 64}
        )
        cases.append(("extra", extra))
        duplicate = json.loads(json.dumps(payload))
        duplicate["assets"].append(dict(duplicate["assets"][0]))
        cases.append(("duplicate", duplicate))
        unsigned = json.loads(json.dumps(payload))
        unsigned["assets"][0].pop("digest")
        cases.append(("unsigned", unsigned))
        draft = json.loads(json.dumps(payload))
        draft["draft"] = True
        cases.append(("draft", draft))
        for label, candidate in cases:
            with self.subTest(label=label), self.assertRaises(sync.SyncError):
                sync.validate_release_payload(candidate, f"core-v{version}")

    def test_downloaded_assets_must_match_release_digest_and_size(self):
        version = "1.0.207+214"
        libraries = asset_bytes(version)
        with tempfile.TemporaryDirectory() as temporary:
            metadata, assets_dir, payload = make_bundle(
                Path(temporary), version, libraries
            )
            release, paths = sync.load_bundle(
                metadata, assets_dir, f"core-v{version}"
            )
            self.assertEqual(len(paths), 9)
            target = assets_dir / sync.asset_filename(version, "windows-x64")
            target.write_bytes(target.read_bytes() + b"x")
            with self.assertRaises(sync.SyncError):
                sync.validate_downloaded_assets(release, assets_dir)
            target.write_bytes(libraries["windows-x64"])
            (assets_dir / "unexpected.txt").write_text("x", encoding="utf-8")
            with self.assertRaises(sync.SyncError):
                sync.validate_downloaded_assets(release, assets_dir)

    def test_fetch_validates_before_writing_metadata(self):
        version = "1.0.207+214"
        libraries = asset_bytes(version)
        with tempfile.TemporaryDirectory() as temporary:
            seed = Path(temporary) / "seed"
            seed.mkdir()
            _metadata, assets_dir, payload = make_bundle(seed, version, libraries)

            def fake_run(args, **_kwargs):
                if args[:2] == ["gh", "api"]:
                    return json.dumps(payload)
                if args[:3] == ["gh", "release", "download"]:
                    output = Path(args[args.index("--dir") + 1])
                    for source in assets_dir.iterdir():
                        shutil.copyfile(source, output / source.name)
                    return ""
                raise AssertionError(args)

            output = Path(temporary) / "fetched"
            with mock.patch.object(sync, "run", side_effect=fake_run):
                metadata = sync.fetch_release(f"core-v{version}", output)
            self.assertTrue(metadata.is_file())
            self.assertEqual(len(list((output / "assets").iterdir())), 9)


class TargetUpdateTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def test_apply_replaces_all_libraries_and_generated_metadata_only(self):
        old_version = "1.0.207+213"
        new_version = "1.0.207+214"
        target = self.root / "target"
        make_target(target, old_version, asset_bytes(old_version))
        metadata, assets_dir, _payload = make_bundle(
            self.root / "bundle", new_version, asset_bytes(new_version)
        )
        release, paths = sync.load_bundle(
            metadata, assets_dir, f"core-v{new_version}"
        )
        changed = sync.apply_sync(target, release, paths, "a" * 40)
        self.assertEqual(
            changed,
            {
                "pubspec.yaml",
                "lib/services/app_build_info.dart",
                "scripts/prepare_ios_core.sh",
                *(
                    f"prebuilt/core/{name}"
                    for name in release.assets
                ),
                *(
                    f"prebuilt/core/{sync.asset_filename(old_version, platform)}"
                    for platform in sync.PLATFORM_EXTENSIONS
                ),
            },
        )
        self.assertEqual(sync.parse_app_version(target), new_version)
        self.assertIn(
            "  static const version = '1.0.207 (214)';",
            (target / "lib/services/app_build_info.dart").read_text(encoding="utf-8"),
        )
        prepare = (target / "scripts/prepare_ios_core.sh").read_text(encoding="utf-8")
        self.assertIn(f"$version\" != '{new_version}'", prepare)
        self.assertIn(f"# SHA256 pinned for core-v{new_version} at {'a' * 40}", prepare)
        for platform in sync.PLATFORM_EXTENSIONS:
            name = sync.asset_filename(new_version, platform)
            if platform.startswith("ios-"):
                self.assertIn(
                    f"{release.assets[name]['expected_sha256']}  {name}", prepare
                )
        self.assertEqual(
            sync.managed_core_files(target / "prebuilt/core"), set(release.assets)
        )
        self.assertFalse(
            (target / "prebuilt/core" / sync.asset_filename(old_version, "linux-x86_64"))
            .exists()
        )
        commit(target, "synced")
        self.assertEqual(sync.validate_changed_paths(target), set())

    def test_patch_helpers_are_idempotent_and_preserve_crlf(self):
        raw = (
            "abstract final class AppBuildInfo {\r\n"
            "  static const version = '1.0.207 (213)';\r\n"
            "}\r\n"
        )
        once = sync.patch_app_build_info(raw, "1.0.207+214")
        self.assertIn("\r\n  static const version = '1.0.207 (214)';\r\n", once)
        self.assertEqual(sync.patch_app_build_info(once, "1.0.207+214"), once)
        pubspec = "name: app\r\nversion: 1.0.207+213\r\n"
        patched = sync.patch_pubspec(pubspec, "1.0.207+214")
        self.assertEqual(patched, "name: app\r\nversion: 1.0.207+214\r\n")

    def test_patch_ios_block_rejects_layout_drift(self):
        with self.assertRaises(sync.SyncError):
            sync.patch_ios_prepare(
                "if [[ \"$version\" != 'old' ]]; then\n",
                "1.0.207+214",
                {
                    name: {"expected_sha256": "0" * 64}
                    for name in sync.expected_asset_names("1.0.207+214")
                },
                "core-v1.0.207+214",
                "a" * 40,
            )

    def test_version_regression_and_same_version_byte_drift(self):
        version = "1.0.207+214"
        release_libraries = asset_bytes(version)
        metadata, assets_dir, _payload = make_bundle(
            self.root / "bundle", version, release_libraries
        )
        release, paths = sync.load_bundle(
            metadata, assets_dir, f"core-v{version}"
        )
        newer = self.root / "newer"
        make_target(newer, "1.0.208+1", asset_bytes("1.0.208+1"))
        current, current_key, release_key, _present = sync.validate_target_version(
            newer, release, paths
        )
        self.assertEqual(current, "1.0.208+1")
        self.assertGreater(current_key, release_key)

        drifted = self.root / "drifted"
        drifted_libraries = dict(release_libraries)
        drifted_libraries["linux-x86_64"] += b"different"
        make_target(drifted, version, drifted_libraries)
        with self.assertRaisesRegex(sync.SyncError, "different core libraries"):
            sync.validate_target_version(drifted, release, paths)

    def test_public_tag_floor_allows_old_debug_but_rejects_newer_or_ambiguous(self):
        release = sync.ReleaseInfo("core-v1.0.207+214", "1.0.207+214", "", {})
        current = [
            "a\trefs/tags/v1.0.207",
            "b\trefs/tags/v1.0.0-debug.20260906",
        ]
        with mock.patch.object(sync, "run", return_value="\n".join(current)):
            sync.validate_public_version_floor(Path("."), release)
        higher = current + ["c\trefs/tags/v1.0.208"]
        with mock.patch.object(
            sync, "run", return_value="\n".join(higher)
        ), self.assertRaisesRegex(sync.SyncError, "below public tag"):
            sync.validate_public_version_floor(Path("."), release)
        ambiguous = current + ["d\trefs/tags/v1.0.207+next"]
        with mock.patch.object(
            sync, "run", return_value="\n".join(ambiguous)
        ), self.assertRaisesRegex(sync.SyncError, "non-standard release tag"):
            sync.validate_public_version_floor(Path("."), release)


class SyncFlowTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def prepare_flow(self, target_version="1.0.207+213"):
        release_version = "1.0.207+214"
        target = self.root / "public"
        app_commit = make_target(
            target, target_version, asset_bytes(target_version)
        )
        core = self.root / "core"
        make_core(core, release_version, app_commit)
        metadata, assets_dir, _payload = make_bundle(
            self.root / "bundle", release_version, asset_bytes(release_version)
        )
        return target, core, metadata, assets_dir, release_version

    def invoke(self, target, core, metadata, assets_dir, version):
        with (
            mock.patch.object(
                sync, "clone_target", side_effect=lambda _repo, dest: copy_tree(target, dest)
            ),
            mock.patch.object(sync, "validate_public_version_floor"),
            contextlib.redirect_stdout(io.StringIO()) as output,
        ):
            result = sync.sync_release(
                f"core-v{version}",
                metadata,
                assets_dir,
                core,
                dry_run=True,
            )
        return result, output.getvalue()

    def test_new_version_dry_run_plans_only_allowlisted_changes(self):
        target, core, metadata, assets_dir, version = self.prepare_flow()
        with mock.patch.object(sync, "existing_pr_guard", return_value=None):
            result, output = self.invoke(
                target, core, metadata, assets_dir, version
            )
        self.assertEqual(result["status"], "dry-run")
        self.assertEqual(len(result["changed"]), 21)
        self.assertIn(f"build(core): sync fqapi_core {version}", output)
        self.assertIn("## 变更", output)
        self.assertIn(f"从 `1.0.207+213` 更新至 `{version}`", output)
        self.assertNotIn("fix(core): change for", output)
        self.assertNotIn("Private native core notes.", output)
        self.assertEqual(git(target, "status", "--porcelain"), "")

    def test_existing_pr_suppresses_duplicate(self):
        target, core, metadata, assets_dir, version = self.prepare_flow()
        existing = {
            "state": "OPEN",
            "url": "https://example.invalid/pr/1",
        }
        with mock.patch.object(sync, "existing_pr_guard", return_value=existing):
            result, output = self.invoke(
                target, core, metadata, assets_dir, version
            )
        self.assertEqual(result["status"], "skipped")
        self.assertEqual(result["reason"], "pr_exists")
        self.assertIn(existing["url"], output)

    def test_target_newer_version_is_skipped(self):
        release_version = "1.0.207+214"
        target_version = "1.0.208+1"
        target = self.root / "public"
        app_commit = make_target(
            target, target_version, asset_bytes(target_version)
        )
        core = self.root / "core"
        make_core(core, release_version, app_commit)
        metadata, assets_dir, _payload = make_bundle(
            self.root / "bundle", release_version, asset_bytes(release_version)
        )
        with mock.patch.object(sync, "existing_pr_guard") as guard:
            result, output = self.invoke(
                target, core, metadata, assets_dir, release_version
            )
        self.assertEqual(result["reason"], "target_newer")
        guard.assert_not_called()
        self.assertIn("already at newer version", output)

    def test_same_version_exact_target_skips_even_with_old_provenance_comment(self):
        version = "1.0.207+214"
        target = self.root / "public"
        app_commit = make_target(target, version, asset_bytes(version))
        core = self.root / "core"
        make_core(core, version, app_commit)
        metadata, assets_dir, _payload = make_bundle(
            self.root / "bundle", version, asset_bytes(version)
        )
        with mock.patch.object(sync, "existing_pr_guard") as guard:
            result, output = self.invoke(
                target, core, metadata, assets_dir, version
            )
        self.assertEqual(result["reason"], "target_matches")
        guard.assert_not_called()
        self.assertIn("byte-for-byte", output)

    def test_same_version_missing_preexisting_files_is_allowed(self):
        version = "1.0.207+214"
        target = self.root / "public"
        app_commit = make_target(target, version, asset_bytes(version))
        for platform in list(sync.PLATFORM_EXTENSIONS)[:2]:
            (target / "prebuilt/core" / sync.asset_filename(version, platform)).unlink()
        core = self.root / "core"
        make_core(core, version, app_commit)
        metadata, assets_dir, _payload = make_bundle(
            self.root / "bundle", version, asset_bytes(version)
        )
        release, paths = sync.load_bundle(
            metadata, assets_dir, f"core-v{version}"
        )
        _current, _current_key, _release_key, present = sync.validate_target_version(
            target, release, paths
        )
        self.assertEqual(len(present), 7)

    def test_existing_pr_guard_checks_branch_marker_and_pending_version(self):
        release = sync.ReleaseInfo(
            "core-v1.0.207+214",
            "1.0.207+214",
            "",
            {},
        )
        existing = {"number": 3, "state": "MERGED", "url": "url"}
        with mock.patch.object(sync, "gh_json", return_value=[existing]):
            self.assertEqual(
                sync.existing_pr_guard("ch6vip/novel-sound", release), existing
            )
        with mock.patch.object(
            sync,
            "gh_json",
            side_effect=[
                [],
                [{"body": "core-release-sync:1.0.207-build-214", "url": "marker"}],
            ],
        ):
            self.assertEqual(
                sync.existing_pr_guard("ch6vip/novel-sound", release)["url"],
                "marker",
            )
        title_match = {
            "title": "build(core): sync fqapi_core 1.0.207+214",
            "state": "CLOSED",
            "url": "title",
        }
        with mock.patch.object(
            sync, "gh_json", side_effect=[[], [], [title_match]]
        ):
            self.assertEqual(
                sync.existing_pr_guard("ch6vip/novel-sound", release)["url"],
                "title",
            )
        pending = {
            "title": "build(core): sync fqapi_core 1.0.207+213",
            "url": "pending",
        }
        with mock.patch.object(
            sync, "gh_json", side_effect=[[], [], [], [pending]]
        ), self.assertRaisesRegex(sync.SyncError, "another core-sync PR"):
            sync.existing_pr_guard("ch6vip/novel-sound", release)


class WorkflowContractTests(unittest.TestCase):
    def test_release_requires_verified_core_repository(self):
        repo = "ch6vip/novel-core"
        alias = "ui70/novel-core"
        details = {"id": 1476369233, "full_name": repo}
        self.assertEqual(sync.CORE_REPOSITORY, repo)
        self.assertEqual(core_repository.CORE_REPOSITORY_ALIASES, {repo, alias})
        for environment_repo, full_name in (
            (repo, repo),
            (repo, alias),
            (alias, repo),
            (alias, alias),
        ):
            with (self.subTest(environment_repo=environment_repo, full_name=full_name),
                  mock.patch.dict(core_repository.os.environ, GITHUB_REPOSITORY=environment_repo),
                  mock.patch.object(subprocess, "check_output") as query):
                query.return_value = json.dumps(details | {"full_name": full_name})
                self.assertEqual(core_repository.require_core_repository(), repo)
                query.assert_called_once_with(["gh", "api", "repos/ch6vip/novel-core"])
        with (mock.patch.dict(core_repository.os.environ, GITHUB_REPOSITORY=repo),
              mock.patch.object(subprocess, "check_output") as query):
            for visibility in (True, False, None):
                with self.subTest(visibility=visibility):
                    payload = details if visibility is None else details | {"private": visibility}
                    query.return_value = json.dumps(payload)
                    self.assertEqual(core_repository.require_core_repository(), repo)
            for change in ({"id": 1}, {"full_name": "other/novel-core"}):
                with self.subTest(change=change), self.assertRaises(ValueError):
                    query.return_value = json.dumps(details | change)
                    core_repository.require_core_repository()
        with mock.patch.dict(core_repository.os.environ, GITHUB_REPOSITORY="other/novel-core"):
            with self.assertRaises(ValueError):
                core_repository.require_core_repository()

    def test_tag_release_runs_isolated_sync_job(self):
        workflow = (ROOT / ".github/workflows/build-core.yml").read_text(
            encoding="utf-8"
        )
        sync_job = workflow.split("  sync-novel-sound:", 1)[1]
        self.assertIn("needs: [release]", sync_job)
        self.assertIn(
            "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/core-v')",
            sync_job,
        )
        self.assertIn("fetch-depth: 0", sync_job)
        self.assertIn("permissions:\n      contents: read", sync_job)
        self.assertEqual(
            workflow.count("${{ secrets.NOVEL_SOUND_SYNC_TOKEN }}"), 1
        )
        self.assertIn(
            "GH_TOKEN: ${{ secrets.NOVEL_SOUND_SYNC_TOKEN }}", sync_job
        )
        self.assertIn("scripts/sync_core_release.py fetch", sync_job)
        self.assertLess(sync_job.index("scripts/sync_core_release.py fetch"),
                        sync_job.rindex("python3 scripts/core_repository.py"))
        self.assertLess(sync_job.rindex("python3 scripts/core_repository.py"),
                        sync_job.index("${{ secrets.NOVEL_SOUND_SYNC_TOKEN }}"))
        self.assertIn("scripts/sync_core_release.py sync", sync_job)
        self.assertNotIn("types: [published]", workflow)
        self.assertNotRegex(workflow, r"gh\s+pr\s+merge|--auto-merge")

    def test_cross_repository_secret_is_isolated_from_checkout(self):
        script = (ROOT / "scripts/sync_core_release.py").read_text(
            encoding="utf-8"
        )
        self.assertNotIn("NOVEL_SOUND_SYNC_TOKEN", script)
        self.assertIn("GH_TOKEN", script)
        workflow = (ROOT / ".github/workflows/build-core.yml").read_text(
            encoding="utf-8"
        )
        checkout = workflow.split("  sync-novel-sound:", 1)[1].split(
            "      - name: Verify and download", 1
        )[0]
        self.assertNotIn("NOVEL_SOUND_SYNC_TOKEN", checkout)
        self.assertNotIn("token:", checkout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
