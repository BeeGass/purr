# Activate a plan

Read the specification sections the user named and the current tree. Do not rewrite the specification.

Write one JSON object to `.agents/plans/activation.json` with these arrays of strings:

- `established`: outcomes the code already supports
- `partial`: outcomes that exist only in part
- `missing`: outcomes the specification requires and the tree does not have
- `assumptions`: claims the plan makes that the tree has not established
- `risks`: early decisions that would force downstream rework if wrong
- `ready`: change ids that are safe to implement next

Use `unknown` when you looked and cannot tell. Then run `.agents/scripts/plan-activate .agents/plans/activation.json`.

Output: `agent next` shows that activation, and you have not edited production code in this step.
