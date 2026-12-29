#!/usr/bin/env python3

import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
from threading import Barrier
import unittest
from unittest import mock

import yaml


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import build_core
import run_codemagic


def elf64(machine=62, align=0x4000):
    header = bytearray(64)
    header[:4] = b"\x7fELF"
    header[4] = 2
    header[5] = 1
    header[6] = 1
    struct.pack_into("<HHI", header, 16, 3, machine, 1)
    struct.pack_into("<Q", header, 32, 64)
    struct.pack_into("<HH", header, 54, 56, 1)
    program = bytearray(56)
    struct.pack_into("<I", program, 0, 1)
    struct.pack_into("<Q", program, 48, align)
    return bytes(header + program)


def elf32(machine=40, align=0x4000):
    header = bytearray(52)
    header[:4] = b"\x7fELF"
    header[4] = 1
    header[5] = 1
    header[6] = 1
    struct.pack_into("<HHI", header, 16, 3, machine, 1)
    struct.pack_into("<I", header, 28, 52)
    struct.pack_into("<HH", header, 42, 32, 1)
    program = bytearray(32)
    struct.pack_into("<I", program, 0, 1)
    struct.pack_into("<I", program, 28, align)
    return bytes(header + program)


def pe64():
    header = bytearray(90)
    header[:2] = b"MZ"
    struct.pack_into("<I", header, 0x3C, 64)
    header[64:68] = b"PE\0\0"
    struct.pack_into("<H", header, 68, 0x8664)
    struct.pack_into(
        "<HHIIIHH",
        header,
        68,
        0x8664,
        0,
        0,
        0,
        0,
        0xF0,
        0x2022,
    )
    struct.pack_into("<H", header, 88, 0x20B)
    return bytes(header)


def macho64(machine):
    header = bytearray(32)
    header[:4] = b"\xcf\xfa\xed\xfe"
    struct.pack_into("<III", header, 4, machine, 0, 6)
    return bytes(header)


class CodemagicWorkflowContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = (ROOT / "codemagic.yaml").read_text(encoding="utf-8")
        cls.validation = cls.workflow.split("  core-validation:\n", 1)[1].split(
            "  core-release:\n", 1
        )[0]
        cls.release = cls.workflow.split("  core-release:\n", 1)[1]

    def test_only_free_manual_mac_workflows_are_defined(self):
        self.assertEqual(
            self.workflow.count("instance_type: mac_mini_m2"),
            2,
        )
        self.assertEqual(self.workflow.count("max_build_duration: 120"), 2)
        self.assertEqual(self.workflow.count('xcode: "26.3"'), 2)
        for forbidden in (
            "triggering:",
            "pull_request",
            "push",
            "tag_patterns",
            "linux_x2",
            "linux_x4",
            "windows_x2",
            "mac_mini_m4",
        ):
            with self.subTest(forbidden=forbidden):
                self.assertNotIn(forbidden, self.workflow)

    def assert_bootstrap_before_build(self, source):
        workflows = yaml.safe_load(source)["workflows"]
        for name in ("core-validation", "core-release"):
            steps = workflows[name]["scripts"]
            positions = []
            for command in ("bootstrap", "build"):
                expected = f"python3 scripts/run_codemagic.py {command}"
                matches = [i for i, step in enumerate(steps) if step.get("script") == expected]
                self.assertEqual(len(matches), 1, (name, command))
                step = steps[matches[0]]
                self.assertNotIn("when", step)
                self.assertFalse(step.get("ignore_failure", False))
                positions.append(matches[0])
            self.assertLess(*positions, name)

    def test_both_workflows_bootstrap_before_build(self):
        self.assert_bootstrap_before_build(self.workflow)

    def test_rejects_inactive_duplicate_or_late_bootstrap(self):
        bootstrap = (
            "      - name: Bootstrap Rust and cross-compile tools\n"
            "        script: python3 scripts/run_codemagic.py bootstrap\n"
        )
        commented = "".join("      # " + line.lstrip() for line in bootstrap.splitlines(True))
        for name in ("core-validation", "core-release"):
            start = self.workflow.index(f"  {name}:\n")
            prefix, job = self.workflow[:start], self.workflow[start:]
            for replacement in (commented, bootstrap * 2, bootstrap + "        ignore_failure: true\n"):
                with self.subTest(name=name, replacement=replacement), self.assertRaises(AssertionError):
                    self.assert_bootstrap_before_build(prefix + job.replace(bootstrap, replacement, 1))
            with self.subTest(name=name, order="late"), self.assertRaises(AssertionError):
                late = job.replace(bootstrap, "", 1).replace("    artifacts:", bootstrap + "    artifacts:", 1)
                self.assert_bootstrap_before_build(prefix + late)

    def test_validation_builds_all_platforms_without_publish_credentials(self):
        self.assertNotIn("groups:", self.validation)
        self.assertIn("python3 scripts/run_codemagic.py build", self.validation)
        self.assertIn("python3 scripts/run_codemagic.py summarize", self.validation)
        self.assertNotIn("run_codemagic.py publish", self.validation)
        self.assertIn("release-assets/*", self.validation)
        self.assertIn("assembly-metadata.json", self.validation)
        self.assertIn("codemagic-report.json", self.validation)
        self.assertIn("dist/*/ios-static-validation.log", self.validation)

    def test_release_requires_exact_tag_and_secret_group(self):
        self.assertIn("groups:\n        - novel_core_release_credentials", self.release)
        input_block = self.release.split("    inputs:\n", 1)[1].split(
            "    environment:\n", 1
        )[0]
        self.assertIn("      release_tag:\n", input_block)
        self.assertIn("        type: string", input_block)
        self.assertNotIn("default:", input_block)
        self.assertIn(
            'preflight --tag "${{ inputs.release_tag }}"', self.release
        )
        self.assertIn(
            'publish --tag "${{ inputs.release_tag }}"', self.release
        )
        for forbidden in (
            "NOVEL_CORE_RELEASE_TOKEN",
            "NOVEL_SOUND_SYNC_TOKEN",
            "github_pat_",
            "ghp_",
            "gh pr merge",
            "--auto-merge",
        ):
            with self.subTest(forbidden=forbidden):
                self.assertNotIn(forbidden, self.workflow)

    def test_artifacts_keep_libraries_and_static_evidence(self):
        for workflow in (self.validation, self.release):
            for artifact in (
                "release-assets/*",
                "assembly-metadata.json",
                "codemagic-report.json",
                "dist/*/metadata.json",
                "dist/*/ios-static-validation.log",
            ):
                with self.subTest(artifact=artifact):
                    self.assertIn(f"      - {artifact}\n", workflow)


class GitHubFallbackContractTests(unittest.TestCase):
    def test_github_workflow_keeps_matrix_and_runs_codemagic_tests(self):
        workflows = ROOT / ".github/workflows"
        workflow = (workflows / "build-core.yml").read_text(encoding="utf-8")
        ios = (workflows / "build-ios.yml").read_text(encoding="utf-8")
        self.assertIn("uses: ./.github/workflows/build-ios.yml", workflow)
        for platform in (
            "android-arm64",
            "android-armv7",
            "windows-x64",
            "linux-x86_64",
        ):
            with self.subTest(platform=platform):
                self.assertIn(f"platform: {platform}", workflow)
        for platform in ("macos-arm64", "macos-x86_64"):
            with self.subTest(platform=platform):
                self.assertIn(f"core-{platform}", workflow)
        for platform in ("ios-arm64", "ios-sim-arm64", "ios-sim-x86_64"):
            with self.subTest(platform=platform):
                self.assertIn(f"core-{platform}", ios)
        self.assertIn("python3 scripts/test_codemagic.py", workflow)
        self.assertGreaterEqual(workflow.count("- 'codemagic.yaml'"), 2)
        self.assertIn("validate_release:", workflow)
        self.assertNotIn("verify_ios_runtime:", workflow)
        self.assertNotIn("intel_preflight:", workflow)


class CrossBuildContractTests(unittest.TestCase):
    def test_macos_cross_commands_preserve_target_triples(self):
        linux, raw_linux = build_core.cargo_build_command(
            "linux-x86_64", "darwin"
        )
        self.assertEqual(linux[:2], ["cargo", "zigbuild"])
        self.assertEqual(raw_linux, "x86_64-unknown-linux-gnu.2.28")
        self.assertIn(raw_linux, linux)

        windows, raw_windows = build_core.cargo_build_command(
            "windows-x64", "darwin"
        )
        self.assertEqual(windows[:3], ["cargo", "xwin", "build"])
        self.assertEqual(raw_windows, "x86_64-pc-windows-msvc")
        self.assertIn(raw_windows, windows)

    def test_native_github_actions_commands_are_unchanged(self):
        linux, raw_linux = build_core.cargo_build_command(
            "linux-x86_64", "linux"
        )
        windows, raw_windows = build_core.cargo_build_command(
            "windows-x64", "windows"
        )
        self.assertEqual(linux[:2], ["cargo", "build"])
        self.assertEqual(windows[:2], ["cargo", "build"])
        self.assertEqual(raw_linux, "x86_64-unknown-linux-gnu")
        self.assertEqual(raw_windows, "x86_64-pc-windows-msvc")

    def test_ndk_toolchain_detects_macos_layout(self):
        with tempfile.TemporaryDirectory() as temporary:
            ndk = Path(temporary)
            legacy = ndk / "toolchains/llvm/prebuilt/darwin-x86_64/bin"
            legacy.mkdir(parents=True)
            self.assertEqual(
                build_core.ndk_tools_dir(ndk, "darwin"),
                (legacy, "darwin-x86_64"),
            )
            native = ndk / "toolchains/llvm/prebuilt/darwin-arm64/bin"
            native.mkdir(parents=True)
            self.assertEqual(
                build_core.ndk_tools_dir(ndk, "darwin"),
                (native, "darwin-arm64"),
            )

    def test_linux_cross_output_accepts_both_suffix_layouts(self):
        with mock.patch.object(build_core, "ROOT", Path("/repo")):
            candidates = build_core.build_output_candidates(
                "linux-x86_64", "darwin"
            )
        self.assertEqual(
            candidates,
            [
                Path("/repo/rust/target/x86_64-unknown-linux-gnu/release/libfqapi_core.so"),
                Path("/repo/rust/target/x86_64-unknown-linux-gnu.2.28/release/libfqapi_core.so"),
            ],
        )

    def test_binary_identity_parsers_cover_all_native_formats(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fixtures = {
                "android-arm64": elf64(183),
                "android-armv7": elf32(40),
                "linux-x86_64": elf64(62, 0x1000),
                "windows-x64": pe64(),
                "macos-arm64": macho64(0x0100000C),
                "macos-x86_64": macho64(0x01000007),
                "ios-arm64": b"!<arch>\n",
            }
            for platform, payload in fixtures.items():
                path = root / f"{platform}.bin"
                path.write_bytes(payload)
                with self.subTest(platform=platform):
                    identity = build_core.validate_binary_identity(path, platform)
                    self.assertIn(identity["format"], {"elf", "pe", "macho", "archive"})
            bad = root / "bad.dll"
            bad.write_bytes(b"not-a-pe")
            with self.assertRaisesRegex(ValueError, "Windows PE"):
                build_core.validate_binary_identity(bad, "windows-x64")


class CodemagicRunnerTests(unittest.TestCase):
    def test_installs_overlap_and_verify_all_targets_once(self):
        ready = Barrier(3, timeout=10)
        with (
            mock.patch.object(run_codemagic, "assert_free_machine", return_value="Apple M2"),
            mock.patch.object(run_codemagic, "download_rustup", side_effect=ready.wait),
            mock.patch.object(run_codemagic, "ensure_llvm", side_effect=ready.wait),
            mock.patch.object(run_codemagic, "ensure_python_tools", side_effect=ready.wait),
            mock.patch.object(run_codemagic, "run") as run,
            mock.patch.object(run_codemagic, "verify_bootstrap_toolchain") as verify,
        ):
            result = run_codemagic.bootstrap()
        run.assert_called_once()
        args = run.call_args.args[0]
        self.assertEqual(args[:4], ["rustup", "toolchain", "install", build_core.META["rust_toolchain"]])
        targets = [args[i + 1] for i, arg in enumerate(args) if arg == "--target"]
        self.assertCountEqual(targets, [build_core.TARGETS[k][0] for k in run_codemagic.PLATFORMS])
        self.assertIn("llvm-tools-preview", args)
        verify.assert_called_once_with(run_codemagic.tool_env(), targets)
        self.assertEqual(result, {"machine": "Apple M2", "tools": verify.return_value})

    def test_installer_failure_stops_bootstrap_before_verification(self):
        for failed in range(3):
            with (
                self.subTest(failed=failed),
                mock.patch.object(run_codemagic, "assert_free_machine"),
                mock.patch.object(run_codemagic, "install_rust") as rust,
                mock.patch.object(run_codemagic, "ensure_llvm") as llvm,
                mock.patch.object(run_codemagic, "ensure_python_tools") as python,
                mock.patch.object(run_codemagic, "verify_bootstrap_toolchain") as verify,
            ):
                (rust, llvm, python)[failed].side_effect = RuntimeError("install failed")
                with self.assertRaisesRegex(RuntimeError, "install failed"):
                    run_codemagic.bootstrap()
                verify.assert_not_called()

    def test_build_reuses_toolchain_and_keeps_all_validation(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(run_codemagic, "ROOT", Path(tmp)),
            mock.patch.object(run_codemagic, "assert_free_machine"),
            mock.patch.object(run_codemagic, "run_python") as run,
        ):
            expected = []
            for key in run_codemagic.PLATFORMS:
                folder = Path(tmp) / "dist" / key
                folder.mkdir(parents=True)
                (folder / "metadata.json").write_text("{}", encoding="utf-8")
                expected.append(("scripts/build_core.py", "build", "--platform", key))
                if key.startswith("ios-"):
                    expected.append(("scripts/build_core.py", "verify-ios-static",
                                     "--platform", key, "--shell", ".ios-shell"))
            expected.append(("scripts/build_core.py", "assemble"))
            result = run_codemagic.build_all()
            self.assertEqual([call.args for call in run.call_args_list], expected)
            self.assertEqual([item["platform"] for item in result["platforms"]],
                             list(run_codemagic.PLATFORMS))
            for key in run_codemagic.PLATFORMS:
                self.assertTrue((Path(tmp) / "incoming" / f"core-{key}" / "metadata.json").is_file())

    def test_stage_state_records_success_and_failure(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary) / "state.json"
            with mock.patch.object(run_codemagic, "STATE_PATH", state):
                run_codemagic.run_stage("one", lambda: {"value": 1})
                loaded = json.loads(state.read_text(encoding="utf-8"))
                self.assertEqual(loaded["stages"][0]["status"], "passed")
                self.assertEqual(loaded["details"], {"value": 1})
                with self.assertRaisesRegex(RuntimeError, "boom"):
                    run_codemagic.run_stage(
                        "two", lambda: (_ for _ in ()).throw(RuntimeError("boom"))
                    )
                loaded = json.loads(state.read_text(encoding="utf-8"))
                self.assertEqual(loaded["stages"][-1]["status"], "failed")

    def test_machine_guard_rejects_paid_apple_silicon(self):
        with (
            mock.patch.object(run_codemagic.sys, "platform", "darwin"),
            mock.patch.object(run_codemagic.platform, "machine", return_value="arm64"),
            mock.patch.object(run_codemagic, "run", return_value="Apple M4"),
        ):
            with self.assertRaisesRegex(ValueError, "free-minute policy"):
                run_codemagic.assert_free_machine()

    def test_homebrew_bootstrap_installs_separate_lld_formula(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            brew = root / "brew"
            brew.write_text("#!/bin/sh\n", encoding="utf-8")
            llvm_bin = root / "llvm/bin"
            lld_bin = root / "lld/bin"
            llvm_bin.mkdir(parents=True)
            lld_bin.mkdir(parents=True)
            for tool in (
                "clang",
                "clang-cl",
                "llvm-ar",
                "llvm-dlltool",
                "llvm-lib",
                "llvm-ranlib",
            ):
                (llvm_bin / tool).write_text("", encoding="utf-8")
            (lld_bin / "lld-link").write_text("", encoding="utf-8")
            listed = [
                subprocess.CompletedProcess(
                    [], 0, stdout="llvm@20 20.1.8\n", stderr=""
                ),
                subprocess.CompletedProcess([], 1, stdout="", stderr="not installed"),
            ]
            with (
                mock.patch.object(run_codemagic, "LLVM_BIN", llvm_bin),
                mock.patch.object(run_codemagic, "LLD_BIN", lld_bin),
                mock.patch.object(
                    run_codemagic.shutil, "which", return_value=str(brew)
                ),
                mock.patch.object(subprocess, "run", side_effect=listed),
                mock.patch.object(run_codemagic, "run") as run,
            ):
                run_codemagic.ensure_llvm()
                env = run_codemagic.tool_env()
            run.assert_called_once()
            self.assertEqual(run.call_args.args[0], [str(brew), "install", "lld@20"])
            paths = env["PATH"].split(os.pathsep)
            self.assertIn(str(lld_bin), paths)
            self.assertIn(str(llvm_bin), paths)

    def test_homebrew_bootstrap_rejects_missing_lld_link(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            brew = root / "brew"
            brew.write_text("#!/bin/sh\n", encoding="utf-8")
            llvm_bin = root / "llvm/bin"
            lld_bin = root / "lld/bin"
            llvm_bin.mkdir(parents=True)
            lld_bin.mkdir(parents=True)
            for tool in (
                "clang",
                "clang-cl",
                "llvm-ar",
                "llvm-dlltool",
                "llvm-lib",
                "llvm-ranlib",
            ):
                (llvm_bin / tool).write_text("", encoding="utf-8")
            installed = subprocess.CompletedProcess(
                [], 0, stdout="20.1.8\n", stderr=""
            )
            with (
                mock.patch.object(run_codemagic, "LLVM_BIN", llvm_bin),
                mock.patch.object(run_codemagic, "LLD_BIN", lld_bin),
                mock.patch.object(
                    run_codemagic.shutil, "which", return_value=str(brew)
                ),
                mock.patch.object(
                    subprocess, "run", side_effect=[installed, installed]
                ),
            ):
                with self.assertRaisesRegex(ValueError, "lld@20 did not provide"):
                    run_codemagic.ensure_llvm()

    def test_homebrew_bootstrap_reports_all_missing_tools_together(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            brew = root / "brew"
            brew.write_text("#!/bin/sh\n", encoding="utf-8")
            llvm_bin = root / "llvm/bin"
            lld_bin = root / "lld/bin"
            llvm_bin.mkdir(parents=True)
            lld_bin.mkdir(parents=True)
            listed = subprocess.CompletedProcess(
                [], 0, stdout="20.1.8\n", stderr=""
            )
            with (
                mock.patch.object(run_codemagic, "LLVM_BIN", llvm_bin),
                mock.patch.object(run_codemagic, "LLD_BIN", lld_bin),
                mock.patch.object(
                    run_codemagic.shutil, "which", return_value=str(brew)
                ),
                mock.patch.object(
                    subprocess, "run", side_effect=[listed, listed]
                ),
            ):
                with self.assertRaises(ValueError) as raised:
                    run_codemagic.ensure_llvm()
            detail = str(raised.exception)
            self.assertIn("llvm@20 did not provide", detail)
            self.assertIn("llvm-lib", detail)
            self.assertIn("lld@20 did not provide", detail)
            self.assertIn("lld-link", detail)

    def test_workflow_contracts_use_bootstrapped_yaml(self):
        self.assertIn("PyYAML", run_codemagic.PYTHON_TOOLS)
        with mock.patch.object(run_codemagic, "run") as run:
            run_codemagic.checks()
        for test in ("test_build_core.py", "test_codemagic.py"):
            run.assert_any_call(
                [run_codemagic.VENV / "bin" / "python", ROOT / "scripts" / test],
                env=run_codemagic.tool_env(), cwd=ROOT,
            )

    def test_python_bootstrap_exposes_zig_and_cargo_tool_paths(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            venv = root / "venv"
            bin_dir = venv / "bin"
            bin_dir.mkdir(parents=True)
            for tool in ("python", "python3", "cargo-xwin", "cargo-zigbuild"):
                (bin_dir / tool).write_text("", encoding="utf-8")
            with (
                mock.patch.object(run_codemagic, "VENV", venv),
                mock.patch.object(
                    run_codemagic,
                    "python_tool_versions",
                    return_value=run_codemagic.PYTHON_TOOLS,
                ),
            ):
                run_codemagic.ensure_python_tools()
                content = (bin_dir / "zig").read_text(encoding="utf-8")
                self.assertIn("#!", content.splitlines()[0])
                self.assertIn(str(bin_dir / "python"), content)
                self.assertIn('-m ziglang "$@"', content)
                env = run_codemagic.tool_env()
            self.assertEqual(
                env["CARGO_ZIGBUILD_PYTHON_PATH"],
                str(bin_dir / "python3"),
            )
            self.assertEqual(
                env["CARGO_ZIGBUILD_ZIG_PATH"],
                str(bin_dir / "zig"),
            )

    def test_bootstrap_resolution_reports_every_missing_command(self):
        with (
            mock.patch.object(
                run_codemagic,
                "BOOTSTRAP_COMMANDS",
                ("zig", "cargo-zigbuild", "lld-link"),
            ),
            mock.patch.object(run_codemagic, "PINNED_TOOL_DIRS", {}),
            mock.patch.object(run_codemagic.shutil, "which", return_value=None),
        ):
            with self.assertRaises(ValueError) as raised:
                run_codemagic.resolve_bootstrap_commands({"PATH": "/unused"})
        detail = str(raised.exception)
        for command in ("zig", "cargo-zigbuild", "lld-link"):
            self.assertIn(command, detail)

    def test_bootstrap_resolution_reports_unexpected_tool_locations(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            actual = root / "actual/zig"
            expected = root / "expected"
            with (
                mock.patch.object(
                    run_codemagic, "BOOTSTRAP_COMMANDS", ("zig",)
                ),
                mock.patch.object(
                    run_codemagic, "PINNED_TOOL_DIRS", {"zig": expected}
                ),
                mock.patch.object(
                    run_codemagic.shutil,
                    "which",
                    return_value=str(actual),
                ),
            ):
                with self.assertRaisesRegex(
                    ValueError, "Unexpected bootstrap tool locations"
                ):
                    run_codemagic.resolve_bootstrap_commands({"PATH": "/unused"})

    def test_bootstrap_probes_continue_after_failures_and_report_all(self):
        commands = {
            "zig": ["zig", "version"],
            "lld_link": ["lld-link", "--version"],
        }
        with mock.patch.object(
            run_codemagic,
            "run",
            side_effect=[RuntimeError("zig broken"), RuntimeError("lld broken")],
        ) as run:
            with self.assertRaises(ValueError) as raised:
                run_codemagic.probe_tool_commands({}, commands)
        self.assertEqual(run.call_count, 2)
        detail = str(raised.exception)
        self.assertIn("zig broken", detail)
        self.assertIn("lld broken", detail)

    def test_secret_env_is_captured_before_child_processes(self):
        home = str(Path.home())
        initial = {
            "NOVEL_CORE_RELEASE_TOKEN": "core-secret",
            "NOVEL_SOUND_SYNC_TOKEN": "sync-secret",
            "UNRELATED": "kept",
            "HOME": home,
            "USERPROFILE": home,
        }
        with (
            mock.patch.dict(os.environ, initial, clear=True),
            mock.patch.dict(run_codemagic.CAPTURED_TOKENS, {}, clear=True),
        ):
            run_codemagic.capture_token_env()
            self.assertNotIn("NOVEL_CORE_RELEASE_TOKEN", os.environ)
            self.assertNotIn("NOVEL_SOUND_SYNC_TOKEN", os.environ)
            self.assertEqual(os.environ["UNRELATED"], "kept")
            core = run_codemagic.core_github_env()
            sync = run_codemagic.sync_github_env()
            self.assertEqual(core["GH_TOKEN"], "core-secret")
            self.assertEqual(sync["GH_TOKEN"], "sync-secret")
            for env in (core, sync):
                self.assertNotIn("NOVEL_CORE_RELEASE_TOKEN", env)
                self.assertNotIn("NOVEL_SOUND_SYNC_TOKEN", env)

    def test_checkout_context_rejects_other_repository_and_commit(self):
        with (
            mock.patch.object(run_codemagic, "assert_free_machine", return_value="Apple M2"),
            mock.patch.dict(
                os.environ,
                {"CM_REPO_SLUG": "someone/fork"},
                clear=False,
            ),
        ):
            with self.assertRaisesRegex(ValueError, "must build"):
                run_codemagic.verify_checkout_context()
        with (
            mock.patch.object(run_codemagic, "assert_free_machine", return_value="Apple M2"),
            mock.patch.dict(
                os.environ,
                {
                    "CM_REPO_SLUG": "ch6vip/novel-core",
                    "CM_COMMIT": "a" * 40,
                },
                clear=False,
            ),
            mock.patch.object(run_codemagic, "run", return_value="b" * 40),
        ):
            with self.assertRaisesRegex(ValueError, "differs from local HEAD"):
                run_codemagic.verify_checkout_context()

    def test_remote_tag_resolves_lightweight_and_annotated_objects(self):
        env = {"GH_TOKEN": "secret"}
        with mock.patch.object(
            run_codemagic,
            "gh_json",
            return_value={"object": {"type": "commit", "sha": "a" * 40}},
        ):
            self.assertEqual(
                run_codemagic.remote_tag_commit("core-v1+216", env),
                "a" * 40,
            )
        responses = [
            {"object": {"type": "tag", "sha": "b" * 40}},
            {"object": {"type": "commit", "sha": "c" * 40}},
        ]
        with mock.patch.object(
            run_codemagic, "gh_json", side_effect=responses
        ) as request:
            self.assertEqual(
                run_codemagic.remote_tag_commit("core-v1+216", env),
                "c" * 40,
            )
        self.assertEqual(request.call_args_list[0].args[0][1], "repos/ch6vip/novel-core/git/ref/tags/core-v1%2B216")

    def test_core_identity_accepts_verified_repository_alias(self):
        with mock.patch.object(
            run_codemagic,
            "gh_json",
            return_value={
                "id": run_codemagic.CORE_REPOSITORY_ID,
                "full_name": "ui70/novel-core",
            },
        ):
            self.assertEqual(
                run_codemagic.verify_core_identity({})["full_name"],
                "ui70/novel-core",
            )
        with mock.patch.object(
            run_codemagic,
            "gh_json",
            return_value={
                "id": run_codemagic.CORE_REPOSITORY_ID,
                "full_name": "someone/novel-core",
            },
        ):
            with self.assertRaisesRegex(ValueError, "Unexpected GitHub repository identity"):
                run_codemagic.verify_core_identity({})

    def test_release_preflight_requires_exact_tag_and_remote_commit(self):
        with self.assertRaisesRegex(ValueError, "must exactly match"):
            run_codemagic.validate_release_request("core-v9.9.9+1")
        with mock.patch.dict(os.environ, {}, clear=True):
            with self.assertRaisesRegex(ValueError, "NOVEL_CORE_RELEASE_TOKEN"):
                run_codemagic.validate_release_request(build_core.TAG)
        with (
            mock.patch.object(
                run_codemagic, "core_github_env", return_value={"GH_TOKEN": "core"}
            ),
            mock.patch.object(run_codemagic, "verify_core_identity"),
            mock.patch.object(run_codemagic, "run", return_value="a" * 40),
            mock.patch.object(
                run_codemagic, "remote_tag_commit", return_value="a" * 40
            ),
            mock.patch.object(run_codemagic, "ensure_local_tag"),
            mock.patch.object(run_codemagic, "release_exists", return_value=False),
            mock.patch.object(
                run_codemagic,
                "sync_github_env",
                side_effect=AssertionError("sync token used during preflight"),
            ),
        ):
            result = run_codemagic.validate_release_request(build_core.TAG)
        self.assertEqual(result["tag_commit"], "a" * 40)

    def test_existing_release_lookup_distinguishes_404(self):
        missing = subprocess.CompletedProcess(
            ["gh"], 1, stdout="", stderr="gh: Not Found (HTTP 404)"
        )
        with mock.patch.object(subprocess, "run", return_value=missing):
            self.assertFalse(run_codemagic.release_exists("core-v1", {}))
        present = subprocess.CompletedProcess(["gh"], 0, stdout="{}", stderr="")
        with mock.patch.object(subprocess, "run", return_value=present):
            self.assertTrue(run_codemagic.release_exists("core-v1", {}))
        denied = subprocess.CompletedProcess(
            ["gh"], 1, stdout="", stderr="HTTP 403"
        )
        with mock.patch.object(subprocess, "run", return_value=denied):
            with self.assertRaisesRegex(RuntimeError, "Could not check"):
                run_codemagic.release_exists("core-v1", {})

    def test_publish_switches_tokens_only_for_matching_phases(self):
        observed = []

        def fake_core_env():
            observed.append(("core_env", None))
            return {"GH_TOKEN": "core-token"}

        def fake_sync_env():
            observed.append(("sync_env", None))
            return {"GH_TOKEN": "sync-token"}

        def fake_validate_sync(env):
            observed.append(("validate_sync", env["GH_TOKEN"]))

        def fake_publish():
            observed.append(("publish", os.environ.get("GH_TOKEN")))

        def fake_fetch(tag, output):
            observed.append(("fetch", os.environ.get("GH_TOKEN")))
            return Path("metadata.json")

        def fake_sync(tag, metadata, assets, core_root):
            observed.append(("sync", os.environ.get("GH_TOKEN")))
            return {"status": "opened", "url": "https://example.invalid/pr/1"}

        with (
            mock.patch.object(run_codemagic, "verify_checkout_context"),
            mock.patch.object(
                run_codemagic,
                "validate_release_request",
                return_value={"tag_commit": "a" * 40},
            ),
            mock.patch.object(
                run_codemagic,
                "core_github_env",
                side_effect=fake_core_env,
            ),
            mock.patch.object(
                run_codemagic,
                "sync_github_env",
                side_effect=fake_sync_env,
            ),
            mock.patch.object(
                run_codemagic,
                "validate_sync_target",
                side_effect=fake_validate_sync,
            ),
            mock.patch.object(build_core, "publish", side_effect=fake_publish),
            mock.patch.object(
                run_codemagic.sync_core_release, "fetch_release", side_effect=fake_fetch
            ),
            mock.patch.object(
                run_codemagic.sync_core_release, "sync_release", side_effect=fake_sync
            ),
            mock.patch.dict(os.environ, {}, clear=True),
        ):
            result = run_codemagic.publish_release(build_core.TAG)
            self.assertEqual(
                observed,
                [
                    ("core_env", None),
                    ("sync_env", None),
                    ("validate_sync", "sync-token"),
                    ("publish", "core-token"),
                    ("fetch", "core-token"),
                    ("sync", "sync-token"),
                ],
            )
            self.assertEqual(result["sync"]["status"], "opened")
            self.assertNotIn("GH_TOKEN", os.environ)
            self.assertNotIn("GITHUB_REF_NAME", os.environ)

    def test_publish_validates_sync_target_before_creating_release(self):
        with (
            mock.patch.object(run_codemagic, "verify_checkout_context"),
            mock.patch.object(
                run_codemagic,
                "validate_release_request",
                return_value={"tag_commit": "a" * 40},
            ),
            mock.patch.object(
                run_codemagic,
                "core_github_env",
                return_value={"GH_TOKEN": "core-token"},
            ),
            mock.patch.object(
                run_codemagic,
                "sync_github_env",
                return_value={"GH_TOKEN": "sync-token"},
            ),
            mock.patch.object(
                run_codemagic,
                "validate_sync_target",
                side_effect=ValueError("denied"),
            ),
            mock.patch.object(build_core, "publish") as publish,
        ):
            with self.assertRaisesRegex(ValueError, "denied"):
                run_codemagic.publish_release(build_core.TAG)
        publish.assert_not_called()

    def test_summary_reports_nine_matching_assets(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            assets_dir = root / "release-assets"
            assets_dir.mkdir()
            for platform in run_codemagic.PLATFORMS:
                folder = root / "incoming" / f"core-{platform}"
                folder.mkdir(parents=True)
                content = platform.encode()
                digest = build_core.hashlib.sha256(content).hexdigest()
                name = f"lib-{platform}"
                (assets_dir / name).write_bytes(content)
                (folder / "metadata.json").write_text(
                    json.dumps({
                        "file": name,
                        "bytes": len(content),
                        "sha256": digest,
                    }),
                    encoding="utf-8",
                )
            (root / "assembly-metadata.json").write_text("{}\n", encoding="utf-8")
            state = root / ".ci-state" / "state.json"
            run_codemagic.write_json(
                state,
                {
                    "stages": [{"name": "build", "status": "passed"}],
                    "details": {"machine": "Apple M2"},
                },
            )
            report = root / "codemagic-report.json"
            with (
                mock.patch.object(run_codemagic, "ROOT", root),
                mock.patch.object(run_codemagic, "STATE_PATH", state),
                mock.patch.object(run_codemagic, "REPORT_PATH", report),
                mock.patch.object(run_codemagic, "run", return_value="d" * 40),
            ):
                result = run_codemagic.summarize()
            self.assertEqual(result["assets"], 9)
            payload = json.loads(report.read_text(encoding="utf-8"))
            self.assertEqual(len(payload["assets"]), 9)
            self.assertTrue(all(asset["matched"] for asset in payload["assets"]))
            self.assertEqual(payload["machine"], "Apple M2")


if __name__ == "__main__":
    unittest.main(verbosity=2)
