# Empty-Queue RSS Audit (`T9.2.1.1`)

- **Date**: 2026-12-30
- **Process**: idle `purr daemon --config=... --run-dir=... --name=bench1` (`Threads: 6`, single-node cluster, 0 jobs, release binary `/cache/cargo/target/release/purr` at 16,334,104 bytes stripped).

## `/proc/<pid>/status` and `smaps_rollup`

| Metric | Value | Notes |
| --- | ---: | --- |
| `VmRSS` | 12,108 kB | Total resident (includes libc/libm/ld shared file pages) |
| `Pss` | **9,395 kB** | Matches benchmark `footprint_empty` (9.3–9.7 MB) |
| `RssAnon` (`Pss_Anon`) | **1,384 kB** | All anonymous heap, stacks, and thread buffers across 6 threads |
| `RssFile` | 10,724 kB | File-backed executable and shared library pages |
| `Pss_File` | **8,011 kB** | Dominated by `purr` itself (7,364 kB `r-xp` + 620 kB `r--p`) |
| `VmExe` | 14,468 kB | `.text` mapped size of `purr` |
| `VmStk` | 132 kB | Main thread stack |
| `Threads` | 6 | Combined controller + node daemon |

## Top `purr` File-Backed Mappings

| Mapping | RSS (kB) | PSS (kB) | Anon (kB) |
| --- | ---: | ---: | ---: |
| `r-xp /cache/cargo/target/release/purr` | **7,364** | **7,364** | 0 |
| `r--p /cache/cargo/target/release/purr` | **620** | **620** | 0 |
| `r--p /cache/cargo/target/release/purr` | **116** | **116** | 116 |
| `rw-p [anon]` (largest) | 720 | 720 | 720 |
| `rw-p [heap]` | 120 | 120 | 120 |

## Root Cause

**Purr's empty-queue RSS gap vs Slurm 25.11.2 (9.3–9.7 MB vs 7.5–7.9 MB) is overwhelmingly `.text` footprint, not idle heap allocations.**

- Actual anonymous runtime memory across 6 threads is only **1.38 MB** (largest single `[anon]` mapping is 720 kB, heap is 120 kB).
- Faulted pages of the `purr` binary account for **8.10 MB** of RSS/PSS (**86%** of PSS!).
- Therefore, reducing the `16.33 MB` stripped binary below `10 MB` (`T9.2.2`) is the primary lever for both `footprint_empty` `< 5.0 MB` (`T9.2.1`) and faster `srun true` / `burst` cold page faults (`T9.3`).
- Secondary lever (`T9.2.1.2`): inspect the 720 kB `[anon]` mapping and `6` idle threads in `purr daemon` (and measure `purr ctld` standalone vs combined `daemon` to match Slurm's 3-process measurement).
