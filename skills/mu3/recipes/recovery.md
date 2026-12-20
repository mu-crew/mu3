# Recovery

Use when a run is `unknown`/stuck `reserved`, a plugin call crashed, or `mu3 next` shows
`unknown_run` / `stuck_reserved_run`. The DB is the ledger; recovery repairs rows, it never rebuilds them.

- **Stuck `reserved`** (delegate never started): `mu3 run settle <run> --status cancelled`, then reserve again.
- **`unknown` / `running` after a crash or lost wake:** check the T3 thread first (`task_status`, or
  read its thread), and for workspace-backed runs `mu3 workspace status <id>` (plugin `workspace.status`).
  Settle from what you observe: `done` only after re-running its evidence.
- **`EFFECT_OUTCOME_UNKNOWN`** on a retried mutation: the effect may have happened. Do **not** mint a new
  one. Reconcile the subject: `mu3 plugin reconcile <effect_id>` (asks the plugin's `effect.reconcile`).
  Permanently unknown: inspect the host yourself, then
  `mu3 effect resolve <effect_id> --applied|--not-applied --reason "<what you saw>"`.
- **Same `--request-id`, different params** is refused (exit 2); use a new id for a different intent.
  Same id + same params replays the stored response: safe to retry.
- **`PLUGIN_DIGEST_CHANGED`:** never auto-run. Inspect the binary, then `mu3 plugin add <name> --update -- <path>`.
- **`WORKTREE_GONE`** at dispose: the arm's commits may live only on a branch; recover the worktree or
  dispose `dropped --reason "worktree lost"`. `STATUS_UNOBSERVABLE`: no workspace plugin, use `--allow-dirty` only after checking by hand.
- **`REMOTE_UNCOLLECTED`:** `mu3 run fetch <run>`.
- **Stuck `pending` workspace** (after reconciling/resolving any unresolved effects):
  `mu3 workspace remove <workspace_id> --force --reason "<why>" --request-id <id>`.
- **Done unit reopened by mistake / closed ws:** `mu3 unit state --ws <ws> <id> open --reason …`,
  `mu3 ws reopen <name> --reason …`.
- **Never** write the DB (`sqlite3`, raw SQL). Inspect with `mu3 sql "<SELECT>" [--all]`; every
  change is a verb, and each logs an event: `mu3 log list --ws <ws> --since-seq <n>`.
- **Lost context?** Re-orient from the DB, not chat: `mu3 status --ws <ws>`, `mu3 log list --ws <ws> --limit 50`,
  `mu3 next --ws <ws>`. Session transcripts are findable by `runs.session_ref` (via `museum`).
