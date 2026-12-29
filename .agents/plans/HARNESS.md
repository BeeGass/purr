# Execution harness

A task is one capability that becomes usable: the outcome, the obligations that must hold with it, and the evidence that is enough to stop. Tasks nest freely. `T1.1.1` sits under `T1.1`, which sits under `T1`. `agent next` walks children before parents. Accepting a child does not accept its parent. A sibling that shares the current `parallel` token may run with this leaf. Any other sibling stays closed until that parent gate passes.

Read this file when opening, continuing, or closing a plan. Field shapes are in `schema.json`.

## What closes

A change is accepted only when `plan-verify` has minted a receipt whose role is `acceptance`, and `plan-validate --close` still accepts that receipt.

`obligations` are part of that outcome. A change cannot close while one of them is unnamed or parked on a later task. `leaves_open` is only for later corpus atoms that are outside this outcome.

`assumed_done` is an assumption, not a receipt.

## Activation

Before the first production edit on a plan, reconcile the specification with the tree:

```bash
.agents/scripts/plan-activate .agents/plans/activation.json
```

The file records what is already true, what is partial, what is missing, which assumptions are unproven, where an early mistake would cause rework, and which change ids are ready. `unknown` is a valid entry. Do not redesign the specification in this step.

Hard prerequisites go in `depends_on`. Preferred order goes in `preferred_after` and does not block. Tasks that share a `parallel` token may run together, and `depends_on` still orders that set. Their `may_change` and `files` paths must not overlap. Spell out the next change fully. Leave later changes coarse until the tree teaches you more.

An exploration is allowed when the expensive uncertainty should be resolved before a large build. `plan-verify --explore ID "finding"` records the finding and does not accept the change. A discarded prototype can be a successful exploration.

## Session loop

```text
agent next → implement inside the boundaries → agent guide, while editing →
agent verify → accept, or record a specific blocker → leave the brief usable
```

`.agents/scripts/agent next` prints the brief: the activation, the outcome, the authority, the obligations, what stays open, the acceptance command, and failed hypotheses. Those notes are claims. If the tree has moved, the stale warning says so.

`guide_cmd` is the cheap check for the current edit. It does not mint a receipt. `verify_cmd` is the acceptance command. The closure command is the meta `verify_cmd`, run because the plan is finished, not after every edit.

The task from `agent next` is the whole assignment. Change only paths in its `boundaries.may_change`. Those paths include the production file that owns the behavior and the test file the command names. `verify_cmd` fails when that behavior is absent. It does not depend on a frozen hash, a review pin, or another task's checker. If it fails for a reason outside the boundary, stop and report the first failure line. Do not edit the ledger, retarget a hash, or switch tasks to make it pass. Do not pipe a live test command into `grep -q`. Wait for the process, then match its saved output.

An in-progress parent does not occupy the path. Only an in-progress leaf does. A leaf on another path still blocks.

`meta.foundation_gate` holds later work while that task is unverified. The walk includes the gate, its descendants, and the prerequisites those tasks name, and it repeats until the set stops growing. An unknown gate selects nothing. A task with `host_scope.satisfies_local_gate` stays unverified. Working validation and Stop treat that child as locally satisfied. Closure still requires an acceptance.

`plan-snapshot` writes `.agents/plans/preexisting-baseline.json` and does not list that file as preexisting. Reads of the file stay available. Writes go through snapshot. A directory symlink is recorded by its destination. A receipt hashes file bytes, including through a symlink to a file.

## Machine-specific work

Run `agent machine` to see the host and its capability tags. A task may contain `"machine":{"hosts":["Manifold"],"requires":["gpu:nvidia"]}`. Any listed host and all required tags must match. Either list can be omitted. Each node selects its own machine. Leave portable work unassigned. Use separate task IDs for runs required on multiple hosts.

The default profile uses the host, OS, architecture, selected CPU features and visible devices. Configure `TRACE_MACHINE` for a host alias and `TRACE_CAPABILITIES` for comma-separated extra tags, e.g. `pool:lab,-gpu:multi`. A leading minus removes a detected tag. Keep the environment consistent across CLI and hooks. The verification command still checks actual hardware.

For pending, unsealed tasks in a draft, use these commands from the project root.

```bash
.agents/scripts/agent machine
.agents/scripts/agent assign T1 --host Manifold --require gpu:nvidia
.agents/scripts/agent assign T2 --local-after T1
.agents/scripts/agent status
```

Repeat a flag to add more values. Host or capability flags replace the entire selector. Ordering flags replace the local ordering list. `--clear` removes both. After settlement, an authorized rescope is required first. The ledger and receipts must be shared or transferred together. A machine assignment does not synchronize copies.

Use `depends_on` for required results. Use `local_after` for ordering that applies only when the named predecessor matches this machine. An unfinished task elsewhere cannot occupy this machine's in-progress path. The runner records `in_progress_on` on attempts in a machine-aware plan. Use authorized `plan-drift --retry` to release an interrupted claim. No assignment, local ordering exception, or missing device counts as acceptance.

## Stopping

Stop expanding verification when the outcome, the obligations, and the affected integration contracts have evidence, and the mandatory gates named by the change have passed. More work has to name a remaining uncertainty.

Do not add cases, sweeps, or a workspace suite the acceptance line does not name. Do not re-check an invariant at a layer that does not own it. The subsystem guide names the owner. `unknown` there means you have not found the owner yet.

Escalate, and stop, when the next step would change specified semantics, break compatibility, add a significant dependency, or drop a required capability:

```bash
.agents/scripts/plan-drift --at T1.2 \
  --reason "What the specification would have to give up" \
  --resolution "Ask before continuing" \
  --escalate
```

Ordinary compiler errors and dead hypotheses stay in the session. Record the hypothesis on the next `plan-verify` so the following session does not repeat it. There is no attempt cap.

## Stale claims

A receipt hashes the files it listed. A later edit makes that claim stale. While you are still editing, `plan-validate` warns and lets you continue. `plan-validate --close` and `plan-archive` refuse a stale claim. Do not rely on it, and do not treat the warning as an order to stop the current edit.

`invalidates` names another accepted change whose outcome must be re-established before closure when the consequence is not a shared file. Re-run the existing narrow command.

## Boundaries

`boundaries.may_change`, `preserve`, and `outside` are the rigid edges. Helper layout, local refactoring, and how many times you run the guide command are not. `files` is the list the receipt will hash. Adding a path you actually changed does not require a rescope. Changing `outcome`, `obligations`, `acceptance`, `verify_cmd`, `source`, or `depends_on` does.

## Drift and archive

`--rescope` returns those changes to pending, clears their evidence, and resets their `spec_sha256` (or `meta_sha256`) to `null` until the next verify seals the new contract. `--retry` clears a block without changing the contract. `--skip` needs the drift this command writes. `skipped` does not satisfy `depends_on`.

`plan-archive` runs closure validation. A drift with `"ephemeral": false` waits until the lesson is in `invariants.md`, a subsystem guide, or an ADR, and you pass `--promoted`.

## The guard

`plan-guard` is the hook. It is not a second task list. Grok reads `.grok/hooks/plan-guard.json`. Codex reads `.codex/hooks.json`. Antigravity reads `.agents/hooks.json`. Muse reads `.muse/hooks.json`. Each file calls `.agents/scripts/plan-guard`. The command walks up from the directory the runtime starts it in to the nearest `.agents/scripts/plan-guard`, so it needs no git, and a nested tree's own guard wins over an outer one. Where no guard is found, it exits 0 with no reply. The folder has to be trusted before a project hook runs, and a hook that fails to start does not block the tool.

A write tool may touch the current node's `boundaries.may_change` and `files`, the same lists on its descendants, and `.agents/plans/` and `.agents/evidence/`. Another path is refused. The refusal names the current task. A shell command is checked too. A script is refused when a write in that script targets `.agents/plans/active.jsonl`, including through a variable assigned to that path. A script that only reads the ledger and writes a different file is allowed. `chmod` or `chattr` on the ledger is refused. `plan-drift` and `plan-verify` remain the writers. `agent files TASK FILE` appends an existing regular file inside that task's `may_change` to `files`. It does not change the acceptance contract or the edit boundary. While no task is ready, `agent status`, `plan-status`, `git status`, `git diff`, `git log`, `git show`, and `engine.py ready` or `graph` stay available. Other tools stay denied. Antigravity is told the current task before each model call. The other three are told on the write itself.

`Stop` continues only when a task is `verified` without a receipt, a verified node still has an open descendant, `in_progress` leaves are neither one ancestor path nor one `parallel` set, or a dirty path is outside the ready task's `may_change`, `files`, `.agents/plans/`, and evidence root and its bytes do not match an earlier verified receipt. It does not run `verify_cmd`. A second stop in the same turn is allowed, so a question can get out.

## Commands

| Command | Result |
| --- | --- |
| `.agents/scripts/agent slice <dir>` | Frontier. Draft the tree, review it, then settle |
| `.agents/scripts/agent settle` | Seal contracts and `evidence_root` without running verify |
| `.agents/scripts/agent next` | Session brief |
| `.agents/scripts/agent verify <id>` | Acceptance receipt, or a failure line |
| `.agents/scripts/agent finish` | Closure check, without archiving |
| `.agents/scripts/plan-activate <file>` | Append what the tree currently supports |
| `.agents/scripts/plan-validate` | Working check; stale claims warn |
| `.agents/scripts/plan-validate --close` | Stale claims fail and `meta.verify_cmd` runs |
| `.agents/scripts/plan-status` | The tree: acceptance, `verify_cmd`, `depends_on`, `preferred_after`, `parallel` |
| `.agents/scripts/plan-guard` | Hook: write scope, and a broken ledger at stop |
| `.agents/scripts/doctor` | Budgets and paths |

Ledger reads, validation, hooks, and writes require `.agents/scripts/trace` or a compatible runner selected by `TRACE_BIN`. The binary is gitignored. After cloning, run `bin/init-agents --update-harness /path/to/project` from the standard checkout if the runner is missing or incompatible. The current default `capabilities` response is `trace-ledger-v3` (with legacy `trace-ledger-v2` compatibility for unmigrated v2 ledgers; convert explicitly via `bin/port-project`).

Structural validation checks the contract without reading receipts. Working validation warns about stale claims. Closure runs the meta command once, then checks the ledger and evidence again. A changed ledger, changed receipt, or changed input can still prevent closure after a successful command.

`plan-status` is the review. Print that output. A retelling is not the list.

Do not hand-edit `status` to `verified`. A receipt records that the runner executed a command. It does not, by itself, prove the outcome was the one the specification required. A skipped hardware path is not a pass.

`cargo test -p PKG --test NAME` exits 0 when that file exists and its `#[test]` functions have empty bodies, and `cargo test --no-run` does not execute tests. Neither establishes the leaf. `plan-verify` refuses a receipt when it can see an empty `#[test]` body, when `acceptance` names a cargo target that no executing `cargo test` runs, or when every `cargo test` invocation uses `--no-run`. Compiling a target and executing a different one does not run the first target. Paths listed in `.agents/disposable-outputs.txt` are disposable build outputs. Any other declared input stays immutable, including a gitignored file. Hook manifests are not write permission. Stop ignores a hook file only when its bytes still match HEAD. A module the checker cannot resolve is not, by itself, a failure. A missing receipt input is reconciled with the acceptance contract. It is not created as an empty test, and it is not dropped from `files` to make the check pass. Cycle checks use each task's own `depends_on`. A parent's prerequisites are not copied onto a child. `verify_cmd` must not change the ledger. If it does, the runner restores the pre-command ledger and refuses the receipt. A declared input that the command removes fails the receipt.

## Diagnostics, severity tiers, and waivers

Shared `DA-*` checks run across `plan-verify`, `plan-validate`, `vacuous_tests.py`, `audit_checks.py`, and `doctor` (codes cover `DA-STUB-*`, `DA-UNWIRED-*`, `DA-TEST-FAKE-*`, `DA-TAUT-*`, `DA-SUPPRESS-*`, `DA-MASK-*`, `DA-AXIOM-*`, `DA-LIC-*`, `DA-SEC-*`, `DA-LOCK-*`, `DA-PIN-*`, `DA-STAGE1-*`, `DA-ARCH-*`):

- **`ERROR`** — hard block; never waivable and prevents `VERIFIED` or sealing. Covers unowned `todo!`/`unimplemented!`, empty/NOP/constant target stubs, fake self-contained tests (zero imports from crate under test), dead `#[cfg(loom)]` without `loom`, unwired `src/` modules / `tests/subtasks/*.rs` / Lean submodules / `globs := #[.one ...]`, masked/failed/zero/unwaived-ignored tests, `EACCES` masks, `sorry`/`admit`/`native_decide`/`unsafe`/inline `attribute [extern]`, tautological proofs (`True := trivial`, `f = f := rfl`, `let _ := ...; rfl`), coarse or non-standard `#print axioms`, tracked ignored/secret artifacts, `pickle.{load,loads,dump,dumps}`, missing root or member `license-file`, missing `Cargo.lock` member coverage, swallowed lock errors (`.ok()`), raw 40-hex `HEAD` SHA pins, and `mktemp`-only Lean checks.
- **`WARNING`** — allowed only with explicit `owner_leaf_id`, `reason`, and `expires` milestone/epoch (via `task.diagnostic_waivers` with optional `meta.epoch`, or inline `trace:allow(DA-..., owner=T..., reason=..., expires=E...)`). Auto-escalates to `ERROR` when unowned, missing reason/expiry, citing a missing/closed owner leaf, or expired.
- **`DEFERRED_EXTERNAL(<GATE_ID>)`** — honest host/environment/key-ceremony deferral matched from `host_scope.deferred` listing exact unrun test names. Receipts record `verification_outcome: "PARTIAL_DEFERRED_EXTERNAL"` and `plan-status` / `plan-validate` display `CLOSED_WITH_EXT_PENDING (ext_blocked_count=N)`, never plain `VERIFIED`.
- **`INFO`** — non-blocking metrics such as transitive multi-version `Cargo.lock` entries.

`diagnostic_waivers` and `meta.epoch` are optional and excluded from legacy v2 seals when absent or null.

## Opt-in P0-A fixtures

The normal commands above use v2. In a disposable fixture only, select a runner built with the `p0a` feature using `TRACE_BIN`. Run `agent p0a compile DRAFT` to preview, `agent p0a settle DRAFT` for the first immutable publication, then `agent p0a inspect`. The draft uses an explicit version 3 meta record followed by v3 tasks. Published task rows contain `intent` and `contract`. There is no execution state in those rows. A different active ledger is never replaced.

See `.agents/verification/README.md` for the policy and archetype files. Decisions name their causal parents. A separate fixture store is required for large objects. The fixture commands do not run tests, approve evidence, migrate a live plan or authorize closure.

## Opt-in P0-B lifecycle

The v3 task may include `input_roots` for the precise directories and files to copy, `absent_inputs` for required missing paths, and `datasets` for declared native data. Paths are workspace relative. Each dataset must be included in the selected source set. Use `cell_machines` to map cells to machine selectors. `qualifications` maps each hard prerequisite ID to rules keyed by the consumer cell. Rules are `same_platform`, `portable`, `global`, `{"all_of":["cpu","metal"]}` or `{"any_of":["cpu","metal"]}`. Every mandatory cell remains a global closure obligation.

The optional `consumes` map selects named exports per hard prerequisite. Omission requires every export from the selected cells. Reading executable bytes requires a matching artifact binding or an explicitly inventoried direct digest even when an API is unchanged.

Select a build with the `p0b` feature only in a disposable fixture. Use `agent p0b probe reflink-landlock` or `agent p0b probe userns-mount` to query Linux isolation. The explicit `agent p0b pytest` and `agent p0b nextest` commands run selected tests under that backend. A diagnostic cannot issue acceptance. On Manifold use a scheduled lease with resource limits.

Use `agent p0b next KEYRING.json`, `agent p0b status KEYRING.json` and `agent p0b plan-guard KEYRING.json` for advisory planning. Supply `--refresh` before the keyring to force a full scan. The same state is available with `--check` for preflight, verification, Stop, finish and archive. These latter commands and write authorization always check content directly.

The explicit `agent p0b ... KEYRING.json` forms and the `TRACE_P0B_KEYRING` override remain for fixtures. A project whose active plan is v3 needs neither; see Unified v3 commands. Run `agent verify TASK@CELL` to capture, reserve, execute and conditionally publish. A superseded result leaves evidence but grants no acceptance. `agent explore TASK@CELL` cannot replace an accepted head. `agent finish` and `agent archive` rerun the final command and require all mandatory cells. Clear the keyring override for ordinary v2 projects.

## Opt-in P0-C governance

In a v3 project the launcher dispatches `agent bundle`, `agent study`, `agent verify --external`, `agent verify --explore`, `agent verify --confirm` and `agent policy-migrate` with nothing configured. For explicit invocation use `agent p0c COMMAND ... KEYRING.json`. A bundle signs its receiver nonce and its entire causal closure. Study owner journals stay outside the project.

A study has a pinned baseline, a physical owner and a fixed budget. Use a fresh request ID for each deliberate new run. Exploration cannot grant acceptance. Confirmation debits before either build and retains a successful frozen result even if a live edit causes exit 4. Restoration of those exact inputs permits recovery. Preview a policy change with `agent policy-migrate --archetype NAME --preview`, then supply that exact digest to `--apply DIGEST`. The swap preserves original evidence and leaves insufficient cells awaiting verification. These operations never convert a v2 plan.

## Porting a v2 plan

With `TRACE_BIN` set to a runner built with `--features v3`, `agent port --preview` reads the v2 ledger, its receipts and run logs, and the cited documents, and prints per task what is generated, open, retired or blocked and why. An open task stays in the plan without a claim and with its reason; it is never ready until a revision gives it a check. A task is blocked only while it is in progress, needs a cell vocabulary or waits for a runner form. It writes nothing in the project. `agent port --apply DIGEST` takes that exact preview digest, archives the v2 ledger under `.agents/plans/archive/` without rewriting it, settles the generated plan and writes one conversion record under `.agents/evidence/conversions/`. Every converted task starts ready without evidence: v2 receipts are referenced in the record and never count under v3. `agent port --rollback RECORD` restores the v2 ledger byte for byte and sets the v3 store aside. Options and rules are in `docs/plans.md` in the standard checkout.

## Revising a settled plan

Edit a copy of the intent, raise the meta `revision` by one, and run `agent rescope --preview DRAFT`, then `agent rescope --apply DIGEST DRAFT`. A task whose check relies on nothing that changed keeps its acceptance; every other task starts ready again. The revision record lists removed tasks and every check that became weaker. Nobody approves it.

## Unified v3 commands

A project runs v3 when its `.agents/scripts/trace` is a build with `--features v3` and the first record of `active.jsonl` is a v3 meta record. Nothing else is configured. Every command and hook (`agent next`, `status`, `preflight`, `verify TASK@CELL`, `explore`, `finish`, `archive`, `stop`, `plan-guard`) reads that record; a v2 plan keeps the v2 behaviour exactly. Start a new plan with `agent settle DRAFT` when no plan is active and the draft is v3, or port a v2 one. To take an existing project live, use `bin/port-project` in the standard checkout (`docs/go-live.md`). Install the build for one project with `init-agents --update-harness --runner FILE TARGET`, which prints a report; `init-agents --restore REPORT TARGET` puts back the old files. Install the build before porting the ledger: the default runner refuses a v3 plan in commands, but its hooks exit 1 without a reply, which a runtime does not treat as a denial.

On first use the runner creates this machine's key and trust file in `${XDG_STATE_HOME:-$HOME/.local/state}/trace/v3/` and signs acceptances with it. Nobody creates or handles a key. `agent setup` prints the issuer. A folder that is inside the project or a sandbox read root, has a link in its path, has other modes, or holds a key that does not match its trust file is refused with the rule; fix or move it by hand. `TRACE_V3_KEYRING`, `TRACE_ISSUER` and `TRACE_SIGNING_KEY` override it, all three or none. A decision signed by a key this machine does not know shows `not_proven_here: UNKNOWN_SIGNER` in `agent next`, and the cell is ready to run again here.

On Manifold, an optional `[lease]` table in `policy.toml` makes `verify`, `explore`, `finish` and `archive` rerun themselves through `lease run` (see `.agents/verification/README.md`). If the scheduler does not start the command, it exits 3 and nothing runs outside it.

An organizational parent groups children without a check of its own. Set `verify_cmd` to `children`, list every direct child in `derived_from`, give it exactly the union of its children's cells, and leave `claims`, `authority_sources`, `obligations`, `archetypes` and `target_symbols` empty. It is current exactly when every cell of every listed child, and every prerequisite it names, is current. It never reserves an attempt, nothing may depend on it, and a requirement cited only by it is unassigned. The policy must name the `organizational-parent` form. See `docs/plans.md` in the standard checkout.

A plan can close through named tasks instead of one command. Set meta `verify_cmd` to `closure-tasks` and list ordinary tasks in `closure_tasks`; the policy must name the `closure-tasks` form. `agent finish` then requires every cell to be current here or open on another machine, repeats every required check from a clean build, and writes the closure record only if all of them repeated (`COMPLETE`, or `COMPLETE_HERE` when cells remain open elsewhere). A check that does not repeat is withdrawn and reported. Without the `v3-runner` build it reports `REPEAT_REQUIRED` and writes nothing. While a closure stands, `agent finish` runs nothing and answers `STANDING` with `closed at TIME; nothing was run now`; `agent finish --again` runs every check again. `agent archive` makes its own closing run and archives only if every check repeated in it, so run `agent archive` when you want the plan closed and archived, and `agent finish` to close without archiving: `finish` then `archive` runs every check twice.

`agent repeat TASK@CELL` runs one accepted check again and withdraws it if it does not repeat. After a failure to repeat, the next acceptance of that cell runs its check three times. With `forms = ["repeats"]` and a `[repeats]` table, each accepted verify draws at random whether to repeat one earlier cell; `agent next` shows draws that are due or deferred. `agent status` lists every check a plan revision weakened. None of this asks anyone to approve anything.

Task intent and its sealed row can carry project-specific JSON fields. Use canonical JSON values and keep runtime fields such as `status`, `receipt_sha256`, `evidence` and `in_progress_on` out of v3 intent. The compiler seals extension values in the contract. Migration preserves the original task row except for its contract reference. A late result retains its original evidence and reports `SUPERSEDED_BY_POLICY_MIGRATION` with exit 4.

Use `agent bundle export TASK@CELL FILE` and `agent bundle import FILE` for one-way offline exchange. Supply `--challenge TOKEN` to both for a receiver-issued challenge. A live external evaluator always needs a fresh per-attempt nonce and a signed echo of the frozen workspace digest. Studies can pin `iterations = K` to run each program with `--iterations K` during warmups and timed pairs. Timings cover entire batches.
