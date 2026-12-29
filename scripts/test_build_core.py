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
import tomllib
import unittest
from unittest import mock

import yaml


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import build_core
import generate_frb
import run_core_tests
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


class FrbGenerationTests(unittest.TestCase):
    def test_only_the_stock_byte_encoder_is_replaced(self):
        checked_in = (ROOT / generate_frb.RUST).read_text(encoding="utf-8")
        self.assertEqual(checked_in.count(generate_frb.MARKER), 1)
        stock = checked_in.replace(generate_frb.MARKER, generate_frb.GENERATED)
        self.assertEqual(generate_frb.use_bulk_encoder(stock), checked_in)
        for invalid in (
            checked_in,
            stock.replace("2.13.0", "2.14.0"),
            stock.replace("for item in self", "for item in self.iter().rev()"),
            stock + generate_frb.GENERATED + "\n",
        ):
            with self.subTest(length=len(invalid)), self.assertRaises(ValueError):
                generate_frb.use_bulk_encoder(invalid)

    def test_generation_stages_a_fresh_pair_without_editing_either_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app = root / "app"
            app.mkdir()
            for file in ("pubspec.yaml", "pubspec.lock", "analysis_options.yaml"):
                (app / file).write_text("", encoding="utf-8")
            (root / "release.json").write_text('{"frb_version":"2.13.0"}', encoding="utf-8")
            rust = root / generate_frb.RUST
            rust.parent.mkdir(parents=True)
            rust.write_bytes(b"keep")
            (root / "rust/Cargo.toml").write_text('[lib]\nname = "fqapi_core"\n', encoding="utf-8")
            original = (ROOT / generate_frb.RUST).read_bytes()
            dart = {name: b"new" for name in verify_ios_static.BINDING_NAMES}
            loader = b"stem: 'fqapi_core',\nioDirectory: 'rust/target/release/',"
            dart["frb_generated.dart"] = loader

            def codegen(command, *, cwd, check):
                self.assertTrue(check)
                self.assertIn("--no-rust-format", command)
                self.assertIn("--no-web", command)
                (cwd / generate_frb.RUST).write_bytes(original.replace(
                    generate_frb.MARKER.encode(), generate_frb.GENERATED.encode(),
                ))
                for name, content in dart.items():
                    (cwd / generate_frb.DART / name).write_bytes(content)

            with mock.patch.object(generate_frb, "ROOT", root), mock.patch.object(generate_frb, "subprocess") as cli:
                cli.check_output.return_value = "flutter_rust_bridge_codegen 2.13.0"
                cli.run.side_effect = codegen
                for name in verify_ios_static.BINDING_NAMES:
                    content = dart.pop(name)
                    with self.subTest(missing=name), self.assertRaisesRegex(ValueError, "Missing or empty"):
                        generate_frb.generate(app)
                    dart[name] = content
                dart["frb_generated.dart"] = loader.replace(b"fqapi_core", b"UNKNOWN")
                with self.assertRaisesRegex(ValueError, "library loader"):
                    generate_frb.generate(app)
                self.assertFalse((root / "dist").exists())
                dart["frb_generated.dart"] = loader
                generate_frb.generate(app)
                first, = (root / "dist").iterdir()
                (first / generate_frb.DART / "stale.dart").touch()
                generate_frb.generate(app)
            second, = set((root / "dist").iterdir()) - {first}
            self.assertEqual((second / generate_frb.RUST).read_bytes(), original)
            self.assertEqual({f.name: f.read_bytes() for f in (second / generate_frb.DART).iterdir()}, dart)
            self.assertEqual(rust.read_bytes(), b"keep")
            self.assertFalse((app / "lib").exists())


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


class ToolchainCacheTests(unittest.TestCase):
    def test_only_a_complete_pinned_host_cache_skips_install(self):
        host = build_core.TARGETS["linux-x86_64"][0]
        version = build_core.META["rust_toolchain"]
        components = ["cargo", "rustc", "rust-std", "rustfmt", "clippy"]
        query = mock.call("rustup", "component", "list", "--installed", "--toolchain", version, capture=True)
        cases = [("true", None, None), ("false", None, None), ("true", "linux-x86_64", None)]
        cases.extend(("true", None, name) for name in components)
        for hit, platform, missing in cases:
            listing = "\n".join(f"{name}-{host}" for name in components if name != missing)
            with self.subTest(hit=hit, platform=platform, missing=missing), \
                    mock.patch.dict(os.environ, CORE_TOOLCHAIN_CACHE_HIT=hit), \
                    mock.patch.object(build_core, "validate") as validate, \
                    mock.patch.object(build_core, "run", return_value=listing) as tool:
                build_core.setup(platform)
                validate.assert_called_once_with()
                calls = tool.call_args_list
                self.assertEqual(query in calls, hit == "true" and not platform)
                self.assertEqual(any(c.args[:3] == ("rustup", "toolchain", "install") for c in calls),
                                 hit != "true" or platform is not None or missing is not None)
                self.assertEqual(calls[-1], mock.call("rustc", "--version", "--verbose"))


class ParallelTests(unittest.TestCase):
    TEST = ("cargo", "test", "--manifest-path", "rust/Cargo.toml", "--locked")
    CLIPPY = ("cargo", "clippy", "--manifest-path", "rust/Cargo.toml", "--locked",
              "--all-targets", "--", "-D", "warnings")

    def artifact(self, executable, test=True):
        return json.dumps({
            "reason": "compiler-artifact", "profile": {"test": test},
            "executable": executable,
        })

    def cargo(self, *args, **kwargs):
        if "--no-run" in args:
            return "\n".join([
                self.artifact(None, False), self.artifact("build-script", False),
                self.artifact("fqapi_core-abc"), self.artifact("new_suite-def"),
                json.dumps({"reason": "build-finished", "success": True}),
            ])
        if "--config" in args:
            config = tomllib.loads(args[-1])
            python, runner, manifest = config["target"]["cfg(all())"]["runner"]
            self.assertEqual(python, sys.executable)
            self.assertEqual(Path(runner), ROOT / "scripts/run_core_tests.py")
            run_core_tests.main(Path(manifest), "fresh/new_suite-def")

    def test_runs_all_harnesses_and_doctests(self):
        plan = ("new-suite", ["fqapi_core", "new_suite"])
        with mock.patch.object(build_core, "parallel_test_plan", return_value=plan), \
                mock.patch.object(build_core, "run", side_effect=self.cargo) as cargo, \
                mock.patch.object(subprocess, "run") as execute:
            build_core.parallel_tests()
        self.assertCountEqual(cargo.call_args_list, [
            mock.call(*self.TEST, "--no-run", "--message-format=json-render-diagnostics", capture=True),
            mock.call(*self.CLIPPY),
            mock.call(*self.TEST, "--doc"),
            mock.call(*self.TEST, "--test", "new-suite", "--config", mock.ANY),
        ])
        self.assertCountEqual(execute.call_args_list, [
            mock.call([binary], check=True)
            for binary in ("fqapi_core-abc", "fresh/new_suite-def")
        ])

    def test_restored_checks_share_the_build_before_linting(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.dict(os.environ, CORE_TEST_CACHE="restore", RUNNER_TEMP=tmp):
            (Path(tmp) / "rust/target").mkdir(parents=True)
            cache = Path(tmp) / ".ci-state/core-tests"
            cache.mkdir(parents=True)
            binary = cache / "new_suite-def"
            binary.write_bytes(b"test")
            binary.chmod(0o755)
            build_core.write_json(cache / "binaries.json", {binary.name: sha256(binary)})
            plan = ("new-suite", ["new_suite"])
            with mock.patch.object(build_core, "parallel_test_plan", return_value=plan), \
                    mock.patch.object(build_core, "run", side_effect=self.cargo) as cargo, \
                    mock.patch.object(subprocess, "run") as execute:
                build_core.parallel_tests()
            self.assertEqual(
                [call for call in cargo.call_args_list if "--config" not in call.args],
                [mock.call(*self.TEST, "--doc"), mock.call(*self.CLIPPY)],
            )
            execute.assert_called_once_with(["fresh/new_suite-def"], check=True)

    def test_invalid_restore_runs_native_checks_without_executing_cached_files(self):
        plan = ("new-suite", ["new_suite"])
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.dict(os.environ, CORE_TEST_CACHE="restore"), \
                mock.patch.object(build_core, "parallel_test_plan", return_value=plan), \
                mock.patch.object(subprocess, "run") as execute:
            cache = Path(tmp) / ".ci-state/core-tests"
            cache.mkdir(parents=True)
            manifest = cache / "binaries.json"
            binary = cache / "new_suite-def"
            binary.write_bytes(b"corrupt")
            binary.chmod(0o755)
            for data in (None, b"{", b"[]", b"{}", b'{"new_suite-missing":"abc"}',
                         b'{"new_suite-def":"wrong"}', b'{"../new_suite-def":"abc"}'):
                with self.subTest(data=data), mock.patch.object(build_core, "run") as cargo, \
                        mock.patch.object(sys, "stderr") as warning:
                    if data is not None:
                        manifest.write_bytes(data)
                    build_core.parallel_tests()
                    self.assertEqual(cargo.call_args_list, [mock.call(*self.CLIPPY), mock.call(*self.TEST)])
                    self.assertIn("Ignoring invalid test cache", warning.write.call_args_list[0].args[0])
            execute.assert_not_called()
            for failure in (self.CLIPPY, self.TEST):
                def fail(*args):
                    if args == failure:
                        raise subprocess.CalledProcessError(101, args)

                with self.subTest(failure=failure), mock.patch.object(build_core, "run", side_effect=fail), \
                        mock.patch.object(sys, "stderr"), self.assertRaises(subprocess.CalledProcessError):
                    build_core.parallel_tests()

    def test_stale_restore_runs_all_tests_with_cargo_and_propagates_failure(self):
        plan = ("new-suite", ["fqapi_core", "new_suite"])
        with mock.patch.dict(os.environ, CORE_TEST_CACHE="restore"), \
                mock.patch.object(build_core, "parallel_test_plan", return_value=plan), \
                mock.patch.object(build_core, "test_binaries", return_value=["fqapi_core-old", "new_suite-old"]), \
                mock.patch.object(subprocess, "run") as execute:
            with mock.patch.object(build_core, "run", side_effect=self.cargo) as cargo:
                build_core.parallel_tests()
            self.assertCountEqual(cargo.call_args_list, [
                mock.call(*self.TEST, "--test", "new-suite", "--config", mock.ANY),
                mock.call(*self.TEST, "--doc"), mock.call(*self.CLIPPY),
                mock.call(*self.TEST, "--tests"),
            ])

            def fail(*args, **kwargs):
                if "--tests" in args:
                    raise subprocess.CalledProcessError(101, args)
                return self.cargo(*args, **kwargs)

            with mock.patch.object(build_core, "run", side_effect=fail), \
                    self.assertRaises(subprocess.CalledProcessError):
                build_core.parallel_tests()
            execute.assert_not_called()

    def test_uncached_runner_rejects_unknown_executable(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, CORE_TEST_CACHE="save"), \
                mock.patch.object(subprocess, "run") as execute:
            manifest = Path(tmp) / "tests.json"
            build_core.write_json(manifest, ["new_suite-old"])
            with self.assertRaisesRegex(ValueError, "unexpected test executable"):
                run_core_tests.main(manifest, "fresh/new_suite-def")
            execute.assert_not_called()

    def test_fails_on_missing_harness_or_runner(self):
        with mock.patch.object(build_core, "parallel_test_plan", return_value=("suite", ["suite"])):
            for artifact, error in ((None, "mismatch"), ("suite-abc", "did not complete")):
                with self.subTest(artifact=artifact), \
                        mock.patch.object(build_core, "run", return_value=self.artifact(artifact)), \
                        self.assertRaisesRegex(ValueError, error):
                    build_core.parallel_tests()

    def test_harness_lint_and_doctest_failures_reach_ci(self):
        for command in ("harness", "clippy", "--doc"):
            def fail(*args, **kwargs):
                if command in args:
                    raise subprocess.CalledProcessError(1, args)
                return self.cargo(*args, **kwargs)

            plan = ("new-suite", ["fqapi_core", "new_suite"])
            with self.subTest(command=command), \
                    mock.patch.object(build_core, "parallel_test_plan", return_value=plan), \
                    mock.patch.object(build_core, "run", side_effect=fail), \
                    mock.patch.object(subprocess, "run") as execute:
                if command == "harness":
                    execute.side_effect = subprocess.CalledProcessError(1, "test")
                with self.assertRaises(subprocess.CalledProcessError):
                    build_core.parallel_tests()

    def test_configured_runners_and_cross_targets_use_native_cargo(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.dict(os.environ, CARGO_HOME=str(Path(tmp) / "home")):
            config = Path(tmp) / ".cargo/config.toml"
            config.parent.mkdir()
            for content in ('[target."cfg(unix)"]\nrunner="wrapper"', '[build]\ntarget="host-tuple"',
                            'include = ["runner.toml"]'):
                with self.subTest(content=content):
                    config.write_text(content, encoding="utf-8")
                    self.assertTrue(build_core.custom_test_runner())
            config.unlink()
            with mock.patch.dict(os.environ, CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="wrapper"):
                self.assertTrue(build_core.custom_test_runner())

    def test_special_targets_use_native_cargo_in_both_cache_modes(self):
        suite = {"name": "suite", "kind": ["test"], "test": True}
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.object(build_core, "custom_test_runner", return_value=False):
            cache = Path(tmp) / ".ci-state/core-tests"
            cache.mkdir(parents=True)
            manifest = cache / "binaries.json"
            manifest.write_bytes(b"stale")
            for mode in ("save", "restore"):
                for target in (
                    {"name": "optional", "kind": ["test"], "test": True, "required-features": ["live"]},
                    {"name": "build", "kind": ["custom-build"], "test": False},
                    {"name": "cli", "kind": ["bin"], "test": False},
                ):
                    metadata = json.dumps({"packages": [{"targets": [suite, target]}]})
                    with self.subTest(mode=mode, target=target), \
                            mock.patch.dict(os.environ, CORE_TEST_CACHE=mode), \
                            mock.patch.object(build_core, "run", return_value=metadata) as cargo:
                        build_core.parallel_tests()
                        self.assertEqual(cargo.call_args_list[1:], [mock.call(*self.CLIPPY), mock.call(*self.TEST)])
                        self.assertEqual(manifest.read_bytes(), b"stale")

    def test_workspaces_and_custom_runners_do_not_share_a_test_environment(self):
        package = {"targets": [{"name": "suite", "kind": ["test"], "test": True}]}
        for packages, custom in (([package, package], False), ([package], True)):
            metadata = json.dumps({"packages": packages})
            with self.subTest(custom=custom), \
                    mock.patch.object(build_core, "custom_test_runner", return_value=custom), \
                    mock.patch.object(build_core, "run", return_value=metadata) as cargo:
                build_core.parallel_tests()
                self.assertEqual(cargo.call_args_list[1:], [mock.call(*self.CLIPPY), mock.call(*self.TEST)])

    @staticmethod
    def clean_tree(command, **kwargs):
        return b"" if command[1] == "status" else b"tree\n"

    def test_cache_key_tracks_checkout_and_compiler_inputs_and_is_order_independent(self):
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(build_core, "parallel_test_plan", return_value=("suite", ["suite"])), \
                mock.patch.object(subprocess, "check_output", side_effect=self.clean_tree):
            output = Path(tmp) / "key"

            def key(**env):
                output.write_bytes(b"")
                with mock.patch.dict(os.environ, clear=True, GITHUB_OUTPUT=str(output),
                                     ImageOS="ubuntu24", ImageVersion="1", **env):
                    build_core.test_cache_key()
                value = output.read_text(encoding="utf-8")
                self.assertRegex(value, r"\Akey=[0-9a-f]{64}\n\Z")
                return value

            default = key()
            self.assertEqual(default, key(GITHUB_RUN_ATTEMPT="2"))
            with mock.patch.object(build_core, "ROOT", Path(tmp) / "other checkout"):
                self.assertNotEqual(default, key())
            for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS",
                         "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
                         "CARGO_PROFILE_TEST_OPT_LEVEL", "RUSTC_WORKSPACE_WRAPPER",
                         "CARGO_BUILD_RUSTC", "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_INCREMENTAL"):
                with self.subTest(name=name):
                    self.assertNotEqual(default, key(**{name: "one"}))
                    self.assertNotEqual(key(**{name: "one"}), key(**{name: "two"}))
            self.assertEqual(key(RUSTFLAGS="one", RUSTC="two"), key(RUSTC="two", RUSTFLAGS="one"))
            self.assertNotEqual(key(RUSTFLAGS="one"), key(CARGO_ENCODED_RUSTFLAGS="one"))

    def test_cache_key_tracks_compilation_inputs_across_ci_only_changes(self):
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.object(build_core, "parallel_test_plan", return_value=("suite", ["suite"])), \
                mock.patch.dict(os.environ, ImageOS="ubuntu24", ImageVersion="1",
                                GITHUB_OUTPUT=str(Path(tmp) / "key")):
            root = Path(tmp)
            git(root, "init")

            def commit(path):
                file = root / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text("input", encoding="utf-8")
                git(root, "add", "--", path)
                git(root, "-c", "user.name=CI", "-c", "user.email=ci@example.org",
                    "commit", "-m", path)

            def key():
                build_core.test_cache_key()
                return (root / "key").read_text(encoding="utf-8").splitlines()[-1]

            commit("rust/Cargo.toml")
            first = key()
            for path in ("scripts/test_build_core.py", ".github/workflows/build-core.yml"):
                commit(path)
                self.assertEqual(first, key(), path)
            with mock.patch.object(build_core, "CARGO_TEST", (*build_core.CARGO_TEST, "--release")):
                self.assertNotEqual(first, key())
            for path in ("rust/src/lib.rs", "rust/tests/test.rs", "rust/Cargo.lock",
                         "assets/config.json", ".cargo/config.toml", "release.json", ".gitattributes"):
                before = key()
                commit(path)
                self.assertNotEqual(before, key(), path)

            for path in ("rust/src/generated.rs", "rust/src/lib.rs"):
                (root / path).write_text("dirty", encoding="utf-8")
                (root / "key").write_bytes(b"")
                build_core.test_cache_key()
                self.assertEqual((root / "key").read_bytes(), b"", path)
                if path.endswith("generated.rs"):
                    (root / path).unlink()

    def test_cache_key_skips_feature_gated_tests_only(self):
        suite = {"name": "suite", "kind": ["test"], "test": True}
        target = {"name": "optional", "kind": ["test"], "test": True, "required-features": ["live"]}
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(build_core, "custom_test_runner", return_value=False):
            output = Path(tmp) / "output"
            for is_test in (True, False):
                output.write_bytes(b"")
                target["test"] = is_test
                metadata = json.dumps({"packages": [{"targets": [suite, target]}]})
                with self.subTest(test=is_test), \
                        mock.patch.dict(os.environ, clear=True, GITHUB_OUTPUT=str(output),
                                        ImageOS="ubuntu24", ImageVersion="1"), \
                        mock.patch.object(build_core, "run", return_value=metadata), \
                        mock.patch.object(subprocess, "check_output", side_effect=self.clean_tree):
                    build_core.main(["test-cache-key"])
                    inputs = b"tree\nubuntu24 1\n" + os.fsencode(ROOT) + b"\0"
                    inputs += json.dumps([self.TEST, {}]).encode()
                    expected = "" if is_test else "key=" + hashlib.sha256(inputs).hexdigest() + "\n"
                    self.assertEqual(output.read_text(encoding="utf-8"), expected)

    def test_cache_save_replaces_partial_extraction(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.dict(os.environ, CORE_TEST_CACHE="save"):
            binary = Path(tmp) / "suite-abc"
            binary.write_bytes(b"rebuilt")
            binary.chmod(0o755)
            cache = Path(tmp) / ".ci-state/core-tests"
            cache.mkdir(parents=True)
            sibling = cache.parent / "unrelated"
            sibling.write_bytes(b"keep")
            (cache / binary.name).write_bytes(b"partial")
            (cache / "stale").touch()
            (cache / "binaries.json").write_bytes(b"{")

            with mock.patch.object(build_core, "run", return_value=self.artifact(str(binary))):
                build_core.test_binaries(["cargo", "test"], ["suite"])
            self.assertEqual(sibling.read_bytes(), b"keep")
            self.assertEqual(set(cache.iterdir()), {cache / binary.name, cache / "binaries.json"})
            os.environ["CORE_TEST_CACHE"] = "restore"
            cached, = build_core.test_binaries([], ["suite"])
            self.assertEqual(Path(cached), cache / binary.name)
            self.assertTrue(Path(cached).samefile(binary))
            self.assertEqual(Path(cached).read_bytes(), b"rebuilt")

    def test_cache_requires_complete_intact_test_binaries(self):
        metadata = json.dumps({"packages": [{"targets": [
            {"name": "fast-check", "kind": ["test"], "test": True},
            {"name": "fast_check", "kind": ["lib"], "test": True},
            {"name": "disabled", "kind": ["test"], "test": False},
        ]}]})
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(build_core, "ROOT", Path(tmp)), \
                mock.patch.dict(os.environ, CORE_TEST_CACHE="save"):
            with mock.patch.object(build_core, "custom_test_runner", return_value=False), \
                    mock.patch.object(build_core, "run", return_value=metadata):
                integration, expected = build_core.parallel_test_plan()
            self.assertEqual(integration, "fast-check")
            self.assertEqual(expected, ["fast_check", "fast_check"])
            binaries = [Path(tmp) / f"fast_check-{suffix}" for suffix in ("abc", "def")]
            for binary in binaries:
                binary.write_bytes(b"test")
                binary.chmod(0o755)
            messages = "\n".join(self.artifact(str(binary)) for binary in binaries)
            with mock.patch.object(build_core, "run", return_value=messages):
                build_core.test_binaries(["cargo", "test"], expected)
            os.environ["CORE_TEST_CACHE"] = "restore"
            cached = build_core.test_binaries([], expected)
            cache = Path(tmp) / ".ci-state/core-tests"
            self.assertEqual([Path(path) for path in cached], [cache / b.name for b in binaries])
            self.assertEqual([Path(path).read_bytes() for path in cached], [b"test", b"test"])
            Path(cached[0]).write_bytes(b"corrupt")
            with self.assertRaisesRegex(ValueError, "Invalid cached"):
                build_core.test_binaries([], expected)
            manifest = Path(cached[0]).with_name("binaries.json")
            records = json.loads(manifest.read_text(encoding="utf-8"))
            for binary in binaries:
                del records[binary.name]
                manifest.write_text(json.dumps(records), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "mismatch"):
                    build_core.test_binaries([], expected)


class WorkflowContractTests(unittest.TestCase):
    PUBLIC_PR = "github.event_name == 'pull_request' && !github.event.repository.private"
    FULL_BUILD = "github.event_name != 'pull_request' || github.event.repository.private"
    TAG_PUSH = "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/core-v')"

    @classmethod
    def setUpClass(cls):
        cls.workflow = (ROOT / ".github/workflows/build-core.yml").read_text(
            encoding="utf-8"
        )
        cls.vps_workflow = (ROOT / ".github/workflows/vps-server.yml").read_text(
            encoding="utf-8"
        )

        cls.core = yaml.load(cls.workflow, Loader=yaml.BaseLoader)
        cls.ios = yaml.load(
            (ROOT / ".github/workflows/build-ios.yml").read_text(encoding="utf-8"),
            Loader=yaml.BaseLoader,
        )

        cls.idroid = yaml.load(
            (ROOT / ".github/actions/build-idroid/action.yml").read_text(encoding="utf-8"),
            Loader=yaml.BaseLoader,
        )
        cls.guest = (ROOT / "scripts/build_idroid.sh").read_text(encoding="utf-8")

    def required_step(self, steps, field, value):
        matches = [step for step in steps if step.get(field) == value]
        self.assertEqual(len(matches), 1, f"Expected one step with {field}={value}")
        self.assertNotIn("continue-on-error", matches[0])
        return matches[0]

    def required_script(self, steps, name, commands):
        step = self.required_step(steps, "name", name)
        self.assertNotIn("if", step)
        lines = step.get("run", "").splitlines()
        for command in commands:
            self.assertIn(command, lines, name)
        return step

    def check_steps(self, jobs):
        checks = jobs["checks"]
        self.assertNotIn("if", checks)
        self.assertNotIn("continue-on-error", checks)
        return checks["steps"]

    def assert_test_cache(self, source):
        steps = self.check_steps(yaml.load(source, Loader=yaml.BaseLoader)["jobs"])
        gate = self.required_step(steps, "run", "python3 scripts/test_build_core.py")
        self.assertNotIn("if", gate)
        inputs = self.required_step(steps, "id", "inputs")
        self.assertEqual(
            inputs.get("if"),
            "github.event_name == 'pull_request' || (github.event_name == 'push' && github.ref == 'refs/heads/main')",
        )
        self.assertEqual(inputs.get("run"), "python3 scripts/build_core.py test-cache-key")
        restore = self.required_step(steps, "id", "tests")
        self.assertEqual(restore.get("if"), "steps.inputs.outputs.key != ''")
        self.assertTrue(restore["uses"].startswith("actions/cache@"))
        self.assertEqual(restore["with"]["path"], ".ci-state/core-tests")
        self.assertEqual(restore["with"]["key"], "core-tests-v2-${{ steps.inputs.outputs.key }}")
        self.assertEqual(restore["with"].get("lookup-only"), "${{ github.event_name == 'push' }}")
        self.assertNotIn("restore-keys", restore["with"])
        checks = self.required_step(steps, "run", "python3 scripts/build_core.py checks --parallel-tests")
        self.assertNotIn("if", checks)
        self.assertEqual(
            checks["env"]["CORE_TEST_CACHE"],
            "${{ github.event_name == 'pull_request' && steps.tests.outputs.cache-hit == 'true' && 'restore' || "
            "steps.inputs.outputs.key != '' && steps.tests.outputs.cache-hit != 'true' && 'save' || '' }}",
        )

    def test_pr_test_cache_requires_a_key(self):
        self.assert_test_cache(self.workflow)

    def assert_vps_gates(self, source):
        # BaseLoader resolves the shared steps and keeps "on" as a string.
        workflow = yaml.load(source, Loader=yaml.BaseLoader)
        for event in ("pull_request", "push"):
            self.assertIn(".github/workflows/vps-server.yml", workflow["on"][event]["paths"])
        jobs = workflow["jobs"]
        command = "python3 scripts/test_build_core.py WorkflowContractTests.test_vps_artifact_gates"
        checks = self.check_steps(jobs)
        gate = self.required_step(checks, "run", command)
        self.assertNotIn("if", gate)
        self.required_script(checks, "Check formatting, run Clippy and tests", (
            "rustfmt --config-path rustfmt.toml --check vps-server/src/*.rs vps-server/tests/*.rs &",
            "fmt=$!",
            "cargo clippy --manifest-path vps-server/Cargo.toml --locked --all-targets -- -D warnings &",
            "lint=$!",
            "cargo test --manifest-path vps-server/Cargo.toml --locked",
            'wait "$lint"',
            'wait "$fmt"',
        ))

        build = jobs["build-linux"]
        checked = jobs["build-linux-checked"]
        self.assertEqual(build.get("if"), self.PUBLIC_PR)
        self.assertNotIn("needs", build)
        self.assertEqual(checked.get("if"), self.FULL_BUILD)
        self.assertEqual(checked.get("needs"), "checks")
        self.assertIs(checked["steps"], build["steps"])
        panel = self.required_step(build["steps"], "name", "Build embedded admin panel")
        binary = self.required_step(build["steps"], "name", "Build release binary")
        self.assertLess(build["steps"].index(panel), build["steps"].index(binary))
        self.assertEqual(panel.get("if"), "steps.binary.outputs.cache-hit != 'true'")
        self.assertEqual(panel.get("if"), binary.get("if"))
        self.assertEqual(panel.get("working-directory"), "vps-server/web")
        self.assertIn("npm ci --no-audit --no-fund", panel["run"].splitlines())
        self.assertIn("npm run build", panel["run"].splitlines())
        self.assertEqual(binary["env"]["NOVEL_CORE_REQUIRE_WEB"], "1")
        self.assertEqual(
            binary["env"]["NOVEL_CORE_RELEASE_TAG"],
            "${{ github.ref_type == 'tag' && github.ref_name || '' }}",
        )
        verify = self.required_script(build["steps"], "Verify packaged binary", (
            'sha256sum "$binary" | cmp - SHA256SUMS',
            "sha256sum -c SHA256SUMS",
        ))

        for name, job in jobs.items():
            self.assertNotIn("continue-on-error", job)
            uploads = [
                step for step in job.get("steps", [])
                if step.get("uses", "").lower().startswith("actions/upload-artifact@")
            ]
            if name not in ("build-linux", "build-linux-checked"):
                self.assertEqual(uploads, [], name)
                continue
            self.assertEqual(len(uploads), 2, name)
            artifact, checksum = uploads
            for upload in uploads:
                self.assertLess(job["steps"].index(verify), job["steps"].index(upload))
                self.assertNotIn("continue-on-error", upload)
                self.assertEqual(upload["with"]["if-no-files-found"], "error")
            self.assertEqual(artifact.get("if"), self.FULL_BUILD)
            self.assertEqual(artifact["with"]["name"], "novel-core-server-linux-x86_64")
            self.assertEqual(
                artifact["with"]["path"].splitlines(),
                ["dist/novel-core-server-linux-x86_64", "dist/SHA256SUMS"],
            )
            self.assertEqual(checksum.get("if"), self.PUBLIC_PR)
            self.assertEqual(checksum["with"]["name"], "novel-core-server-linux-x86_64-checksum")
            self.assertEqual(checksum["with"]["path"], "dist/SHA256SUMS")

        release = jobs["release"]
        self.assertEqual(release.get("needs"), ["checks", "build-linux-checked"])
        self.assertEqual(release.get("if"), "startsWith(github.ref, 'refs/tags/vps-v')")

    def test_vps_artifact_gates(self):
        self.assert_vps_gates(self.vps_workflow)

    def test_vps_checks_and_binary_verification_cannot_be_skipped(self):
        for name in ("Check formatting, run Clippy and tests", "Verify packaged binary"):
            marker = f"      - name: {name}\n"
            self.assertEqual(self.vps_workflow.count(marker), 1)
            for condition in ("if: false", "continue-on-error: true"):
                with self.subTest(step=name, condition=condition):
                    modified = self.vps_workflow.replace(marker, f"{marker}        {condition}\n")
                    with self.assertRaises(AssertionError):
                        self.assert_vps_gates(modified)

    def test_checks_must_run_and_propagate_failures(self):
        for source, check in ((self.workflow, self.assert_test_cache),
                              (self.vps_workflow, self.assert_vps_gates)):
            for condition in ("if: false", "continue-on-error: true"):
                with self.subTest(workflow=source.splitlines()[0], condition=condition):
                    modified = source.replace("  checks:\n", f"  checks:\n    {condition}\n", 1)
                    with self.assertRaises(AssertionError):
                        check(modified)

    def test_commented_workflow_gates_are_rejected(self):
        for source, check, lines in (
            (self.workflow, self.assert_test_cache, (
                "        if: github.event_name == 'pull_request' || "
                "(github.event_name == 'push' && github.ref == 'refs/heads/main')",
                "        if: steps.inputs.outputs.key != ''",
                "          lookup-only: ${{ github.event_name == 'push' }}",
            )),
            (self.vps_workflow, self.assert_vps_gates, (
                f"        if: {self.FULL_BUILD}",
                f"        if: {self.PUBLIC_PR}",
                "          npm run build",
                '          wait "$fmt"',
                '          wait "$lint"',
                '          sha256sum "$binary" | cmp - SHA256SUMS',
                "          sha256sum -c SHA256SUMS",
                "    needs: [checks, build-linux-checked]",
                "    if: startsWith(github.ref, 'refs/tags/vps-v')",
            )),
        ):
            for line in lines:
                with self.subTest(gate=line.strip()):
                    original = f"\n{line}\n"
                    self.assertEqual(source.count(original), 1)
                    # Keep shell comments inside the YAML block scalar.
                    commented = re.sub(r"^(\s*)", r"\1# ", line)
                    with self.assertRaises(AssertionError):
                        check(source.replace(original, f"\n{commented}\n"))

    def test_only_main_pushes_use_the_separate_checks_queue(self):
        workflow = yaml.load(self.workflow, Loader=yaml.BaseLoader)
        self.assertEqual(workflow["concurrency"], {
            "group": (
                "${{ github.event_name == 'push' && github.ref == 'refs/heads/main' "
                "&& 'core-checks' || 'core' }}-${{ github.ref }}"
            ),
            "cancel-in-progress": "${{ github.event_name == 'pull_request' }}",
        })

    def assert_matrix_gates(self, jobs):
        parallel = ["checks", "build", "ios", "macos"]
        for name in parallel:
            self.assertNotIn("needs", jobs[name])
        self.assertEqual(jobs["assemble"]["needs"], parallel)
        self.assertEqual(jobs["release"]["needs"], [*parallel, "assemble"])
        self.assertEqual(jobs["sync-novel-sound"]["needs"], ["release"])
        for name in (*parallel, "assemble", "release", "sync-novel-sound"):
            self.assertNotIn("continue-on-error", jobs[name])
        # A status function anywhere in the expression disables the implicit
        # success() gate, even if the tag / dispatch predicates still match.
        validation = "github.event_name == 'workflow_dispatch' && inputs.validate_release"
        for name in ("build", "ios", "macos", "assemble"):
            self.assertEqual(" ".join(jobs[name]["if"].split()), f"({self.TAG_PUSH}) || ({validation})")
        for name in ("release", "sync-novel-sound"):
            self.assertEqual(jobs[name]["if"], self.TAG_PUSH)

    def test_matrix_starts_independently_but_assembly_and_publish_wait_for_checks(self):
        self.assert_matrix_gates(self.core["jobs"])

    def test_matrix_rejects_overrides_of_implicit_success(self):
        for job in ("build", "ios", "macos", "assemble", "release", "sync-novel-sound"):
            with self.subTest(job=job):
                modified = copy.deepcopy(self.core["jobs"])
                modified[job]["if"] = "success() == false || " + modified[job]["if"]
                with self.assertRaises(AssertionError):
                    self.assert_matrix_gates(modified)

    def test_pr_main_checks_and_release_matrix_contracts_are_preserved(self):
        events = self.core["on"]
        self.assertEqual(set(events), {"pull_request", "push", "workflow_dispatch"})
        for event in ("pull_request", "push"):
            self.assertEqual(events[event]["branches"], ["main"])
            for path in (
                "rust/**", "assets/**", ".cargo/**", ".gitattributes", "rustfmt.toml",
                "release.json", "codemagic.yaml", "scripts/**",
                ".github/workflows/build-core.yml", ".github/workflows/build-ios.yml",
                ".github/actions/build-idroid/**",
            ):
                self.assertIn(path, events[event]["paths"])
        self.assertEqual(events["push"]["tags"], ["core-v*"])
        jobs = self.core["jobs"]
        checks = self.check_steps(jobs)
        for suite in ("build_core", "codemagic", "sync_core_release", "verify_idroid"):
            gate = self.required_step(checks, "run", f"python3 scripts/test_{suite}.py")
            self.assertNotIn("if", gate)

        build = jobs["build"]
        self.assertEqual(build["runs-on"], "${{ matrix.runner }}")
        self.assertCountEqual(
            [(entry["platform"], entry["runner"]) for entry in build["strategy"]["matrix"]["include"]],
            [
                ("android-arm64", "ubuntu-24.04"),
                ("android-armv7", "ubuntu-24.04"),
                ("windows-x64", "windows-latest"),
                ("linux-x86_64", "ubuntu-24.04"),
            ],
        )
        ios = jobs["ios"]
        self.assertEqual(ios["uses"], "./.github/workflows/build-ios.yml")
        self.assertNotIn("secrets", ios)
        self.assertNotIn("with", ios)

    def test_dispatch_uses_static_checks_without_runner_overrides(self):
        inputs = self.core["on"]["workflow_dispatch"]["inputs"]
        self.assertEqual(set(inputs), {"validate_release"})
        option = inputs["validate_release"]
        self.assertEqual(option["default"], "false")
        self.assertEqual(option["type"], "boolean")
        for event in ("workflow_dispatch", "workflow_call"):
            self.assertFalse(self.ios["on"][event])
        self.assertEqual(set(self.ios["jobs"]), {"build"})
        for name in ("assemble", "release"):
            steps = self.core["jobs"][name]["steps"]
            assemble = self.required_step(steps, "run", "python3 scripts/build_core.py assemble")
            self.assertNotIn("if", assemble)

    def test_publish_permissions_are_isolated_from_sync(self):
        jobs = self.core["jobs"]
        self.assertEqual(self.core["permissions"], {"contents": "read", "actions": "read"})
        self.assertEqual(jobs["release"]["permissions"], {"contents": "write", "actions": "read"})
        self.assertEqual(jobs["sync-novel-sound"]["permissions"], {"contents": "read"})
        self.assertNotRegex(self.workflow, r"gh\s+pr\s+merge|--auto-merge")

    def test_release_defaults_to_static_ios_checks(self):
        self.assertEqual(set(self.ios["on"]), {"workflow_call", "workflow_dispatch"})
        self.assertEqual(self.ios["permissions"], {"contents": "read", "actions": "read"})
        build = self.ios["jobs"]["build"]
        self.assertNotIn("if", build)
        self.assertNotIn("continue-on-error", build)
        steps = build["steps"]
        inputs = self.required_step(steps, "id", "inputs")
        self.assertNotIn("if", inputs)
        self.assertIn("python3 scripts/build_core.py validate", inputs["run"].splitlines())
        bindings = self.required_step(steps, "name", "Read the shell's pinned FRB bindings")
        self.assertNotIn("if", bindings)
        self.assertEqual(bindings["with"]["repository"], "${{ steps.inputs.outputs.app_repository }}")
        self.assertEqual(bindings["with"]["ref"], "${{ steps.inputs.outputs.app_commit }}")
        guest = self.required_step(steps, "uses", "./source/.github/actions/build-idroid")
        self.assertLess(steps.index(bindings), steps.index(guest))
        verify = self.required_step(steps, "run", "python3 scripts/verify_idroid.py")
        self.assertNotIn("if", verify)
        self.assertLess(steps.index(guest), steps.index(verify))

    def test_ios_assembly_uses_only_verified_archives(self):
        steps = self.ios["jobs"]["build"]["steps"]
        verify = self.required_step(steps, "run", "python3 scripts/verify_idroid.py")
        for platform in ("ios-arm64", "ios-sim-arm64", "ios-sim-x86_64"):
            upload = self.required_upload(steps, f"source/dist/{platform}/*", f"core-{platform}")
            self.assertLess(steps.index(verify), steps.index(upload))

        for job in ("assemble", "release"):
            download = self.required_step(
                self.core["jobs"][job]["steps"], "run",
                'gh run download "$GITHUB_RUN_ID" --repo "$GITHUB_REPOSITORY" '
                "--pattern 'core-*' --dir incoming",
            )
            self.assertNotIn("if", download)

    def required_upload(self, steps, path, name):
        uploads = [
            step for step in steps
            if step.get("uses", "").startswith("actions/upload-artifact@")
            and step["with"]["path"] == path
        ]
        self.assertEqual(len(uploads), 1)
        upload = uploads[0]
        self.assertNotIn("if", upload)
        self.assertNotIn("continue-on-error", upload)
        self.assertEqual(upload["with"]["name"], name)
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        return upload

    def test_github_workflows_only_schedule_linux_and_windows_runners(self):
        for path in (ROOT / ".github/workflows").glob("*.y*ml"):
            workflow = yaml.load(path.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
            for name, job in workflow["jobs"].items():
                if "uses" in job:
                    continue  # Reusable workflows declare their own runners.
                with self.subTest(workflow=path.name, job=name):
                    runner = job["runs-on"]
                    if runner == "${{ matrix.runner }}":
                        labels = [entry["runner"] for entry in job["strategy"]["matrix"]["include"]]
                    else:
                        labels = [runner]
                    for label in labels:
                        self.assertRegex(label, r"^(ubuntu|windows)-[a-zA-Z0-9.-]+$")

    def test_all_apple_libraries_use_idroid_on_linux_arm(self):
        ios = self.ios["jobs"]["build"]
        macos = self.core["jobs"]["macos"]
        for platform, job in (("ios", ios), ("macos", macos)):
            with self.subTest(platform=platform):
                self.assertEqual(job["runs-on"], "ubuntu-24.04-arm")
                steps = job["steps"]
                self.assertEqual(steps[0]["with"]["ref"], "${{ github.sha }}")
                self.assertEqual(steps[0]["with"]["path"], "source")
                build = self.required_step(steps, "uses", "./source/.github/actions/build-idroid")
                self.assertNotIn("if", build)
                self.assertEqual(build["with"]["platform"], platform)
                if platform == "macos":
                    for target in ("macos-arm64", "macos-x86_64"):
                        upload = self.required_upload(steps, f"source/dist/{target}/*", f"core-{target}")
                        self.assertLess(steps.index(build), steps.index(upload))

    def test_macos_guest_sets_native_sdk_and_per_architecture_deployment_targets(self):
        lines = [line.strip() for line in self.guest.splitlines()]
        macos = lines.index("macos)")
        loop = lines.index('for platform in "${targets[@]}"; do')
        build = lines.index('python3 scripts/build_core.py build --platform "$platform"')
        self.assertIn('SDKROOT=$(xcrun --sdk macosx --show-sdk-path)', lines[macos:loop])
        self.assertIn("export SDKROOT", lines[macos:loop])
        self.assertIn('export CFLAGS="-isysroot $SDKROOT"', lines[macos:loop])
        for arch, minimum in (("arm64", "11.0"), ("x86_64", "10.12")):
            self.assertIn(f"macos-{arch}) export MACOSX_DEPLOYMENT_TARGET={minimum} ;;", lines[loop:build])

    def test_idroid_runs_pinned_xcode_and_static_checks_offline(self):
        self.assertEqual(self.idroid["runs"]["using"], "composite")
        steps = self.idroid["runs"]["steps"]
        xcode = self.required_step(steps, "id", "xcode")
        self.assertNotIn("if", xcode)
        self.assertRegex(xcode["uses"], r"^owngoal-dev/xcodebuild-linux-action-arm64@[0-9a-f]{40}$")
        self.assertEqual(xcode["with"]["enable-network"], "false")
        self.assertEqual(xcode["with"]["github-token"], "")
        launch = self.required_script(steps, "Build and verify the requested Apple libraries in the guest", (
            '  -- /bin/bash /work/workspace/source/scripts/build_idroid.sh "$PLATFORM"',
        ))
        self.assertLess(steps.index(xcode), steps.index(launch))
        self.assertEqual(launch["env"]["PLATFORM"], "${{ inputs.platform }}")
        self.assertEqual(launch["env"]["RUNNER"], "${{ steps.xcode.outputs.runner }}")
        lines = [line.strip() for line in self.guest.splitlines()]
        for line in (
            "set -euo pipefail",
            'export CARGO_HOME="$PWD/guest-cargo" CARGO_NET_OFFLINE=true CODE_SIGNING_ALLOWED=NO',
            "targets=(ios-arm64 ios-sim-arm64 ios-sim-x86_64)",
            "targets=(macos-arm64 macos-x86_64)",
            'for platform in "${targets[@]}"; do',
            'python3 scripts/build_core.py build --platform "$platform"',
            'python3 scripts/build_core.py verify-ios-static --platform "$platform" --shell ../bindings',
        ):
            self.assertIn(line, lines)


if __name__ == "__main__":
    unittest.main(verbosity=2)
