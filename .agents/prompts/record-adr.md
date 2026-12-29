# Record a decision

Read `.agents/ADR.md` and `.agents/adr/0000-template.md`. Choose the next free number. Write `.agents/adr/NNNN-short-title.md` with Status, Date, Context, Decision, and Consequences. Link it from `ADR.md`.

Consequences name the invariant, architecture note, or verification command that now enforces the decision. If this ADR came from a drift record, put the ADR id in that record's `adr_ref` only through `plan-drift` when the plan is still active. On an archived plan, leave the archive byte-stable and point at the ADR from the new note instead.

Output: the new ADR path and the index row.
