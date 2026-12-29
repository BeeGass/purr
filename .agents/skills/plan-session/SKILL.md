---
name: plan-session
description: >
  Start a session that prepares or follows an .agents task list. Use when the
  user runs /plan-session, says "take the plan and work with me", "make a
  detailed task list", "initialize .agents", or "migrate .agent". Runs
  bin/orient and asks only the decisions that command prints.
metadata:
  short-description: "Start or continue an .agents task list"
---

# Plan session

Run this from the directory the user is in. It uses the project's own `.agents/scripts/orient` when that exists, then the standard checkout named by `DOT_AGENT_ROOT`, then the default one:

```bash
if [ -x .agents/scripts/orient ]; then
  .agents/scripts/orient --apply
elif [ -n "${DOT_AGENT_ROOT:-}" ]; then
  "$DOT_AGENT_ROOT/bin/orient" --apply
else
  "$HOME/Projects/dot-agent/bin/orient" --apply
fi
```

Follow `action`. `orient --apply` creates `.agents/` when it is missing, runs `init-agents --merge` when `.agents/` is an older tree, and moves `.agent/` to `.agents/` before that merge when only the singular directory exists. Ledger reads, validation, hooks, and writes run in the `trace` binary at `.agents/scripts/trace`. `writers` says which writers the tree has. When it says `rust-missing-binary` or `rust-incompatible-binary`, `action` is `update-harness`, which reinstalls that binary. Init, merge, and update may build it with `cargo` on first run. When `action` is `none`, the harness is already current. Do not init or merge again.

`orient --apply` copies any missing plan-guard hook file: `.grok/hooks/plan-guard.json`, `.codex/hooks.json`, `.agents/hooks.json`, and `.muse/hooks.json`. When it prints `hooks: unwired` and a path, that file already exists and does not call `plan-guard`. Add the plan-guard entries from the matching file in the dot-agent template into that file. Keep every other hook. Do not replace the file.

Ask the lines under `ask:`, one at a time, and wait. The user decides whether the session reads code, plan documents, or both. Do not read sources they excluded.

When they want a task list, follow `.agents/prompts/plan-task.md` from the draft step. Read only the sources they chose. When plan documents are in scope and they have `execution_order`, run `agent slice` on that directory and use its unblocked roots. Ask where evidence is saved only if `orient` printed that question. Default `.agents/evidence`. Another disk is `meta.evidence_root`. Ask if they want to review the list. When they do, print the `agent status` output itself. It is the review. Apply only the revision they asked for, and keep ids they have already read. Then run `agent settle`. When `agent next` prints a parallel set, give each id to its own subagent. Do not change sealed fields or `evidence_root` after that unless they explicitly ask.

When they want to continue a sealed list, run `agent next` and follow it. Do not redraft the list and do not ask about the evidence location.
