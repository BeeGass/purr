# Implement one change

Use this when `agent next` names the change. The outcome plus its obligations is the finish line. `leaves_open` is not.

## Before editing

1. Read the brief. If activation is missing or disagrees with the tree, run `plan-activate` before production edits.
2. Read each `source` entry and the subsystem guide for those paths, including who owns validation.
3. If a `depends_on` id is not accepted, stop. `preferred_after` may be unfinished; the brief says so, and you may still start.
4. Put files you will change into `files` when they exist. Adding one later does not require a rescope.

## While editing

- Make the outcome and the obligations true. The acceptance sentence names the cases.
- Run `guide_cmd` while the edit is in progress. It does not accept the change.
- Keep later atoms in `leaves_open`. Do not start them.
- If the edit breaks another accepted change, add its id to `invalidates` or re-run its `verify_cmd` before closure.
- If the next step would change specified semantics, break compatibility, add a significant dependency, or drop an obligation, `plan-drift --escalate` and stop.

## Accept

Run `agent verify` with a hypothesis after any failed attempt. The hypothesis must differ from the traps in the brief.

Then run `plan-validate`. A stale warning means do not rely on that claim at closure. It does not stop the next edit inside this change.
