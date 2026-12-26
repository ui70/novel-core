"""Select a successful, reviewed +224 producer run, never an arbitrary ZIP URL."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import zipfile
from pathlib import Path

REPO = "ui70/novel-core"
PRODUCER = "99abb501ef2cdbb0f2d780c8e6436017c68bac5a"
ORIGINAL = 51965960335
ORIGINAL_SHA = "c5a17a949b3953e890eb7fcfac1067b78a934911ee7a06adfae3b3d6b4595125"
ORIGINAL_LIBS = {
    "ios-arm64": "016f5f5b2d83795bfce414668abffcbd0b810191388bec5031f35892d4fc5d28",
    "ios-sim-arm64": "8fb9afe34966d62c6e45820f1b5c078bd9b61e9b086332e1ae467ceaf3c626fb",
    "ios-sim-x86_64": "4d589858fc054e2e587ba76533c7e6ce38eefcd0940c95aee5691194670fea3b",
}
CANDIDATE = Path("candidate.zip")
RECEIPT = Path("evidence/core-input.json")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def api(path):
    return subprocess.check_output(["gh", "api", f"repos/{REPO}/actions/{path}"])


def select_artifact(run, artifacts):
    original = run["id"] == ORIGINAL
    expected = "a58dd95c7206e50194382bd1136f5c0822d6da21" if original else PRODUCER
    if (run["repository"]["full_name"] != REPO or run["head_repository"]["full_name"] != REPO
            or run["path"] != ".github/workflows/ios-idroid-experiment.yml"
            or run["head_branch"] != "experiment/idroid-ios-libraries" or run["head_sha"] != expected
            or run["event"] != ("pull_request" if original else "workflow_dispatch")
            or run["conclusion"] != "success"):
        raise ValueError("Expected a successful reviewed Core +224 build on the iDroid library branch")
    matches = [a for a in artifacts if a["name"] == "ios-idroid-1.0.208-224" and not a["expired"]]
    if len(matches) != 1:
        raise ValueError("No unique live archive. Supply core_run_id from a fresh +224 producer run.")
    asset = matches[0]
    if asset["workflow_run"]["id"] != run["id"] or not re.fullmatch(r"sha256:[0-9a-f]{64}", asset["digest"]):
        raise ValueError("Artifact source or SHA-256 missing")
    if original and (asset["id"] != 17919527682 or asset["digest"] != "sha256:" + ORIGINAL_SHA):
        raise ValueError("Original +224 artifact changed")
    return asset


def check_zip(path, run_id, expected):
    if digest(path.read_bytes()) != expected:
        raise ValueError("Core artifact ZIP digest mismatch")
    with zipfile.ZipFile(path) as z:
        if len(z.namelist()) != len(set(z.namelist())):
            raise ValueError("Duplicate artifact entries")
        if run_id != ORIGINAL:
            tools = json.loads(z.read("toolchain.json"))
            if tools["run_id"] != str(run_id) or tools["workflow_commit"] != PRODUCER:
                raise ValueError("Unexpected toolchain provenance")
        hashes = {}
        for target, original_sha in ORIGINAL_LIBS.items():
            base = f"source/dist/{target}/"
            name = f"fqapi_core-1.0.208+224-{target}.a"
            meta = json.loads(z.read(base + "metadata.json"))
            check = meta["ios_static_validation"]
            sha = digest(z.read(base + name))
            if (meta["core_commit"] != "9dd9875bd6bb0d267efaf425867df211c096b7fb"
                    or meta["app_version"] != "1.0.208+224" or meta["file"] != name
                    or meta["platform"] != target or check["platform"] != target
                    or sha != meta["sha256"] or sha != check["sha256"]
                    or digest(z.read(base + "ios-static-validation.log")) != check["log_sha256"]
                    or (run_id == ORIGINAL and sha != original_sha)):
                raise ValueError(f"Unverified +224 input for {target}")
            hashes[target] = sha
        return hashes


def select_run(run_id):
    if not re.fullmatch(r"[1-9][0-9]*", run_id):
        raise ValueError("core_run_id must be a positive GitHub Actions run ID")
    run = json.loads(api(f"runs/{run_id}"))
    if run["id"] != int(run_id):
        raise ValueError("Core run ID mismatch")
    asset = select_artifact(run, json.loads(api(f"runs/{run_id}/artifacts"))["artifacts"])
    return run["id"], asset["id"], asset["digest"].split(":")[1]


def stage(original_zip=None):
    # An offline copy is accepted only for the original, independently pinned ZIP.
    if original_zip is not None:
        run_id, artifact_id, sha = ORIGINAL, 17919527682, ORIGINAL_SHA
        data = original_zip.read_bytes()
    else:
        run_id, artifact_id, sha = select_run(os.environ["CORE_RUN_ID"])
        data = api(f"artifacts/{artifact_id}/zip")
    CANDIDATE.write_bytes(data)
    libs = check_zip(CANDIDATE, run_id, sha)
    source = {"source_run": run_id, "source_artifact": artifact_id, "zip_sha256": sha,
              "verified_inputs": libs}
    RECEIPT.parent.mkdir(exist_ok=True)
    RECEIPT.write_text(json.dumps(source, indent=2) + "\n")
    print(RECEIPT.read_text())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original-zip", type=Path, help="Use the saved +224 trial ZIP offline")
    stage(parser.parse_args().original_zip)
