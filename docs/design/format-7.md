# Format-7 Store and Protocol Evolution Specification

- **Status**: Draft specification (`T10.1`)
- **Predecessor**: Format-6 (`VERSION = 6`, `PROTOCOL = 6`)
- **Compatibility rule**: Append-only `postcard` encoding. Format-1 through Format-6 stores remain readable verbatim via `purr_core::format::read_as`. An older store is never overwritten in place with Format-7 frames without an upgrade snapshot.

## New Fields (all gated by `format::since_7` / `format::before_7`)

Every new field sits at the **end** of its existing struct (or as a new enum variant at the **end** of its enum) and defaults to a zero-overhead Format-6-equivalent value when decoding versions `< 7`.

1. **HA Epoch Fencing (`T5.1.2`, `T5.1.3`)**
   - `State` / WAL header envelope (optional HA mode only; single-node WAL unchanged):
     - `epoch: u64` (default `0` in single-node mode; monotonically incremented on every election starting at `1` when HA is enabled).
     - `term_index: u64` (sequence index within `epoch`).
   - Node controller registration / durable node state:
     - `observed_epoch: u64` (default `0`; `purr-node` refuses `Launch`/`End`/`Signal`/`Freeze`/`Limit` from any strictly lower epoch).
   - New `Event` variant appended at end:
     - `Event::EpochFence { epoch: u64, at: Time }`.

2. **Configurable Shepherd Grace Floor (`T5.4.1`)**
   - `Params` and `NodeParams` (end of struct, `since_7`):
     - `shepherd_grace_floor: Option<Span>` (default `None` → retains the historical `5s` floor in `crates/node/src/shepherd.rs`).
     - When `Some(floor)` is configured (e.g. `ShepherdGraceFloor=250ms` in `purr.conf`), `shepherd::end::grace()` uses `span(kill_wait).max(span(floor))` without bypassing SIGTERM → wait → SIGKILL group cleanup.
   - `purr-node` validates `floor <= 60s` and refuses malformed durations at config load time.

3. **Timezone-Aware `scrontab` (`T6.3.2`)**
   - `CrontabEntry` (end of struct, `since_7`):
     - `tz: Option<String>` (default `None` → pure UTC semantics identical to Format-6).
     - When `Some(zone)` (parsed from `CRON_TZ=<zone>`), DST spring-forward skipped wall times never fabricate duplicate launches, and fall-back repeated wall times fire at most once per logical occurrence using the stored watermark.

4. **Dynamic Nodes Lifecycle (`T6.2.1`)**
   - `NodeState` / `State` (end of struct, `since_7`):
     - `dynamic_nodes: Vec<DynamicNodeRecord>` (default empty; preserves static `slurm.conf` nodes untouched).
     - Supports `Join`, `Drain`, and safe `Evict` (refused while active runs remain) across controller restarts.

## Upgrade and Downgrade Rules

1. **Before bumping `VERSION` to `7` (`T10.2`):** Capture an authentic Format-6 store fixture under `crates/store/tests/store/fixture-v6/` using the unmodified `VERSION = 6` writer.
2. **Bump (`T10.3`):** Set `purr_core::format::VERSION = 7`, add `since_7` / `before_7` helpers in `crates/core/src/format.rs`, and verify `fixture-v1` through `fixture-v6` all recover cleanly.
3. **Wire compatibility:** Existing `v1`–`v6` local clients omit Format-7 fields via `before_7` and receive explicit version errors for new Format-7-only RPCs.
4. **Downgrade safety:** Downgrading from Format-7 back to Format-6 is **not** automatic; sites must drain/back up prior to upgrade.
