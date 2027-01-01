"""Run one deterministic shard of the purr-sim CI or nightly sweeps."""

from __future__ import annotations

import argparse
import subprocess
from pathlib import Path

__all__ = ["main", "seeds"]

_STRIDE = 1_000_000
_DOMAIN = 1 << 60


def seeds(
    run: int, nightly: bool, fuzz: bool, total: int, shard: int, shards: int
) -> range:
    """Split one run's seed block into adjacent, balanced half-open ranges."""
    if run <= 0 or (run + 1) * _STRIDE > _DOMAIN:
        raise ValueError("run number outside the reserved seed range")
    if not 0 <= shard < shards:
        raise ValueError("shard must be a zero-based index below the shard count")
    limit = 100_000 if fuzz else _STRIDE
    if not 1 <= total <= limit:
        raise ValueError(f"{'fuzz' if fuzz else 'fault'} seed count must be 1–{limit}")
    # Four independent domains. Rerunning a workflow reuses its run number.
    base = (2 * int(nightly) + int(fuzz)) * _DOMAIN + run * _STRIDE
    return range(base + total * shard // shards, base + total * (shard + 1) // shards)


def main() -> int:
    """Run both modes, persist their commands and logs, and fail if either fails."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workflow", choices=("ci", "nightly"))
    parser.add_argument("--run", type=int, required=True)
    parser.add_argument("--shard", type=int, required=True)
    parser.add_argument("--shards", type=int, required=True)
    parser.add_argument("--logs", type=Path, required=True)
    parser.add_argument("--faults", type=int)
    parser.add_argument("--fuzz", type=int)
    args = parser.parse_args()
    nightly = args.workflow == "nightly"
    faults = (
        args.faults if args.faults is not None else (1_000_000 if nightly else 50_000)
    )
    fuzz = args.fuzz if args.fuzz is not None else (50_000 if nightly else 3_000)
    try:
        ranges = {
            mode: seeds(
                args.run, nightly, mode == "fuzz", total, args.shard, args.shards
            )
            for mode, total in (("faults", faults), ("fuzz", fuzz))
        }
    except ValueError as error:
        parser.error(str(error))

    args.logs.mkdir(parents=True, exist_ok=True)
    failed = False
    with (args.logs / "summary.txt").open("w", encoding="utf-8") as summary:
        for mode, block in ranges.items():
            if not block:  # Small manual sweeps may have fewer seeds than runners.
                print(f"{mode}: no seeds assigned", file=summary)
                continue
            cmd = [
                "target/release/purr-sim",
                mode,
                "--from",
                str(block.start),
                "--seeds",
                str(len(block)),
            ]
            print(*cmd, file=summary, flush=True)
            print(*cmd, flush=True)
            log = args.logs / f"{mode}.log"
            with log.open("wb") as output:
                result = subprocess.run(
                    cmd, stdout=output, stderr=subprocess.STDOUT, check=False
                )
            print(f"{mode} exit={result.returncode}", file=summary, flush=True)
            print(log.read_text(encoding="utf-8", errors="replace"), end="", flush=True)
            failed |= result.returncode != 0
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
