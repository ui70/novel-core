"""Producer selection and archive integrity checks without network or Apple tools."""

import json
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

import ios_candidate as c


class CandidateTests(unittest.TestCase):
    def setUp(self):
        repo = {"full_name": c.REPO}
        self.run = {
            "id": 23, "repository": repo, "head_repository": repo,
            "path": ".github/workflows/ios-idroid-experiment.yml",
            "head_branch": "experiment/idroid-ios-libraries", "head_sha": c.PRODUCER,
            "event": "workflow_dispatch", "conclusion": "success",
        }
        self.asset = {"name": "ios-idroid-1.0.208-224", "expired": False, "id": 42,
                      "digest": "sha256:" + "a" * 64, "workflow_run": {"id": 23}}

    def test_accept_new_reviewed_build_only(self):
        self.assertEqual(c.select_artifact(self.run, [self.asset]), self.asset)
        for field, value in (("conclusion", "failure"), ("event", "pull_request"),
                             ("head_branch", "experiment/idroid-app-validation"),
                             ("head_repository", {"full_name": "other/fork"}), ("head_sha", "other")):
            with self.subTest(field=field), self.assertRaises(ValueError):
                c.select_artifact({**self.run, field: value}, [self.asset])

    def test_reject_stale_duplicate_or_foreign_artifact(self):
        for assets in ([], [self.asset, self.asset], [{**self.asset, "expired": True}],
                       [{**self.asset, "workflow_run": {"id": 9}}]):
            with self.assertRaises(ValueError):
                c.select_artifact(self.run, assets)

    def test_reject_invalid_input_before_contacting_github(self):
        with patch.object(c, "api") as api, self.assertRaises(ValueError):
            c.select_run("../other")
        api.assert_not_called()

    def test_archives_are_bound_to_run_and_static_validation(self):
        folder = self.enterContext(tempfile.TemporaryDirectory())
        path = Path(folder) / "build.zip"
        with zipfile.ZipFile(path, "w") as z:
            z.writestr("toolchain.json", json.dumps({"run_id": "23", "workflow_commit": c.PRODUCER}))
            for target in c.ORIGINAL_LIBS:
                base = f"source/dist/{target}/"
                name = f"fqapi_core-1.0.208+224-{target}.a"
                data = target.encode()
                z.writestr(base + name, data)
                z.writestr(base + "ios-static-validation.log", b"log")
                z.writestr(base + "metadata.json", json.dumps({
                    "core_commit": "9dd9875bd6bb0d267efaf425867df211c096b7fb",
                    "file": name, "app_version": "1.0.208+224", "platform": target,
                    "sha256": c.digest(data), "ios_static_validation": {
                        "platform": target, "sha256": c.digest(data), "log_sha256": c.digest(b"log")},
                }))
        sha = c.digest(path.read_bytes())
        self.assertEqual(set(c.check_zip(path, 23, sha)), set(c.ORIGINAL_LIBS))
        for run_id, expected in ((24, sha), (23, "0" * 64), (c.ORIGINAL, sha)):
            with self.assertRaises(ValueError):
                c.check_zip(path, run_id, expected)


if __name__ == "__main__":
    unittest.main()
