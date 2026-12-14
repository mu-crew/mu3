# Cleanup (teardown when done)

Run this checklist after `mu3 ws close <ws>` succeeds (or when cancelling an abandoned
workstream) so no stray delegates, schedules, workspaces, worktrees, or caches linger.
Lean into **T3 Code**'s native tools first; `mu3` cleans up only what it owns.

## 1. T3 Code teardown

- **Delegates:** stop any leftover or superseded child runs with `task_cancel` (never
  `t3_thread_interrupt` on a `childThreadId`), then `mu3 run settle <id> --status cancelled`.
- **Schedules:** if you set up a keep-driving loop (`/mu3-until`, long workstream), call
  `delete_scheduled_task` once the stop rule holds.
- **PRs & previews:** call `unwatch_pull_request` on any PR you watched,
  `unlink_pull_requests({ states: ["merged", "closed"] })` if asked to tidy PR links, and
  `t3_preview_close` on any preview tab you opened for checks.
- **Worktrees:** run `t3_worktree_list` to audit remaining checkouts and branches. Leave
  T3-owned delegate worktrees to T3 Code; remove managed `mu3 wt` checkouts with
  `mu3 wt prune --ws <ws>` below, and remove any manual external-sandbox worktrees/branches
  you created directly (`git worktree remove <path>` + `git branch -d <branch>`).
- **Threads:** if the user asks to settle or archive finished threads (including this one),
  call `t3_thread_organize`.

## 2. `mu3` & remote teardown

- **Prune managed worktrees** (refuses dirty or unlanded trees automatically):
  ```bash
  mu3 wt prune --ws <ws>
  ```
- **Archive the closed workstream** so it leaves default `mu3 ws list` and `mu3 next` (the
  SQLite audit trail stays intact and reversible via `mu3 ws reopen`):
  ```bash
  mu3 ws archive <ws>
  ```
- **Remote workspaces (`mule`):** remove every active workspace once its commits are collected
  and landed:
  ```bash
  mu3 workspace list --ws <ws>
  mu3 workspace remove <workspace_id> --request-id <id>
  ```
- **Ephemeral hosts:** drain, then release (with `--request-id`):
  ```bash
  mu3 host drain <host>
  mu3 host release <host> --request-id <id>
  ```
- **Collected remote refs:** once landed and closed, prune local `refs/mu3/<run_id>` refs
  created by `mu3 run fetch`:
  ```bash
  git for-each-ref --format='%(refname)' refs/mu3/ | xargs -r -n1 git update-ref -d
  ```

## 3. Local scratch & caches

- Delete temporary `/tmp` scratch directories you created for the job.
- Clear verification artifacts left in the repo (`__pycache__`, `.pytest_cache`, stray logs)
  and confirm `git status --short` is empty on the target branch.
