"""Offline GitHub REST and Git fixtures for squash and promotion decisions."""

import contextlib
import io
import json
import os
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch

import ci_scope

__all__ = []

_REPO = "example/purr"
_BASE, _HEAD, _MERGE, _SQUASH, _TREE = (c * 40 for c in "abcde")
_MAIN, _PUBLIC, _PARENT, _CANDIDATE = (c * 40 for c in "1234")
_PASSED = {"status": "completed", "conclusion": "success"}
_NAMES = (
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
    "simulation (0)",
    "simulation (1)",
    "simulation (2)",
    "simulation (3)",
)


class PushScopeTests(unittest.TestCase):
    def setUp(self):
        self.env = {
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF": "refs/heads/dev",
            "GITHUB_REPOSITORY": _REPO,
            "GITHUB_SHA": _SQUASH,
            "GITHUB_EVENT_PATH": "push.json",
        }
        self.event = {
            "ref": "refs/heads/dev",
            "repository": {"full_name": _REPO},
            "before": _BASE,
            "after": _SQUASH,
            "forced": False,
            "deleted": False,
            "created": False,
        }
        self.pr = {
            "number": 25,
            "state": "closed",
            "merge_commit_sha": _SQUASH,
            "created_at": "2027-01-01T01:00:00Z",
            "merged_at": "2027-01-01T02:00:00Z",
            "base": {"ref": "dev", "repo": {"full_name": _REPO}},
            "head": {"ref": "topic", "repo": {"full_name": _REPO}, "sha": _HEAD},
        }
        self.run = {
            **_PASSED,
            "id": 11,
            "run_attempt": 2,
            "head_sha": _HEAD,
            "head_branch": "topic",
            "event": "pull_request",
            "name": "CI",
            "path": ".github/workflows/ci.yml",
            "repository": {"full_name": _REPO},
            "head_repository": {"full_name": _REPO},
            "display_title": f"CI PR #25 · {_MERGE}",
            "created_at": "2027-01-01T01:10:00Z",
            "updated_at": "2027-01-01T01:50:00Z",
        }
        self.merge = {
            "sha": _MERGE,
            "parents": [{"sha": _BASE}, {"sha": _HEAD}],
            "tree": {"sha": _TREE},
        }
        self.squash = {
            "sha": _SQUASH,
            "parents": [{"sha": _BASE}],
            "tree": {"sha": _TREE},
        }
        self.jobs = [
            {**_PASSED, "name": name, "run_id": 11, "run_attempt": 2, "head_sha": _HEAD}
            for name in _NAMES
        ]
        self.pulls = [self.pr]
        self.runs = {"total_count": 1, "workflow_runs": [self.run]}
        self.report = {"total_count": len(self.jobs), "jobs": self.jobs}
        api = f"repos/{_REPO}"
        self.replies = {
            f"{api}/git/commits/{_SQUASH}": self.squash,
            f"{api}/commits/{_SQUASH}/pulls?per_page=100": self.pulls,
            f"{api}/actions/workflows/ci.yml/runs?event=pull_request&head_sha={_HEAD}": self.runs,
            f"{api}/git/commits/{_MERGE}": self.merge,
            f"{api}/actions/runs/11/attempts/2/jobs?per_page=100": self.report,
        }

    def check(self, expected=1, error=None):
        def respond(command, timeout):
            self.assertEqual(command[:-1], ["gh", "api", "--method", "GET"])
            self.assertGreater(timeout, 0)
            if error:
                raise error
            return json.dumps(self.replies[command[-1]]).encode()

        with (
            patch.dict(os.environ, self.env, clear=True),
            patch.object(Path, "read_text", return_value=json.dumps(self.event)),
            patch.object(subprocess, "check_output", side_effect=respond) as calls,
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            self.assertEqual(ci_scope.main(), expected)
            return calls.call_count

    def test_exact_dev_squash(self):
        self.assertEqual(self.check(0), 5)

    def promotion(self, push=False):
        api = f"repos/{_REPO}"
        self.env["GITHUB_SHA"] = _MAIN
        self.candidate = {
            "sha": _CANDIDATE,
            "parents": [{"sha": _PARENT}],
            "tree": {"sha": _PUBLIC},
            "message": f"Promote\n\nPromoted-Dev-Commit: {_SQUASH}",
        }
        self.result = {
            "sha": _MAIN,
            "parents": [{"sha": _PARENT}],
            "tree": {"sha": _PUBLIC},
        }
        self.replies[f"{api}/git/commits/{_CANDIDATE}"] = self.candidate
        self.replies[f"{api}/git/commits/{_MAIN}"] = self.result
        self.promotion_pr = {
            **self.pr,
            "number": 26,
            "head": {**self.pr["head"], "sha": _CANDIDATE},
            "base": {**self.pr["base"], "ref": "main", "sha": _PARENT},
            "merge_commit_sha": _MAIN,
        }
        if push:
            self.env["GITHUB_REF"] = self.event["ref"] = "refs/heads/main"
            self.event.update(before=_PARENT, after=_MAIN)
            self.replies[f"{api}/commits/{_MAIN}/pulls?per_page=100"] = [
                self.promotion_pr
            ]
        else:
            self.env.update(
                GITHUB_REF="refs/pull/26/merge",
                GITHUB_EVENT_NAME="pull_request",
                GITHUB_BASE_REF="main",
            )
            self.result["parents"].append({"sha": _CANDIDATE})
            self.promotion_pr.update(state="open", merged_at=None)
            self.event.update(number=26, pull_request=self.promotion_pr)
        self.files = b"100755 blob " + _HEAD.encode() + b"\tbin\nscript\0"
        self.private = b"040000 tree " + _TREE.encode() + b"\t.agents\0"
        self.git = {
            ("rev-parse", "--verify", "refs/remotes/origin/dev"): _SQUASH.encode(),
            ("rev-parse", "--verify", f"{_SQUASH}^"): _BASE.encode(),
            ("ls-tree", "-z", _SQUASH): self.private + self.files,
            ("ls-tree", "-z", _MAIN): self.files,
        }
        self.enterContext(
            patch.object(ci_scope, "_git", side_effect=lambda *args: self.git[args])
        )

    def test_promotion_pr_uses_all_dev_jobs(self):
        self.promotion()
        self.assertEqual(self.check(0), 7)
        for job in self.jobs:
            with self.subTest(job=job["name"]), patch.dict(job, conclusion="skipped"):
                self.check()

    def test_main_push_independently_proves_the_same_dev_source(self):
        self.promotion(push=True)
        self.assertEqual(self.check(0), 8)
        with patch.dict(self.promotion_pr, merge_commit_sha=_HEAD):
            self.check()
        with patch.dict(self.jobs[0], conclusion="failure"):
            self.check()

    def test_promotion_requires_a_single_exact_current_source(self):
        self.promotion()
        for obj, key, value in (
            (self.env, "GITHUB_BASE_REF", "dev"),
            (self.env, "GITHUB_REF", "refs/pull/1/merge"),
            (self.promotion_pr["head"], "repo", {"full_name": "fork/purr"}),
            (self.candidate, "message", ""),
            (self.candidate, "message", f"Promoted-Dev-Commit: {_SQUASH[:8]}"),
            (self.candidate, "message", "\n".join([self.candidate["message"]] * 2)),
            (self.candidate, "parents", [{"sha": _BASE}]),
            (self.result, "tree", {"sha": _HEAD}),
            (self.result, "parents", [{"sha": _PARENT}]),
            (
                self.git,
                ("rev-parse", "--verify", "refs/remotes/origin/dev"),
                _BASE.encode(),
            ),
        ):
            with self.subTest(key=key, value=value), patch.dict(obj, {key: value}):
                self.check()

    def test_public_projection_includes_modes_and_exact_paths(self):
        self.promotion()
        for actual in (
            b"",
            self.private + self.files,
            self.files.replace(b"755", b"644"),
            self.files.replace(b"bin\nscript", b"script"),
            self.files.replace(_HEAD.encode(), _BASE.encode()),
        ):
            with (
                self.subTest(actual=actual),
                patch.dict(self.git, {("ls-tree", "-z", _MAIN): actual}),
            ):
                self.check()
        for protected in (b".agents-old", b"docs", b"src", b"\n.agents"):
            changed = self.private.replace(b".agents", protected) + self.files
            with (
                self.subTest(protected=protected),
                patch.dict(self.git, {("ls-tree", "-z", _SQUASH): changed}),
            ):
                self.check()

    def test_github_can_report_run_name_in_both_title_fields(self):
        self.run["name"] = self.run["display_title"]
        self.assertEqual(self.check(0), 5)
        self.run["name"] = self.run["display_title"] = f"CI PR #24 · {_MERGE}"
        self.check()

    def test_reject_other_events_before_api_access(self):
        for obj, key, value in (
            (self.env, "GITHUB_EVENT_NAME", "pull_request"),
            (self.env, "GITHUB_EVENT_NAME", "schedule"),
            (self.env, "GITHUB_EVENT_NAME", "workflow_dispatch"),
            (self.env, "GITHUB_REF", "refs/heads/topic"),
            (self.env, "GITHUB_SHA", _BASE),
            (self.event, "ref", "refs/heads/main"),
            (self.event, "forced", True),
            (self.event, "created", True),
            (self.event, "deleted", True),
            (self.event, "repository", {"full_name": "fork/purr"}),
        ):
            with self.subTest(key=key, value=value), patch.dict(obj, {key: value}):
                self.assertEqual(self.check(), 0)

    def test_mismatched_evidence(self):
        for obj, key, value in (
            (self.squash, "sha", _MERGE),
            (self.squash, "parents", [{"sha": _HEAD}]),
            (self.squash, "parents", self.merge["parents"]),
            (self.pr, "state", "open"),
            (self.pr, "number", ".*"),
            (self.run, "id", None),
            (self.run, "run_attempt", 0),
            (self.pr, "merge_commit_sha", _HEAD),
            (self.pr, "merged_at", None),
            (self.pr["head"], "repo", {"full_name": "another/purr"}),
            (self.pr["base"], "ref", "main"),
            (self.pr["base"], "repo", None),
            (self.run, "event", "push"),
            (self.run, "name", "Unrelated workflow"),
            (self.run, "path", ".github/workflows/other.yml"),
            (self.run, "head_repository", {"full_name": "fork/purr"}),
            (self.run, "repository", {"full_name": "fork/purr"}),
            (self.run, "head_sha", _BASE),
            (self.run, "head_branch", "other"),
            (self.run, "display_title", f"CI PR #24 · {_MERGE}"),
            (self.run, "display_title", "untrusted PR title"),
            (self.run, "status", "in_progress"),
            (self.run, "conclusion", "failure"),
            (self.run, "created_at", "2026-12-30T01:10:00Z"),
            (self.run, "updated_at", "2027-01-01T02:30:00Z"),
            (self.merge, "sha", _SQUASH),
            (self.merge, "tree", {"sha": _BASE}),
            (self.merge["parents"][0], "sha", _HEAD),
            (self.merge["parents"][1], "sha", _BASE),
            (self.jobs[0], "run_id", 10),
            (self.jobs[1], "run_attempt", 1),
            (self.jobs[2], "head_sha", _BASE),
            (self.jobs[3], "status", "in_progress"),
            (self.jobs[4], "name", "green"),
            (self.report, "total_count", 19),
            (self.runs, "total_count", 2),
            (self.runs, "workflow_runs", []),
            (self.runs, "workflow_runs", [self.run, self.run]),
        ):
            with self.subTest(key=key, value=value), patch.dict(obj, {key: value}):
                self.check()

    def test_every_job_is_required(self):
        for job in self.jobs:
            with self.subTest(job=job["name"]), patch.dict(job, conclusion="skipped"):
                self.check()
        self.jobs.pop()
        self.report["total_count"] -= 1
        self.check()

    def test_ambiguous_missing_and_unavailable_evidence(self):
        self.pulls.append(self.pr)
        self.check()
        self.pulls.clear()
        self.check()
        for error in (
            OSError(),
            subprocess.TimeoutExpired("gh", 12),
            subprocess.CalledProcessError(1, "gh"),
            json.JSONDecodeError("invalid", "", 0),
        ):
            with self.subTest(error=error):
                self.assertEqual(self.check(error=error), 1)


if __name__ == "__main__":
    unittest.main()
