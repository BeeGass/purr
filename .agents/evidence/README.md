# Evidence

`plan-verify` writes `<task_id>/<check_id>.receipt.json`, `<check_id>.output.log`, and, on failure, `<check_id>.failures.jsonl` under `meta.evidence_root`. When that field is absent, the directory is `.agents/evidence`. Another disk is a valid root. Receipts, failure lines, and command logs all go there. After `agent settle`, changing the root is `plan-drift --rescope meta`, and only when the user asks.

Commit the receipt and the failure lines. The log is gitignored. A receipt proves that `verify_cmd` exited 0 while the declared files had the recorded SHA-256 digests. It closes that check's acceptance sentence only.

`plan-validate` recomputes the receipt hash. A later edit to a listed file makes the claim stale. During an edit that is a warning. `plan-validate --close` fails until `plan-verify` runs again. The hash shows the recorded command still matches those bytes. It does not by itself prove the outcome was the right one.
