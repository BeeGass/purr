# Subsystem guides

One file per area an agent can change without loading the rest of the tree. The router in `.agents/AGENTS.md` names the file for each path.

Keep a guide under 200 lines. Include the traps a new session gets wrong: resource cleanup, sealed fields, capability limits, and the command that covers a typical edit. Point at the owning code instead of pasting it.

`_template.md` is the pattern. A filled guide uses a concrete name. Bootstrap requires at least one filled guide.
