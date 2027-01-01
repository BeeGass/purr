"""Check workflow action references offline and run actionlint when available."""

import argparse
import re
import shutil
import subprocess
import sys
from pathlib import Path

__all__ = ["check_references", "main"]

ROOT = Path(__file__).resolve().parents[1]
USES = re.compile(r"""^\s*(?:-\s*)?uses:\s*['"]?([^\s#'"]*)""")
COMMIT = re.compile(r"[\w./-]+@[0-9a-f]{40}")


def check_references(paths: list[Path]) -> list[str]:
    """Require a full Git revision for each external action in the workflow steps."""
    failures = []
    for path in paths:
        for n, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            match = USES.match(line)
            if (
                match
                and not match[1].startswith("./")
                and not COMMIT.fullmatch(match[1])
            ):
                failures.append(f"{path}:{n}: pin {match[1]!r} to its full commit SHA")
    return failures


def main() -> int:
    """Run the workflow checks without downloading tools on a developer machine."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--actionlint", default=shutil.which("actionlint"))
    args = parser.parse_args()
    paths = sorted(
        p
        for p in (ROOT / ".github/workflows").iterdir()
        if p.suffix in {".yml", ".yaml"}
    )
    if not paths:
        parser.error("no workflow definitions found")
    errors = check_references(paths)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    print(f"Checked direct action pins in {len(paths)} workflows")
    if args.actionlint:
        return subprocess.run(
            [args.actionlint, *paths], cwd=ROOT, check=False
        ).returncode
    print("actionlint unavailable locally. CI requires a checksum-verified copy.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
