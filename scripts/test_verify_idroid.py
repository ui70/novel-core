#!/usr/bin/env python3
"""Targeted checks for iDroid's per-member and full export validation."""

import hashlib
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest import mock

import verify_idroid as verify


ARM64 = 0x0100000C
X86_64 = 0x01000007
MAGIC = b"!<arch>\n"


def obj(cpu=ARM64, platform=2, symbol=b"_api"):
    version = b""
    if platform == "legacy":
        version = struct.pack("<4I", 0x25, 16, 0, 0)
    elif platform:
        version = struct.pack("<6I", 0x32, 24, platform, 0, 0, 0)
    offset = 32 + len(version) + 24
    strings = b"\0" + symbol + b"\0_hidden\0"
    header = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 1, 1 + bool(version), offset - 32, 0, 0)
    # One public definition, then local, private external, undefined and debugging entries.
    entries = b"".join(
        struct.pack("<IBBHQ", 1 if flags == 15 else len(symbol) + 2, flags, 1, 0, 0)
        for flags in (15, 14, 31, 1, 225)
    )
    symtab = struct.pack("<6I", 2, 24, offset, 5, offset + len(entries), len(strings))
    return header + version + symtab + entries + strings


def member(data):
    data = b"code.o\0\0" + data
    return b"#1/8".ljust(48) + str(len(data)).encode().ljust(10) + b"\x60\n" + data + b"\n" * (len(data) % 2)


class IdroidTests(unittest.TestCase):
    def setUp(self):
        self.reference = {"common_exports": ["_api"], "targets": {
            "ios-arm64": {"unversioned": [], "exports": []}
        }}

    def test_reviewed_release_covers_every_target_and_ffi_symbol(self):
        baseline = json.loads(verify.BASELINE.read_text(encoding="utf-8"))
        self.assertEqual(set(baseline["targets"]), set(verify.build_core.IOS_ARCH))
        self.assertEqual(set(verify.TARGETS), set(verify.build_core.IOS_ARCH))
        for target, spec in baseline["targets"].items():
            with self.subTest(target=target):
                self.assertRegex(spec["sha256"], r"^[a-f0-9]{64}$")
                exports = baseline["common_exports"] + spec["exports"]
                self.assertEqual(len(exports), 78)
                self.assertEqual(len(set(exports)), 78)
                self.assertTrue({"_" + s for s in verify.build_core.IOS_SYMBOLS} <= set(exports))
                self.assertEqual(spec["unversioned"], [])

    def test_legacy_and_current_platforms(self):
        for name, cpu, platform in (
            ("ios-arm64", ARM64, "legacy"),
            ("ios-sim-arm64", ARM64, 7),
            ("ios-sim-x86_64", X86_64, "legacy"),
        ):
            with self.subTest(target=name):
                self.assertEqual(verify.inspect(MAGIC + member(obj(cpu, platform)), name), ({"_api"}, []))

    def test_rejects_mixed_members_and_export_drift(self):
        good = MAGIC + member(obj())
        self.assertEqual(verify.verify_exports(good, "ios-arm64", self.reference), ["_api"])
        for invalid in (
            good[:-1], good + member(obj(cpu=X86_64)), good + member(obj(platform=7)),
            good + member(obj(symbol=b"_extra")), MAGIC + member(obj(symbol=b"_renamed")),
        ):
            with self.assertRaises(ValueError):
                verify.verify_exports(invalid, "ios-arm64", self.reference)

    def test_untagged_members_require_exact_name_digest_and_count(self):
        untagged = obj(platform=None)
        archive = MAGIC + member(obj()) + member(untagged)
        allowed = self.reference["targets"]["ios-arm64"]["unversioned"]
        allowed.append(["code.o", hashlib.sha256(untagged).hexdigest()])
        self.assertEqual(verify.verify_exports(archive, "ios-arm64", self.reference), ["_api"])
        for invalid in (
            archive + member(untagged), archive.replace(b"code.o", b"fake.o"),
            archive.replace(b"_hidden", b"_edited"),
        ):
            with self.assertRaisesRegex(ValueError, "without platform metadata"):
                verify.verify_exports(invalid, "ios-arm64", self.reference)

    def test_rejects_different_commit_before_exporting(self):
        core = verify.build_core
        target = "ios-arm64"
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(core, "ROOT", Path(tmp)), \
                mock.patch.object(core, "validate"), mock.patch.object(core, "run", return_value="b" * 40):
            folder = Path(tmp) / "dist" / target
            folder.mkdir(parents=True)
            archive = folder / core.filename(target)
            archive.write_bytes(MAGIC + member(obj()))
            item = {
                "platform": target, "target": core.TARGETS[target][0], "file": archive.name,
                "core_commit": "a" * 40, "rust_tree": core.META["rust_tree"], "app_version": core.VERSION,
                "sha256": core.digest(archive), "bytes": archive.stat().st_size,
            }
            (folder / "metadata.json").write_text(json.dumps(item), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "identity or checksum mismatch"):
                verify.main()
            self.assertFalse((folder / "exports.txt").exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
