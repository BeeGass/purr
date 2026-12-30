#!/usr/bin/env python3
"""Verify that a PR targeting `main` is a harness-free promotion of a commit on `dev`."""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import subprocess
import sys

__all__ = [
    "check_promotion",
    "git",
    "is_clean_harness_strip",
    "main",
    "run_self_test",
]

HARNESS_RE = re.compile(
    r"(^|/)(AGENTS\.md|CLAUDE\.md|\.agents|\.agent|\.codex|\.grok|\.muse|\.claude)(/|$)"
)
TRAILER_RE = re.compile(r"^Promoted-Dev-Commit:\s*([0-9a-fA-F]{7,40})\s*$", re.MULTILINE)


def git(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    """Run a git subcommand inside repo and capture text output."""
    return subprocess.run(
        ["git", *args],
        cwd=repo,
        text=True,
        capture_output=True,
        check=False,
    )


def is_clean_harness_strip(repo: Path, dev_commit: str, head_sha: str) -> tuple[bool, list[str]]:
    """Return True if head_sha's tree equals dev_commit's tree minus forbidden harness paths."""
    diff_res = git(repo, "diff", "--name-status", dev_commit, head_sha)
    if diff_res.returncode != 0:
        return False, [diff_res.stderr.strip()]
    unexpected: list[str] = []
    for line in diff_res.stdout.splitlines():
        if not line:
            continue
        parts = line.split("\t", 1)
        if len(parts) != 2:
            unexpected.append(line)
            continue
        status, path = parts
        if status != "D" or not HARNESS_RE.search(path):
            unexpected.append(line)
    return len(unexpected) == 0, unexpected


def check_promotion(repo: Path, head_ref: str, dev_ref: str) -> tuple[bool, str]:
    """Verify head_ref is a harness-free promotion derived from an ancestor of dev_ref."""
    head_res = git(repo, "rev-parse", "--verify", head_ref)
    if head_res.returncode != 0:
        return False, f"cannot resolve head ref '{head_ref}': {head_res.stderr.strip()}"
    dev_res = git(repo, "rev-parse", "--verify", dev_ref)
    if dev_res.returncode != 0:
        return False, f"cannot resolve dev ref '{dev_ref}': {dev_res.stderr.strip()}"

    head_sha = head_res.stdout.strip()
    dev_sha = dev_res.stdout.strip()

    # 1. HEAD must contain zero forbidden harness paths.
    ls_res = git(repo, "ls-tree", "-r", "--name-only", head_sha)
    if ls_res.returncode != 0:
        return False, f"git ls-tree failed on {head_sha}: {ls_res.stderr.strip()}"
    leaked = [p for p in ls_res.stdout.splitlines() if HARNESS_RE.search(p)]
    if leaked:
        return False, f"HEAD ({head_sha[:12]}) contains forbidden harness paths: {leaked[:10]}"

    # 2. Direct ancestor of dev (already harness-free).
    if git(repo, "merge-base", "--is-ancestor", head_sha, dev_sha).returncode == 0:
        return True, f"OK: {head_sha[:12]} is a harness-free ancestor of {dev_ref} ({dev_sha[:12]})"

    # 3. Collect verified dev ancestor candidates (trailer, HEAD^1, and recent dev history).
    candidates: list[str] = []
    body_res = git(repo, "log", "-1", "--format=%B", head_sha)
    if body_res.returncode == 0:
        for match in TRAILER_RE.finditer(body_res.stdout):
            resolved = git(repo, "rev-parse", "--verify", match.group(1))
            if resolved.returncode == 0:
                candidates.append(resolved.stdout.strip())

    parent_res = git(repo, "rev-parse", "--verify", f"{head_sha}^1")
    if parent_res.returncode == 0:
        candidates.append(parent_res.stdout.strip())

    rev_res = git(repo, "rev-list", "--max-count=50", dev_sha)
    if rev_res.returncode == 0:
        for sha in rev_res.stdout.splitlines():
            if sha and sha not in candidates:
                candidates.append(sha)

    first_mismatch: tuple[str, list[str]] | None = None
    for cand in candidates:
        if git(repo, "merge-base", "--is-ancestor", cand, dev_sha).returncode != 0:
            continue
        clean, unexpected = is_clean_harness_strip(repo, cand, head_sha)
        if clean:
            return (
                True,
                f"OK: {head_sha[:12]} is a bit-exact harness-free promotion of {dev_ref} commit {cand[:12]}",
            )
        if first_mismatch is None:
            first_mismatch = (cand, unexpected)

    if first_mismatch is not None:
        cand, unexpected = first_mismatch
        return (
            False,
            f"PR head {head_sha[:12]} modifies non-harness files relative to {dev_ref} "
            f"({cand[:12]}): {unexpected[:10]}",
        )
    return (
        False,
        f"PR head {head_sha[:12]} does not match any harness-stripped commit on {dev_ref} ({dev_sha[:12]})",
    )


def run_self_test() -> int:
    """Verify positive (dev-parented and main-parented) and negative promotion scenarios."""
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)
        subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
        subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)

        (repo / "src.txt").write_text("v0\n", encoding="utf-8")
        subprocess.run(["git", "add", "src.txt"], cwd=repo, check=True)
        subprocess.run(["git", "commit", "-q", "-m", "initial main"], cwd=repo, check=True)

        subprocess.run(["git", "checkout", "-q", "-b", "dev"], cwd=repo, check=True)
        (repo / "src.txt").write_text("v1\n", encoding="utf-8")
        (repo / "AGENTS.md").write_text("dev only\n", encoding="utf-8")
        (repo / ".agents").mkdir()
        (repo / ".agents" / "plan.jsonl").write_text("{}\n", encoding="utf-8")
        subprocess.run(["git", "add", "."], cwd=repo, check=True)
        subprocess.run(["git", "commit", "-q", "-m", "dev commit"], cwd=repo, check=True)
        dev_sha = git(repo, "rev-parse", "dev").stdout.strip()

        # Negative 1: dev itself still has harness paths.
        ok, _ = check_promotion(repo, "dev", "dev")
        assert not ok, "expected dev with harness paths to fail"

        # Positive 1: promotion commit parented on main (after squash-merge workflows).
        subprocess.run(["git", "checkout", "-q", "-b", "promote", "main"], cwd=repo, check=True)
        (repo / "src.txt").write_text("v1\n", encoding="utf-8")
        subprocess.run(["git", "add", "src.txt"], cwd=repo, check=True)
        subprocess.run(
            ["git", "commit", "-q", "-m", f"promote\n\nPromoted-Dev-Commit: {dev_sha}"],
            cwd=repo,
            check=True,
        )
        ok, msg = check_promotion(repo, "promote", "dev")
        assert ok, f"expected main-parented clean promotion to pass, got: {msg}"

        # Negative 2: side branch altering product file relative to dev.
        (repo / "src.txt").write_text("unreviewed bypass\n", encoding="utf-8")
        subprocess.run(["git", "add", "src.txt"], cwd=repo, check=True)
        subprocess.run(["git", "commit", "-q", "--amend", "-m", "tampered"], cwd=repo, check=True)
        ok, _ = check_promotion(repo, "promote", "dev")
        assert not ok, "expected tampered promotion to fail"

    print("SELF-TEST PASSED: check_main_promotion.py verified positive and negative cases.")
    return 0


def main() -> int:
    """CLI entry point for verifying dev -> main promotion pull requests."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--head", default="HEAD", help="PR head commit/ref (default: HEAD)")
    parser.add_argument("--dev", default="origin/dev", help="Integration branch ref (default: origin/dev)")
    parser.add_argument("--self-test", action="store_true", help="Run isolated self-test")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    ok, msg = check_promotion(Path.cwd(), args.head, args.dev)
    stream = sys.stdout if ok else sys.stderr
    print(msg, file=stream)
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
