# Workspace agent router

Read this file before planning or editing. For a multi-step task, follow `.agents/plans/HARNESS.md`.

## Operating rules

1. Track work as a tree of tasks in `.agents/plans/active.jsonl`. Start with `.agents/scripts/agent next`. The plan guard refuses a write outside the current node's boundaries.
2. Reach `verified` only through `.agents/scripts/agent verify`. Accepting a child does not accept its parent.
3. Use `agent machine` for machine-specific work. Leave off-machine tasks outstanding. Use `local_after` only for ordering that is optional elsewhere. Start a node only when its own `depends_on` ids are verified, or locally satisfied by `host_scope.satisfies_local_gate`. A parent's `depends_on` closes that parent and does not block a descendant that does not list it. A sibling that shares the current `parallel` token may run with this leaf. Any other sibling waits for the parent gate. The parent gate waits until its children are done.
4. Obligations close with the change. `leaves_open` is a later atom and stays open. Escalate when the next step would change specified semantics, break compatibility, add a significant dependency, or drop an obligation.
5. `guide_cmd` steers the edit. `verify_cmd` accepts the change. A wider suite does not close a later claim.
6. Read the routing row for a path before editing that path. `unknown` is a valid fact when you have not established it.

## Commands

- Language / toolchain: {{TODO: name and version}}
- Fast check: `{{TODO: one command}}`
- Fast test: `{{TODO: one command that covers the edit}}`
- Full gate: `{{TODO: one command, named only by a check that accepts the full gate}}`
- Environment: `.agents/scripts/env-probe`

## Routing

| Path or question | Read |
| --- | --- |
| Hard contracts | `.agents/invariants.md` |
| Module boundaries | `.agents/ARCHITECTURE.md` |
| Decisions | `.agents/ADR.md` |
| Durable facts | `.agents/MEMORY.md` |
| Verification table | `.agents/docs/verification.md` |
| How a plan executes | `.agents/plans/HARNESS.md` |
| Implementing one corpus atom | `.agents/playbooks/implement-atom.md` |
| Turning a corpus into tasks | `.agents/prompts/plan-task.md` |
| `{{TODO: path or area}}` | `.agents/subsystems/{{TODO: guide-name}}.md` |

## Harness

- `.agents/scripts/agent slice <corpus-dir>` — frontier, then draft, review, and settle
- `.agents/scripts/agent settle` — seal the accepted task list and evidence location
- `.agents/scripts/agent next` — session brief for the ready change
- `.agents/scripts/agent verify <id>` — run acceptance and mint a receipt
- `.agents/scripts/agent finish` — closure check, without archiving (`--again` runs every check even while a closure stands)
- `.agents/scripts/agent archive` — v3: runs every check again, then archives; use it alone to close and archive
- `.agents/scripts/plan-status` — the tree, including acceptance, dependencies, and `parallel`
- `.agents/scripts/plan-validate` — working check; `--close` fails stale claims
- `.agents/scripts/plan-activate` — record what the tree currently supports
- `.agents/scripts/plan-guard` — hook that checks a write and a broken ledger
- `.agents/scripts/doctor` — path and line budgets; `--strict` rejects placeholder markers

## Where a fact lives

| Kind | Place |
| --- | --- |
| Operating rule | This file |
| Hard contract | `.agents/invariants.md` |
| System shape | `.agents/ARCHITECTURE.md` |
| Decision | `.agents/adr/`, linked from `.agents/ADR.md` |
| Durable fact | `.agents/memory/`, linked from `.agents/MEMORY.md` |
| Session procedure | `.agents/docs/` |
| Authorized execution | `.agents/plans/active.jsonl` |
| Proof a change was accepted | `.agents/evidence/` |
| Reusable procedure | `.agents/playbooks/` |
| Prompt and its output contract | `.agents/prompts/` |
| Script to keep | `.agents/scripts/` |
| Working review | `.agents/scratchpad/` |
| Identified, not authorized | `.agents/backlog/OPEN.md` |
