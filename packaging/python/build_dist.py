#!/usr/bin/env python3
"""Deterministic, zero-external-dependency PEP 427 wheel and sdist builder for sdk/python."""

from __future__ import annotations

import base64
import hashlib
import io
from pathlib import Path
import re
import sys
import tarfile
import zipfile

__all__ = [
    "build_sdist",
    "build_wheel",
    "main",
    "read_version",
    "record_digest",
]

ROOT = Path(__file__).resolve().parents[2]
SDK_DIR = ROOT / "sdk" / "python"
CLIENT_PY = SDK_DIR / "purr_client.py"
PYPROJECT = SDK_DIR / "pyproject.toml"
LICENSE_FILE = ROOT / "LICENSE"
README_FILE = ROOT / "README.md"

FIXED_ZIP_DT = (2026, 12, 30, 0, 0, 0)
FIXED_MTIME = 1798588800


def read_version() -> str:
    """Read and cross-check the package version from purr_client.py and pyproject.toml."""
    py_text = CLIENT_PY.read_text(encoding="utf-8")
    m_py = re.search(r'^__version__\s*=\s*"([^"]+)"', py_text, re.MULTILINE)
    if not m_py:
        raise RuntimeError("missing __version__ in sdk/python/purr_client.py")
    toml_text = PYPROJECT.read_text(encoding="utf-8")
    m_toml = re.search(r'^version\s*=\s*"([^"]+)"', toml_text, re.MULTILINE)
    if not m_toml:
        raise RuntimeError("missing version in sdk/python/pyproject.toml")
    if m_py.group(1) != m_toml.group(1):
        raise RuntimeError(
            f"version mismatch: purr_client.py={m_py.group(1)} vs pyproject.toml={m_toml.group(1)}"
        )
    return m_py.group(1)


def record_digest(data: bytes) -> str:
    """Compute a PEP 427 RECORD urlsafe-base64 SHA-256 digest string."""
    digest = hashlib.sha256(data).digest()
    b64 = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return f"sha256={b64}"


def build_wheel(out_dir: Path, version: str) -> Path:
    """Build a deterministic PEP 427 pure-Python wheel in out_dir."""
    dist_info = f"purr_client-{version}.dist-info"
    wheel_path = out_dir / f"purr_client-{version}-py3-none-any.whl"
    readme_text = README_FILE.read_text(encoding="utf-8")
    metadata = (
        "Metadata-Version: 2.1\n"
        "Name: purr-client\n"
        f"Version: {version}\n"
        "Summary: Zero-dependency typed Python 3 stdlib client SDK for purr rest / slurmrestd\n"
        "Home-page: https://github.com/BeeGass/purr\n"
        "Author: BeeGass\n"
        "License: MIT\n"
        "Requires-Python: >=3.9\n"
        "Description-Content-Type: text/markdown\n\n"
        f"{readme_text}"
    ).encode("utf-8")
    wheel_meta = (
        "Wheel-Version: 1.0\n"
        "Generator: purr-build-dist\n"
        "Root-Is-Purelib: true\n"
        "Tag: py3-none-any\n"
    ).encode("utf-8")

    entries: list[tuple[str, bytes]] = [
        ("purr_client.py", CLIENT_PY.read_bytes()),
        (f"{dist_info}/LICENSE", LICENSE_FILE.read_bytes()),
        (f"{dist_info}/METADATA", metadata),
        (f"{dist_info}/WHEEL", wheel_meta),
    ]
    record_lines = [
        f"{arcname},{record_digest(payload)},{len(payload)}"
        for arcname, payload in entries
    ]
    record_arc = f"{dist_info}/RECORD"
    record_lines.append(f"{record_arc},,")
    entries.append((record_arc, ("\n".join(record_lines) + "\n").encode("utf-8")))

    with zipfile.ZipFile(wheel_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for arcname, payload in entries:
            info = zipfile.ZipInfo(arcname, date_time=FIXED_ZIP_DT)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = 0o644 << 16
            zf.writestr(info, payload)
    return wheel_path


def build_sdist(out_dir: Path, version: str) -> Path:
    """Build a deterministic PEP 517 source distribution tarball in out_dir."""
    base = f"purr_client-{version}"
    sdist_path = out_dir / f"{base}.tar.gz"
    readme_text = README_FILE.read_text(encoding="utf-8")
    pkg_info = (
        "Metadata-Version: 2.1\n"
        "Name: purr-client\n"
        f"Version: {version}\n"
        "Summary: Zero-dependency typed Python 3 stdlib client SDK for purr rest / slurmrestd\n"
        "Home-page: https://github.com/BeeGass/purr\n"
        "Author: BeeGass\n"
        "License: MIT\n"
        "Requires-Python: >=3.9\n"
        "Description-Content-Type: text/markdown\n\n"
        f"{readme_text}"
    ).encode("utf-8")
    pyproject_sdist = (
        PYPROJECT.read_text(encoding="utf-8")
        .replace('readme = "../../README.md"', 'readme = "README.md"')
        .encode("utf-8")
    )
    files: list[tuple[str, bytes]] = [
        (f"{base}/PKG-INFO", pkg_info),
        (f"{base}/pyproject.toml", pyproject_sdist),
        (f"{base}/purr_client.py", CLIENT_PY.read_bytes()),
        (f"{base}/test_purr_client.py", (SDK_DIR / "test_purr_client.py").read_bytes()),
        (f"{base}/LICENSE", LICENSE_FILE.read_bytes()),
        (f"{base}/README.md", README_FILE.read_bytes()),
    ]
    with tarfile.open(sdist_path, "w:gz") as tf:
        for arcname, payload in files:
            ti = tarfile.TarInfo(name=arcname)
            ti.size = len(payload)
            ti.mtime = FIXED_MTIME
            ti.mode = 0o644
            ti.uid = 0
            ti.gid = 0
            ti.uname = "root"
            ti.gname = "root"
            tf.addfile(ti, io.BytesIO(payload))
    return sdist_path


def main() -> int:
    """CLI entry point for building purr-client wheel and sdist artifacts."""
    out_arg = sys.argv[1] if len(sys.argv) > 1 else str(ROOT / "dist")
    out_dir = Path(out_arg)
    out_dir.mkdir(parents=True, exist_ok=True)
    version = read_version()
    whl = build_wheel(out_dir, version)
    sdist = build_sdist(out_dir, version)
    print(f"Built {whl} ({whl.stat().st_size} bytes)")
    print(f"Built {sdist} ({sdist.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
