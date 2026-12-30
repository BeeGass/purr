#!/usr/bin/env python3
"""Pin and verify SHA-256 / SHA-512 checksums across all per-OS Purr release package manifests."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile

__all__ = [
    "main",
    "parse_sha256sums",
    "pin_all_manifests",
    "run_self_test",
    "verify_manifests",
]

HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
HEX128_RE = re.compile(r"^[0-9a-f]{128}$")
ZERO64 = "0" * 64
ZERO128 = "0" * 128


def parse_sha256sums(text: str) -> dict[str, str]:
    """Parse a standard `sha256sum` manifest into `{filename: sha256_hex}`."""
    mapping: dict[str, str] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2:
            raise ValueError(f"malformed SHA256SUMS line: {raw!r}")
        digest = parts[0].lower()
        name = parts[-1].lstrip("*")
        if not HEX64_RE.match(digest):
            raise ValueError(f"invalid SHA-256 digest {digest!r} for {name!r}")
        mapping[Path(name).name] = digest
    return mapping


def _replace_marker_sha256(text: str, marker: str, digest: str) -> str:
    pattern = re.compile(
        rf'([0-9a-f]{{64}})([\'");\s]*#\s*PIN:{re.escape(marker)}(?=\s|$))'
    )
    updated, count = pattern.subn(rf"{digest}\2", text)
    if count == 0:
        raise RuntimeError(f"missing `# PIN:{marker}` marker in manifest")
    return updated


def pin_all_manifests(
    root: Path,
    version: str,
    sha256_map: dict[str, str],
    source_sha256: str,
    source_sha512: str,
) -> list[str]:
    """Update version strings and cryptographic hashes across all per-OS manifests under root."""
    source_sha256 = source_sha256.lower()
    source_sha512 = source_sha512.lower()
    if not HEX64_RE.match(source_sha256):
        raise ValueError(f"invalid source_sha256: {source_sha256}")
    if not HEX128_RE.match(source_sha512):
        raise ValueError(f"invalid source_sha512: {source_sha512}")

    def need(artifact_suffix: str) -> str:
        fname = f"purr-{version}-{artifact_suffix}"
        if fname not in sha256_map:
            raise KeyError(f"SHA256SUMS missing required artifact {fname!r}")
        return sha256_map[fname]

    touched: list[str] = []

    # 1. Homebrew source formula (HomebrewFormula/purr.rb)
    hb_src = root / "HomebrewFormula" / "purr.rb"
    hb_text = hb_src.read_text(encoding="utf-8")
    hb_text = re.sub(
        r'url "https://github\.com/BeeGass/purr/archive/refs/tags/v[^"]+\.tar\.gz"',
        f'url "https://github.com/BeeGass/purr/archive/refs/tags/v{version}.tar.gz"',
        hb_text,
    )
    hb_text = re.sub(r'sha256 "[0-9a-f]{64}"', f'sha256 "{source_sha256}"', hb_text, count=1)
    hb_src.write_text(hb_text, encoding="utf-8")
    touched.append("HomebrewFormula/purr.rb")

    # 2. Homebrew prebuilt binary formula (HomebrewFormula/purr-bin.rb)
    hb_bin = root / "HomebrewFormula" / "purr-bin.rb"
    bin_text = hb_bin.read_text(encoding="utf-8")
    bin_text = re.sub(r'version "[^"]+"', f'version "{version}"', bin_text, count=1)
    bin_text = re.sub(
        r'releases/download/v[^/\s"]+/purr-[0-9]+\.[0-9]+\.[0-9]+-',
        f"releases/download/v{version}/purr-{version}-",
        bin_text,
    )
    for suffix in [
        "macos-arm64.tar.gz",
        "macos-x86_64.tar.gz",
        "linux-aarch64.tar.gz",
        "linux-x86_64.tar.gz",
    ]:
        bin_text = _replace_marker_sha256(bin_text, f"purr-{suffix}", need(suffix))
    hb_bin.write_text(bin_text, encoding="utf-8")
    touched.append("HomebrewFormula/purr-bin.rb")

    # 3. Windows Scoop manifest (packaging/scoop/purr.json)
    scoop_path = root / "packaging" / "scoop" / "purr.json"
    scoop = json.loads(scoop_path.read_text(encoding="utf-8"))
    scoop["version"] = version
    scoop["architecture"]["64bit"] = {
        "url": f"https://github.com/BeeGass/purr/releases/download/v{version}/purr-{version}-windows-x86_64.zip",
        "hash": need("windows-x86_64.zip"),
        "extract_dir": f"purr-{version}-windows-x86_64",
    }
    scoop["architecture"]["arm64"] = {
        "url": f"https://github.com/BeeGass/purr/releases/download/v{version}/purr-{version}-windows-arm64.zip",
        "hash": need("windows-arm64.zip"),
        "extract_dir": f"purr-{version}-windows-arm64",
    }
    scoop_path.write_text(json.dumps(scoop, indent=2) + "\n", encoding="utf-8")
    touched.append("packaging/scoop/purr.json")

    # 4. Windows WinGet manifests (packaging/winget/BeeGass.purr*.yaml)
    for wg_rel in [
        "packaging/winget/BeeGass.purr.yaml",
        "packaging/winget/BeeGass.purr.locale.en-US.yaml",
    ]:
        p = root / wg_rel
        t = p.read_text(encoding="utf-8")
        t = re.sub(r"^PackageVersion:\s*.+$", f"PackageVersion: {version}", t, flags=re.MULTILINE)
        t = re.sub(
            r"releases/tag/v[^\s]+",
            f"releases/tag/v{version}",
            t,
        )
        p.write_text(t, encoding="utf-8")
        touched.append(wg_rel)

    wg_inst = root / "packaging" / "winget" / "BeeGass.purr.installer.yaml"
    wgi_text = wg_inst.read_text(encoding="utf-8")
    wgi_text = re.sub(
        r"^PackageVersion:\s*.+$", f"PackageVersion: {version}", wgi_text, flags=re.MULTILINE
    )
    wgi_text = re.sub(
        r"releases/download/v[^/\s]+/purr-[0-9]+\.[0-9]+\.[0-9]+-windows-(x86_64|arm64)\.zip",
        rf"releases/download/v{version}/purr-{version}-windows-\1.zip",
        wgi_text,
    )
    wgi_text = re.sub(
        r"purr-[0-9]+\.[0-9]+\.[0-9]+-windows-(x86_64|arm64)\\purr\.exe",
        rf"purr-{version}-windows-\1\\purr.exe",
        wgi_text,
    )
    wgi_text = _replace_marker_sha256(
        wgi_text, "purr-windows-x86_64.zip", need("windows-x86_64.zip")
    )
    wgi_text = _replace_marker_sha256(
        wgi_text, "purr-windows-arm64.zip", need("windows-arm64.zip")
    )
    wg_inst.write_text(wgi_text, encoding="utf-8")
    touched.append("packaging/winget/BeeGass.purr.installer.yaml")

    # 5. Nix derivation (packaging/nix/package.nix)
    nix_path = root / "packaging" / "nix" / "package.nix"
    nix_text = nix_path.read_text(encoding="utf-8")
    nix_text = re.sub(r'version = "[^"]+";', f'version = "{version}";', nix_text, count=1)
    for suffix in [
        "linux-x86_64-musl.tar.gz",
        "linux-aarch64-musl.tar.gz",
        "macos-arm64.tar.gz",
        "macos-x86_64.tar.gz",
    ]:
        nix_text = _replace_marker_sha256(nix_text, f"purr-{suffix}", need(suffix))
    nix_path.write_text(nix_text, encoding="utf-8")
    touched.append("packaging/nix/package.nix")

    # 6. Arch Linux PKGBUILD & PKGBUILD.bin
    arch_src = root / "packaging" / "arch" / "PKGBUILD"
    as_text = arch_src.read_text(encoding="utf-8")
    as_text = re.sub(r"^pkgver=.+$", f"pkgver={version}", as_text, flags=re.MULTILINE)
    as_text = _replace_marker_sha256(as_text, "source-tarball", source_sha256)
    arch_src.write_text(as_text, encoding="utf-8")
    touched.append("packaging/arch/PKGBUILD")

    arch_bin = root / "packaging" / "arch" / "PKGBUILD.bin"
    ab_text = arch_bin.read_text(encoding="utf-8")
    ab_text = re.sub(r"^pkgver=.+$", f"pkgver={version}", ab_text, flags=re.MULTILINE)
    ab_text = _replace_marker_sha256(
        ab_text, "purr-linux-x86_64.tar.gz", need("linux-x86_64.tar.gz")
    )
    ab_text = _replace_marker_sha256(
        ab_text, "purr-linux-aarch64.tar.gz", need("linux-aarch64.tar.gz")
    )
    arch_bin.write_text(ab_text, encoding="utf-8")
    touched.append("packaging/arch/PKGBUILD.bin")

    # 7. Alpine Linux APKBUILD
    apk_path = root / "packaging" / "alpine" / "APKBUILD"
    apk_text = apk_path.read_text(encoding="utf-8")
    apk_text = re.sub(r"^pkgver=.+$", f"pkgver={version}", apk_text, flags=re.MULTILINE)
    apk_text = re.sub(
        r'sha512sums="\n[0-9a-f]{128}\s+purr-[^\n]+\.tar\.gz\n"',
        f'sha512sums="\n{source_sha512}  purr-{version}.tar.gz\n"',
        apk_text,
    )
    apk_path.write_text(apk_text, encoding="utf-8")
    touched.append("packaging/alpine/APKBUILD")

    # 8. Fedora / RHEL RPM spec (packaging/rpm/purr.spec)
    rpm_path = root / "packaging" / "rpm" / "purr.spec"
    rpm_text = rpm_path.read_text(encoding="utf-8")
    rpm_text = re.sub(
        r"^Version:\s+.+$", f"Version:        {version}", rpm_text, flags=re.MULTILINE
    )
    rpm_text = _replace_marker_sha256(rpm_text, "source-tarball", source_sha256)
    rpm_path.write_text(rpm_text, encoding="utf-8")
    touched.append("packaging/rpm/purr.spec")

    # 9. Docker Compose cluster sandbox (packaging/container/compose.yaml)
    compose_path = root / "packaging" / "container" / "compose.yaml"
    compose_text = compose_path.read_text(encoding="utf-8")
    compose_text = re.sub(
        r"ghcr\.io/beegass/purr:[0-9]+\.[0-9]+\.[0-9]+",
        f"ghcr.io/beegass/purr:{version}",
        compose_text,
    )
    compose_path.write_text(compose_text, encoding="utf-8")
    touched.append("packaging/container/compose.yaml")

    # 10. Committed release SHA256SUMS ledger (packaging/checksums/SHA256SUMS)
    sums_dir = root / "packaging" / "checksums"
    sums_dir.mkdir(parents=True, exist_ok=True)
    sums_lines = [f"{digest}  {fname}" for fname, digest in sorted(sha256_map.items())]
    sums_lines.append(f"{source_sha256}  purr-{version}-source.tar.gz")
    (sums_dir / "SHA256SUMS").write_text("\n".join(sums_lines) + "\n", encoding="utf-8")
    touched.append("packaging/checksums/SHA256SUMS")

    return touched


def verify_manifests(root: Path, require_pinned: bool) -> list[str]:
    """Validate structure of all OS manifests; when require_pinned=True, forbid zero sentinel hashes."""
    errors: list[str] = []
    manifests = [
        "HomebrewFormula/purr.rb",
        "HomebrewFormula/purr-bin.rb",
        "packaging/scoop/purr.json",
        "packaging/winget/BeeGass.purr.yaml",
        "packaging/winget/BeeGass.purr.installer.yaml",
        "packaging/winget/BeeGass.purr.locale.en-US.yaml",
        "packaging/nix/flake.nix",
        "packaging/nix/package.nix",
        "packaging/arch/PKGBUILD",
        "packaging/arch/PKGBUILD.bin",
        "packaging/alpine/APKBUILD",
        "packaging/rpm/purr.spec",
        "packaging/container/compose.yaml",
    ]
    for rel in manifests:
        path = root / rel
        if not path.is_file():
            errors.append(f"missing OS manifest: {rel}")
            continue
        text = path.read_text(encoding="utf-8")
        if rel.endswith(".json"):
            try:
                parsed = json.loads(text)
                if len(parsed.get("bin", [])) < 20:
                    errors.append(f"{rel}: expected >= 20 command shims in `bin`")
            except json.JSONDecodeError as exc:
                errors.append(f"{rel}: invalid JSON ({exc})")
        if require_pinned and (ZERO64 in text or ZERO128 in text):
            errors.append(f"{rel}: contains unpinned zero sentinel hash")
    if require_pinned:
        sums_file = root / "packaging" / "checksums" / "SHA256SUMS"
        if not sums_file.is_file():
            errors.append("missing packaging/checksums/SHA256SUMS")
        else:
            sums_text = sums_file.read_text(encoding="utf-8")
            if ZERO64 in sums_text:
                errors.append("packaging/checksums/SHA256SUMS contains unpinned zero hash")
    return errors


def run_self_test(repo_root: Path) -> int:
    """Copy manifests into an isolated temp directory, pin synthetic digests, and verify."""
    errors = verify_manifests(repo_root, require_pinned=False)
    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory() as tmp:
        tmp_root = Path(tmp)
        for rel in [
            "HomebrewFormula/purr.rb",
            "HomebrewFormula/purr-bin.rb",
            "packaging/scoop/purr.json",
            "packaging/winget/BeeGass.purr.yaml",
            "packaging/winget/BeeGass.purr.installer.yaml",
            "packaging/winget/BeeGass.purr.locale.en-US.yaml",
            "packaging/nix/flake.nix",
            "packaging/nix/package.nix",
            "packaging/arch/PKGBUILD",
            "packaging/arch/PKGBUILD.bin",
            "packaging/alpine/APKBUILD",
            "packaging/rpm/purr.spec",
            "packaging/container/compose.yaml",
        ]:
            dst = tmp_root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(repo_root / rel, dst)

        artifacts = [
            "macos-arm64.tar.gz",
            "macos-x86_64.tar.gz",
            "macos.tar.gz",
            "linux-x86_64.tar.gz",
            "linux-aarch64.tar.gz",
            "linux-x86_64-musl.tar.gz",
            "linux-aarch64-musl.tar.gz",
            "windows-x86_64.zip",
            "windows-arm64.zip",
            "windows.zip",
        ]
        fake_map = {
            f"purr-0.2.0-{suffix}": f"{idx + 1:064x}"
            for idx, suffix in enumerate(artifacts)
        }
        src256 = "a" * 64
        src512 = "b" * 128
        pin_all_manifests(tmp_root, "0.2.0", fake_map, src256, src512)
        pinned_errors = verify_manifests(tmp_root, require_pinned=True)
        if pinned_errors:
            for err in pinned_errors:
                print(f"SELF-TEST ERROR: {err}", file=sys.stderr)
            return 1
    print("SELF-TEST PASSED: pin_release_manifests.py verified all 13 OS manifests.")
    return 0


def main() -> int:
    """CLI entry point for pinning and verifying per-OS release manifests."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="Repository root")
    parser.add_argument("--version", default="0.2.0", help="Release version (e.g. 0.2.0)")
    parser.add_argument("--sha256sums", help="Path to release SHA256SUMS file")
    parser.add_argument("--source-sha256", help="SHA-256 hex of v<version>.tar.gz source archive")
    parser.add_argument("--source-sha512", help="SHA-512 hex of v<version>.tar.gz source archive")
    parser.add_argument(
        "--verify-no-unpinned",
        action="store_true",
        help="Fail if any manifest still carries a zero sentinel checksum",
    )
    parser.add_argument("--self-test", action="store_true", help="Run isolated self-test")
    args = parser.parse_args()
    root = Path(args.root).resolve()

    if args.self_test:
        return run_self_test(root)

    if args.sha256sums:
        if not args.source_sha256 or not args.source_sha512:
            print(
                "ERROR: --source-sha256 and --source-sha512 are required with --sha256sums",
                file=sys.stderr,
            )
            return 1
        sums_map = parse_sha256sums(Path(args.sha256sums).read_text(encoding="utf-8"))
        touched = pin_all_manifests(
            root, args.version, sums_map, args.source_sha256, args.source_sha512
        )
        print(f"Pinned {len(touched)} OS manifests to v{args.version}: {', '.join(touched)}")

    errors = verify_manifests(root, require_pinned=args.verify_no_unpinned)
    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
