#!/usr/bin/env python3

import copy
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import build_core
import verify_ios_static


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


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


class MachOStaticTests(unittest.TestCase):
    def test_parses_modern_and_legacy_versions_for_all_ios_targets(self):
        modern_simulator = (
            "Load command 4\n"
            "          cmd LC_BUILD_VERSION\n"
            "      cmdsize 32\n"
            "     platform 7\n"
            "        minos 14.0\n"
            "          sdk 18.5\n"
        )
        legacy_device = (
            "Load command 5\n"
            "      cmd LC_VERSION_MIN_IPHONEOS\n"
            "  cmdsize 16\n"
            "  version 10.0\n"
            "      sdk 18.5\n"
        )
        self.assertEqual(
            verify_ios_static.parse_macho_versions(
                modern_simulator, "IOSSIMULATOR"
            ),
            [{
                "command": "LC_BUILD_VERSION",
                "platform": "IOSSIMULATOR",
                "minimum_os": "14.0.0",
                "sdk": "18.5.0",
            }],
        )
        self.assertEqual(
            verify_ios_static.parse_macho_versions(legacy_device, "IOS"),
            [{
                "command": "LC_VERSION_MIN_IPHONEOS",
                "platform": "IOS",
                "minimum_os": "10.0.0",
                "sdk": "18.5.0",
            }],
        )

    def test_rejects_wrong_platform_and_newer_archive_minimum(self):
        records = [{
            "command": "LC_BUILD_VERSION",
            "platform": "MACOS",
            "minimum_os": "15.0.0",
            "sdk": "18.5.0",
        }]
        with self.assertRaisesRegex(ValueError, "Unexpected Mach-O platform"):
            verify_ios_static.validate_archive_versions(
                records, "IOSSIMULATOR", "15.0", "ios-sim-arm64"
            )
        records[0]["platform"] = "IOSSIMULATOR"
        records[0]["minimum_os"] = "16.0.0"
        with self.assertRaisesRegex(ValueError, "minimum OS above"):
            verify_ios_static.validate_archive_versions(
                records, "IOSSIMULATOR", "15.0", "ios-sim-arm64"
            )

    def test_link_versions_must_exactly_match_deployment_target_and_sdk(self):
        records = [{
            "command": "LC_BUILD_VERSION",
            "platform": "IOSSIMULATOR",
            "minimum_os": "15.0.0",
            "sdk": "18.5.0",
        }]
        verify_ios_static.validate_link_versions(
            records, "IOSSIMULATOR", "15.0", "18.5"
        )
        for field, value, message in (
            ("platform", "IOS", "unexpected iOS build metadata"),
            ("minimum_os", "16.0.0", "unexpected iOS build metadata"),
            ("sdk", "18.6.0", "used SDK"),
        ):
            candidate = copy.deepcopy(records)
            candidate[0][field] = value
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, message):
                verify_ios_static.validate_link_versions(
                    candidate, "IOSSIMULATOR", "15.0", "18.5"
                )

    def test_dependencies_only_allow_system_libraries_and_frameworks(self):
        output = (
            "/tmp/probe:\n"
            "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1.0.0)\n"
            "\t/System/Library/Frameworks/Security.framework/Versions/A/Security "
            "(compatibility version 1.0.0, current version 1.0.0)\n"
        )
        self.assertEqual(
            verify_ios_static.parse_dependencies(output),
            [
                "/System/Library/Frameworks/Security.framework/Versions/A/Security",
                "/usr/lib/libSystem.B.dylib",
            ],
        )
        for dependency in (
            "@rpath/libevil.dylib",
            "/opt/homebrew/lib/libfoo.dylib",
            "/usr/local/lib/libfoo.dylib",
        ):
            with self.subTest(dependency=dependency), self.assertRaisesRegex(
                ValueError, "Unexpected linked dependency"
            ):
                verify_ios_static.parse_dependencies(
                    f"/tmp/probe:\n\t{dependency} (compatibility version 1.0.0)\n"
                )

    def test_bindings_must_match_pinned_shell_and_rust_generated_constants(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "core"
            shell = Path(temporary) / "shell"
            (root / "rust/src").mkdir(parents=True)
            shell.mkdir()
            git(shell, "init")
            (shell / "lib/src/rust").mkdir(parents=True)
            for name in verify_ios_static.BINDING_NAMES:
                (shell / "lib/src/rust" / name).write_text(
                    f"binding {name}\n", encoding="utf-8"
                )
            (shell / "lib/src/rust/frb_generated.dart").write_text(
                "String get codegenVersion => '2.13.0';\n"
                "int get rustContentHash => -284957787;\n",
                encoding="utf-8",
            )
            (root / "rust/src/frb_generated.rs").write_text(
                'FLUTTER_RUST_BRIDGE_CODEGEN_VERSION: &str = "2.13.0";\n'
                "FLUTTER_RUST_BRIDGE_CODEGEN_CONTENT_HASH: i32 = -284957787;\n",
                encoding="utf-8",
            )
            (root / "rust/Cargo.toml").write_text(
                "[package]\n"
                'name = "fqapi_core"\n'
                'version = "0.1.0"\n'
                "[dependencies]\n"
                'flutter_rust_bridge = "=2.13.0"\n',
                encoding="utf-8",
            )
            git(shell, "add", "-A")
            git(
                shell,
                "-c", "user.name=Test",
                "-c", "user.email=test@localhost",
                "commit", "-m", "fixture",
            )
            commit = git(shell, "rev-parse", "HEAD")
            meta = {
                "app_commit": commit,
                "frb_version": "2.13.0",
            }
            binding = verify_ios_static.inspect_bindings(root, meta, shell)
            self.assertEqual(binding["shell_commit"], commit)
            self.assertEqual(binding["frb_content_hash"], -284957787)
            self.assertEqual(
                set(binding["shell_binding_sha256"]),
                set(verify_ios_static.BINDING_NAMES),
            )
            (root / "rust/src/frb_generated.rs").write_text(
                'FLUTTER_RUST_BRIDGE_CODEGEN_VERSION: &str = "2.13.0";\n'
                "FLUTTER_RUST_BRIDGE_CODEGEN_CONTENT_HASH: i32 = 1;\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "content hash differs"):
                verify_ios_static.inspect_bindings(root, meta, shell)

    def test_verify_runs_sdk_link_probe_and_records_static_evidence(self):
        archive_versions = (
            "Load command 0\n"
            "  cmd LC_BUILD_VERSION\n"
            "  platform 7\n"
            "  minos 14.0\n"
            "  sdk 18.5\n"
            "Load command 1\n"
            "  cmd LC_BUILD_VERSION\n"
            "  platform IOSSIMULATOR\n"
            "  minos 15.0\n"
            "  sdk 18.5\n"
        )
        probe_versions = (
            "Load command 7\n"
            "  cmd LC_BUILD_VERSION\n"
            "  platform IOSSIMULATOR\n"
            "  minos 15.0\n"
            "  sdk 18.5\n"
        )
        dependencies = (
            "/tmp/probe:\n"
            "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n"
            "\t/System/Library/Frameworks/Security.framework/Security "
            "(compatibility version 1.0.0)\n"
        )
        calls = []

        def fake_run(*args, cwd=None):
            arguments = list(map(str, args))
            calls.append(arguments)
            if arguments[:3] == ["xcrun", "lipo", "-archs"]:
                return "x86_64"
            if arguments[:4] == ["xcrun", "otool", "-l", arguments[3]]:
                return archive_versions if arguments[3].endswith(".a") else probe_versions
            if arguments[:2] == ["xcrun", "otool"] and "-L" in arguments:
                return dependencies
            if arguments[:2] == ["xcrun", "--sdk"] and "--show-sdk-path" in arguments:
                return "/Xcode/iPhoneSimulator.sdk"
            if arguments[:2] == ["xcrun", "--sdk"] and "--show-sdk-version" in arguments:
                return "18.5"
            if arguments[:2] == ["xcrun", "--sdk"] and arguments[3] == "clang":
                Path(arguments[arguments.index("-o") + 1]).write_bytes(b"probe")
                return ""
            if arguments[0] == "llvm-nm":
                return "\n".join("_" + symbol for symbol in build_core.IOS_SYMBOLS)
            raise AssertionError(f"Unexpected command: {arguments}")

        bindings = {
            "shell_commit": build_core.META["app_commit"],
            "shell_binding_sha256": {
                name: "a" * 64 for name in verify_ios_static.BINDING_NAMES
            },
            "frb_codegen_version": build_core.META["frb_version"],
            "frb_content_hash": -284957787,
        }
        with tempfile.TemporaryDirectory() as temporary:
            temporary = Path(temporary)
            archive = temporary / "archive.a"
            archive.write_bytes(b"archive")
            log = temporary / "ios-static-validation.log"
            with (
                mock.patch.object(verify_ios_static, "run", side_effect=fake_run),
                mock.patch.object(
                    verify_ios_static, "inspect_bindings", return_value=bindings
                ),
            ):
                evidence = verify_ios_static.verify(
                    ROOT,
                    build_core.META,
                    archive,
                    "ios-sim-x86_64",
                    build_core.IOS_SYMBOLS,
                    temporary,
                    log,
                    "llvm-nm",
                    temporary,
                )
            link_call = next(call for call in calls if call[0] == "xcrun" and call[3] == "clang")
            self.assertIn("--target=x86_64-apple-ios15.0-simulator", link_call)
            self.assertIn("-force_load", link_call)
            self.assertIn("-export_dynamic", link_call)
            self.assertIn("-undefined", link_call)
            self.assertIn("error", link_call)
            self.assertIn("Security", link_call)
            self.assertIn("CoreFoundation", link_call)
            self.assertIn("-liconv", link_call)
            self.assertIn("-lz", link_call)
            self.assertEqual(evidence["method"], "static-macho-sdk-link")
            self.assertEqual(evidence["archive_architectures"], ["x86_64"])
            self.assertEqual(evidence["macho_platforms"], ["IOSSIMULATOR"])
            self.assertEqual(evidence["minimum_member_minimum_os"], "14.0.0")
            self.assertEqual(evidence["maximum_member_minimum_os"], "15.0.0")
            self.assertEqual(evidence["link"]["target"], "x86_64-apple-ios15.0-simulator")
            self.assertEqual(evidence["link"]["minimum_os"], "15.0.0")
            self.assertEqual(evidence["link"]["sdk_version"], "18.5")
            self.assertEqual(evidence["link"]["linked_sdk_version"], "18.5.0")
            self.assertEqual(evidence["log_sha256"], sha256(log))
            self.assertEqual(
                json.loads(log.read_text(encoding="utf-8")),
                {key: value for key, value in evidence.items() if key != "log_sha256"},
            )


def make_core_fixture(temporary, *, with_runtime=False):
    root = Path(temporary)
    (root / "rust/src").mkdir(parents=True)
    (root / "rust/src/frb_generated.rs").write_text(
        'FLUTTER_RUST_BRIDGE_CODEGEN_VERSION: &str = "2.13.0";\n'
        "FLUTTER_RUST_BRIDGE_CODEGEN_CONTENT_HASH: i32 = -284957787;\n",
        encoding="utf-8",
    )
    (root / "rust/Cargo.toml").write_text(
        "[package]\n"
        'name = "fqapi_core"\n'
        'version = "0.1.0"\n'
        "[dependencies]\n"
        'flutter_rust_bridge = "=2.13.0"\n',
        encoding="utf-8",
    )
    items = {}
    for platform in ("ios-arm64", "ios-sim-arm64", "ios-sim-x86_64"):
        folder = root / "incoming" / f"core-{platform}"
        folder.mkdir(parents=True)
        arch = verify_ios_static.ARCH[platform]
        kind = "IOS" if platform == "ios-arm64" else "IOSSIMULATOR"
        sdk = "iphoneos" if platform == "ios-arm64" else "iphonesimulator"
        target = (
            f"{arch}-apple-ios15.0"
            + ("" if platform == "ios-arm64" else "-simulator")
        )
        digest = f"{platform.encode().hex():0<64}"[:64]
        static_log = folder / "ios-static-validation.log"
        static_log.write_text(f"static {platform}\n", encoding="utf-8")
        evidence = {
            "method": "static-macho-sdk-link",
            "platform": platform,
            "sha256": digest,
            "arch": arch,
            "archive_architectures": [arch],
            "macho_platforms": [kind],
            "version_load_commands": 2,
            "minimum_member_minimum_os": "14.0.0" if kind == "IOSSIMULATOR" else "10.0.0",
            "maximum_member_minimum_os": "15.0.0",
            "ffi_symbols": list(build_core.IOS_SYMBOLS),
            "shell_commit": build_core.META["app_commit"],
            "shell_binding_sha256": {
                name: "b" * 64 for name in verify_ios_static.BINDING_NAMES
            },
            "frb_codegen_version": "2.13.0",
            "frb_content_hash": -284957787,
            "link": {
                "arch": arch,
                "target": target,
                "platform": kind,
                "deployment_target": "15.0",
                "minimum_os": "15.0.0",
                "sdk": sdk,
                "sdk_version": "18.5",
                "linked_sdk_version": "18.5.0",
                "dependencies": [
                    "/System/Library/Frameworks/Security.framework/Security",
                    "/usr/lib/libSystem.B.dylib",
                ],
            },
            "log_sha256": sha256(static_log),
        }
        item = {
            "platform": platform,
            "target": build_core.TARGETS[platform][0],
            "file": build_core.filename(platform),
            "sha256": digest,
            "bytes": 123,
            "core_commit": "c" * 40,
            "app_version": build_core.VERSION,
            "rust_tree": build_core.META["rust_tree"],
            "toolchains": {
                "archive_arch": arch,
                "ffi_symbols": list(build_core.IOS_SYMBOLS),
                "macho_platforms": ["2" if kind == "IOS" else "7"],
                "deployment_target": "15.0",
                "sdk_version": "18.5",
            },
            "ios_static_validation": evidence,
        }
        if with_runtime and platform.startswith("ios-sim-"):
            runtime_log = folder / "ios-validation.log"
            runtime_log.write_text(f"runtime {platform}\n", encoding="utf-8")
            item["ios_validation"] = {
                "method": "flutter-process-frb-version",
                "platform": platform,
                "sha256": digest,
                "device": {
                    "id": "simulator-id",
                    "targetPlatform": "ios",
                    "emulator": True,
                },
                "result": {
                    "ok": True,
                    "arch": arch,
                    "hash": -284957787,
                    "version": "fqapi_core 0.1.0",
                },
                "flutter": {"frameworkVersion": "3.50.0"},
                "shell_commit": build_core.META["app_commit"],
                "shell_binding_sha256": {
                    name: "b" * 64 for name in verify_ios_static.BINDING_NAMES
                },
                "log_sha256": sha256(runtime_log),
            }
        items[platform] = item
    return items


class BuildCoreStaticValidationTests(unittest.TestCase):
    def test_static_group_passes_without_simulator_runtime_records(self):
        with tempfile.TemporaryDirectory() as temporary:
            fixture = make_core_fixture(temporary)
            with mock.patch.object(build_core, "ROOT", Path(temporary)):
                result = build_core.require_ios_group(fixture)
            self.assertEqual(result["ios-arm64"]["method"], "static-macho-sdk-link")
            self.assertFalse(result["ios-arm64"]["physical_device_runtime_verified"])
            self.assertFalse(result["ios-sim-arm64"]["runtime_verified"])
            self.assertFalse(result["ios-sim-x86_64"]["runtime_verified"])

    def test_static_validation_rejects_tampering_and_incompatible_archives(self):
        mutations = {
            "missing-evidence": lambda items, _: items["ios-sim-arm64"].pop("ios_static_validation"),
            "digest": lambda items, _: items["ios-sim-arm64"]["ios_static_validation"].update(sha256="0" * 64),
            "newer-minimum": lambda items, _: items["ios-arm64"]["ios_static_validation"].update(maximum_member_minimum_os="16.0.0"),
            "unsafe-dependency": lambda items, _: items["ios-sim-x86_64"]["ios_static_validation"]["link"].update(dependencies=["/opt/homebrew/lib/libfoo.dylib"]),
            "shell-commit": lambda items, _: items["ios-sim-arm64"]["ios_static_validation"].update(shell_commit="d" * 40),
            "binding-hash": lambda items, _: items["ios-sim-arm64"]["ios_static_validation"]["shell_binding_sha256"].update({"api.dart": "bad"}),
            "source-drift": lambda items, _: items["ios-sim-x86_64"].update(core_commit="e" * 40),
            "static-log": lambda items, temporary: (temporary / "incoming/core-ios-sim-arm64/ios-static-validation.log").write_text("tampered\n", encoding="utf-8"),
        }
        for name, mutation in mutations.items():
            with self.subTest(name=name):
                with tempfile.TemporaryDirectory() as temporary:
                    fixture = make_core_fixture(temporary)
                    mutation(fixture, Path(temporary))
                    with mock.patch.object(build_core, "ROOT", Path(temporary)):
                        with self.assertRaises(ValueError):
                            build_core.require_ios_group(fixture)

    def test_runtime_records_are_optional_by_default_but_required_when_requested(self):
        with tempfile.TemporaryDirectory() as temporary:
            fixture = make_core_fixture(temporary, with_runtime=True)
            with mock.patch.object(build_core, "ROOT", Path(temporary)):
                result = build_core.require_ios_group(fixture, require_runtime=True)
                self.assertTrue(result["ios-sim-arm64"]["runtime_verified"])
                self.assertTrue(result["ios-sim-x86_64"]["runtime_verified"])
            fixture["ios-sim-x86_64"].pop("ios_validation")
            with mock.patch.object(build_core, "ROOT", Path(temporary)):
                with self.assertRaisesRegex(ValueError, "runtime verification is missing"):
                    build_core.require_ios_group(fixture, require_runtime=True)
                default = build_core.require_ios_group(fixture)
                self.assertTrue(default["ios-sim-arm64"]["runtime_verified"])
                self.assertFalse(default["ios-sim-x86_64"]["runtime_verified"])

    def test_invalid_optional_runtime_evidence_still_fails(self):
        with tempfile.TemporaryDirectory() as temporary:
            fixture = make_core_fixture(temporary, with_runtime=True)
            fixture["ios-sim-arm64"]["ios_validation"]["result"]["version"] = "stale"
            with mock.patch.object(build_core, "ROOT", Path(temporary)):
                with self.assertRaisesRegex(ValueError, "host load/version verification"):
                    build_core.require_ios_group(fixture)


class ParallelTests(unittest.TestCase):
    def artifact(self, executable, test=True):
        return json.dumps({
            "reason": "compiler-artifact", "profile": {"test": test},
            "executable": executable,
        })

    def test_runs_all_harnesses_and_doctests(self):
        messages = "\n".join([
            self.artifact(None, False), self.artifact("build-script", False),
            self.artifact("fqapi_core-abc"), self.artifact("new_suite-def"),
            json.dumps({"reason": "build-finished", "success": True}),
        ])
        with mock.patch.object(build_core, "run", return_value=messages) as cargo, \
                mock.patch.object(subprocess, "run") as execute:
            build_core.parallel_tests()
        test = ("cargo", "test", "--manifest-path", "rust/Cargo.toml", "--locked")
        self.assertCountEqual(cargo.call_args_list, [
            mock.call(*test, "--no-run", "--message-format=json-render-diagnostics", capture=True),
            mock.call("cargo", "clippy", "--manifest-path", "rust/Cargo.toml", "--locked",
                      "--all-targets", "--", "-D", "warnings"),
            mock.call(*test, "--doc"),
        ])
        self.assertCountEqual(execute.call_args_list, [
            mock.call([binary], cwd=ROOT / "rust", check=True)
            for binary in ("fqapi_core-abc", "new_suite-def")
        ])

    def test_fails_on_missing_harness_or_nonzero_exit(self):
        with mock.patch.object(build_core, "run", return_value=self.artifact(None)):
            with self.assertRaises(ValueError):
                build_core.parallel_tests()
        with mock.patch.object(build_core, "run", return_value=self.artifact("failed-suite")), \
                mock.patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(1, "test")):
            with self.assertRaises(subprocess.CalledProcessError):
                build_core.parallel_tests()

    def test_lint_and_doctest_failures_reach_ci(self):
        for command in ("clippy", "--doc"):
            def fail(*args, **kwargs):
                if command in args:
                    raise subprocess.CalledProcessError(1, args)
                return self.artifact("suite-abc")

            with self.subTest(command=command), mock.patch.object(build_core, "run", side_effect=fail), \
                    mock.patch.object(subprocess, "run"):
                with self.assertRaises(subprocess.CalledProcessError):
                    build_core.parallel_tests()

    def test_feature_gated_targets_use_cargo_in_both_cache_modes(self):
        metadata = json.dumps({"packages": [{"targets": [
            {"name": "suite", "test": True},
            {"name": "optional", "test": True, "required-features": ["live"]},
        ]}]})
        test = ["cargo", "test"]
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)):
            cache = Path(tmp) / ".ci-state/core-tests"
            cache.mkdir(parents=True)
            manifest = cache / "binaries.json"
            manifest.write_bytes(b"stale")
            for mode in ("save", "restore"):
                for selected in (["suite-abc"], ["suite-abc", "optional-def"]):
                    messages = "\n".join(self.artifact(path) for path in selected)
                    with self.subTest(mode=mode, selected=selected), \
                            mock.patch.dict(os.environ, CORE_TEST_CACHE=mode), \
                            mock.patch.object(build_core, "run", side_effect=[metadata, messages]) as cargo:
                        binaries, restored = build_core.test_binaries(test)
                        self.assertFalse(restored)
                        self.assertEqual(binaries, selected)
                        cargo.assert_called_with(*test, "--no-run", "--message-format=json-render-diagnostics",
                                                 capture=True)
                        self.assertEqual(manifest.read_bytes(), b"stale")

    def test_cache_key_skips_feature_gated_tests_only(self):
        target = {"name": "optional", "test": True, "required-features": ["live"]}
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            for is_test in (True, False):
                output.write_bytes(b"")
                target["test"] = is_test
                metadata = json.dumps({"packages": [{"targets": [{"name": "suite", "test": True}, target]}]})
                with self.subTest(test=is_test), \
                        mock.patch.dict(os.environ, GITHUB_OUTPUT=str(output), ImageOS="ubuntu24", ImageVersion="1"), \
                        mock.patch.object(build_core, "run", return_value=metadata), \
                        mock.patch.object(subprocess, "check_output", return_value=b"tree\n"):
                    build_core.main(["test-cache-key"])
                    expected = "" if is_test else "key=" + hashlib.sha256(b"tree\nubuntu24 1\n").hexdigest() + "\n"
                    self.assertEqual(output.read_text(encoding="utf-8"), expected)

    def test_cache_save_replaces_partial_extraction(self):
        metadata = json.dumps({"packages": [{"targets": [{"name": "suite", "test": True}]}]})
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.dict(os.environ, CORE_TEST_CACHE="save"):
            binary = Path(tmp) / "suite-abc"
            binary.write_bytes(b"rebuilt")
            cache = Path(tmp) / ".ci-state/core-tests"
            cache.mkdir(parents=True)
            sibling = cache.parent / "unrelated"
            sibling.write_bytes(b"keep")
            (cache / binary.name).write_bytes(b"partial")
            (cache / "stale").touch()
            (cache / "binaries.json").write_bytes(b"{")

            with mock.patch.object(build_core, "run", side_effect=[metadata, self.artifact(str(binary))]):
                build_core.test_binaries(["cargo", "test"])
            self.assertEqual(sibling.read_bytes(), b"keep")
            self.assertEqual(set(cache.iterdir()), {cache / binary.name, cache / "binaries.json"})
            os.environ["CORE_TEST_CACHE"] = "restore"
            with mock.patch.object(build_core, "run", return_value=metadata):
                (cached,), restored = build_core.test_binaries([])
            self.assertTrue(restored)
            self.assertTrue(Path(cached).samefile(binary))
            self.assertEqual(Path(cached).read_bytes(), b"rebuilt")

    def test_cache_requires_complete_intact_test_binaries(self):
        metadata = json.dumps({"packages": [{"targets": [
            {"name": "suite", "test": True}, {"name": "example", "test": False},
        ]}]})
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.dict(os.environ, CORE_TEST_CACHE="save"):
            binary = Path(tmp) / "suite-abc"
            binary.write_bytes(b"test")
            with mock.patch.object(build_core, "run", side_effect=[metadata, self.artifact(str(binary))]):
                build_core.test_binaries(["cargo", "test"])
            os.environ["CORE_TEST_CACHE"] = "restore"
            with mock.patch.object(build_core, "run", return_value=metadata):
                (cached,), restored = build_core.test_binaries([])
                self.assertTrue(restored)
                self.assertEqual(Path(cached).read_bytes(), b"test")
                Path(cached).write_bytes(b"corrupt")
                with self.assertRaisesRegex(ValueError, "Invalid cached"):
                    build_core.test_binaries([])
                Path(cached).with_name("binaries.json").write_text("{}", encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "mismatch"):
                    build_core.test_binaries([])


class WorkflowContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = (ROOT / ".github/workflows/build-core.yml").read_text(
            encoding="utf-8"
        )

    def job(self, name, following):
        return self.workflow.split(f"  {name}:\n", 1)[1].split(
            f"  {following}:\n", 1
        )[0]

    def step(self, name):
        start = self.workflow.index(f"      - name: {name}\n")
        end = self.workflow.find("\n      - ", start + 1)
        return self.workflow[start:end]

    def test_pr_test_cache_requires_a_key(self):
        inputs = self.step("Identify PR test inputs")
        self.assertIn("if: github.event_name == 'pull_request'\n", inputs)
        self.assertIn("run: python3 scripts/build_core.py test-cache-key", inputs)
        restore = self.step("Restore matching PR test executables")
        self.assertIn("if: steps.inputs.outputs.key != ''\n", restore)
        checks = self.step("Check formatting, run Clippy and test the core")
        self.assertIn("steps.inputs.outputs.key != '' && 'save' || ''", checks)

    def test_vps_artifact_gates(self):
        self.workflow = (ROOT / ".github/workflows/vps-server.yml").read_text(encoding="utf-8")
        checks = self.job("checks", "build-linux")
        self.assertIn(
            "\n      - run: python3 scripts/test_build_core.py WorkflowContractTests.test_vps_artifact_gates\n",
            checks,
        )
        for event, following in (("pull_request", "push"), ("push", "workflow_dispatch")):
            trigger = self.workflow.split(f"  {event}:\n", 1)[1].split(f"  {following}:\n", 1)[0]
            self.assertIn("\n      - '.github/workflows/vps-server.yml'\n", trigger)
        build = self.job("build-linux", "build-linux-checked")
        checked = self.job("build-linux-checked", "release")
        release = self.job("release", "__end__")
        public = "github.event_name == 'pull_request' && !github.event.repository.private"
        full = "github.event_name != 'pull_request' || github.event.repository.private"
        self.assertIn(f"\n    if: {public}\n", build)
        self.assertNotIn("needs:", build)
        self.assertIn("steps: &linux-build-steps", build)
        self.assertIn(f"\n    if: {full}\n", checked)
        self.assertIn("\n    needs: checks\n", checked)
        self.assertIn("steps: *linux-build-steps", checked)
        artifact = self.step("Upload private build artifact")
        checksum = self.step("Upload checksum only for public pull requests")
        self.assertIn(f"if: {full}\n", artifact)
        self.assertIn("dist/novel-core-server-linux-x86_64\n            dist/SHA256SUMS", artifact)
        self.assertIn(f"if: {public}\n", checksum)
        self.assertIn("path: dist/SHA256SUMS\n", checksum)
        self.assertIn("needs: [checks, build-linux-checked]", release)
        self.assertIn("if: startsWith(github.ref, 'refs/tags/vps-v')", release)

    def test_pr_main_checks_and_release_matrix_contracts_are_preserved(self):
        checks = self.job("checks", "build")
        build = self.job("build", "assemble")
        assemble = self.job("assemble", "release")
        release = self.job("release", "sync-novel-sound")
        sync = self.job("sync-novel-sound", "__end__")
        self.assertIn("python3 scripts/test_build_core.py", checks)
        platforms = dict(re.findall(
            r"- platform: ([a-z0-9_+-]+)\n\s+runner: ([a-z0-9.-]+)", build
        ))
        self.assertEqual(platforms, {
            "android-arm64": "ubuntu-24.04",
            "android-armv7": "ubuntu-24.04",
            "windows-x64": "windows-latest",
            "linux-x86_64": "ubuntu-24.04",
            "macos-arm64": "macos-15",
            "macos-x86_64": "macos-15",
            "ios-arm64": "macos-15",
            "ios-sim-arm64": "macos-15",
            "ios-sim-x86_64": "macos-15",
        })
        self.assertIn("runtime_runner: macos-15-intel", build)
        self.assertIn(
            "runs-on: ${{ matrix.runtime_runner && github.event_name == "
            "'workflow_dispatch' && inputs.verify_ios_runtime && "
            "matrix.runtime_runner || matrix.runner }}",
            build,
        )
        for job in (build, assemble):
            self.assertIn("startsWith(github.ref, 'refs/tags/core-v')", job)
            self.assertIn(
                "github.event_name == 'workflow_dispatch' && inputs.validate_release",
                job,
            )
        self.assertIn("needs: [release]", sync)
        self.assertIn("if: startsWith(github.ref, 'refs/tags/core-v')", sync)
        self.assertNotIn("types: [published]", self.workflow)
        self.assertNotRegex(self.workflow, r"gh\s+pr\s+merge|--auto-merge")

    def test_release_defaults_to_static_ios_checks(self):
        static_step = self.step("Verify iOS archive statically against the SDK and bindings")
        self.assertIn("if: startsWith(matrix.platform, 'ios-')", static_step)
        self.assertNotIn("verify_ios_runtime", static_step)
        self.assertIn("scripts/build_core.py verify-ios-static", static_step)
        bindings_step = self.step("Read the shell's pinned FRB bindings")
        self.assertIn("if: startsWith(matrix.platform, 'ios-')", bindings_step)
        for name in (
            "Restore the pinned Flutter host toolchain",
            "Install the pinned Flutter host toolchain",
            "Enable the pinned Flutter host toolchain",
            "Run manual iOS simulator runtime handshake",
        ):
            with self.subTest(step=name):
                block = self.step(name)
                self.assertIn("github.event_name == 'workflow_dispatch'", block)
                self.assertIn("inputs.verify_ios_runtime", block)
                self.assertIn("startsWith(matrix.platform, 'ios-sim-')", block)
        runtime_run = self.step("Run manual iOS simulator runtime handshake")
        self.assertIn("scripts/build_core.py verify-ios", runtime_run)
        self.assertIn("--device auto", runtime_run)
        self.assertEqual(self.workflow.count("macos-15-intel"), 1)

    def test_manual_runtime_mode_reaches_assembly_requirement(self):
        self.assertIn(
            "verify_ios_runtime:\n"
            "        description: With validate_release, also run Flutter iOS simulator runtime handshakes",
            self.workflow,
        )
        self.assertIn("default: false", self.workflow)
        assemble_step = self.step("Assemble and validate all nine libraries")
        self.assertIn("REQUIRE_IOS_RUNTIME: ${{ github.event_name == 'workflow_dispatch'", assemble_step)
        self.assertIn("if [ \"$REQUIRE_IOS_RUNTIME\" = \"true\" ]", assemble_step)
        self.assertIn("python3 scripts/build_core.py assemble \"${args[@]}\"", assemble_step)


if __name__ == "__main__":
    unittest.main(verbosity=2)
