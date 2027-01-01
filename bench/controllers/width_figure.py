"""Draw the two burst tails on the same scale from the frozen follow-up."""

import argparse
import csv
import math
import statistics
from pathlib import Path

__all__ = ["main"]

_NAMES = {
    "Purr": "Purr · depth 100", "Easy": "One reservation",
    "WidthTiered": "Width tiering only", "GpSde": "GP + forecast",
    "GuardedEkf": "Guarded EKF", "GuardedIekf": "Guarded IEKF",
}


def _draw(rows: dict, dark: bool) -> str:
    ink, note, grid, bg, bar = (
        ("#ebf0f5", "#afbcc9", "#34414d", "#0d1117", "#79baff")
        if dark else ("#1f2328", "#526273", "#dbe2ea", "#ffffff", "#226bb7")
    )
    orange = "#ff9959" if dark else "#bd490b"
    svg = [
        '<svg xmlns="http://www.w3.org/2000/svg" width="950" height="378" viewBox="0 0 950 378" '
        'role="img" aria-labelledby="t d" font-family="system-ui, sans-serif">',
        '<title id="t">Wide-job protection during bursts</title>',
        '<desc id="d">Mean of 50 per-seed 95th percentile wait times. The four '
        'tiered policies reduce the wide-job tail while increasing the overall tail.</desc>',
        f'<rect width="950" height="378" rx="12" fill="{bg}"/>',
    ]

    def label(x, y, msg, size=14, color=ink, anchor="start", weight=400):
        svg.append(f'<text x="{x}" y="{y}" font-size="{size}" font-weight="{weight}" '
                   f'text-anchor="{anchor}" fill="{color}">{msg}</text>')

    label(18, 31, "Who waits during a burst?", 21, weight=650)
    label(18, 54, "Mean p95 wait in seconds   ·   50 paired seeds   ·   256 jobs on 32 slots per seed", 14, note)
    label(18, 90, "Policy", 14, weight=600)
    for panel, (field, title) in enumerate((("wide_p95_s", "Wide jobs · 9+ slots"), ("p95_s", "All jobs"))):
        left = 208 + 377 * panel
        label(left, 90, title, 15, weight=600)
        for value in (0, 2000, 4000, 6000):
            x = left + value * 0.04
            label(x, 113, f"{value:,}", 12, note, "middle")
            svg.append(f'<path d="M{x} 119V332" stroke="{grid}"/>')
        for i, (key, name) in enumerate(_NAMES.items()):
            y = 128 + i * 36
            if not panel:
                label(18, y+14, name)
            avg = statistics.fmean(float(rows[key, seed][field]) for seed in range(1001, 1051))
            if not 0 <= avg <= 7000:
                raise ValueError("unexpected range for archived plot")
            width = avg * 0.04
            svg.append(f'<rect x="{left}" y="{y}" width="{width:.2f}" height="17" '
                       f'rx="2" fill="{orange if i < 2 else bar}"/>')
            label(left + 339, y+14, f"{avg:,.0f}", 14, ink, "end", 550)
    label(18, 360, "Both panels start at zero. Shorter bars mean less waiting. The all-job percentile includes wide jobs.", 13, note)
    return "\n".join([*svg, "</svg>", ""])


def main() -> None:
    """Read all 300 burst observations and write both SVG themes."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", type=Path)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    rows = {}
    with args.input.open(encoding="utf-8", newline="") as source:
        for row in csv.DictReader(source, strict=True):
            if row["case"] != "burst":
                continue
            key = row["policy"], int(row["seed"])
            if key in rows or key[0] not in _NAMES or key[1] not in range(1001, 1051):
                raise ValueError("invalid burst inventory")
            for field in ("p95_s", "wide_p95_s"):
                if not math.isfinite(float(row[field])) or float(row[field]) < 0:
                    raise ValueError("invalid latency")
            rows[key] = row
    if len(rows) != 300:
        raise ValueError("incomplete follow-up")
    args.directory.mkdir(parents=True, exist_ok=True)
    for theme in ("dark", "light"):
        path = args.directory / f"wide-jobs-{theme}.svg"
        path.write_text(_draw(rows, theme == "dark"), encoding="utf-8")


if __name__ == "__main__":
    main()
