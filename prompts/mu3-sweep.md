---
description: "Sweep with mu3: the same change over many files or call sites, one unit per site"
argument-hint: "<change, and where>"
---
Run a sweep with mu3. Load the mu3 skill, then read its
`recipes/orchestrator-loop.md` and `recipes/split.md` in full. Enumerate the
sites with a command, one `work` unit per site blocking a goal unit
(`mu3 unit add` / `unit edge`), a shared brief on the goal's
`mu3 log add --kind brief` event, a stop rule that re-runs the enumeration to
zero. Dispatch up to the ceiling via `mu3 run reserve` + `delegate_task`;
chain units that touch the same files.

Change: $@
