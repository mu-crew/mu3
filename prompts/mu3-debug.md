---
description: "Debug with mu3: independent hypotheses from separate evidence, each attacked, fix verified"
argument-hint: "<symptom>"
---
Debug this with mu3. Load the mu3 skill, then read its `recipes/split.md`,
`recipes/findings.md` and `recipes/adversarial-review.md`. One `--kind explore`
run per independent hypothesis in a shared `--wave hypotheses`, each reading
separate evidence and ending in `PREDICTS:`; a `--kind refute` run attacks each
survivor; `mu3 run dispose` every `explore` arm (`kept` / `dropped` / `deferred`). Fix only the hypothesis that holds
(a work unit, worktree), then a cross-family review gate.

Symptom: $@
