"""systemd socket bridge for an operator-staged, local Novel Core release."""

import http.client
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import time

ROOT = Path("/opt/novel-core")
RELEASES = ROOT / "releases"
STAGED = ROOT / "staged"
CURRENT = ROOT / "current"
PREVIOUS = ROOT / "previous"
SERVICE = "novel-core-server"
PORT = int(os.environ.get("NOVEL_CORE_UPGRADE_PORT", "18921"))


def trusted(path, *, binary=False):
    meta = path.lstat()
    kind = stat.S_ISREG if binary else stat.S_ISDIR
    if not kind(meta.st_mode) or meta.st_uid or meta.st_mode & 0o022:
        raise ValueError("release tree must be owned by root and immutable to other users")
    if binary and not meta.st_mode & stat.S_IXOTH:
        raise ValueError("release is not executable by the service")


def release(link):
    if link.lstat().st_uid:
        raise ValueError("untrusted release link")
    path = Path(os.readlink(link))
    if path.parent != RELEASES or path.name in {".", ".."}:
        raise ValueError("release must be an absolute direct child of releases")
    trusted(path)
    trusted(path / SERVICE, binary=True)
    return path


def replace_link(link, target):
    tmp = ROOT / f".rollout-{os.getpid()}-{link.name}"
    tmp.symlink_to(target)
    try:
        tmp.replace(link)
    finally:
        tmp.unlink(missing_ok=True)


def health():
    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=1)
    try:
        conn.request("GET", "/healthz")
        response = conn.getresponse()
        state = json.loads(response.read(1024))
        if isinstance(state, dict):
            return response.status, state.get("status")
    except (OSError, ValueError, http.client.HTTPException):
        return None
    finally:
        conn.close()
    return None


def restart():
    subprocess.run(
        ["/usr/bin/systemctl", "restart", SERVICE + ".service"],
        check=True, timeout=45, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
    )
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if health() == (200, "ok"):
            return
        time.sleep(0.5)
    raise RuntimeError("health check timed out")


def activate(client, request):
    if not re.fullmatch(rb"[0-9]+\.[0-9]+\.[0-9]+\n", request) or len(request) > 65:
        raise ValueError("invalid version")
    trusted(ROOT)
    trusted(RELEASES)
    old = release(CURRENT)
    candidate = release(STAGED)
    if candidate == old or candidate.name != "vps-v" + request[:-1].decode("ascii"):
        raise ValueError("version does not match the pre-staged release")
    if health() != (503, "draining"):
        raise RuntimeError("service is not draining")

    # The member holds its operation guard until this reply. The hub only
    # counts success after observing a new healthy boot and the consumed link.
    client.sendall(b"OK\n")
    replace_link(CURRENT, candidate)
    try:
        restart()
        if release(CURRENT) != candidate or release(STAGED) != candidate:
            raise RuntimeError("release links changed while restarting")
        replace_link(PREVIOUS, old)
        STAGED.unlink()
    except Exception:
        if os.readlink(CURRENT) == str(candidate):
            print("Upgrade failed, restoring the previous release", file=sys.stderr)
            replace_link(CURRENT, old)
            restart()
        raise


def main():
    import fcntl

    # Serialize helper instances even if the socket connection closes early.
    directory = os.open(ROOT, os.O_DIRECTORY | os.O_RDONLY)
    try:
        fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with socket.socket(fileno=0) as client:
            client.settimeout(3)
            with client.makefile("rb") as source:
                activate(client, source.readline(66))
    finally:
        os.close(directory)


if __name__ == "__main__":
    main()
