# Cleanup (teardown when done)

Run this checklist after `mu3 ws close <ws>` succeeds (or when cancelling an abandoned
workstream) so no stray delegates, schedules, workspaces, worktrees, or scratch files linger.
Lean into **T3 Code**'s native tools first; `mu3` cleans up only what it owns.

Re-entering old work ("catch me up", is this PR still worth it?) is
[catch-up](catch-up.md), not this recipe.

**Safety rule:** preview before deleting anything outside `mu3`'s managed state. Never
force-remove a dirty worktree, truly unmerged/unpushed commits, or an open workstream with
unfinished work without human confirmation. Clean (`git status --short` empty) worktrees and
local branches whose PR is verified `MERGED` on the forge at the exact worktree `HEAD` (e.g.
squash-merged on GitHub) are already landed and safe to remove automatically. Stop or remove
a task-started process or resource only by a **recorded handle** — a task id, a PID after
checking its command line, or a named DB/branch. Port, process name, and pattern are not
handles.

## 1. T3 Code teardown

- **Delegates:** stop any leftover or superseded child runs with `task_cancel` (never
  `t3_thread_interrupt` on a `childThreadId`), then `mu3 run settle <id> --status cancelled`.
- **Schedules:** if you set up a keep-driving watchdog on a long workstream, call
  `delete_scheduled_task` once the stop rule holds.
- **PRs & previews:** call `unwatch_pull_request` on any PR you watched,
  `unlink_pull_requests({ states: ["merged", "closed"] })` if asked to tidy PR links, and
  `t3_preview_close` on any preview tab you opened for checks.
- **Threads:** if the user asks to settle or archive finished threads (including this one),
  call `t3_thread_organize`.

## 2. Worktrees, `mu3`, & remote teardown

- **Managed worktrees (`mu3 wt`):** preview first, then prune (refuses dirty, active, or
  unlanded trees automatically):
  ```bash
  mu3 wt prune --ws <ws> --dry-run
  mu3 wt prune --ws <ws>
  ```
- **Reconcile squash-merged PRs:** when PRs were squash-merged on GitHub instead of merged via
  `mu3 land`, `mu3 wt prune` skips them as `unlanded` and `mu3 ws close` trips Close Guard.
  For each skipped worktree:
  1. Confirm `git -C <wt> status --short` is empty (clean).
  2. Verify the branch's PR is `MERGED` into the target branch at the exact worktree `HEAD`
     (`gh api "repos/<owner>/<repo>/pulls?state=closed&head=<owner>:<branch>"` shows
     `merged_at != null` and `head.sha == $(git -C <wt> rev-parse HEAD)`), or that `HEAD` is
     already an ancestor of `origin/main`.
  3. If verified clean + merged, tear it down without pausing:
     ```bash
     mu3 wt rm --ws <ws> <unit> --force --reason "PR #<n> merged (<merge_sha>)"
     git -C <repo> branch -D <branch>
     ```
  4. Once every unit in `<ws>` is either terminal or verified-merged, close and archive it:
     ```bash
     mu3 ws close <ws> --force --reason "All PRs merged"
     mu3 ws archive <ws>
     ```
  5. If a worktree is dirty or has unpushed/unmerged commits, stop and ask before forcing.
- **T3 & manual worktrees:** audit with `t3_worktree_list` and `git -C <repo> worktree list`.
  Leave T3-owned delegate worktrees to T3 Code; remove only manual external-sandbox
  worktrees/branches you created directly (`git worktree remove <path>` +
  `git branch -d <branch>` + `git worktree prune`) once verified clean and landed.
- **Remote workspaces (`mule`):** remove every active workspace once its commits are collected
  and landed:
  ```bash
  mu3 workspace list --ws <ws>
  mu3 workspace remove <workspace_id> --request-id <id>
  # stuck pending workspace (after resolving effects): add --force --reason "<why>"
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
- **Archive the closed workstream** so it leaves default `mu3 ws list` and `mu3 next` (the
  SQLite audit trail stays intact and reversible via `mu3 ws reopen`):
  ```bash
  mu3 ws archive <ws>
  ```

## 3. Scratch areas, `/tmp` files & repo caches

- **Session `/tmp` scratch:** list candidate paths first, then delete only temporary files or
  directories created for this workstream/session (rendered board HTMLs, throwaway DBs/repos,
  temp worktrees, ad-hoc logs).
- **Repo caches & stray outputs:** clear verification artifacts left in the repo
  (`__pycache__`, `.pytest_cache`, stray logs, untracked test outputs) and confirm
  `git -C <repo> status --short` is empty on the target branch.
