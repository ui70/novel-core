#!/usr/bin/env python3
"""Cargo target runner for the Core package's independent test harnesses."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import sys


def execute(binary):
    print(f"Running {binary}", flush=True)
    subprocess.run([binary], check=True)


def main(manifest, cargo_binary):
    binaries = json.loads(manifest.read_text(encoding="utf-8"))
    # Use Cargo's freshly selected executable exactly once, even on a cache hit.
    names = [Path(binary).name for binary in binaries]
    selected = Path(cargo_binary).name
    if selected not in names:
        if os.environ.get("CORE_TEST_CACHE") != "restore":
            raise ValueError(f"Cargo selected an unexpected test executable: {selected}")
        print("Cargo selected a different executable. Rebuilding all test targets.", flush=True)
        manifest.with_suffix(".stale").touch()
        return
    binaries[names.index(selected)] = cargo_binary
    slow = {"playback_recovery", "device_pool", "decoder_retry_mixed", "device_pool_no_key"}
    binaries.sort(key=lambda path: Path(path).name.rsplit("-", 1)[0] not in slow)
    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(execute, binaries))
    manifest.with_suffix(".done").touch()


if __name__ == "__main__":
    main(Path(sys.argv[1]), sys.argv[2])
