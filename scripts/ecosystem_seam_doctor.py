#!/usr/bin/env python3
"""Fast (<2s) multi-repository Seam, Toolchain, Wiring, Lean-TCB & Hygiene Doctor.

Checks cross-repository and workspace-level invariants that single-crate unit tests miss:
  1. `rust-toolchain.toml` channel vs `Cargo.toml` `rust-version` (MSRV) & `edition` parity.
  2. Workspace member `[lints] workspace = true` inheritance & unwired `tests/*.rs` detection
     when `autotests = false` (`DA-UNWIRED-RUST-TEST`).
  3. `license` / `license-file` existence, `path = "..."` cross-repo dependency resolution,
     and `.gitattributes` LF line-ending lock (`* text=auto eol=lf`).
  4. Lean 4 TCB integrity (`lake-manifest.json` `"packages": []` closed TCBs, nested-comment
     and string-stripped zero `sorry`/`sorryAx`/`admit`/`native_decide`/`ofReduceBool`/
     `trustCompiler`, and TLA+ `specs/*.tla` / `proof/tla/*.tla` negative-spec parity).
  5. Git-tracked files matching `.gitignore` secret/cache patterns (`DA-SEC-TRACKED-IGNORED`),
     stray `.orig`/`.rej` patch remnants, and broken symlinks.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

__all__ = ["audit_repo", "has_lean_proof_hole", "main", "strip_lean_comments_and_strings"]

PATH_DEP_RE = re.compile(r'path\s*=\s*"([^"]+)"')
CHANNEL_RE = re.compile(r'channel\s*=\s*"([^"]+)"')
MSRV_RE = re.compile(r'rust-version\s*=\s*"([^"]+)"')
EDITION_RE = re.compile(r'edition\s*=\s*"([^"]+)"')
LIC_FILE_RE = re.compile(r'license-file\s*=\s*"([^"]+)"')
PLAN_FILE_RE = re.compile(
    r"(?:^|[/_-])(?:phase[-_]?\d+|task[-_]?\d+|subtasks?|pillar[-_]?[a-z0-9]|wave[-_]?\d+|step[-_]?\d+|milestone[-_]?\d+|part[-_]?\d+)(?:[._-]|$)",
    re.IGNORECASE,
)


def strip_lean_comments_and_strings(src: str) -> str:
    """Strip nested `/- ... -/` block comments, `--` line comments, and `"..."` strings."""
    out: list[str] = []
    i, n = 0, len(src)
    depth = 0
    in_line = False
    in_str = False
    while i < n:
        ch = src[i]
        if ch == "\n":
            in_line = False
            out.append("\n")
            i += 1
            continue
        if in_line:
            i += 1
            continue
        if in_str:
            if ch == "\\":
                i += 2
                continue
            if ch == '"':
                in_str = False
            out.append(" ")
            i += 1
            continue
        if depth > 0:
            if ch == "/" and i + 1 < n and src[i + 1] == "-":
                depth += 1
                i += 2
                continue
            if ch == "-" and i + 1 < n and src[i + 1] == "/":
                depth -= 1
                i += 2
                continue
            i += 1
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "-":
            depth = 1
            i += 2
            continue
        if ch == "-" and i + 1 < n and src[i + 1] == "-":
            in_line = True
            i += 2
            continue
        if ch == '"':
            in_str = True
            out.append(" ")
            i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def has_lean_proof_hole(cleaned: str) -> bool:
    """Return True if comment/string-stripped Lean source uses forbidden proof holes."""
    if re.search(r"\b(sorry|sorryAx|native_decide|ofReduceBool|trustCompiler)\b", cleaned):
        return True
    return bool(re.search(r"(?<!\bdef\s)(?<!\btheorem\s)(?<!\blemma\s)(?<!\|\s)(?<!\.)\badmit\b", cleaned))


def audit_repo(hub: Path, rel_pkg: str) -> dict:
    """Audit toolchain parity, lint inheritance, wiring, Lean TCBs, TLA+ mutants, and hygiene."""
    pdir = hub / rel_pkg
    ga = pdir / ".gitattributes"
    info: dict = {
        "package": rel_pkg,
        "toolchain_channel": None,
        "editions": [],
        "msrvs": [],
        "missing_lints_inheritance": [],
        "unwired_rust_tests": [],
        "broken_path_deps": [],
        "missing_license_files": [],
        "lean_tcb": None,
        "tla_negative_spec_gaps": [],
        "tracked_sensitive_files": [],
        "plan_artifact_files": [],
        "broken_symlinks": [],
        "patch_remnants": [],
        "has_lf_gitattributes": ga.exists() and ("eol=lf" in ga.read_text(errors="replace")),
    }

    tc = pdir / "rust-toolchain.toml"
    if tc.exists():
        m = CHANNEL_RE.search(tc.read_text(errors="replace"))
        if m:
            info["toolchain_channel"] = m.group(1)

    root_ctoml = pdir / "Cargo.toml"
    has_workspace_lints = root_ctoml.exists() and ("[workspace.lints" in root_ctoml.read_text(errors="replace"))

    editions: set[str] = set()
    msrvs: set[str] = set()
    for ctoml in sorted(pdir.rglob("Cargo.toml")):
        if any(
            part in {".git", ".agents", ".ravel", "target", "node_modules", "vendor", "private", ".claude"}
            for part in ctoml.relative_to(pdir).parts
        ):
            continue
        rel_c = ctoml.relative_to(pdir).as_posix()
        txt = ctoml.read_text(errors="replace")
        for em in EDITION_RE.finditer(txt):
            editions.add(em.group(1))
        for mm in MSRV_RE.finditer(txt):
            msrvs.add(mm.group(1))
        for lm in LIC_FILE_RE.finditer(txt):
            lf = (ctoml.parent / lm.group(1)).resolve()
            if not lf.exists():
                info["missing_license_files"].append(f"{rel_c} -> {lm.group(1)}")
        for pm in PATH_DEP_RE.finditer(txt):
            dep_dir = (ctoml.parent / pm.group(1)).resolve()
            if not dep_dir.exists():
                info["broken_path_deps"].append(f"{rel_c} -> {pm.group(1)}")

        if has_workspace_lints and ctoml != root_ctoml and "[package]" in txt:
            # Skip standalone sub-workspaces (`[workspace]`) and crates that declare explicit
            # `[lints.rust]` + `[lints.clippy]` tables (e.g., an `unsafe`-leaf FFI crate).
            is_standalone_ws = bool(re.search(r"^\s*\[workspace\]", txt, flags=re.MULTILINE))
            has_explicit_tables = bool(
                re.search(r"^\s*\[lints\.rust\]", txt, flags=re.MULTILINE)
                and re.search(r"^\s*\[lints\.clippy\]", txt, flags=re.MULTILINE)
            )
            if (
                not is_standalone_ws
                and not has_explicit_tables
                and not re.search(r"^\s*\[lints\]", txt, flags=re.MULTILINE)
            ):
                info["missing_lints_inheritance"].append(rel_c)

        if re.search(r"^\s*autotests\s*=\s*false\b", txt, flags=re.MULTILINE):
            tests_dir = ctoml.parent / "tests"
            if tests_dir.is_dir():
                declared = set(re.findall(r'path\s*=\s*"tests/([^"]+)"', txt)) | {
                    f"{n}.rs" for n in re.findall(r"\[\[test\]\][\s\S]*?name\s*=\s*\"([^\"]+)\"", txt)
                }
                for tf in sorted(tests_dir.glob("*.rs")):
                    if tf.name not in declared:
                        info["unwired_rust_tests"].append(tf.relative_to(pdir).as_posix())

    info["editions"] = sorted(editions)
    info["msrvs"] = sorted(msrvs)

    # Lean 4 TCB check
    lake_manifests = [
        m
        for m in pdir.rglob("lake-manifest.json")
        if not any(part in {"target", ".lake", ".agents", ".ravel", "private", ".claude"} for part in m.relative_to(pdir).parts)
    ]
    if lake_manifests:
        lean_holes: list[str] = []
        closed_pkgs = True
        for lm in lake_manifests:
            mdata = json.loads(lm.read_text(errors="replace"))
            if mdata.get("packages") != []:
                closed_pkgs = False
            for lf in sorted(lm.parent.rglob("*.lean")):
                if ".lake" in lf.parts:
                    continue
                cleaned = strip_lean_comments_and_strings(lf.read_text(errors="replace"))
                if has_lean_proof_hole(cleaned):
                    lean_holes.append(lf.relative_to(pdir).as_posix())
        info["lean_tcb"] = {
            "manifests": [m.relative_to(pdir).as_posix() for m in lake_manifests],
            "closed_zero_external_packages": closed_pkgs,
            "forbidden_token_files": lean_holes,
        }

    # TLA+ intentional-breakage negative spec parity (`specs/*.tla` or `proof/tla/*.tla`)
    for rel_specs in ("specs", "proof/tla"):
        specs_dir = pdir / rel_specs
        if specs_dir.is_dir():
            cfgs = [c.name for c in specs_dir.glob("*.cfg")]
            tlas = sorted(specs_dir.glob("*.tla"))
            has_mutants: set[str] = set()
            extends_map: dict[str, set[str]] = {}
            for tla in tlas:
                stem = tla.stem
                if any(c.startswith((f"{stem}_bug", f"{stem}_mutant_")) for c in cfgs):
                    has_mutants.add(stem)
                txt = tla.read_text(encoding="utf-8", errors="replace")
                ext: set[str] = set()
                for em in re.finditer(r"^\s*EXTENDS\s+(.+)$", txt, flags=re.MULTILINE):
                    for tok in em.group(1).split(","):
                        ext.add(tok.strip())
                extends_map[stem] = ext
            for tla in tlas:
                stem = tla.stem
                if stem.endswith("Trace") or stem in has_mutants:
                    continue
                if any(stem in extends_map.get(m, set()) for m in has_mutants):
                    continue
                if cfgs:
                    info["tla_negative_spec_gaps"].append(tla.relative_to(pdir).as_posix())

    # Git-tracked secret/artifact check (`DA-SEC-TRACKED-IGNORED`)
    if (pdir / ".git").exists():
        r = subprocess.run(
            ["git", "-C", str(pdir), "ls-files"],
            capture_output=True,
            text=True,
        )
        if r.returncode == 0:
            for tracked in r.stdout.splitlines():
                base = Path(tracked).name
                if base == ".env" or base.endswith((".pyc", ".pickle", ".pem", ".key")):
                    info["tracked_sensitive_files"].append(tracked)

    # Hygiene: broken symlinks & .orig / .rej remnants
    for dp, dns, fns in os.walk(pdir):
        dns[:] = [
            d
            for d in dns
            if d
            not in {
                ".git",
                ".agents",
                ".ravel",
                ".venv",
                ".venv-training",
                "target",
                "node_modules",
                ".next",
                ".lake",
                "vendor",
                "private",
                ".claude",
            }
        ]
        for fn in fns:
            fp = Path(dp) / fn
            if fp.is_symlink() and not fp.exists():
                info["broken_symlinks"].append(fp.relative_to(pdir).as_posix())
            if fn.endswith((".orig", ".rej")):
                info["patch_remnants"].append(fp.relative_to(pdir).as_posix())
            if fp.suffix in {".rs", ".py", ".ts", ".tsx", ".mjs", ".js", ".lean"}:
                rel_f = fp.relative_to(pdir).as_posix()
                if PLAN_FILE_RE.search(rel_f):
                    info["plan_artifact_files"].append(rel_f)

    return info


def main() -> int:
    """CLI entrypoint for the fast ecosystem seam, Lean-TCB, and hygiene doctor."""
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--hub", default=".", help="Workspace or multi-repo hub root")
    ap.add_argument("--packages-json", help="Optional JSON file mapping package paths")
    ap.add_argument("--out-json", help="Optional output JSON report path")
    args = ap.parse_args()

    t0 = time.perf_counter()
    hub = Path(args.hub).resolve()
    if args.packages_json:
        pkgs = list(json.loads(Path(args.packages_json).read_text()).keys())
    elif (hub / "Cargo.toml").exists() or (hub / "pyproject.toml").exists() or (hub / "package.json").exists():
        pkgs = ["."]
    else:
        pkgs = [p.parent.relative_to(hub).as_posix() for p in sorted(hub.glob("*/Cargo.toml"))]

    reports = [audit_repo(hub, pkg) for pkg in pkgs]
    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)

    hard_errors: list[str] = []
    warnings: list[str] = []
    for r in reports:
        pkg = r["package"]
        if r["missing_license_files"]:
            hard_errors.append(f"{pkg}: missing license-file {r['missing_license_files']}")
        if r["unwired_rust_tests"]:
            hard_errors.append(f"{pkg}: DA-UNWIRED-RUST-TEST {r['unwired_rust_tests']}")
        if r["lean_tcb"] and r["lean_tcb"]["forbidden_token_files"]:
            hard_errors.append(f"{pkg}: DA-LEAN-SORRY-OR-AXIOM in {r['lean_tcb']['forbidden_token_files']}")
        if r["tracked_sensitive_files"]:
            hard_errors.append(f"{pkg}: DA-SEC-TRACKED-IGNORED {r['tracked_sensitive_files']}")
        if r["broken_symlinks"]:
            hard_errors.append(f"{pkg}: broken symlinks {r['broken_symlinks']}")
        if r["patch_remnants"]:
            hard_errors.append(f"{pkg}: patch remnants {r['patch_remnants']}")
        if r["missing_lints_inheritance"]:
            warnings.append(f"{pkg}: member crates missing `[lints] workspace = true`: {r['missing_lints_inheritance']}")
        if not r["has_lf_gitattributes"]:
            warnings.append(f"{pkg}: missing `.gitattributes` `* text=auto eol=lf` lock")
        if r["tla_negative_spec_gaps"]:
            warnings.append(f"{pkg}: TLA+ specs without negative mutant/bug cfg: {r['tla_negative_spec_gaps']}")
        if r["plan_artifact_files"]:
            warnings.append(f"{pkg}: DA-NAME-PLAN-ARTIFACT files: {r['plan_artifact_files'][:5]}")

    summary = {
        "packages_audited": len(reports),
        "elapsed_ms": elapsed_ms,
        "hard_errors": hard_errors,
        "warnings": warnings,
        "reports": reports,
    }
    if args.out_json:
        Path(args.out_json).write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    print(
        f"ECOSYSTEM_SEAM_DOCTOR {'PASS' if not hard_errors else 'FAIL'}: "
        f"audited {len(reports)} package(s) in {elapsed_ms} ms | "
        f"hard_errors={len(hard_errors)} warnings={len(warnings)}"
    )
    for err in hard_errors:
        print(f"  [ERROR] {err}", file=sys.stderr)
    for warn in warnings:
        print(f"  [WARN]  {warn}", file=sys.stderr)
    return 0 if not hard_errors else 1


if __name__ == "__main__":
    sys.exit(main())
