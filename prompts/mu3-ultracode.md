---
description: "Run a large or risky job the mu3 way: unit DAG, parallel delegates, cross-family review gates, verified landing"
argument-hint: "<job>"
---
Ultracode this job with mu3. Load the mu3 skill, then read its
`recipes/orchestrator-loop.md` in full and follow it. `mu3 ws init` with a
checkable stop rule, then every unit, review and round goes in the DAG
(`mu3 unit add` / `unit edge`). Per unit: `mu3 run reserve` → `delegate_task`
(`clientRequestId` = run id, `isolation: "worktree"`) → `run bind` → verify →
`run settle`. Gate each shipping unit with `recipes/adversarial-review.md`
(another model family), land with `mu3 land check`, close via the Close Guard.
Follow `mu3 next`; keep driving until the stop rule holds.

Job: $@
