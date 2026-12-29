# Slice a corpus

Use this when the user wants a task tree. They decide whether the session reads code, plan documents, or both. The entry is the `plan-session` skill, which runs `bin/orient` and then `.agents/prompts/plan-task.md`.

## What is already decided

`execution_order` and `execution_after` are the order when those fields exist. Filenames are not. Order 0 is context, not a task. `slice_limit` counts root tasks. Nested steps do not count.

A leaf is one behavior and one command that fails when that behavior is absent. Do not create a single child whose verify_cmd only repeats its parent. Make that node a leaf root instead. A claim with no command of its own is an obligation on its parent. Wiring a directory belongs on the behavior's node, or on one leaf whose command fails when the named tests did not run. A production check `depends_on` the implementation it qualifies. `depends_on` is only where one node consumes another's result. `preferred_after` is schedule only. Tasks that share a `parallel` token may run together. Their `may_change` and `files` paths must not overlap. A study closes when its protocol ran and the result is recorded, including a negative or inconclusive result. An audit closes when the finding is recorded, including no change. A follow-on the result does not unlock is skipped with `plan-drift` after that receipt exists. Spell out the current branch. Later roots stay a title and a source. Source documents stay the authority. Ask before a task changes a named algorithm, public name, format, or phase meaning.

## Review, then lock

Read the unblocked roots and draft `active.jsonl`. Ask where evidence should be saved. The default is `.agents/evidence`. Another path is `meta.evidence_root`. Ask if the user wants to review, and print the `agent status` output when they do. Apply only the revision they asked for, and keep ids they have already read. Revise until they accept.

`agent settle` seals every task contract and `evidence_root`. After that, change those fields only when the user explicitly asks, through `plan-drift --rescope`. Then `agent next` is the brief until the slice is archived.

## Stop

- The user has not accepted the tree.
- The slice passes `agent finish` and archives.
- An escalation is waiting on the user.
- An edit stales an atom outside the slice. Record `consequence` and do not implement it.
