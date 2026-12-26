"""Launch the unmodified +224 App on a fresh iPhone simulator."""

import json
import os
import platform
import plistlib
import subprocess
import time
from pathlib import Path

APP = Path("app/build/ios/iphonesimulator/Runner.app").resolve()
EVIDENCE = Path("evidence")
VERSION = "fqapi_core 0.1.0"  # Rust Cargo package version, independent of App build +224.
# On a fresh +224 install ShellDock uses zh_CN. The drama tab is optional.
HOME_TABS = ("首页", "书架", "我的")
ERROR_TITLES = ("无法读取本地数据", "启动失败")


def simctl(*args, timeout=60):
    return subprocess.run(
        ["xcrun", "simctl", *args], check=True, text=True, stdout=subprocess.PIPE,
        timeout=timeout,
    ).stdout.strip()


def select_iphone():
    inventory = json.loads(simctl("list", "-j"))
    ios = [item for item in inventory["runtimes"]
           if item["isAvailable"] and ".iOS-" in item["identifier"]]
    for runtime in sorted(
        ios,
        key=lambda item: tuple(map(int, item["version"].split("."))),
        reverse=True,
    ):
        for model in runtime.get("supportedDeviceTypes", []):
            if model["name"].startswith("iPhone"):
                return runtime, model
        for device in inventory["devices"].get(runtime["identifier"], []):
            if device["isAvailable"] and device["name"].startswith("iPhone"):
                return runtime, dict(name=device["name"], identifier=device["deviceTypeIdentifier"])
    raise RuntimeError("No installed, available iOS runtime with iPhone support")


def check_alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError as exc:
        raise RuntimeError("Runner exited before the smoke check completed") from exc


def wait_for_core(backend, pid, result):
    # Only retain specific success indicators. Never export the app's data or logs.
    log = backend / "backend.log"
    state = backend / "core_library.json"
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        check_alive(pid)
        lines = log.read_text(encoding="utf-8").splitlines() if log.exists() else []
        result["rust_init"] = "Rust core init returned: running" in lines
        result["local_health"] = "backend healthy" in lines
        if state.exists():
            saved = json.loads(state.read_text(encoding="utf-8"))
            if saved.get("activeFile") is not None:
                raise RuntimeError("App selected an imported core")
            if "activeVersion" in saved and "activeFile" in saved:
                if saved["activeVersion"] != VERSION:
                    raise RuntimeError("Unexpected Rust package version")
                result.update(activeVersion=VERSION, activeFile=None)
        if result["rust_init"] and result["local_health"] and "activeVersion" in result:
            return
        time.sleep(1)
    raise TimeoutError("Local core did not pass init, health and version checks within 120s")


def wait_for_home(udid, pid, result):
    # AppBootstrap starts Rust and local data initialization concurrently.
    # Only a successful bootstrap renders RootShell and its navigation bar.
    image = EVIDENCE / "simulator.png"
    reader = Path(__file__).with_name("read_ios_home.swift")
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        check_alive(pid)
        result["stage"] = "capture App screen"
        remaining = max(1, deadline - time.monotonic())
        simctl("io", udid, "screenshot", str(image), timeout=min(15, remaining))
        result["stage"] = "verify home navigation with Vision"
        try:
            output = subprocess.check_output(
                ["xcrun", "--sdk", "macosx", "swift", reader, image,
                 "|".join(HOME_TABS), "|".join(ERROR_TITLES)],
                text=True, encoding="utf-8", timeout=max(1, deadline - time.monotonic()),
            )
            matches = json.loads(output)
            if not isinstance(matches, list) or any(m not in HOME_TABS + ERROR_TITLES for m in matches):
                raise ValueError("Unexpected Vision output")
        except (subprocess.SubprocessError, ValueError) as exc:
            result["ui_status"] = "recognition_failed"
            raise RuntimeError("Vision could not inspect the simulator screenshot") from exc
        for title in ERROR_TITLES:
            if title in matches:
                result.update(ui_status="startup_error", error_title=title)
                raise RuntimeError(f"Simulator shows a startup error: {title}")
        result["visible_tabs"] = [tab for tab in HOME_TABS if tab in matches]
        if result["visible_tabs"] == list(HOME_TABS):
            check_alive(pid)
            result.update(ui_status="home_navigation_visible", ui_ready=True)
            return
        result["ui_status"] = "navigation_unconfirmed"
        time.sleep(min(2, max(0, deadline - time.monotonic())))
    raise TimeoutError("Could not confirm home navigation within 60s. Inspect simulator.png.")


def main():
    EVIDENCE.mkdir(exist_ok=True)
    result = {
        "passed": False, "stage": "check simulator build", "host": platform.machine(),
        "core_healthy": False, "ui_ready": False, "ui_status": "not_checked",
    }
    udid = None
    try:
        bundle = plistlib.loads((APP / "Info.plist").read_bytes())["CFBundleIdentifier"]
        if bundle != "com.fqapp.fqapp" or platform.machine() != "arm64":
            raise RuntimeError("Expected the +224 Runner on Apple Silicon")
        result["stage"] = "create iPhone"
        runtime, model = select_iphone()
        result.update(device=model["name"], ios=runtime["version"], bundle=bundle)
        udid = simctl("create", "Core +224 smoke", model["identifier"], runtime["identifier"])
        result["stage"] = "boot"
        simctl("bootstatus", udid, "-b", timeout=240)
        result["stage"] = "install"
        simctl("install", udid, str(APP), timeout=120)
        result["stage"] = "launch"
        pid = int(simctl("launch", udid, bundle).split(":")[-1].strip())
        if pid <= 0:
            raise RuntimeError("simctl did not return a valid Runner PID")
        result.update(pid=pid, stage="verify local Rust startup")
        data = Path(simctl("get_app_container", udid, bundle, "data"))
        wait_for_core(data / "Library/Application Support/backend", pid, result)
        result.update(core_healthy=True, stage="wait for first Flutter frame")
        time.sleep(8)  # The first Flutter frame is independent of backend startup.
        wait_for_home(udid, pid, result)
        result.update(passed=True, stage="complete")
    finally:
        try:
            print(json.dumps(result, indent=2), flush=True)
            (EVIDENCE / "simulator.json").write_text(json.dumps(result, indent=2) + "\n")
            if udid and not result["passed"]:
                try:
                    simctl("io", udid, "screenshot", str(EVIDENCE / "failure.png"), timeout=20)
                except subprocess.SubprocessError:
                    print("Failure screenshot unavailable")
        finally:
            if udid:
                try:
                    simctl("shutdown", udid)
                finally:
                    simctl("delete", udid)


if __name__ == "__main__":
    main()
