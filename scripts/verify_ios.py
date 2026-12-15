"""Run an exact candidate archive in a temporary Flutter iOS host."""

import hashlib
import json
import platform as host_platform
import queue
import re
import shutil
import subprocess
import threading
import time
import tomllib

MARKER = "NOVEL_CORE_IOS_SMOKE "


def run(*args, cwd=None):
    print("+ " + " ".join(map(str, args)), flush=True)
    return subprocess.check_output(list(map(str, args)), text=True, cwd=cwd).strip()


def run_host(command, log, host):
    messages = queue.Queue()
    process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, text=True, bufsize=1, cwd=host)

    def read_output():
        for line in process.stdout:
            messages.put(line)
        messages.put(None)

    reader = threading.Thread(target=read_output, daemon=True)
    reader.start()
    app_id = None
    try:
        deadline = time.monotonic() + 600
        with log.open("w", encoding="utf-8") as output:
            while time.monotonic() < deadline:
                try:
                    line = messages.get(timeout=1)
                except queue.Empty:
                    continue
                if line is None:
                    break
                output.write(line)
                output.flush()
                print(line.rstrip(), flush=True)
                # Flutter also forwards early iOS stdout as plain lines before
                # the VM service attaches, even when --machine is enabled.
                host_log = line if app_id and line.startswith("flutter: " + MARKER) else None
                try:
                    events = json.loads(line)
                except json.JSONDecodeError:
                    events = []
                if not isinstance(events, list):
                    continue
                for event in events:
                    if not isinstance(event, dict):
                        continue
                    params = event.get("params", {})
                    if event.get("event") == "app.start":
                        app_id = params.get("appId")
                    message = params.get("log", "")
                    # iOS device logs can retain Flutter's "flutter: " prefix.
                    if (event.get("event") == "app.log" and app_id
                            and params.get("appId") == app_id and MARKER in message):
                        host_log = message
                    if event.get("event") == "app.stop" and params.get("appId") == app_id:
                        raise ValueError(f"iOS host stopped before its handshake; see {log}: {params}")
                if host_log:
                    result = json.loads(host_log.split(MARKER, 1)[1])
                    if result.get("ok") is not True:
                        raise ValueError(f"iOS host rejected the core: {result}")
                    return result
        raise ValueError(f"No successful iOS host handshake within 600 seconds; see {log}")
    finally:
        if process.poll() is None:
            if app_id:
                try:
                    process.stdin.write(json.dumps([{
                        "id": 1, "method": "app.stop", "params": {"appId": app_id},
                    }]) + "\n")
                    process.stdin.flush()
                    process.wait(timeout=15)
                except (OSError, subprocess.TimeoutExpired):
                    pass
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=15)
        reader.join(timeout=5)
        process.stdout.close()
        process.stdin.close()


def verify(root, meta, archive, platform, shell, device_id, temporary, symbols, log, team):
    if not shutil.which("flutter"):
        raise ValueError("verify-ios requires Flutter on PATH")
    simulator = platform.startswith("ios-sim-")
    arch = "x86_64" if platform == "ios-sim-x86_64" else "arm64"
    device = None
    if device_id == "auto":
        if not simulator or host_platform.machine() != arch:
            raise ValueError(f"Automatic simulator selection requires a matching {arch} Mac")
        available = json.loads(run("xcrun", "simctl", "list", "devices", "available", "--json"))
        iphones = [(runtime, device) for runtime, devices in available["devices"].items()
                   if ".iOS-" in runtime for device in devices
                   if device.get("isAvailable") and device["name"].startswith("iPhone")]
        if not iphones:
            raise ValueError("No available iPhone simulator in this Xcode installation")
        runtime, selected = next(((runtime, device) for runtime, device in iphones
                                  if device["state"] == "Booted"), iphones[0])
        device_id = selected["udid"]
        if selected["state"] != "Booted":
            run("xcrun", "simctl", "boot", device_id)
        run("xcrun", "simctl", "bootstatus", device_id, "-b")
        device = {
            "id": device_id,
            "name": selected["name"],
            "runtime": runtime,
            "targetPlatform": "ios",
            "emulator": True,
            "isSupported": True,
        }
    else:
        devices = json.loads(run("flutter", "devices", "--machine", "--device-timeout", "60"))
        device = next((item for item in devices if item["id"] == device_id), None)
    if (not device or device.get("targetPlatform") != "ios"
            or device.get("emulator") != simulator):
        raise ValueError(f"Select an existing {'simulator' if simulator else 'physical iPhone'} for {platform}")
    if (team and not re.fullmatch(r"[A-Z0-9]{10}", team)) or (not simulator and not team):
        raise ValueError("Physical-device validation requires --team with an Apple development team ID")

    bindings = shell / "lib/src/rust"
    generated = (bindings / "frb_generated.dart").read_text(encoding="utf-8")
    expected_hash = int(re.search(r"int get rustContentHash => (-?\d+);", generated)[1])
    frb_version = re.search(r"String get codegenVersion => '([^']+)';", generated)[1]
    if frb_version != meta["frb_version"]:
        raise ValueError("Shell FRB version differs from release.json")
    shell_commit = run("git", "-C", shell, "rev-parse", "HEAD")
    if shell_commit != meta["app_commit"]:
        raise ValueError("Shell bindings must come from release.json.app_commit")
    cargo = tomllib.loads((root / "rust/Cargo.toml").read_text(encoding="utf-8"))
    expected_version = f"fqapi_core {cargo['package']['version']}"
    sha256 = hashlib.sha256(archive.read_bytes()).hexdigest()
    flutter_version = json.loads(run("flutter", "--version", "--machine"))
    if flutter_version["frameworkVersion"] != meta["ios_smoke_flutter_version"]:
        raise ValueError("Flutter host version differs from release.json")

    host = temporary / "core_smoke"
    run("flutter", "create", "--empty", "--platforms=ios", "--project-name=core_smoke",
        "--org=org.novelcore", "--no-pub", host)
    (host / "pubspec.yaml").write_text(
        "name: core_smoke\npublish_to: none\nenvironment:\n  sdk: '>=3.4.0 <4.0.0'\n"
        "dependencies:\n  flutter:\n    sdk: flutter\n"
        f"  flutter_rust_bridge: {frb_version}\n", encoding="utf-8")
    copied = host / "lib/src/rust"
    copied.mkdir(parents=True)
    binding_hashes = {}
    for name in ("api.dart", "frb_generated.dart", "frb_generated.io.dart"):
        source = bindings / name
        shutil.copyfile(source, copied / name)
        binding_hashes[name] = hashlib.sha256((copied / name).read_bytes()).hexdigest()
    shutil.copyfile(root / "scripts/ios_smoke.dart", host / "lib/main.dart")
    frameworks = host / "ios/Frameworks"
    frameworks.mkdir()
    shutil.copyfile(archive, frameworks / "libfqapi_core.a")
    flags = (
        f"\nIPHONEOS_DEPLOYMENT_TARGET = {meta['ios_deployment_target']}\n"
        'OTHER_LDFLAGS = $(inherited) -force_load "$(SRCROOT)/Frameworks/libfqapi_core.a" '
        "-framework Security -framework CoreFoundation -Wl,-export_dynamic -liconv -lz\n"
        "DEAD_CODE_STRIPPING = NO\nSTRIP_INSTALLED_PRODUCT = NO\n"
    )
    if team:
        flags += f"DEVELOPMENT_TEAM = {team}\nCODE_SIGN_STYLE = Automatic\n"
    for configuration in ("Debug", "Release"):
        with (host / f"ios/Flutter/{configuration}.xcconfig").open("a", encoding="utf-8") as config:
            config.write(flags)
    run("flutter", "pub", "get", cwd=host)
    command = [
        "flutter", "run", "--machine", "--debug" if simulator else "--release",
        "--device-id", device_id, "--target", str(host / "lib/main.dart"),
        f"--dart-define=CORE_EXPECTED_HASH={expected_hash}",
        f"--dart-define=CORE_EXPECTED_VERSION={expected_version}",
        f"--dart-define=CORE_EXPECTED_ARCH={arch}",
        f"--dart-define=CORE_REQUIRED_SYMBOLS={','.join(symbols)}",
    ]
    print("+ " + " ".join(command), flush=True)
    result = run_host(command, log, host)
    if (result.get("hash"), result.get("version"), result.get("arch")) != (
            expected_hash, expected_version, arch):
        raise ValueError(f"Unexpected iOS host handshake: {result}")
    print(f"Verified {platform}: {json.dumps(result)}", flush=True)
    return {
        "method": "flutter-process-frb-version", "platform": platform, "sha256": sha256,
        "device": device, "result": result, "flutter": flutter_version,
        "shell_commit": shell_commit,
        "shell_binding_sha256": binding_hashes, "log_sha256": hashlib.sha256(log.read_bytes()).hexdigest(),
    }
