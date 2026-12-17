# Test health

Use when you define gates, verify a merge, add tests, or a merged slow gate exceeds its budget.

## Gate contract

Read the repo's `## Gates` (AGENTS.md or README): fast, slow and targeted commands, the slow
budget. Never waive a repo check.

- **Worker:** fast while iterating; before finishing, slow tests for the changed area, then
  fast on the final commit. Record both, or why one is inapplicable.
- **Reviewer:** reuse equivalent worker records; run only what they leave uncovered.
- **Orchestrator:** one pinned merged tree per batch gets the full slow gate, plus fast if slow
  omits it, before push.
- **Host admission.** Heavy gates queue for a per-host slot budget through `muzzle`
  (`muzzle run --rule <rule> -- <gate cmd>`; `muzzle status` shows holders and waiters). `muzzle`'s
  own harness hook/extension may wrap matching commands for you. Never fan out more gate runs than the host has slots.

Record a gate as a `note` event on the unit and cite it in `--evidence` at settle:

```text
GATE: commit=<sha>; command=<exact command + filters>; scope=<full|area>
RESULT: exit=<code>; duration=<wall>; counts=<tests>; skips=<none|reasons>
CONDITIONS: <toolchain, host, env, cache state>
```

```bash
mu3 log add --ws <ws> --unit <id> --kind note --body "<GATE/RESULT/CONDITIONS>"
```

Reuse needs the same tree, command, scope and conditions. A targeted pass, zero selected cases
or a skipped required check is not a full pass.

**Proof vs permanent tests.** Prove every fix directly (before/after repro, temporary test,
or runtime check) and cite it in `--evidence`, then delete temporary repro tests unless they
clear the repo's permanent CI bar. A kept test sits at the lowest level that catches a
realistic regression.

## Upkeep

At a milestone or budget crossing, without stopping independent work:

1. Profile each gate step and the 20 slowest tests (BEFORE: time, counts, skips).
2. One explore run per area (`run reserve --kind explore`, a `--wave test-health`):
   KEEP, SPEED-UP, MOVE-DOWN, MERGE or DELETE.
3. A refute run checks each MERGE/DELETE: which failure goes uncaught? Unresolved means KEEP.
4. Dispatch survivors as test-only work units with review.
5. Re-measure (AFTER); smaller alone proves no coverage.
6. Dispose every explore arm (`run dispose … --reason`), then commit
   `docs/test-health/<date>.md`: BEFORE/AFTER, verdicts, the remaining bottleneck.
