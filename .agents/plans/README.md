# Plans

`active.jsonl` is the authorized slice of change contracts. `HARNESS.md` is how a change moves. `schema.json` is the record shape. `archive/` holds finished plans.

Other markdown files in this directory are notes or corpus commentary. They are not the live checklist, and a box in one of them is not a receipt.

| Path | Role |
| --- | --- |
| `HARNESS.md` | Execution rules |
| `schema.json` | `meta`, `check`, and `drift` fields |
| `active.jsonl` | Current slice |
| `archive/` | Plans that `plan-archive` moved |

Receipts live under `.agents/evidence/<task_id>/`.
