# Bootstrap this .agents tree

Read `.agents/AGENTS.md` and `.agents/plans/HARNESS.md`. Run `.agents/scripts/agent status` and `.agents/scripts/agent next`.

The active task is `bootstrap-agents`. Do this and nothing else:

1. If `git status` shows dirty test paths you did not create, run `.agents/scripts/plan-snapshot` before editing.
2. For `T1.1`, set `env-probe` so `toolchain` and `test_runner` name this repository's real commands, or the string `unknown` if you cannot tell. Set `customized` to true only after you have looked. Run `.agents/scripts/agent verify T1.1`, then `.agents/scripts/agent verify T1`.
3. For `T2.1`, replace markers in `.agents/ARCHITECTURE.md`. State the dependency direction you found. Where you did not find one, write `unknown`. Add one guide under `.agents/subsystems/` other than `README.md` or `_template.md`, and name its validation owner or `unknown`. `T2.1`'s `may_change` covers `.agents/subsystems/`. Before the first verify, add the guide to `T2.1`'s `files` with `.agents/scripts/agent files T2.1 .agents/subsystems/<guide>.md`. Run `.agents/scripts/agent verify T2.1`, then `.agents/scripts/agent verify T2`.
4. For `T3.1`, replace markers in `.agents/invariants.md`, `.agents/AGENTS.md`, `.agents/MEMORY.md`, and `.agents/docs/verification.md` with facts or `unknown`. Point the router at the guide from `T2`. Run `.agents/scripts/agent verify T3.1`, then `.agents/scripts/agent verify T3`.
5. Run `.agents/scripts/agent finish`, then `.agents/scripts/plan-archive`.

Do not invent a fact to clear a placeholder. Do not modify production source or tests. Do not mark a change verified by hand.

Output: `agent status` shows 3/3 outcomes accepted, and `active.jsonl` is under `.agents/plans/archive/`.
