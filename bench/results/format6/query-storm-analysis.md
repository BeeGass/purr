# Format-6 `query_storm` Tail-Latency Analysis (`T2.2.2` / `T2.2.3`)

Source: release build of `purr-ctld`'s `tests/query_storm.rs` run in Slurm job `84980`
(`--cpus 16 --mem 24G`), 8 concurrent readers, 50,000 brief array queries (64 tasks per reply),
64 admission probes per condition (`idle` and `concurrent`).

## Observed Results

| `trace` | Unrelated tasks | 50k query ms | Direct cache hits / misses | Concurrent p50 / p95 / p99 / max (µs) | Scheduler pass p50 / max (µs) |
|---|---:|---:|---:|---:|---:|
| `false` | 5,000 | 859 | 49,213 / 787 | 1,226 / 1,364 / 1,393 / 1,406 | n/a |
| `false` | 0 | 865 | 49,124 / 876 | 1,403 / 2,021 / 2,108 / 2,304 | n/a |
| `true` | 5,000 | 856 | 49,256 / 744 | 1,214 / 1,333 / 1,392 / 3,125 | 3 / 5 |
| `true` | 0 | 855 | 49,133 / 867 | 1,318 / 1,994 / 2,457 / 3,687 | 3 / 5 |

## Comparison to Earlier Development Runs

Earlier development runs documented in [`docs/performance.md`](../../../docs/performance.md) saw
2.84–3.74 s for 50,000 queries and 35.6–358.7 ms loaded dispatch maxima. On the current Format-6
tree (with shared `OutFrame::Shared` reuse, coalesced `WakeGate`/misses, and the array
trace-amplification fix), all four conditions completed in **855–865 ms** (98.3–98.5% direct cache
hit rate) with loaded dispatch maxima of **1.406–3.687 ms** (no 35–359 ms spikes observed) and
selecting scheduler passes of **3 µs median / 5 µs max**.

## Caveats

- Single sequential run (64 probes per condition) on a shared host inside a Slurm cgroup lease;
  idle p50 (`1,999–2,183 µs`, max `5,995–8,786 µs`) exceeded concurrent p50 due to cold-start /
  CPU-frequency and `fdatasync` variance (`store_sync_us` 129–170 ms across 66–129 batches).
- A statistically powered pinned alternating multi-round tail bound across hardware classes remains
  future work rather than proved by one 64-probe run.
