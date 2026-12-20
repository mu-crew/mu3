# Orchestrator loop

For dispatch, verification and landing. Any harness in T3 Code can run it.

## Setup (once)

```bash
mu3 ws init <ws> --repo <repo> --stop-rule "<checkable condition>"
mu3 unit add --ws <ws> goal "<goal>" --kind goal
mu3 unit add --ws <ws> a "<unit a>" --before goal   # kind work, deliverable code (inline edge)
mu3 unit edge --ws <ws> a b                         # or wire edges separately: a blocks b
```

Put the criteria, stop rule and concurrency ceiling (`CONCURRENCY: 4`) in the goal's
`mu3 log add --kind brief` event. For fix/check loops, also write an upfront no-progress rule
(e.g. two rounds with no drop in failures: stop and `human_needed`). Share common context
there; unit briefs only add what differs.

## Each turn

1. `mu3 next --ws <ws>`; for a compact overview `mu3 status --ws <ws>` (add `--section all` for the full snapshot).
2. **Dispatch** every `ready_unit` up to the ceiling. Per unit:
   1. `mu3 run reserve --ws <ws> --unit <id> --harness <h> --model <m>` → `data.run.id`.
   2. `delegate_task`: `task` = [brief](brief.md), `clientRequestId = run.id`,
      `isolation: "worktree"` (or `"shared"` for read-only `review`/`refute`),
      `role: "implementation"|"review"|"research"`, `target` with `options` as an object per
      [models](models.md). Keep `taskId`.
   3. `mu3 run bind <run.id> --external-thread-id <thread> --session-ref <thread> [--worktree <path>] [--provider <p> --model <m>]`.
3. **Wake** (a delegate settled): read its summary, then verify; trust evidence you re-ran.
   - good: `mu3 run settle <run.id> --status done --summary "<…>" --evidence "<cmd>: <result>"`
   - bad: `--status failed --summary "<why>"`, then re-brief a new run (new `run reserve`)
   - needs a human: `mu3 log add --kind human_needed`, continue other work.
4. **Gate** each shipping unit with [adversarial-review](adversarial-review.md).
5. **Land**: [merge](merge.md) → `mu3 land check --ws <ws> <id> --record --close` (or `land record` + `unit state <id> done` for squashed/attested landings).
6. Back to 1. Close with `mu3 ws close <ws>` once the stop rule holds
   (`--dry-run` first; the Close Guard names what is missing), then run [cleanup](cleanup.md).

## Rules

- **Reserve before delegate.** `clientRequestId = run.id` makes a retried `delegate_task`
  idempotent and links the T3 thread to the run.
- **Never settle `done` on the child's say-so.** Re-run the VERIFY command in its worktree.
- **`unknown` is not dead.** check its T3 thread, then settle it explicitly ([recovery](recovery.md)) before re-dispatch.
- **Chain units that edit the same files** with `unit edge` so merges never conflict.
- **Ceiling:** one delegate per ready unit, never above the goal's `CONCURRENCY`.
- **Multiple arms of one question** share `--wave <label>` ([split](split.md)).
- **Status lines** are `mu3 log add --kind log`, one per wave; then back to work.
- To stop work: `task_cancel` (or interrupt the T3 thread) then
  `mu3 run settle <run> --status cancelled`.
