# Turn sources into a task tree

The user has already said what this session may read: the code, the plan documents, or both. Do not read anything they excluded. Do not read `STANDARD.md` or the harness scripts.

1. If `.agents/scripts/agent` is missing, run `/home/beegass/Projects/dot-agent/bin/orient --apply` in this directory and stop if it refuses.
2. When plan documents are in scope, run `.agents/scripts/agent slice <corpus-dir>` and use the unblocked roots it prints. When code is in scope, read the code that implements those roots, or the code the user named.
3. Draft `.agents/plans/active.jsonl` from that reading. On a dirty tree, run `plan-snapshot` first. Follow the drafting rules below.
4. Ask where evidence should be saved if this draft has not been settled. The default is `.agents/evidence`. Record another path as `meta.evidence_root`. Receipts, failure lines, and command logs go there.
5. Ask whether they want to review the task list. If yes, run `agent status` and print that output. It lists each node's title, acceptance sentence, `verify_cmd`, `depends_on`, `preferred_after`, and `parallel`. Do not replace it with a retelling.
6. Apply the revision they asked for, then print `agent status` again. Keep ids they have already read. An attached review is not a new spec unless they say to apply it.
7. When they accept the list, run `agent settle`. Do not change sealed fields, including `evidence_root`, unless they explicitly ask. That later change is `plan-drift --rescope`.
8. Show `agent next` and stop.

## Drafting rules

Source documents stay the authority. A task may sequence them. If a task would change a named algorithm, public name, format, or phase meaning, ask and record the answer before the task says the new meaning. Do not edit the corpus so the task becomes true.

A leaf is one behavior and one command that fails when that behavior is absent. A claim with no command of its own is an obligation on its parent. Do not create a single child whose `verify_cmd` only repeats its parent. Wiring a directory belongs on the behavior's node, or on one leaf whose command fails when the named tests did not run. A production check `depends_on` the implementation it qualifies. Nesting is the review structure. It does not make an earlier node wait on a later subsystem.

A study closes when its protocol ran and the result is recorded, including a negative or inconclusive result. An invalid protocol fails `verify_cmd`. That task is `verified` because its outcome is the recorded result. An audit closes when the finding is recorded, including no change. A follow-on the result does not unlock stays pending until that receipt exists. `plan-drift` then skips it. Later work `depends_on` the gate and uses `preferred_after` for the optional branch.

`depends_on` is only where one node consumes another's result. `preferred_after` is schedule only. Do not paste the same rule onto every root.

Run `agent machine` when a task needs a particular host, OS, or device. Give each mandatory environment its own task and verification command. Use `machine.hosts` for alternatives and `machine.requires` for capabilities that must all be present. Use `local_after` only for ordering that can be ignored when the predecessor cannot run here. Leave real dependencies in `depends_on`. Show deferred work alongside local work during review.

`parallel` names a set that may run at the same time. Tasks that share one token may each be given to a subagent. `depends_on` still orders that set. Their `may_change` and `files` paths must not overlap. A token on only one task is not a set. Do not put a task in the same set as its ancestor. Leave the field off when the task runs alone. When `agent next` prints a parallel set, give each id to its own subagent.

Output: the user has accepted the tree, `agent settle` has sealed it, and `agent next` names the deepest leaf of the first root. Product code is unchanged.

For an explicitly requested P0-A test fixture, use the v3 task schema and `.agents/verification/README.md`. Keep authority sources and future target symbols separate. Name required claims, cells, controls, and pinned oracles. Leave runtime fields out. Preview in a disposable project with `agent p0a compile DRAFT`. Continue to author ordinary project plans in v2.

For an explicitly requested P0-B fixture, list exact case IDs in the sealed claims and supply the corresponding runner selectors. Include tests, code, configuration and native datasets in the frozen input roots. Map each ambiguous prerequisite cell explicitly. A different execution host cannot waive a hard requirement.
