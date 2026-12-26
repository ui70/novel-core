#!/usr/bin/env python3
"""Regenerate the paired Rust and Dart bindings in isolation for review."""

import argparse
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib

from verify_ios_static import BINDING_NAMES

ROOT = Path(__file__).resolve().parents[1]
RUST = Path("rust/src/frb_generated.rs")
DART = Path("lib/src/rust")
VERSION = "2.13.0"

# Exact output of 2.13.0 with rust_format disabled. Review new codecs manually.
GENERATED = """                impl SseEncode for Vec<u8> {
                    // Codec=Sse (Serialization based), see doc to use other codecs
                    fn sse_encode(self, serializer: &mut flutter_rust_bridge::for_generated::SseSerializer) {<i32>::sse_encode(self.len() as _, serializer);
        for item in self { <u8>::sse_encode(item, serializer); }}
                }"""
MARKER = "                // Vec<u8> encoding lives in frb_bytes.rs."


def use_bulk_encoder(source):
    if (f'FLUTTER_RUST_BRIDGE_CODEGEN_VERSION: &str = "{VERSION}";' not in source
            or len(re.findall(r"\bimpl\s+SseEncode\s+for\s+Vec\s*<\s*u8\s*>", source)) != 1
            or source.count("\n" + GENERATED + "\n") != 1 or MARKER in source):
        raise ValueError("Unexpected FRB Vec<u8> encoder. Review the generated wire format and frb_bytes.rs.")
    return source.replace(GENERATED, MARKER)


def generate(app):
    version = json.loads((ROOT / "release.json").read_text(encoding="utf-8"))["frb_version"]
    tool = "flutter_rust_bridge_codegen"
    if version != VERSION or subprocess.check_output([tool, "--version"], text=True).strip() != f"{tool} {VERSION}":
        raise ValueError(f"Expected {tool} {VERSION} and the same release.json frb_version")

    # Recreate the original joint layout so the Dart loader keeps rust/target/release/.
    with tempfile.TemporaryDirectory(prefix="novel-frb-") as tmp:
        stage = Path(tmp)
        shutil.copytree(ROOT / "rust", stage / "rust", ignore=shutil.ignore_patterns("target"))
        for name in ("pubspec.yaml", "pubspec.lock", "analysis_options.yaml"):
            shutil.copyfile(app / name, stage / name)
        (stage / DART).mkdir(parents=True)
        subprocess.run([
            tool, "generate", "--rust-input", "crate::api", "--rust-root", "rust/",
            "--dart-output", DART.as_posix(), "--no-web", "--no-rust-format",
            "--no-add-mod-to-lib", "--no-auto-upgrade-dependency", "--stop-on-error",
        ], cwd=stage, check=True)
        source = use_bulk_encoder((stage / RUST).read_text(encoding="utf-8"))
        for name in BINDING_NAMES:
            binding = stage / DART / name
            if not binding.is_file() or not binding.stat().st_size:
                raise ValueError(f"Missing or empty FRB Dart binding: {name}")
        # FRB can silently emit 'UNKNOWN' when cargo metadata fails.
        stem = tomllib.loads((stage / "rust/Cargo.toml").read_text(encoding="utf-8"))["lib"]["name"]
        dart = (stage / DART / "frb_generated.dart").read_text(encoding="utf-8")
        if f"stem: '{stem}'," not in dart or "ioDirectory: 'rust/target/release/'," not in dart:
            raise ValueError("Unexpected FRB library loader. Check cargo metadata and the crate layout.")
        (ROOT / "dist").mkdir(exist_ok=True)
        out = Path(tempfile.mkdtemp(prefix="frb-", dir=ROOT / "dist"))
        (out / RUST).parent.mkdir(parents=True, exist_ok=True)
        (out / RUST).write_bytes(source.encode("utf-8"))
        shutil.copytree(stage / DART, out / DART)
        print(f"Review both binding sets in {out} before updating either repository.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, required=True, help="Local novel-sound checkout")
    generate(parser.parse_args().app)
