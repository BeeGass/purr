"""Build the GitHub release page and check the payload before publication."""

import argparse
import hashlib
import re
import sys
from pathlib import Path

import tomllib

__all__ = ["artifacts", "main", "read", "render", "verify_dist", "version"]

ROOT = Path(__file__).resolve().parents[1]
REPO = "https://github.com/BeeGass/purr"
VERSION = r"[0-9]+\.[0-9]+\.[0-9]+"


def read(path: str) -> str:
    """Read a repository-relative source or template."""
    return (ROOT / path).read_text(encoding="utf-8")


def version() -> str:
    """Match every local package in every shipped lockfile to the workspace."""
    v = tomllib.loads(read("Cargo.toml"))["workspace"]["package"]["version"]
    if not re.fullmatch(VERSION, v):
        raise ValueError(f"invalid release version {v!r}")
    for prefix in (
        "",
        "bench/plots/",
        "packaging/lua/",
        "packaging/pmi/",
        "packaging/windows/",
        "policy/",
        "proof/tla/tools/",
    ):
        if (
            prefix
            and tomllib.loads(read(prefix + "Cargo.toml"))["package"]["version"] != v
        ):
            raise ValueError(f"stale version in {prefix}Cargo.toml")
        packages = tomllib.loads(read(prefix + "Cargo.lock"))["package"]
        local = [p for p in packages if "source" not in p]
        if not local or any(p["version"] != v for p in local):
            raise ValueError(f"stale or absent local package in {prefix}Cargo.lock")
    for path, marker in {
        "CITATION.cff": f'version: "{v}"',
        "proof/lakefile.lean": f'version := v!"{v}"',
        "packaging/man/purr.1": f'"purr {v}"',
        "packaging/windows/install.ps1": f'$Version = "{v}"',
        "sdk/python/pyproject.toml": f'version = "{v}"',
        "sdk/python/purr_client.py": f'__version__ = "{v}"',
    }.items():
        if marker not in read(path):
            raise ValueError(f"expected {v} in {path}")
    return v


def artifacts(v: str) -> set[str]:
    """Names emitted by the native, cross, launcher and SDK build jobs."""
    names = {
        "install.sh",
        "install-transition.sh",
        "install-coexist.sh",
        f"purr_client-{v}.tar.gz",
        f"purr_client-{v}-py3-none-any.whl",
    }
    for arch, deb in (
        ("x86_64", "amd64"),
        ("aarch64", "arm64"),
        ("ppc64le", "ppc64el"),
        ("riscv64", "riscv64"),
    ):
        names.update(
            {
                f"purr-{v}-linux-{arch}.tar.gz",
                f"purr_{v}_{deb}.deb",
                f"purr-{v}-1.{arch}.rpm",
            }
        )
        if arch in ("x86_64", "aarch64"):
            names.update(
                {
                    f"purr-{v}-linux-{arch}-musl.tar.gz",
                    f"purr_{v}_{arch}.apk",
                    f"purr-{v}-1-{arch}.pkg.tar.zst",
                }
            )
    for suffix in ("", "-arm64", "-x86_64"):
        names.update(
            {f"purr-{v}-macos{suffix}.tar.gz", f"purr-{v}-windows{suffix}.zip"}
        )
    return names


def verify_dist(directory: Path, v: str) -> None:
    """Reject incomplete payloads and bind a supplied ledger to every file."""
    expected = artifacts(v)
    actual = {p.name for p in directory.iterdir() if p.name != "SHA256SUMS"}
    if expected != actual:
        raise ValueError(
            f"missing {sorted(expected - actual)}, unexpected {sorted(actual - expected)}"
        )
    ledger = directory / "SHA256SUMS"
    if ledger.is_symlink() or (ledger.exists() and not ledger.is_file()):
        raise ValueError("expected a regular SHA256SUMS file")
    checksums = []
    for name in sorted(expected):
        path = directory / name
        if not path.is_file() or path.is_symlink() or not path.stat().st_size:
            raise ValueError(f"invalid or empty artifact {path}")
        if ledger.exists():
            with path.open("rb") as payload:
                digest = hashlib.file_digest(payload, "sha256").hexdigest()
            checksums.append(f"{digest}  {name}")
    if checksums and sorted(ledger.read_text(encoding="utf-8").splitlines()) != sorted(
        checksums
    ):
        raise ValueError("SHA256SUMS must match every release file exactly once")


def render(v: str, changelog: str, template: str, run: str) -> str:
    """Render the newest release with tag-specific links and a separate title line."""
    headings = list(
        re.finditer(
            rf"^## ({VERSION}) \(\d{{4}}-\d{{2}}-\d{{2}}\)(?: — (.+))?$",
            changelog,
            re.MULTILINE,
        )
    )
    if (
        len(headings) < 2
        or headings[0][1] != v
        or sum(m[1] == v for m in headings) != 1
    ):
        raise ValueError(
            f"expected one newest changelog section for {v} and a previous release"
        )
    previous = headings[1][1]
    changes = changelog[headings[0].end() : headings[1].start()].strip()
    if (
        not changes
        or re.search(r"^## ", changes, re.MULTILINE)
        or template.count("{{changes}}") != 1
    ):
        raise ValueError("empty or ambiguous release section")
    source = f"{REPO}/blob/v{v}"
    download = f"{REPO}/releases/download/v{v}"
    changes = re.sub(r"\]\((?!https?://|#)([^)]+)\)", rf"]({source}/\1)", changes)
    fields = {
        "changes": changes,
        "version": v,
        "previous": previous,
        "source": source,
        "download": download,
        "release": f"{REPO}/releases/tag/v{v}",
        "compare": f"{REPO}/compare/v{previous}...v{v}",
        "run": run,
    }
    result = re.sub(r"\{\{(\w+)\}\}", lambda m: fields[m[1]], template)
    if "{{" in result or "}}" in result:
        raise ValueError("unexpanded release placeholder")
    downloads = artifacts(v) | {"SHA256SUMS"}
    for name in re.findall(re.escape(download) + r"/([^)]+)\)", result):
        if name not in downloads:
            raise ValueError(f"link to unknown release artifact {name}")
    title = f"purr v{v}"
    if headings[0][2]:
        title += " — " + headings[0][2]
    return f"# {title}\n\n{result.rstrip()}\n"


def main() -> int:
    """Print a preview or write release notes and return the version to CI."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", help="expected Git tag, including v")
    parser.add_argument("--dist", type=Path, help="check collected release files")
    parser.add_argument("--run-id", type=int, help="link to a specific Actions run")
    parser.add_argument(
        "--output", type=Path, help="write release Markdown to this file"
    )
    args = parser.parse_args()
    v = version()
    if args.tag and args.tag != f"v{v}":
        raise ValueError(f"tag {args.tag} does not match v{v}")
    if args.dist:
        verify_dist(args.dist, v)
    workflow = f"{REPO}/actions/workflows/release.yml"
    run = f"{REPO}/actions/runs/{args.run_id}" if args.run_id else workflow
    notes = render(v, read("CHANGELOG.md"), read("packaging/release-notes.md"), run)
    if args.output:
        args.output.write_text(notes, encoding="utf-8")
        print(v)
    else:
        sys.stdout.write(notes)
    return 0


if __name__ == "__main__":
    sys.exit(main())
