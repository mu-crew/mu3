---
name: mu3
description: >-
  Structure, verification gates and durable history for multi-step, multi-model
  work in T3 Code. Use for crews of delegated agents with a unit DAG, review
  gates, tournaments, finding triage, 4-rung landing verification, stale-work
  catch-up, and visual boards (status, next, split, join, land). Never write
  mu3's DB (no `sqlite3`); read with `mu3 sql "<SELECT>"`, change with a verb.
---

# mu3

Give complex tasks structure, verification gates, and durable history inside
T3 Code, so multi-step, multi-model work lands cleanly instead of
drifting in chat.

**T3 Code owns** threads, `delegate_task`, worktrees, transcripts, approvals.
**`mu3` owns** the durable state machine: units + DAG, runs + waves, dispositions,
landing proof, events. Every `mu3` call prints one JSON envelope
`{v, ok, data|error, next:[{argv, why}]}`. **Follow `next`.** Exit codes:
`0` ok · `1` runtime/plugin error · `2` guard refused · `3` human needed · `5` usage.
`mu3 guide` and `mu3 <verb> --help` outrank this skill; verbs not listed in `mu3 guide` don't exist.

## Keep-driving contract

<!-- mu3:keep-driving -->
**While delegates run, keep driving.** Your turn ends only when everything you own
is `done|rejected|wontfix`, or only a human can decide (scope, spend, irreversible
or external action, hardware-key tap): record `mu3 log add --ws <ws> --kind
human_needed --body "<reason>"`, then stop. A status summary is a `mu3 log add
--kind log` line, not a stopping point. An error never means a human is needed.
<!-- /mu3:keep-driving -->

- **Wake-on-settle:** `delegate_task` runs async; its completion wakes you. Never
  poll `task_status`, `sleep`, or loop. Dispatch every ready unit, then end the turn
  only if nothing is left to do; the next wake-up resumes the loop.
- **Orient with `mu3 next --ws <ws>`** (human-needed → undisposed wave arms →
  stale/unknown runs → ready to land/close → ready work). Run its `next` argv.
- **Unattended only:** a T3 `schedule_task` interval watchdog (≥ 1200 s) whose prompt
  is "run `mu3 next --ws <ws>`, continue per the mu3 skill"; `delete_scheduled_task` when
  the stop rule holds. No daemons, no extensions, no hooks.

## Reserve → Delegate → Settle

1. `mu3 run reserve --ws <ws> --unit <id> --harness <h> --model <m>` → `data.run.id` (UUID).
2. Always dispatch via T3 Code's `delegate_task` (never native `Agent`, `spawn_agent`, or
   `mu_delegate`) with `clientRequestId = data.run.id`, `role` (`"implementation"` for code work,
   `"review"` for reviews/refutes, `"research"` for read-only exploration — never `"work"`),
   `isolation: "worktree"` for code-editing runs or `isolation: "shared"` for read-only
   `review`/`refute`/read-only `explore` runs, a self-contained [brief](recipes/brief.md), and
   `target` from `orchestrator_capabilities` with `options` as an object
   (`{"effort":"medium"}` or `{"reasoningEffort":"high"}`, [models](recipes/models.md)).
3. `mu3 run bind <run.id> --external-thread-id <thread> --session-ref <thread>` (add
   `--worktree <path>` for code runs so mu3 observes `base_sha`/`head_sha` — follow-up `work`
   runs on the same unit or units created with `mu3 wt add` inherit `--worktree` automatically;
   pass `--provider` / `--model` if the actual delegated model differs from `reserve`).
4. On wake: read the result, **re-run the child's evidence yourself**, then
   `mu3 run settle <run.id> --status done|failed|cancelled --summary "<…>" --evidence "<cmd>: <result>"`.
5. Reserved but never started: `mu3 run settle <run.id> --status cancelled`.

Only a `done` unit whose landing is solid ships: `mu3 land check --ws <ws> <unit> --record --close`
(Close Guard is on by default; `--force --reason` is a human-level override).

## Rules

- **Typed flags only.** Verdicts, dispositions, evidence enter via `--verdict`,
  `run dispose … --reason`, `--evidence`; never parse prose tags into state.
- **No implicit drops.** Every waved/explore arm gets `run dispose kept|dropped|deferred`.
- **Checks are runs.** Review/refute/judge = `run reserve --kind review|refute` bound to
  `--subject-sha <head_sha>` and settled with a typed `--verdict`
  ([adversarial-review](recipes/adversarial-review.md)).
- **Findings are units** (`--kind finding`) blocking their goal ([findings](recipes/findings.md)).
- **Retries:** pass `--request-id <id>` on mutations; never resend a timed-out
  plugin call, `plugin reconcile` its effect ([recovery](recipes/recovery.md)).
- **Stop rule on the goal first** (`ws init --stop-rule`, or the goal unit's title).
- **Edit or build: `isolation: "worktree"`.** Read-only `review`/`refute`/read-only `explore`
  runs use `isolation: "shared"`. If T3 cannot create a worktree (e.g. non-git multi-repo T3
  project root or nested/external `--repo`), use `mu3 wt add --ws <ws> <unit>` (auto-wired into
  `run bind`) + `isolation: "shared"`, and clean up landed worktrees with `mu3 wt prune --ws <ws>`.
- **Inline DAG edges:** `mu3 unit add --ws <ws> <id> "<title>" --after <blocker> --before <blocked>`
  wires edges atomically in one call.
- Pass prose with `--summary`/`--body` quoted; keep each ≤ a few lines.

## CLI reference

Run `mu3 guide` for the full CLI cheat sheet (all verbs, flags, exit codes, and DB path), or `mu3 <verb> --help` for exact usage.

`mu3 ws init demo --repo .` pins `target_ref` (default `refs/remotes/origin/<base>` if `origin` exists, else `refs/heads/<base>`). DB: `$MU3_DB` else `$XDG_STATE_HOME/mu3/mu3.db`.

## Recipes

- [orchestrator-loop](recipes/orchestrator-loop.md): dispatch, wake, settle, land
- [brief](recipes/brief.md): what a delegate reads (and does)
- [models](recipes/models.md): pick provider/model/effort per role
- [adversarial-review](recipes/adversarial-review.md): gate a unit before it counts
- [findings](recipes/findings.md): triage reported problems
- [merge](recipes/merge.md): land finished units, `land check`/`record`
- [test-health](recipes/test-health.md): gates, pinned-tip verification
- [split](recipes/split.md): subtasks (DAG) vs wave (shared `--wave`)
- [course-correct](recipes/course-correct.md): reshape a long job; stale-work MODERNIZE/REWORK/CLOSE gate
- [catch-up](recipes/catch-up.md): re-enter old work — DROP or CONTINUE + ELI5 (not teardown)
- [remote-workers](recipes/remote-workers.md): placements, `mule`, Linked Env, `link.fetch`
- [recovery](recipes/recovery.md): `effect resolve`, `plugin reconcile`, `run fetch`
- [cleanup](recipes/cleanup.md): teardown after `ws close` (T3 tools, `ws archive`, remote workspaces, caches)
- [visuals](recipes/visuals.md): `/mu3-status`, `/mu3-next`, and on-demand split/join/land inline boards

## Slash prompts

`/mu3-ultracode` full DAG + gates (main entrypoint) · `/mu3-review` review/audit panel + refute ·
`/mu3-status` workstream board · `/mu3-next` attention queue · `/mu3-catch-up` re-enter old work ·
`/mu3-cleanup` teardown.

## Patterns

- **tournament:** competing `--wave` arms, pair-judged, one `kept` winner ([split](recipes/split.md#wave))
- **debug:** parallel `--kind explore` hypotheses (`PREDICTS:`), refute survivors, fix what holds ([split](recipes/split.md#wave), [findings](recipes/findings.md))
- **research:** `--kind explore` angles (`CLAIM:` + source/quote), refute each, separate `unverified` ([split](recipes/split.md#wave), [findings](recipes/findings.md))
- **sweep:** enumerate sites → one `work` unit per site + stop rule to zero ([split](recipes/split.md#sweeps))
- **until / loop:** `ws init <ws> --stop-rule` + upfront no-progress threshold in `brief` ([orchestrator-loop](recipes/orchestrator-loop.md))
- **split / join / land boards:** inline plan, wave-dispose, or landing-ladder visuals ([visuals](recipes/visuals.md))
