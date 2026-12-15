"""Verify the live GitHub destination before publishing or syncing a release."""

import json
import os
import subprocess


CORE_REPOSITORY = "ch6vip/novel-core"
CORE_REPOSITORY_ID = 1476369233


def require_private_core():
    if os.environ.get("GITHUB_REPOSITORY") != CORE_REPOSITORY:
        raise ValueError(f"Release workflow must run in {CORE_REPOSITORY}")
    details = json.loads(subprocess.check_output(["gh", "api", f"repos/{CORE_REPOSITORY}"]))
    if (details.get("id") != CORE_REPOSITORY_ID
            or details.get("full_name") != CORE_REPOSITORY
            or details.get("private") is not True):
        raise ValueError(f"Expected private {CORE_REPOSITORY} (ID {CORE_REPOSITORY_ID}); "
                         "check repository visibility before re-running failed jobs")
    return CORE_REPOSITORY


if __name__ == "__main__":
    require_private_core()
