"""Verify the live GitHub destination before publishing or syncing a release."""

import json
import os
import subprocess


CORE_REPOSITORY = "ch6vip/novel-core"
CORE_REPOSITORY_ALIASES = frozenset({
    CORE_REPOSITORY,
    "ui70/novel-core",
})
CORE_REPOSITORY_ID = 1476369233


def require_core_repository():
    if os.environ.get("GITHUB_REPOSITORY") not in CORE_REPOSITORY_ALIASES:
        raise ValueError(f"Release workflow must run in {CORE_REPOSITORY}")
    details = json.loads(subprocess.check_output(["gh", "api", f"repos/{CORE_REPOSITORY}"]))
    if (details.get("id") != CORE_REPOSITORY_ID
            or details.get("full_name") not in CORE_REPOSITORY_ALIASES):
        raise ValueError(f"Expected {CORE_REPOSITORY} (ID {CORE_REPOSITORY_ID})")
    return CORE_REPOSITORY


if __name__ == "__main__":
    require_core_repository()
