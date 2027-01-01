"""Render the controller comparison from the paired report, once per theme."""

import argparse
import csv
import math
from html import escape
from pathlib import Path

__all__ = ["main"]

_NAMES = {
    "Easy": "One reservation", "Oracle": "Oracle · diagnostic", "Short": "Short request + age",
    "Gp": "GP only", "Linear": "GP + linear KF", "Ekf": "GP + EKF",
    "Iekf": "GP + IEKF", "Ieks": "GP + IEKS", "Intrinsic": "IEKS · adjusted labels",
    "Sde": "IEKS + forecast", "Pid": "IEKS + PID", "Mpc": "IEKS + MPC",
    "Full": "Full · IEKS", "FullEkf": "Full · EKF", "FullIekf": "Full · IEKF",
    "Guarded": "Guarded", "Full100": "Full · depth 100", "Guarded100": "Guarded · depth 100",
}


def _draw(table: dict, dark: bool) -> str:
    ink, muted, grid, alt, bg, accent = (
        ("#e6edf3", "#a6b3bf", "#45505d", "#161e28", "#0d1117", "#ff9656")
        if dark else ("#1f2328", "#566472", "#d3dae1", "#f6f8fa", "#ffffff", "#be470b")
    )
    svg = [
        '<svg xmlns="http://www.w3.org/2000/svg" width="960" height="671" viewBox="0 0 960 671" '
        'role="img" aria-labelledby="title desc" font-family="system-ui, sans-serif">',
        '<title id="title">Controller changes in wait time at 85% offered load</title>',
        '<desc id="desc">Differences from native Purr. Negative times mean shorter waits. '
        'Intervals are paired across independent workload seeds. A lower average can hide '
        'longer waits for jobs that need nine or more slots.</desc>',
        f'<rect width="960" height="671" fill="{bg}" rx="12"/>',
    ]

    def text(x, y, value, size=13, color=ink, align="start", weight=400):
        svg.append(f'<text x="{x}" y="{y}" font-size="{size}" fill="{color}" font-weight="{weight}" '
                   f'text-anchor="{align}">{escape(value)}</text>')

    def line(x1, y1, x2, y2, color=grid, width=1):
        svg.append(f'<line x1="{x1:.2f}" y1="{y1}" x2="{x2:.2f}" y2="{y2}" '
                   f'stroke="{color}" stroke-width="{width}"/>')

    def number(x):
        return f"{x:+.1f}".replace("-", "−")

    mean = "mean_wait_s"
    reference = float(table["Easy", mean]["baseline_mean"])
    text(18, 32, "Queue wait at 85% offered load", 21, weight=650)
    text(18, 56, f"Seconds relative to Purr   ·   Baseline mean {reference:.1f} s   ·   "
         "19 paired seeds   ·   256 jobs on 32 slots per seed", 14, muted)
    text(18, 89, "Policy", 14, weight=600)
    text(410, 89, "Mean change and 95% interval", 14, align="middle", weight=600)
    for x, label in [(661, "Mean"), (783, "All jobs p95"), (940, "Wide jobs p95")]:
        text(x, 89, label, 14, align="end", weight=600)
    rows = [table[key, mean] for key in _NAMES]
    bound = max(abs(float(row[k])) for row in rows for k in ("ci95_low", "ci95_high"))
    step = max(10, math.ceil(bound / 60) * 20)
    for i in range(18):
        if i % 2 == 0:
            svg.append(f'<rect x="12" y="{122 + 28*i}" width="936" height="28" fill="{alt}"/>')
    for n in range(-3, 4):
        x = 410 + 56 * n
        line(x, 120, x, 626, muted if n == 0 else grid, 1.6 if n == 0 else 1)
        text(x, 111, f"{n*step:d}".replace("-", "−"), 12, muted, "middle")
    for i, (key, name) in enumerate(_NAMES.items()):
        y = 136 + i * 28
        row = table[key, mean]
        left, middle, right = (410 + 56 * float(row[k]) / step for k in ("ci95_low", "delta", "ci95_high"))
        text(19, y + 5, name, 13, weight=500)
        line(left, y, right, y, muted, 1.8)
        for x in (left, right):
            line(x, y-4, x, y+4, muted, 1.5)
        svg.append(f'<circle cx="{middle:.2f}" cy="{y}" r="4.5" fill="{accent}" stroke="{bg}"/>')
        for x, metric in [(661, mean), (783, "p95_s"), (940, "wide_p95_s")]:
            text(x, y+5, number(float(table[key, metric]["delta"])), 14, ink, "end", 550)
    line(12, 628, 947, 628)
    text(18, 653, "Negative values favor the policy. Wide jobs use at least nine slots. "
         "Intervals are pointwise bootstrap estimates.", 13, muted)
    return "\n".join([*svg, "</svg>", ""])


def main() -> None:
    """Use a complete paired run and write the dark and light SVGs."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paired", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    table = {}
    with args.paired.open(encoding="utf-8", newline="") as f:
        for row in csv.DictReader(f):
            if row["case"] != "mixed" or row["baseline"] != "Purr":
                continue
            if row["metric"] not in {"mean_wait_s", "p95_s", "wide_p95_s"}:
                continue
            key = row["policy"], row["metric"]
            if row["n"] != "19" or key in table or key[0] not in _NAMES:
                raise ValueError(f"unexpected or incomplete row {key}")
            table[key] = row
    if len(table) != len(_NAMES) * 3:
        raise ValueError("missing comparison")
    args.output.mkdir(parents=True, exist_ok=True)
    for theme in ("light", "dark"):
        path = args.output / f"controllers-{theme}.svg"
        path.write_text(_draw(table, theme == "dark"), encoding="utf-8")


if __name__ == "__main__":
    main()
