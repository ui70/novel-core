"""Local regression cases for Apple linker maps. No Apple tools required."""

import unittest
from pathlib import Path
from unittest.mock import patch

from check_ios_app import REQUIRED, exported_symbols, inspect_link_map


class LinkEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.root = Path("sample app").resolve()
        self.bundle = self.root / "build/ios/iphonesimulator/Runner.app"
        self.product = self.root / "build/ios/Debug-iphonesimulator/Runner.app/Runner.debug.dylib"
        self.archive = self.root / "ios/Frameworks/iphonesimulator/libfqapi_core.a"
        self.exports = {name: 0x100003ABC + 4 * n for n, name in enumerate(sorted(REQUIRED))}
        self.symbols = {"Runner": {}, "Runner.debug.dylib": self.exports}
        self.lines = [
            f"# Path: {self.product}", "# Arch:   arm64 ", "# Object files:",
            f"[  1] {self.archive}(fqapi_core.rcgu.o)",
            f"[  2] {self.archive}[3](bridge.o)",
            "[  3] /other/plugin.a(plugin.o)",
            "# Sections:", "# Symbols:", "# Address\tSize\tFile  Name",
            *(f"0x{addr:X}\t0x00000004\t[  {n % 2 + 1}] {name}"
              for n, (name, addr) in enumerate(self.exports.items())),
        ]

    def owners(self, lines):
        return inspect_link_map(lines, self.archive, self.bundle, self.symbols)["owners"]

    def test_debug_library_and_flutter_copy(self):
        self.assertEqual(self.owners(self.lines).keys(), REQUIRED)
        self.lines[0] = f"# Path: {self.bundle / 'Runner.debug.dylib'}"
        self.assertEqual(self.owners(self.lines).keys(), REQUIRED)

    def test_no_cross_binary_or_cross_directory_matches(self):
        for output in (self.bundle / "Runner", self.root / "other/Runner.app/Runner.debug.dylib"):
            with self.subTest(output=output):
                self.assertFalse(self.owners([f"# Path: {output}", *self.lines[1:]]))
        other = self.root / "other/iphonesimulator/libfqapi_core.a"
        self.assertFalse(self.owners([s.replace(str(self.archive), str(other)) for s in self.lines]))

    def test_only_live_symbols_from_the_right_object_and_address(self):
        last = self.lines[-1]
        for tail in ([last.replace("[  1]", "[  3]")],
                     [last.replace(last.split()[0], "0xDEADBEEF")],
                     ["# Dead Stripped Symbols:", last]):
            with self.subTest(tail=tail):
                self.assertNotEqual(self.owners(self.lines[:-1] + tail).keys(), REQUIRED)

    def test_device_nm_and_architecture(self):
        bundle = self.root / "build/ios/iphoneos/Runner.app"
        archive = self.root / "ios/Frameworks/iphoneos/libfqapi_core.a"
        product = self.root / "build/ios/Release-iphoneos/Runner.app/Runner"
        nm = "".join(f"{addr:016x} T {name}\n" for name, addr in self.exports.items())
        with patch("subprocess.check_output", return_value=nm + "0000000000000100 T _unrelated\n"):
            exports = {"Runner": exported_symbols(bundle / "Runner")}
        self.assertEqual(exports["Runner"], self.exports)
        lines = [line.replace(str(self.archive), str(archive)) for line in self.lines]
        lines[0] = f"# Path: {product}"
        self.assertEqual(inspect_link_map(lines, archive, bundle, exports)["owners"].keys(), REQUIRED)
        lines[1] = "# Arch: x86_64"
        self.assertFalse(inspect_link_map(lines, archive, bundle, exports)["owners"])


if __name__ == "__main__":
    unittest.main()
