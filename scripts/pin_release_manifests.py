#!/usr/bin/env python3
"""Pin OS packages to one published release and verify them against its checksum ledgers."""

from __future__ import annotations

import argparse
import json
import re
import shutil
import sys
import tempfile
from pathlib import Path

import tomllib

if __package__:
    from .release_notes import REPO, VERSION, artifacts
else:
    from release_notes import REPO, VERSION, artifacts

__all__ = [
    "main",
    "parse_sha256sums",
    "pin_all_manifests",
    "run_self_test",
    "verify_manifests",
]

SUMS = "packaging/checksums/SHA256SUMS"
SOURCE_SUMS = "packaging/checksums/SHA512SUMS"
BREW = "HomebrewFormula/purr.rb"
BREW_BIN = "HomebrewFormula/purr-bin.rb"
SCOOP = "packaging/scoop/purr.json"
WINGET = "packaging/winget/BeeGass.purr.yaml"
INSTALLER = "packaging/winget/BeeGass.purr.installer.yaml"
LOCALE = "packaging/winget/BeeGass.purr.locale.en-US.yaml"
FLAKE = "packaging/nix/flake.nix"
NIX = "packaging/nix/package.nix"
ARCH = "packaging/arch/PKGBUILD"
ARCH_BIN = "packaging/arch/PKGBUILD.bin"
ALPINE = "packaging/alpine/APKBUILD"
RPM = "packaging/rpm/purr.spec"
COMPOSE = "packaging/container/compose.yaml"
MANIFESTS = (
    BREW,
    BREW_BIN,
    SCOOP,
    WINGET,
    INSTALLER,
    LOCALE,
    FLAKE,
    NIX,
    ARCH,
    ARCH_BIN,
    ALPINE,
    RPM,
    COMPOSE,
)


def _parse_sums(text: str, width: int) -> dict[str, str]:
    entries: dict[str, str] = {}
    for line in text.splitlines():
        if not line.strip():
            continue
        match = re.fullmatch(rf"([0-9a-fA-F]{{{width}}})[ \t]+\*?([\w.+-]+)", line)
        if not match or not int(match[1], 16):
            raise ValueError(f"invalid SHA{width * 4}SUMS line: {line!r}")
        name = match[2]
        if name in entries:
            raise ValueError(f"duplicate checksum for {name}")
        entries[name] = match[1].lower()
    return entries


def parse_sha256sums(text: str) -> dict[str, str]:
    """Read one nonzero SHA-256 per release filename, with no directory aliases."""
    return _parse_sums(text, 64)


def _artifacts(version: str) -> set[str]:
    if not re.fullmatch(VERSION, version):
        raise ValueError(f"invalid release version {version!r}")
    names = artifacts(version)
    if version == "0.2.0":
        # The three standalone installer downloads first shipped in 0.2.1.
        names = {name for name in names if not name.endswith(".sh")}
    return names


def _render(
    root: Path,
    version: str,
    sums: dict[str, str],
    source_sha256: str,
    source_sha512: str,
) -> dict[str, str]:
    """Bind the package fields to their platform, filename and release checksums."""
    expected = _artifacts(version)
    if set(sums) != expected:
        raise ValueError(
            f"missing {sorted(expected - sums.keys())}, unexpected {sorted(sums.keys() - expected)}"
        )
    source_name = f"purr-{version}-source.tar.gz"
    sha256 = {**dict(sorted(sums.items())), source_name: source_sha256.lower()}
    if not all(
        re.fullmatch(r"[0-9a-f]{64}", digest) and int(digest, 16)
        for digest in sha256.values()
    ):
        raise ValueError("expected nonzero SHA-256 digests")
    if not re.fullmatch(r"[0-9a-fA-F]{128}", source_sha512) or not int(
        source_sha512, 16
    ):
        raise ValueError("expected a nonzero source SHA-512 digest")
    checksums = "".join(f"{digest}  {name}\n" for name, digest in sha256.items())
    source_checksum = f"{source_sha512.lower()}  {source_name}\n"

    files = {p: (root / p).read_text(encoding="utf-8") for p in MANIFESTS}
    files[SUMS] = checksums
    files[SOURCE_SUMS] = source_checksum

    def field(path: str, prefix: str, *values: str) -> None:
        # Only rewrite known directive lines. A missing/duplicate directive
        # or an unexpected target layout requires a corresponding recipe change.
        pattern = re.compile(rf"^([ \t]*{re.escape(prefix)}).*$", re.MULTILINE)
        if len(pattern.findall(files[path])) != len(values):
            raise ValueError(f"{path}: expected {len(values)} {prefix!r} directive(s)")
        replacements = iter(values)
        files[path] = pattern.sub(lambda m: m[1] + next(replacements), files[path])

    def targets(path: str, pattern: str, expected: list[str]) -> None:
        if re.findall(pattern, files[path], re.MULTILINE) != expected:
            raise ValueError(
                f"{path}: unexpected platform targets, expected {expected}"
            )

    def digest(suffix: str) -> str:
        return sums[f"purr-{version}-{suffix}"]

    def url(suffix: str, token: str = version) -> str:
        return f"{REPO}/releases/download/v{token}/purr-{token}-{suffix}"

    archive = f"{REPO}/archive/refs/tags/v"
    field(BREW, "url ", f'"{archive}{version}.tar.gz"')
    field(BREW, "sha256 ", f'"{source_sha256.lower()}"')

    targets(
        BREW_BIN,
        r"^\s*(on_\w+) do$",
        [
            "on_macos",
            "on_arm",
            "on_intel",
            "on_linux",
            "on_arm",
            "on_intel",
        ],
    )
    brew = (
        "macos-arm64.tar.gz",
        "macos-x86_64.tar.gz",
        "linux-aarch64.tar.gz",
        "linux-x86_64.tar.gz",
    )
    field(BREW_BIN, "version ", f'"{version}"')
    field(BREW_BIN, "url ", *(f'"{url(s)}"' for s in brew))
    field(BREW_BIN, "sha256 ", *(f'"{digest(s)}" # PIN:purr-{s}' for s in brew))

    windows = ("windows-x86_64.zip", "windows-arm64.zip")
    scoop = json.loads(files[SCOOP])
    if (
        not isinstance(scoop, dict)
        or not isinstance(scoop.get("bin"), list)
        or len(scoop["bin"]) < 20
    ):
        raise ValueError(f"{SCOOP}: expected at least 20 command shims")
    scoop["version"] = version
    scoop["architecture"] = {
        arch: {
            "url": url(suffix),
            "hash": digest(suffix),
            "extract_dir": f"purr-{version}-{suffix.removesuffix('.zip')}",
        }
        for arch, suffix in zip(("64bit", "arm64"), windows, strict=True)
    }
    files[SCOOP] = json.dumps(scoop, indent=2) + "\n"

    for path in (WINGET, INSTALLER, LOCALE):
        field(path, "PackageVersion: ", version)
    field(LOCALE, "ReleaseNotesUrl: ", f"{REPO}/releases/tag/v{version}")
    targets(INSTALLER, r"^\s*- Architecture: (\S+)$", ["x64", "arm64"])
    field(INSTALLER, "InstallerUrl: ", *(url(s) for s in windows))
    field(
        INSTALLER,
        "InstallerSha256: ",
        *(f"{digest(s)} # PIN:purr-{s}" for s in windows),
    )
    field(
        INSTALLER,
        "- RelativeFilePath: ",
        *(f"purr-{version}-{s.removesuffix('.zip')}\\purr.exe" for s in windows),
    )

    systems = ["x86_64-linux", "aarch64-linux", "aarch64-darwin", "x86_64-darwin"]
    targets(FLAKE, r'"([\w]+-(?:linux|darwin))"', systems)
    targets(NIX, r"^\s*([\w]+-(?:linux|darwin)) = \{$", systems)
    nix = ("linux-x86_64-musl.tar.gz", "linux-aarch64-musl.tar.gz", *brew[:2])
    field(NIX, "version = ", f'"{version}";')
    field(NIX, "url = ", *(f'"{url(s, "${version}")}";' for s in nix))
    field(NIX, "sha256 = ", *(f'"{digest(s)}"; # PIN:purr-{s}' for s in nix))

    for path in (ARCH, ARCH_BIN, ALPINE):
        field(path, "pkgver=", version)
    field(
        ARCH,
        "source=",
        '("${pkgname}-${pkgver}.tar.gz::' + archive + '${pkgver}.tar.gz")',
    )
    field(ARCH, "sha256sums=", f"('{source_sha256.lower()}') # PIN:source-tarball")
    for arch in ("x86_64", "aarch64"):
        suffix = f"linux-{arch}.tar.gz"
        field(ARCH_BIN, f"source_{arch}=", f'("{url(suffix, "${pkgver}")}")')
        field(
            ARCH_BIN, f"sha256sums_{arch}=", f"('{digest(suffix)}') # PIN:purr-{suffix}"
        )

    field(ALPINE, "source=", '"$pkgname-$pkgver.tar.gz::' + archive + '$pkgver.tar.gz"')
    files[ALPINE] = re.sub(
        rf"purr_{VERSION}_<arch>\.apk", f"purr_{version}_<arch>.apk", files[ALPINE]
    )
    files[ALPINE], count = re.subn(
        r'^sha512sums="\n[^"\n]*\n"$',
        f'sha512sums="\n{source_sha512.lower()}  purr-{version}.tar.gz\n"',
        files[ALPINE],
        flags=re.MULTILINE,
    )
    if count != 1:
        raise ValueError(f"{ALPINE}: expected a single source checksum")
    field(RPM, "Version:", f"        {version}")
    field(
        RPM,
        "Source0:",
        "        " + archive + "%{version}.tar.gz#/%{name}-%{version}.tar.gz",
    )
    field(RPM, "# Source0 SHA-256: ", f"{source_sha256.lower()} # PIN:source-tarball")
    field(COMPOSE, "image: ", *([f"ghcr.io/beegass/purr:{version}"] * 4))
    return files


def pin_all_manifests(
    root: Path,
    version: str,
    sha256_map: dict[str, str],
    source_sha256: str,
    source_sha512: str,
) -> list[str]:
    """Prepare and validate all package recipes before writing any files."""
    files = _render(root, version, sha256_map, source_sha256, source_sha512)
    (root / "packaging/checksums").mkdir(parents=True, exist_ok=True)
    touched: list[str] = []
    for path, rendered in files.items():
        target = root / path
        if not target.exists() or target.read_text(encoding="utf-8") != rendered:
            target.write_text(rendered, encoding="utf-8")
            touched.append(path)
    return touched


def verify_manifests(
    root: Path, require_pinned: bool, version: str | None = None
) -> list[str]:
    """Check every pin against the published ledger, which can lag the workspace."""
    missing = [
        f"missing OS manifest: {p}" for p in MANIFESTS if not (root / p).is_file()
    ]
    if missing:
        return missing
    try:
        if not require_pinned:
            _render(root, "1.23.45", _sample_checksums(), "a" * 64, "b" * 128)
            return []
        entries = parse_sha256sums((root / SUMS).read_text(encoding="utf-8"))
        sources = [
            n for n in entries if re.fullmatch(rf"purr-({VERSION})-source\.tar\.gz", n)
        ]
        if len(sources) != 1:
            return [f"{SUMS}: expected exactly one source archive"]
        name = sources[0]
        published = name.removeprefix("purr-").removesuffix("-source.tar.gz")
        if version is not None and version != published:
            return [f"{SUMS}: expected v{version}, found v{published}"]
        source256 = entries.pop(name)
        if published == "0.2.0" and not (root / SOURCE_SUMS).exists():
            # The original 0.2.0 ledger predates the separate SHA-512 file.
            source512 = (
                "1c987fc2015e6493b3317bd4ad980c66b63dd8468a5137c65f51c2a138b6352ff"
                "97eda58a6759a239631e7f8332e110b94f4e864506db75714dd55cece23ab8b"
            )
        else:
            source_sums = _parse_sums(
                (root / SOURCE_SUMS).read_text(encoding="utf-8"), 128
            )
            if set(source_sums) != {name}:
                return [f"{SOURCE_SUMS}: expected only {name}"]
            source512 = source_sums[name]
        expected = _render(root, published, entries, source256, source512)
        return [
            f"{path}: package version, URL, target or digest differs from the v{published} ledger"
            for path in MANIFESTS
            if (root / path).read_text(encoding="utf-8") != expected[path]
        ]
    except (OSError, ValueError) as exc:
        return [str(exc)]


def _sample_checksums() -> dict[str, str]:
    return {
        name: f"{n:064x}" for n, name in enumerate(sorted(_artifacts("1.23.45")), 1)
    }


def run_self_test(repo_root: Path) -> int:
    """Pin synthetic digests and exercise verification without modifying the source tree."""
    with tempfile.TemporaryDirectory() as tmp:
        trial = Path(tmp)
        for rel in MANIFESTS:
            (trial / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(repo_root / rel, trial / rel)
        pin_all_manifests(trial, "1.23.45", _sample_checksums(), "a" * 64, "b" * 128)
        errors = verify_manifests(trial, require_pinned=True)
        if errors:
            for err in errors:
                print(f"SELF-TEST ERROR: {err}", file=sys.stderr)
            return 1
        target = trial / BREW_BIN
        target.write_text(
            re.sub(
                "[0-9a-f]{64}", "f" * 64, target.read_text(encoding="utf-8"), count=1
            ),
            encoding="utf-8",
        )
        if not verify_manifests(trial, require_pinned=True):
            print("SELF-TEST ERROR: accepted a stale binary checksum", file=sys.stderr)
            return 1
    print(
        f"SELF-TEST PASSED: verified {len(MANIFESTS)} manifests and rejected a stale checksum."
    )
    return 0


def main() -> int:
    """CLI entry point for pinning and verifying per-OS release manifests."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument(
        "--version",
        help="Release X.Y.Z (default when pinning: workspace version, when checking: published version)",
    )
    parser.add_argument("--sha256sums", help="Path to the published SHA256SUMS file")
    parser.add_argument(
        "--source-sha256", help="SHA-256 hex of the GitHub tag source archive"
    )
    parser.add_argument(
        "--source-sha512", help="SHA-512 hex of the GitHub tag source archive"
    )
    parser.add_argument(
        "--verify-no-unpinned",
        action="store_true",
        help="Check package versions, URLs, architectures and digests against the committed ledgers",
    )
    parser.add_argument(
        "--self-test", action="store_true", help="Run isolated self-test"
    )
    args = parser.parse_args()
    root = Path(args.root).resolve()
    try:
        if args.self_test:
            return run_self_test(root)
        if args.sha256sums:
            if not args.source_sha256 or not args.source_sha512:
                parser.error(
                    "--source-sha256 and --source-sha512 are required with --sha256sums"
                )
            if args.version is None:
                cargo = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
                args.version = cargo["workspace"]["package"]["version"]
            sums = parse_sha256sums(Path(args.sha256sums).read_text(encoding="utf-8"))
            touched = pin_all_manifests(
                root, args.version, sums, args.source_sha256, args.source_sha512
            )
            print(
                f"Pinned v{args.version}. Changed {len(touched)} files: {', '.join(touched)}"
            )
        errors = verify_manifests(
            root,
            require_pinned=args.verify_no_unpinned or bool(args.sha256sums),
            version=args.version,
        )
    except (KeyError, OSError, ValueError) as exc:
        errors = [str(exc)]
    for err in errors:
        print(f"ERROR: {err}", file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    raise SystemExit(main())
