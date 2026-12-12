---
description: "Loop with mu3 until a check is clean (tsc, lint, tests), with a stop rule written first"
argument-hint: "<stop rule, e.g. npx tsc --noEmit exits 0>"
---
Loop with mu3 until this holds. Load the mu3 skill, then read its
`recipes/orchestrator-loop.md` in full. `mu3 ws init --stop-rule "<rule>"`, and
write a no-progress rule (e.g. two rounds with no drop in failures: stop and
`human_needed`) in the goal's `brief` event first. One `work` unit per round;
you run the check yourself after each settle and record it as `--evidence`.

Stop rule: $@
