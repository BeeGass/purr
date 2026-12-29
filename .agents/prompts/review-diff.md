# Review a consequential change

Use this when the change is hard to undo or easy to fake with a local test. Read the `source` sections, the `outcome`, the `obligations`, the diff, and the acceptance receipt. Ignore the implementing session's summary where the receipt and the diff disagree.

The question is: which required behavior, boundary, or integration obligation is still unsupported or contradicted?

Report `bug` or `design` findings with a `file:line` anchor. An empty review says `findings: none`. Do not list style nits. Flag an outcome or obligation whose acceptance sentence names a failure mode the diff does not exercise. Do not ask for a test the acceptance sentence does not name, and do not widen the task.

Also say if a `leaves_open` atom was implemented or marked done, or if a failure log shows a hypothesis this diff repeats.

Output: the finding list, or `findings: none`.
