"""Allow a smaller push run only after full PR CI passed on the same Git tree.

The workflow first checks that the CI definitions and this gate did not change.
Any nonzero exit requests the full suite, including temporary API failures.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path

__all__ = ["main"]

_JOBS = {
    "scope",
    "release-integrity",
    "linux-bin",
    "macos",
    "licences",
    "proofs",
    "models",
    "root",
    "extras",
    "windows",
    "windows-wsl",
    "green",
    "test (ubuntu-24.04)",
    "test (ubuntu-24.04-arm)",
    *(f"simulation ({index})" for index in range(4)),
}


def _get(endpoint):
    command = ["gh", "api", "--method", "GET", endpoint]
    return json.loads(subprocess.check_output(command, timeout=12))


def _require(ok, reason):
    if not ok:
        raise ValueError(reason)


def _oid(value):
    _require(re.fullmatch(r"[0-9a-f]{40}", value) and value != "0" * 40, "invalid SHA")
    return value


def _number(value):
    _require(type(value) is int and value > 0, "invalid GitHub identifier")
    return value


def _passed(record):
    return record["status"] == "completed" and record["conclusion"] == "success"


def _verify(env, event, get):
    repo, ref = env["GITHUB_REPOSITORY"], env["GITHUB_REF"]
    _require(
        env["GITHUB_EVENT_NAME"] == "push"
        and ref in {"refs/heads/dev", "refs/heads/main"}
        and event["repository"]["full_name"] == repo
        and event["ref"] == ref
        and event["after"] == env["GITHUB_SHA"]
        and all(event[key] is False for key in ("forced", "created", "deleted")),
        "not a normal push to dev or main",
    )
    before, after = _oid(event["before"]), _oid(event["after"])
    api = f"repos/{repo}"
    squash = get(f"{api}/git/commits/{after}")
    _require(
        squash["sha"] == after and [p["sha"] for p in squash["parents"]] == [before],
        "push is not a single commit on the previous tip",
    )
    pulls = get(f"{api}/commits/{after}/pulls?per_page=100")
    _require(len(pulls) == 1, "missing or ambiguous pull request")
    pr = pulls[0]
    number, head = _number(pr["number"]), _oid(pr["head"]["sha"])
    _require(
        pr["state"] == "closed"
        and pr["merged_at"]
        and pr["merge_commit_sha"] == after
        and pr["base"]["repo"]["full_name"] == pr["head"]["repo"]["full_name"] == repo
        and f"refs/heads/{pr['base']['ref']}" == ref,
        "pull request does not match the squash or repository",
    )

    # Filtering for success would hide a superseding failed or in-progress run.
    runs = get(
        f"{api}/actions/workflows/ci.yml/runs?event=pull_request&head_sha={head}"
    )
    _require(
        runs["total_count"] == len(runs["workflow_runs"]) == 1, "expected one PR run"
    )
    run = runs["workflow_runs"][0]
    _require(
        _passed(run)
        and run["event"] == "pull_request"
        and run["name"] in ("CI", run["display_title"])
        and run["path"] == ".github/workflows/ci.yml"
        and run["repository"]["full_name"]
        == run["head_repository"]["full_name"]
        == repo
        and run["head_sha"] == head
        and run["head_branch"] == pr["head"]["ref"]
        and pr["created_at"]
        <= run["created_at"]
        <= run["updated_at"]
        <= pr["merged_at"],
        "no successful CI run for this PR head before merge",
    )
    # GitHub's native run-name records github.sha, the tested merge, distinct
    # from both the workflow run's head_sha and the final squash commit.
    title = re.fullmatch(rf"CI PR #{number} · ([0-9a-f]{{40}})", run["display_title"])
    _require(title, "missing PR merge SHA in the CI run name")
    merge = get(f"{api}/git/commits/{title[1]}")
    _require(
        merge["sha"] == title[1]
        and [p["sha"] for p in merge["parents"]] == [before, head]
        and merge["tree"]["sha"] == _oid(squash["tree"]["sha"]),
        "tested parents or tree differ from the squash",
    )

    run_id, attempt = _number(run["id"]), _number(run["run_attempt"])
    report = get(f"{api}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")
    jobs = report["jobs"]
    _require(
        report["total_count"] == len(jobs) == len(_JOBS)
        and {job["name"] for job in jobs} == _JOBS
        and all(
            _passed(job)
            and job["run_id"] == run_id
            and job["run_attempt"] == attempt
            and job["head_sha"] == head
            for job in jobs
        ),
        "incomplete or unsuccessful PR job set",
    )
    return (
        f"PR #{number}, CI run {run_id} attempt {attempt}, tree {merge['tree']['sha']}"
    )


def main() -> int:
    """Exit successfully only for an exact match with a fully tested PR."""
    try:
        event = json.loads(
            Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8")
        )
        evidence = _verify(os.environ, event, _get)
    except (
        OSError,
        subprocess.SubprocessError,
        ValueError,
        TypeError,
        KeyError,
    ) as error:
        print(f"Full CI required ({error})", file=sys.stderr)
        return 1
    print(f"Verified {evidence}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
