# Verification policy for opt-in P0-A fixtures

Ordinary plans use v2. To exercise the fixture compiler in a disposable project, put the following files under this directory. The runner reads all paths relative to the project root. The reference text must contain exactly one line equal to the anchor. The example oracle is the literal text `shape-error` followed by LF.

## policy.toml

```toml
version = 1
required_archetypes = ["behavior"]
[requirements.shape]
path = "requirement.md"
anchor = "# Shape"
claims = ["reject"]
oracles = ["reference"]
assurance = ["executed"]
[projections."shape.validation"]
kind = "validation"
interface = "shape-v1"
observer = "runner"
[oracles.reference]
path = "oracle.txt"
sha256 = "efe557ef7b2c946940816111431ad4ca77940248b7d37817c8a90c412ef6077e"
[implies]
accounted = ["executed"]
```

## archetypes/behavior.toml

```toml
version = 1
[[claims]]
id = "reject"
requirement = "shape"
subject = "tensor::matmul"
evaluator = "TestAccounting"
version = 1
observations = ["shape"]
predicate = "case_passed"
cells = ["portable"]
assurance = ["accounted"]
exports = ["shape.validation"]
controls = ["wrong_dimensions"]
```

Use `extends = ["behavior"]` at the file root of another version 1 archetype to include those claims. A repeated claim ID must agree in full. Policy rules combine by conjunction. In this fixture vocabulary each obligation is a requirement ID, and each task declares the same IDs as its authority sources. Coverage must include every requirement in the selected policy.

Each export must name a policy projection. Settlement pins its kind, interface and observer. Evidence must agree with those fields, the claim, and the subject digest in its witness. Matching an observer name checks record consistency only. A fixture record cannot establish runtime behavior or replace a production receipt.

### P0-C policy extensions

The unified `v3` feature (including `p0c`) reads `[issuers.NAME]` for assurance limits, `[providers.NAME]` for a pinned independent observer and `[studies.FAMILY]` for a physical owner, baseline pin, paired protocol and allocation. Put only public policy here. The keyring constrains each grant by status, role, host and assurance. By default it is the machine's own trust file, created on first use outside this tree; nobody creates keys. Keep authoritative journals outside this tree too. Keep an authenticated family genesis independently of the project. An ordinary runner cannot establish protected properties. The policy compiler rejects unallocated studies and unsupported metrics.

Task records retain the v3 intent schema. A changed archetype requires a migration preview and a matching apply request. Canonical project extensions are preserved. The migration records the old and new contracts and the exact policy difference, retains original receipts and issues causal successors only for sufficient observations.

### Runner extensions

The `v3-runner` feature reads a `[cargo]` table. `registry = "locked"` admits crates.io packages whose `.crate` bytes match the `Cargo.lock` checksum, and `registry_build_code = true` additionally admits their build scripts and procedural macros. Git dependencies are refused. `siblings = ["rax"]` lets Cargo path dependencies enter `../rax`, which is captured beside the frozen project and pinned file by file. `rustfmt_sha256` pins the rustfmt binary for `formatted` claims.

`forms = ["repeats"]` with `[repeats]`, `one_in = 10` and `budget_s = 600` (the defaults) repeats one earlier accepted cell at random after an accepted verify, when its recorded duration fits the budget. The table is sealed into every contract; plans without it keep their digests and draw nothing.

The same feature adds `StructuralCheck` claims with predicate `clean` (Cargo build, check or clippy records, assurance `compiler_observed`) or `formatted` (pinned `cargo fmt --check`, assurance `format_observed`). Neither implies test accounting. A task may seal `"steps": [{"id": ..., "cmd": ...}]` with `verify_cmd` set to `steps`; every claim then names its `step`. Case IDs of the form `BINARY_ID#TEST` select tests across several Cargo targets. See `docs/port-runner.md` in the dot-agent repository.

### Scheduler request

An optional `[lease]` table sets what `verify`, `explore`, `finish` and `archive` request from `lease run` on a machine that has `$HOME/.local/bin/lease`. Outside a Slurm job the command reruns itself through it before taking any lock. A task or cell can override any value.

```toml
[lease]
cpus = 4
mem = "8G"
time = "1h"
[lease.tasks.T3]
mem = "16G"
[lease.cells."T3@gpu"]
shards = 24
```

`cpus` is 1 to 32, `mem` at most 48G, `time` at most 3d, `shards` 1 to 96. The table is part of the sealed policy, so a change needs `agent rescope`. With the `revision-pins` form it keeps every acceptance. Without `lease` on the machine the command runs directly.

## Recommended strict lint and Formal-TDD posture

- **Rust:** enable `-D warnings`, `clippy::todo`, `clippy::unimplemented`, `clippy::dbg_macro`, `dead_code`, `unused_imports`, and `clippy::unwrap_used` / `clippy::expect_used` / `clippy::panic` in non-test library code. Avoid blanket `#[allow(warnings)]`, `#[allow(dead_code)]`, or `#[ignore]` without a structured `trace:allow(...)` or `diagnostic_waivers` record naming `owner_leaf_id`, `reason`, and `expires`. Declare `license-file` (or `license.workspace = true`) on **every** workspace member `Cargo.toml`, keeping first-party proprietary licenses distinct from third-party dependency SPDX allowlists.
- **Lean 4:** keep `lean-toolchain` and `lakefile.{lean,toml}` in-place (never `mktemp`-only), set `autoImplicit = false` (and recommend `-DwarningAsError=true`), use `.submodules` / `.andSubmodules` instead of `.one` when submodules exist, and emit one explicit per-theorem `'name' depends on axioms: [...]` line restricted to `{propext, Classical.choice, Quot.sound}` (reject coarse aggregate summaries like `[propext, ...] / none` or `remaining_*`).
- **Stage-1 before Stage-2 (Formal-TDD):** formal protocol claims (seqlock, lock-free, consensus, state machines, `Formal-TDD`) require real live-code Stage-1 tooling (`.tla` + TLC, `stateright`, `loom` in `Cargo.toml`, `kani`, `tla-ts`, `ctgrind`/`dudect`, or `ProtocolTraceGraphV1`) rather than `proptest`-only or hand-rolled local toy models. Scheduled later-phase gaps must carry an owned, expiring `WARNING` waiver.
