#!/usr/bin/env python3

import copy
import hashlib
import json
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
import generate_frb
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
