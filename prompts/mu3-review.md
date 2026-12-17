---
description: "Review or audit panel with mu3: parallel focused reviewers, each finding refuted, one report"
argument-hint: "[diff, PR, branch, path, or scope to audit]"
---
Run a review or find-refute-synthesize audit panel with mu3. Load the mu3 skill,
then read its `recipes/findings.md` and `recipes/adversarial-review.md` in full.
Fix known issues and run checks before dispatching the wave. Reserve one
`mu3 run reserve --kind review` run per angle (e.g. correctness, tests, security,
scope, or explicit rules/claims), another model family where it counts, all in one
`--wave review` (use `isolation: "shared"` for read-only checks). Verify findings
as results arrive, but do not edit files until all reviewers in the wave settle.
Merge duplicates, record each surviving problem as a `--kind finding`
unit blocking the goal, refute each with a `--kind refute` run settled with a
typed `--verdict confirmed|refuted|unverified` + `--evidence`, close confirmed
review-only findings as `wontfix --reason "confirmed; review-only, no fix in
scope"` (or `rejected` if disproved), and report only `confirmed` findings from
`mu3 status --ws <ws> --section runs` (disposition applies only to `work`/`explore` runs, not
`review`/`refute`).

Target: ${@:-the uncommitted changes in this repo}
