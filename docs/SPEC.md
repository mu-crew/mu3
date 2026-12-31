# mu3 — First-Principles Specification

`mu3` is the `mu-crew` orchestrator built from first principles for **T3 Code**.

- **T3 Code owns:** threads, multi-harness local & Linked-Env execution (`delegate_task` / `t3_thread_launch`), streaming transcripts, Lineage, worktrees, and interactive human approvals.
- **`mu3` owns:** the 100% Rust durable coordination state machine (SQLite), placement tracking, DAG/wave invariants, 4-rung git landing verification, an out-of-process JSON-RPC plugin seam, `museum` session-archive integration, and built-in inline visual recipes (`/mu3-*`).

---

## 1. Core Principles

1. **100% Rust core binary, zero transport or local-subagent spawning.** The core spawns only registered plugin executables and read-only `git` subprocesses — never SSH, tmux/Rex, cloud SDKs, or local agent loops.
2. **Harness-agnostic.** Any harness inside T3 Code (`pi`, `claude`, `codex`, `muse`, `grok`) can orchestrate via the `mu3` CLI + standard Agent Skills (`SKILL.md`). `mu3` itself ships no Pi extension and no JS/Node runtime (inline HTML/SVG/JS exists only inside on-demand `html_render` visuals).
3. **Agent-only, 100% JSON CLI.** Every invocation (including parse errors) emits one versioned JSON envelope on stdout:
   - Success: `{"v": 1, "ok": true, "data": ..., "next": [{"argv": ["mu3", ...], "why": "..."}]}`
   - Failure: `{"v": 1, "ok": false, "error": {"code": "...", "message": "...", "details": ...}, "next": [...]}`
   - Deterministic exit codes: `0` ok · `1` runtime/plugin/unknown-effect error · `2` guard/invariant refused · `3` human action required (hardware key tap / `human_needed`) · `5` CLI usage/parse error (clap errors overridden out of exit `2`).
   - Exit `0` also means the envelope was written in full to the stdout descriptor the process was given. If that write fails (e.g. a broken pipe, a full disk or a read-only descriptor), a command that would have exited `0` exits `1` instead, and an `OUTPUT_FAILED` envelope with `details.command_exit_code` goes to stderr. `command_exit_code = 0` means any mutation was committed: check the state, or replay with the same `--request-id`, before retrying. A caller that starts `mu3` with stdout closed (`1>&-`) is not covered: the Rust runtime opens `/dev/null` in its place before `mu3` runs, so the write succeeds.
   - Mutating CLI verbs accept `--request-id <id>`: `request_receipts` stores `(request_id, verb, params_hash, effect_id, status, exit_code, response_json)` as `pending` *before* spawning any plugin effect; reusing a `--request-id` with different `params_hash` refuses (exit `2`), and retrying a crashed plugin call returns `EFFECT_OUTCOME_UNKNOWN` with a reconcile hint instead of minting a duplicate effect.
4. **Never store volatile process state or parsed prose tags in SQLite.** Verdicts, dispositions, and evidence enter only via typed CLI flags. Commit SHAs (`base_sha`, `head_sha`) are observed by `mu3` itself (never trusted from caller flags) and never deleted on close.
5. **Storage & concurrency:** SQLite in WAL mode (`busy_timeout = 5000ms`, `foreign_keys = ON`, `PRAGMA user_version = 1`). Lookup indexes that only affect speed are created on open when missing, without bumping `user_version`. All multi-statement mutations and audit `events` run in a single `BEGIN IMMEDIATE` transaction. External calls (git / plugin RPCs) always run **outside** `BEGIN IMMEDIATE`, then revalidate status/`head_sha` inside the transaction.

---

## 2. Placement & Execution Matrix

All 3 placements are first-class (every agent loop runs in T3 Code: local `delegate_task` or a T3 Linked Environment) and mix freely within one workstream. `mu3` DB always lives locally (`$MU3_DB` or `$XDG_STATE_HOME/mu3/mu3.db`). Run IDs are UUIDs (safe as `clientRequestId` and `refs/mu3/<run_id>` across DBs).

| Placement | Agent loop | Code & shell | Execution path | Status / Git source |
|---|---|---|---|---|
| **`local`** | local | local | T3 `delegate_task` (`isolation: "worktree"\|"shared"`) with `clientRequestId = run.id` | local read-only `git` |
| **`remote_workspace`** | local (harness with remote-workspace tool routing, e.g. Pi + `mule`) | remote host (`mule`) | T3 `delegate_task` on a supported harness + `workspace`/`link` plugin | plugin `workspace.status` + `link.fetch` |
| **`remote_loop` (T3 Linked Env)** | remote host | remote host | T3 `delegate_task` / `t3_thread_launch` with `environmentId` & `clientRequestId = run.id` | T3 thread + `link.fetch` (or `STATUS_UNOBSERVABLE`) |

- **Reserve → Delegate → Settle:** before calling T3 `delegate_task` / `t3_thread_launch`, the orchestrator calls `mu3 run reserve` (mints UUID `run.id`), passes `clientRequestId = run.id`, then calls `mu3 run bind` and `mu3 run settle`. Stuck `reserved` runs can be cleared with `mu3 run settle <id> --status cancelled`.
- **`museum` integration:** `runs.session_ref` stores the session/transcript locator (T3 thread ID or `.jsonl` path) so `museum` archives and indexes runs across machines and harnesses.

---

## 3. Data Model (11 SQLite Tables)

Timestamps are ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SS.sssZ`). Schema versioned via `PRAGMA user_version = 1`.
Tables `units`, `workspaces`, and `runs` each declare `UNIQUE(workstream_id, id)` so all cross-table references use composite foreign keys `(workstream_id, <fk>)` preventing cross-workstream links.

1. **`workstreams`** — `id PK, name UNIQUE, repo, base_ref, target_ref, stop_rule, status (open|closed|archived), created_at, updated_at`
   - `target_ref` is fixed at `ws init` (`refs/heads/*` or `refs/remotes/*`, never `refs/mu3/*`; defaults to `refs/remotes/origin/<base_ref>` when `origin` exists, else `refs/heads/<base_ref>`).
   - `closed` = completed (guarded by `ws close`, see §4.5; `--force --reason` to override); `archived` = hidden from default listings.
2. **`units`** — `id PK, workstream_id FK(workstreams), local_id, title, kind (goal|work|finding|merge), deliverable (code|none), status (open|active|parked|done|rejected|wontfix), current_run_id NULL, target_placement, created_at, updated_at`, `UNIQUE(workstream_id, local_id)`, `UNIQUE(workstream_id, id)`, `FOREIGN KEY (workstream_id, current_run_id) REFERENCES runs(workstream_id, id) ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED`
   - `deliverable` defaults to `code` for `work`/`merge` and `none` for `goal`/`finding`. Changing `deliverable` logs a `mutation` event and is refused on `done` units unless reopened. `current_run_id` always references a `done` `kind='work'` run belonging to the same `(workstream_id, unit_id)`.
3. **`edges`** — `(workstream_id, blocker_id, blocked_id) PK`, `CHECK(blocker_id <> blocked_id)`, composite FKs to `units(workstream_id, id)`; acyclicity enforced under `BEGIN IMMEDIATE`.
4. **`plugins`** — `name PK, argv_json, resolved_path, digest_sha256, protocol_version, seams_json, registered_at`
   - `seams_json` maps each seam to `{ harnesses: ["*"] | ["pi"|"claude"|"codex"|"muse"|"grok"], idempotent_effects: bool }`.
5. **`hosts`** — `id PK, name UNIQUE, plugin_name FK(plugins) RESTRICT, host_ref, repo, state (pending|ready|draining|released|degraded|unknown), meta_json, created_at, updated_at`
6. **`workspaces`** — `id PK, workstream_id FK(workstreams), host_id NULL FK(hosts) RESTRICT, plugin_name NULL FK(plugins) RESTRICT, path, branch, base_sha, head_sha, state (pending|active|removed), created_at, updated_at`, `UNIQUE(workstream_id, id)`
7. **`runs`** — `id PK (UUID), workstream_id FK(workstreams), unit_id NULL, wave TEXT NULL, workspace_id NULL, kind (work|review|refute|explore), placement (local|remote_workspace|remote_loop), harness (pi|claude|codex|muse|grok), host_id NULL FK(hosts) RESTRICT, env_id NULL, external_run_id, external_thread_id, session_ref, provider, model, subject_sha, status (reserved|running|done|failed|cancelled|unknown), verdict (pass|fail|confirmed|refuted|unverified|NULL), disposition (kept|dropped|deferred|NULL), disposition_reason TEXT NULL, evidence, summary, worktree_path, branch, base_sha, head_sha, settle_seq NULL, created_at, finished_at`, `UNIQUE(workstream_id, id)`
   - Composite FKs to `units` and `workspaces`.
   - `CHECK` ties `verdict` to `kind`: `work|explore` → `NULL`; `review` → `NULL|pass|fail`; `refute` → `NULL|confirmed|refuted|unverified`.
   - `CHECK` ties `disposition` to `kind`: `review|refute` → `disposition IS NULL`; `work|explore` → `NULL|kept|dropped|deferred` (and `disposition IS NULL OR disposition_reason IS NOT NULL`).
8. **`landings`** — `id PK, workstream_id FK(workstreams), unit_id, run_id, target_ref, base_sha, source_sha, landed_base_sha, landed_sha, rung (landed|attested|patch|unverified), verified_at`, composite FKs to `units` and `runs`.
9. **`events`** — `seq PK AUTOINCREMENT, workstream_id FK(workstreams), unit_id NULL, run_id NULL, ref_seq NULL FK(events.seq), kind (brief|note|human_needed|human_resolved|mutation|log), actor, body, meta_json, created_at`, composite FKs to `units` and `runs`.
   - Partial unique index: `UNIQUE(ref_seq) WHERE kind = 'human_resolved'`.
10. **`effects`** — `effect_id PK (UUID), workstream_id NULL, plugin_name FK(plugins) RESTRICT, method, subject_kind, subject_id, params_json, params_hash, status (pending|applied|not_applied|unknown), result_json, deadline_at, created_at, updated_at`
11. **`request_receipts`** — `request_id PK, verb, params_hash, effect_id NULL FK(effects), status (pending|done), exit_code, response_json, created_at, updated_at`

---

## 4. Workflows & Hard Invariants

Only **2 splits** (**Subtasks** in the DAG, and **Wave** as `runs` sharing a `wave` label — no `fork` primitive and no separate `sets`/`decisions` tables):

1. **DAG acyclicity & terminal immutability (`unit edge` / `unit unedge` / `unit state`):**
   - `unit edge` verifies same-workstream, acyclicity, and refuses adding blockers to `done` units (unless `--reopen`), all under `BEGIN IMMEDIATE` (exit `2`).
   - `unit unedge --reason <text>` removes an edge and logs a `mutation` event (refused on `done` blocked units unless reopened).
   - Transitioning a unit to `rejected` or `wontfix` requires `--reason <text>` (logged as a `mutation` event).
   - Once a unit is `done` (or its workstream is `closed`), refuse `run reserve`, `run settle`, `run dispose`, `unit edge`, and reopening any of its blockers until the `done` unit (and closed workstream) is reopened first.
2. **Observed SHAs & `units.current_run_id`:**
   - At `run bind` / `run settle`, `mu3` observes `base_sha` and `head_sha` itself (local `git rev-parse` or plugin `workspace.status`) — never accepts raw SHAs from flags.
   - Settling a `work` run as `status='done'` on a `deliverable='code'` unit requires a non-empty `base_sha..head_sha` diff (never applied to `failed`/`cancelled` runs, and never rejecting a non-empty commit merely because `target_ref` already contains it). For non-wave `work` runs (`wave IS NULL`), settling as `done` sets `units.current_run_id = run.id`.
3. **Waves, Tournaments & Finding Triage (`run dispose` + `unit state`):**
   - **Finding sweeps:** each finding is a `unit` (`kind='finding'`) blocking its parent goal. Keep = attach a blocking `work` (`deliverable='code'`) unit or switch the finding to `deliverable='code'` and work to `done`; Drop = `unit state <id> rejected --reason "..."` (or `wontfix`); Defer = `unit unedge --reason "..."` (keeping a blocker `parked` still blocks closing).
   - **Waves & tournaments:** waves are scoped by `(workstream_id, unit_id, wave)` and count only `work|explore` arms. Code tournaments use `kind='work'`; non-code exploration/advice waves use `kind='explore'` (never promoted to `current_run_id`). Judge calls are `runs` (`kind='review'`, same `wave`, `subject_sha = arm.head_sha`).
   - **`mu3 run dispose <run-id> kept|dropped|deferred --reason <text> [--redispose]`:**
     - `kept` requires `status='done'` (refuses `reserved|running|unknown|failed|cancelled`, exit `2`); `dropped|deferred` require `status IN ('done','failed','cancelled')`.
     - Changing an existing non-NULL `disposition` requires `--redispose` (prevents silent last-write-wins overwrites).
     - For `kept` or `deferred` on a `work` run of a `deliverable='code'` unit: checks worktree cleanliness outside the transaction (`WORKTREE_GONE` if missing, `HEAD == runs.head_sha`, `STATUS_UNOBSERVABLE` for Linked Env without workspace plugin; refuses dirty/untracked with exit `2` unless `--allow-dirty`), then refuses with `HEAD_MISMATCH` if `runs.head_sha` moved during the check.
     - Re-validates under `BEGIN IMMEDIATE`: keeping a `work` run on a unit enforces at most one `kept` `work` run per unit (refusing a second unless the prior winner is moved to `dropped`/`deferred`) and atomically sets `units.current_run_id = run.id`. Moving the current run to `dropped`/`deferred` atomically clears `units.current_run_id = NULL`.
     - Records a `mutation` event with the rationale.
4. **4-Rung Landing Ladder (`land check` / `land record`):**
   - Uses **only** `workstreams.target_ref` and `units.current_run_id` (`source_sha = runs.head_sha`, `base_sha = runs.base_sha`).
   - Every local git call scrubs `GIT_*`, sets `GIT_OPTIONAL_LOCKS=0` and `GIT_NO_LAZY_FETCH=1`, passes `--no-replace-objects -c core.fsmonitor= -c core.hooksPath=/dev/null`, and for diffs passes `--no-ext-diff --no-textconv --no-color --no-renames --binary`. Shallow clones return `SHALLOW_REPO`; partial clones return `PARTIAL_REPO` (exit `2`).
   - Solid rungs = `{landed, attested}`; dashed rungs = `{patch, unverified}`:
     - **`landed` (solid):** `source_sha` is ancestor of `target_ref` with non-empty `base_sha..source_sha`.
     - **`attested` (solid):** `landed_sha` is ancestor of `target_ref`, `landed_base_sha` is ancestor of `landed_sha` and either equals `base_sha` or is **not** an ancestor of `base_sha` (and `landed_sha` is not an ancestor of `base_sha`), diff `base_sha..source_sha` is non-empty, and `git patch-id --verbatim` (whitespace-sensitive) over `base_sha..source_sha` equals `git patch-id --verbatim` over `landed_base_sha..landed_sha` (handling squash merges and multi-commit rebases; merge commits diffed against first parent).
     - **`patch` (dashed):** `git cherry` match only (hint, not proof).
     - **`unverified` (dashed):** no git proof yet (or `REMOTE_UNCOLLECTED` with `link.fetch` next hint).
   - `link.fetch` requires `expected_sha` (`runs.head_sha`), writes **only** into `refs/mu3/<run_id>`, and `mu3` verifies the local ref SHA after return. `run settle` and `run reobserve` refuse, like `run fetch`, when that check fails (`FETCH_VERIFY_FAILED`) or the fetch moved `target_ref` (`TARGET_REF_MOVED`). A move that put the head on `target_ref` is recorded as a `mutation` event, and all three verbs keep refusing until `target_ref` no longer contains that head. That a head is already on `target_ref` never replaces fetching and verifying it. All three hold a per-run lock in `<state>/run-locks/`, so `run settle` and `run reobserve` wait until a concurrent fetch of the run is verified.
   - A landing row stores `landed_base_sha`/`landed_sha` only for the `attested` rung, which verified them. `land check --close` records the row and closes the unit in one transaction, and refuses with `CURRENT_RUN_CHANGED` if the unit is on another run by then.
5. **Close Guard (ON BY DEFAULT on every `unit state <id> done` and `ws close`):**
   - On `unit state <id> done`, refuses (exit `2`) if:
     - any direct blocker is not in `{done, rejected, wontfix}` (`parked` still blocks);
     - any run on the unit has status `reserved`, `running`, or `unknown`;
     - any `done` `explore` run on the unit, or any `done` `work` run on the unit with `wave IS NOT NULL`, has `disposition IS NULL` (**no implicit drops**);
     - for `deliverable='code'` units, `current_run_id` is NULL, points to a run not in `{status='done', kind='work', unit_id=unit.id}`, or has `disposition IN ('dropped','deferred')`;
     - the unit has any `fail`/`refuted` review verdict not superseded by a later `pass` (by `settle_seq`), scoped to `subject_sha = current_run.head_sha` (or `subject_sha IS NULL` on `deliverable='none'` units, so losing tournament arms' `fail` verdicts never block closing);
     - for `deliverable='code'` units, live-rechecked landing rung for `current_run_id` is not solid (`{landed, attested}`); for `goal` units, any `done` `deliverable='code'` direct blocker's live-rechecked landing is not solid.
   - On `ws close`, refuses (exit `2`) if:
     - any unit in the workstream is not in `{done, rejected, wontfix}`;
     - any `done` `deliverable='code'` unit fails live-rechecked solid landing;
     - any standalone run (`unit_id IS NULL`) has status `reserved|running|unknown`, or is a `done` `explore` / waved `work` run with `disposition IS NULL`.
   - Bypass requires `--force --reason <text>` (logged as a `mutation` event). `--dry-run` checks without mutating.
6. **Read-only SQL (`mu3 sql`):**
   - Opens with `PRAGMA query_only = ON`, SQLite authorizer denying `ATTACH`/`DETACH`/`PRAGMA`/writes/extension-loading, `sqlite3_stmt_readonly` on every prepared statement, 2s progress-handler timeout, and row cap (default 500, `--all` up to 10,000).

---

## 5. Clean-Slate Plugin Protocol v1 (JSON-RPC 2.0 over NDJSON stdio)

- **Framing:** one-shot child process per call; single NDJSON request line on `stdin` (≤ 1 MB), single NDJSON response line on `stdout` (≤ 4 MB, UTF-8, matching `id`); `stderr` drained concurrently (64 KB cap). Process-group kill on timeout (default 30s; `host.acquire`/`workspace.prepare`/`link.fetch` 300s).
- **Security:** explicit registration (`mu3 plugin add <name> -- /abs/path [args...]`). Canonicalizes `argv[0]`, `stat`s target and ancestor dirs (owner = current UID or `root` for Nix, `mode & 0o022 == 0` unless sticky), and pins `digest_sha256` of `argv[0]` (register compiled binaries or direct executable scripts, not `python3 /path/script.py`). On digest mismatch, **refuses** with `PLUGIN_DIGEST_CHANGED` until explicit `mu3 plugin add --update` (never auto-executes a changed binary). Scrubs inherited env to an allowlist. Threat model: protects against accidental/cross-user tampering, not malicious same-UID code.
- **Write-ahead `effects`:** mutating methods (`host.acquire`, `host.release`, `workspace.prepare`, `workspace.remove`) reserve their `pending` subject row (`hosts`/`workspaces`) and persist an `effects` row (`effect_id`, `params_json`, `params_hash`, `deadline_at = now + timeout + grace`) *before* spawn. Startup sweep marks only `pending` rows with `deadline_at < now` as `unknown` via `UPDATE ... WHERE status='pending'`, and takes the write lock only when such a row exists. `effect.reconcile` repairs subject rows; `effect resolve --applied|--not-applied --reason` provides manual escape for permanently-unknown effects.
- **Standard JSON-RPC error codes:** `-32001 WORKTREE_GONE`, `-32002 HUMAN_NEEDED` (maps to CLI exit `3`), `-32003 NOT_FOUND`, `-32004 HOST_UNREACHABLE`.
- **3 seams — 10 RPC methods total:**
  - **Core (2):** `plugin.hello` → `{ protocol: 1, name, version, seams }`, `effect.reconcile({ effect_id })` → `{ state: "applied"|"not_applied"|"unknown", result? }`
  - **`host` (3):** `host.acquire({ effect_id, name, params })` → `{ host_ref, meta }`, `host.status({ host_ref })` → `{ state, age_ms?, meta? }`, `host.release({ effect_id, host_ref })` → `{ released: true }`
  - **`link` (2):** `link.check({ host_ref })` → `{ ok, latency_ms, detail? }`, `link.fetch({ host_ref, remote_repo, local_repo, rev, target_ref, expected_sha })` → `{ fetched_sha }`
  - **`workspace` (3):** `workspace.prepare({ effect_id, host_ref?, repo, base_sha, branch? })` → `{ path, branch, base_sha }`, `workspace.status({ host_ref?, path })` → `{ head_sha, branch, detached, dirty (required boolean), untracked_count, observed_at }`, `workspace.remove({ effect_id, host_ref?, path, force? })` → `{ removed: true }` (CLI `workspace remove --force --reason <why>` may also clear a stuck `pending` row locally once no unresolved effects remain, logged as a `mutation` event)

---

## 6. CLI Surface (100% JSON, Agent-Only)

All verbs accept `--db <path>` (or `$MU3_DB`); mutations accept `--request-id <id>`.

- **Workstreams:** `ws init`, `ws list`, `ws show`, `ws stats`, `ws close` (guarded), `ws archive` (only from `closed`), `ws reopen` (from `closed` or `archived`)
- **Units & DAG:** `unit add [--after <id>] [--before <id>]`, `unit get`, `unit list`, `unit deliverable`, `unit edge`, `unit unedge`, `unit state` (Close Guard on by default for `done`)
- **Runs & Waves:** `run reserve`, `run bind`, `run settle`, `run dispose` (`kept|dropped|deferred --reason`), `run reobserve`, `run fetch`, `run list`
- **Landings:** `land check [--record] [--close]`, `land record`
- **Managed Worktrees:** `wt add [--dir <path>] [--from <ref>]`, `wt rm [--force --reason <why>]`, `wt prune [--dry-run]` (`wt prune`, and `wt rm` without `--force` (`RUNS_IN_FLIGHT`), never remove a worktree used by an in-flight run of any workstream, and trust a recorded `attested` landing only after verifying it again; `run bind`, `wt rm` and `wt prune` take a per-checkout lock in `<state>/worktree-locks/`, where any directory in a checkout stands for its root, and `wt prune` skips a checkout that is `locked`; all three refuse to change git on an archived workstream)
- **Events:** `log add` (`brief|note|human_needed|human_resolved|log`), `log list`
- **Plugins, Hosts, Workspaces, Effects:** `plugin add [--update]|list|rm|reconcile`, `effect resolve`, `host add|acquire|check|drain|release|list`, `workspace prepare|status|remove|list`
- **Queries:** `next` (priority queue: human-needed → undisposed wave arms → stale/unknown runs → ready to land/close → ready work/findings), `status [--section <summary|units|dag|runs|waves|human|next|all>]` (progressive-disclosure compact overview + targeted chunks), `sql` (read-only)
- **Setup, Diagnostics & Reference:** `init` (installs embedded Agent Skill + slash prompts), `doctor [--deep]` (checks git, db, repos, plugins, effects, runs, human_needed, skills, harness_assets, `mu_conflicts`), `guide` (live CLI verb/flag reference generated from `clap`)

---

## 7. Built-in Skills & Slash Prompts

Shipped embedded in the binary (`skills/mu3/` + `prompts/mu3-*.md`) and installed via `mu3 init`. See [`docs/prompts.md`](prompts.md) for the complete index of all 6 `/mu3-*` slash prompts and 14 recipes.
