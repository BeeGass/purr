# Verification

Three stages, and they are not the same command.

While editing, run the change's `guide_cmd`. It does not accept the change.

At the change boundary, run `verify_cmd`. That is enough when the outcome, the obligations, and the named cases have been exercised.

At plan closure, run the meta command and `.agents/scripts/agent finish`. Earlier receipts that no longer match the tree are stale and do not count.

Do not re-run a check at a layer that does not own the invariant. The subsystem guide names the owner.

| Change | Command |
| --- | --- |
| The edit under the active change | That change's `guide_cmd`, then `verify_cmd` when the outcome is ready |
| Agent-tree paths and line budgets | `.agents/scripts/doctor` |
| Plan structure and receipts | `.agents/scripts/plan-validate` |
| Fast feedback during an edit | `{{TODO: command}}` |
| Full gate | `{{TODO: command}}` |

A command proves its own exit status on the current files. A count copied from an older note is not a new run. A receipt closes that check's acceptance sentence only.

## Static Diagnostics (`audit_checks.py`)

Run `.agents/scripts/audit_checks.py --check <mode>` (`all`, `rust`, `lean`, `repo`, `tla`, `receipt`, `stage1`, `axioms`, `external-tools`):

| Code | Check | Mode |
| --- | --- | --- |
| `DA-STAGE1-002` | TLC2 anti-theater: forbids `-deadlock` in logs/scripts and non-terminal/unguarded `UNCHANGED vars` stutter arms (allows guarded `Done`/`TerminalDone`/`TerminalHalted`); checks clean TLC stdout logs (no-error + temporal properties) and adjacent mutant-kill violation logs (`WARNING` if missing). | `tla`, `all` |
| `DA-MASK-006` | Receipt honesty: flags re-hash fields (`previous_write_set_sha256*`, `remint_reason*`, `reminted_at*`) lacking `"rehash_only": true`, forbids combining `rehash_only` and `reverified`, and flags weak existence/regex-only `verify_cmd`s lacking a real runner (exempt for `DOC-OR-SCAFFOLD` / `doc_gate` / `inventory_gate`). | `receipt --receipt <path>` |
| `DA-AXIOM-007` | Lean TOML & `AuditRunner.lean` parity: verifies `lakefile.toml` sets `autoImplicit = false` and `"-DwarningAsError=true"` in `moreLeanArgs` (warns `DA-STUB-002` on 0-byte skeletons), and checks `AuditRunner.lean` enforces standalone non-std `axiom` checks, `extern`/`implemented_by`/`isUnsafe`/`_unsafe_rec` checks, and unimported/multi-module coverage. | `lean`, `all` |
| `DA-TEST-FAKE-003` | Deep test-reality checks: flags `#[cfg(loom)]` `mod`/`fn` blocks that never reference the crate under test, and flags test files referencing `ProtocolTraceGraphV1` without deserializing/parsing JSON (`serde_json::from_str`/`from_slice`/`from_reader`, `json.loads`, `JSON.parse`). | `rust`, `all` |
| `DA-PORT-001` | Portability: flags hardcoded Linux numeric octal/hex `O_NOFOLLOW`/`O_CLOEXEC` literals inside `#[cfg(unix)]` outside `#[cfg(target_os = "linux")]`; use `libc::O_NOFOLLOW` / `libc::O_CLOEXEC`. | `rust`, `all` |

Historical/archive paths (audits, evidence, and `.ravel` engineering snapshots) and negative conformance fixtures (validation-report lean-proof and `negative`/`negatives` fixture dirs) downgrade `DA-SEC-001`/`002`, `DA-AXIOM-004`/`005`, and `DA-TAUT-002`/`003` to `INFO` while keeping live source, crate, proof, lean, example, and test trees strict `ERROR`.

## Recommended External Tool Stack

Probe host availability (always exits `0`; missing tools report `DEFERRED_EXTERNAL`) via `.agents/scripts/audit_checks.py --check external-tools`:

- Mutation testing: `cargo-mutants` (Rust), `mutmut` (Python)
- Structural/policy hygiene: `ast-grep`, `cargo-deny`, `cargo-shear`, `cargo-semver-checks`
- Shared Lean environment auditing: canonical `AuditRunner.lean` (per-constant `env.constants` + `axiomInfo`, compiler/unsafe checks, `walkDir` coverage)
- Cross-language trace conformance: `ProtocolTraceGraphV1` exported and replayed via `stateright`, `modelator`, Python `Hypothesis`, or `tla-ts` (`tlc` / `tla2tools.jar`, `cargo-kani`, `dudect`)
