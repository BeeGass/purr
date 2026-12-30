# Format-6 Idle-Host Baseline Profile (`T9.1`)

- **Date**: 2026-12-30
- **Source TSVs**: [idle-baseline.tsv](idle-baseline.tsv), [binary-bloat.tsv](binary-bloat.tsv)
- **Prior Batch-3 reference (loadavg 8.8–18.3)**: [footprint.tsv](footprint.tsv), [srun_true.tsv](srun_true.tsv), [burst.tsv](burst.tsv)
- **Host state before idle run**: `loadavg 3.92 4.08 4.90`, `Mem: 63838 MiB total / 18289 MiB available`, `Swap: 25455 / 32767 MiB used` (still under moderate host swap pressure; `purr` vs Slurm 25.11.2 compared back-to-back on the same host).

## Idle-Host Head-to-Head (`purr` Format-6 vs Slurm 25.11.2)

| Scenario | Metric | Purr (Format-6, idle run) | Slurm 25.11.2 default | Slurm 25.11.2 tuned | Target (`T9.2` / `T9.3`) |
| --- | --- | --- | --- | --- | --- |
| `footprint` | Empty queue RSS (MB) | **9.7** (r1, r2) | 7.7–7.9 | 7.9 | `< 5.0` MB (`T9.2.1`) |
| `footprint` | Empty wakeups/s | **0.1** | 158.9–236.0 | 124.6–131.3 | keep `<= 1.0`/s |
| `footprint` | 10,000-job queue RSS (MB) | **34.1–34.2** | 83.6–84.1 | 84.2–84.4 | keep `< 40` MB |
| `footprint` | 10,000-job wakeups/s | **0.1** | 129.6–173.7 | 164.2–235.8 | keep `<= 1.0`/s |
| `srun_true` | `squeue` empty p50 (ms) | **0.50–0.58** (p90 `0.71–0.86`) | 1.12–1.17 | 1.27–1.31 | keep `< 1.0` ms |
| `srun_true` | `srun true` p50 (ms) | **4.85–5.24** (p90 `6.05–6.69`) | 15.59–15.86 | 26.78–26.79 | `< 2.5` ms (`T9.3.1`) |
| `burst` | 1,000 separate jobs (s / jobs/s) | **1.981–2.035 s** (491.4–504.7/s) | — | 2.590–3.489 s (286.7–386.0/s) | `< 0.6` s (`T9.3.2`) |
| `burst` | 1,000 array jobs (s / jobs/s) | **1.989–2.111 s** (473.6–502.9/s) | — | 2.559–3.383 s (295.6–390.8/s) | `< 0.6` s (`T9.3.2`) |

## Release Binary Section Breakdown (`purr`, already stripped)

From [binary-bloat.tsv](binary-bloat.tsv) (`unstripped_bytes = 16,334,112`, `stripped_bytes = 16,334,104`, `nm: no symbols`):

| Section | Bytes | Share of 16.33 MB |
| --- | ---: | ---: |
| `.text` | 14,813,334 | 90.7% |
| `.eh_frame` + `.eh_frame_hdr` | 785,784 | 4.8% |
| `.rodata` | 462,208 | 2.8% |
| `.rela.dyn` | 129,024 | 0.8% |
| `.data.rel.ro` | 110,536 | 0.7% |
| `.gcc_except_table` | 15,960 | 0.1% |
| Everything else | ~16,323 | 0.1% |

## Key Conclusions

1. **Empty-queue RSS (9.7 MB vs Slurm 7.7–7.9 MB) is NOT host noise.** It reproduces across Batch 3 (9.3–9.6 MB) and the quieter Batch 11 run (9.7 MB). Next step: capture `/proc/$PID/smaps_rollup` and `VmRSS`/`RssAnon`/`RssFile` on a live `purr ctld` process to separate mapped `.text` file pages from anonymous heap allocations (`T9.2.1.1`).
2. **Release binary size (16.33 MB) is 90.7% real `.text` machine code (14.81 MB), not debug symbols.** `Cargo.toml` already configures `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, and `strip = "symbols"`. Next step: build with `--profile bench` (inherits `release`, `strip = "none"`, `debug = "line-tables-only"`) and sort `nm --print-size --size-sort` to attribute the 14.81 MB `.text` (`T9.2.2.1`).
3. **`srun_true` (4.85–5.24 ms vs `0.1.0`'s 1.88–1.99 ms) and `burst` (1.98–2.11 s vs `0.1.0`'s 0.32–0.42 s) remain real regressions versus `0.1.0`** despite still outperforming Slurm 25.11.2 by 3x–5x (`srun_true`) and 1.3x–1.75x (`burst` tuned).
