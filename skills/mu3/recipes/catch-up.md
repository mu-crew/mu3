# Catch up (re-enter old work)

Use when the human says "catch up" / "catch me up", or asks what an old thread,
workstream, or PR is doing. Goal: get them back into flow in ~15 seconds, or
clear obsolete work out of the way.

**Not [cleanup](cleanup.md).** Cleanup tears down a finished (or abandoned)
workstream after `ws close`. Catch-up decides whether the *work* still matters,
then either drops it or brings it current and briefs the human.

**Not a full [course-correct](course-correct.md).** Course-correct reshapes an
active DAG mid-flight. Catch-up's CONTINUE path *calls* course-correct's stale-work
gate before pushing a revive.

A catch-up request authorizes: closing **this thread's / this workstream's own**
PRs and obsolete issues, a teammate handoff comment, updating onto the latest
base when CONTINUE, stopping task-started resources by recorded handle, and
settling the thread on DROP. Never merge or close a teammate's PR.

## 1. Still needed?

Orient from live state, not memory: `mu3 status` / `mu3 ws list` if a workstream
is involved; fetch the default branch; read live PRs and issues this thread owns
(prefer T3 Code's `pull_request_read` / `read_issue` over forge CLIs when available).

- Already merged or closed?
- Does the problem still exist on the default branch (not fixed, removed, or
  obsoleted by newer architecture)?
- Is a teammate further along (merged fix or a further-along open PR)?
- Still significant enough to deserve the human's attention?

Choose **DROP** only when the evidence is clear. Choose **CONTINUE** when the
work is still needed or when dropping is a borderline call.

Log the choice: `mu3 log add --ws <ws> --kind note --body "CATCH-UP: DROP|CONTINUE — <one-line why>"`
when a workstream is in play.

## 2A. DROP — close, notify, clean, settle

1. **Close.** Close this thread's open PR(s) and obsolete issues *we* opened,
   with a one-line reason (`pull_request_update` or forge CLI). If closing in
   favor of a teammate's *open* PR, leave the shared bug/feature issue open for
   theirs to close.
2. **Notify.** If closed in favor of a teammate's open PR, comment on theirs
   (`pull_request_respond` or forge CLI): ours (link it) closed in their favor;
   ask them to tell the user directly if theirs will not merge.
3. **Clean.** Stop or remove task-started processes and resources by **recorded
   handle** only (same rule as [cleanup](cleanup.md): task id, PID after checking
   its command line, or named DB/branch — never port, process name, or pattern).
   Leave shared data, unhandled items, and user-owned dirty worktree files
   untouched and note them. `unwatch_pull_request` if watching, and
   `delete_scheduled_task` if a keep-driving watchdog was active. If this thread
   owns a mu3 crew, cancel leftover delegates (`task_cancel` +
   `mu3 run settle <id> --status cancelled`). If the workstream itself is still
   open, mark remaining open units `wontfix --reason "dropped in catch-up"`,
   close it (`mu3 ws close <ws>`), and run [cleanup](cleanup.md) — or, if
   unlanded work makes abandoning it a judgment call, pause, ask, and leave the
   thread unsettled.
4. **Settle.** If every close and comment succeeded: in T3 Code, call
   `t3_thread_organize` with settle as the last tool call, then a brief receipt.
   On any failure, report the blocker and leave the thread unsettled.

## 2B. CONTINUE — modernize, then ELI5

1. **Modernize** via [course-correct](course-correct.md) *Stale work*: answer the
   four conceptual-conflict questions, then MODERNIZE / REWORK / CLOSE.
   - **MODERNIZE:** record the pre-rebase head SHA, update onto the latest base
     (disposable worktree if the active checkout is dirty), verify with
     `git range-diff` / final diff and focused checks, and push only with the
     forge's safe force pinned to the pre-rebase SHA
     (`git push --force-with-lease=<branch>:<pre-rebase-sha>`).
   - **REWORK:** stop before pushing; put the smallest rewrite in the ELI5.
   - **CLOSE:** treat as DROP from step 2A (evidence already cited).
   - No PR yet: update a clean local branch onto latest base; leave dirty user
     edits untouched.
2. **ELI5.** Leave the thread *unsettled*. Plain English the human can scan in
   15 seconds — no commit logs or diff play-by-play:

   - **What this is:** one sentence on the problem and why it still matters.
   - **Where it's at:** PR/issue / workstream link, what's built, rebase/rework
     status, live CI/review (or mu3 unit) state.
   - **What's left:** 1–3 bullets on real blockers or remaining work.
   - **Next step:** one concrete action or single decision, recommendation first.

   If a judgment call is required and a workstream is in play, also
   `mu3 log add --ws <ws> --kind human_needed --body "catch-up: see ELI5"`.
