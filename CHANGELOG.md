# Changelog

## 0.2.8 (2026-12-31)

### Changed

- `/mu3-cleanup` and `recipes/cleanup.md` now automatically reconcile clean worktrees whose branch has a verified `MERGED` PR matching `HEAD` (removing the worktree, deleting the squash-merged local branch, and closing/archiving the workstream once all units are terminal or merged), pausing only for dirty worktrees, unmerged commits, or unfinished open workstreams.

## 0.2.7 (2026-12-31)

### Fixed

- `mu3 wt rm` and `mu3 wt prune` no longer delete unlanded commits after `mu3 land record` was given
  a `--landed-sha` it did not need. Such a SHA is no longer stored, and rows that already have one
  are not trusted.
- `mu3 wt rm` and `mu3 wt prune` verify a recorded `attested` landing again before they rely on it.
- `mu3 wt prune` keeps worktrees that an in-flight run of another workstream is using.
- `mu3 run bind` can no longer bind a checkout that `mu3 wt prune` or `mu3 wt rm` is deleting, and
  `wt prune` notices runs and units that changed after it started.
- `mu3 run bind`, `wt rm` and `wt prune` treat a directory inside a checkout as the whole checkout, so
  a run bound to a subdirectory protects it, and `run bind` records the checkout's root.
- `mu3 wt rm` without `--force` refuses with `RUNS_IN_FLIGHT` while a run is using the worktree.
- `mu3 wt prune` no longer reloads every unit and run for each worktree. Existing databases gain a
  lookup index on open; `user_version` is unchanged.
- `mu3 wt add`, `wt rm` and `wt prune` refuse an archived workstream before they change git, not after.
- `mu3 wt add` validates `--from`, and ignores replace refs and grafts, so it checks out the commit
  it reports.
- Git filter drivers whose name contains `=` or is not UTF-8 are disabled like all others. For
  names with `=`, that needs Git 2.31; older versions are refused with `GIT_TOO_OLD`.
- `mu3 land record` and `mu3 run dispose` refuse with `HEAD_MISMATCH` when the run's head moves
  while they verify it.
- `mu3 land check --close` records the landing and closes the unit in one transaction, so a refused
  close leaves no landing behind. It refuses when the unit moved to another run in the meantime.
- `mu3 run settle` and `mu3 run reobserve` refuse when `link.fetch` moved the target ref or did not
  leave the head at `refs/mu3/<run_id>`, and keep refusing while the target ref still contains a
  head put there by such a fetch. They wait for a concurrent `mu3 run fetch` of the same run to be
  verified.
- `mu3 run reserve` refuses workspaces that are not active or belong to another workstream.
- Concurrent `mu3 run bind` calls can no longer leave a run with one workspace's ID and another's head.
- `mu3 next` no longer suggests closing a unit based on the landing of an earlier head, or starting
  a new run on a unit whose current run is `unknown`.
- `mu3 unit state` reports the `from` status it actually replaced.
- An empty `MU3_DB` or `XDG_STATE_HOME` counts as unset, and non-UTF-8 values are used as given.
- `mu3 sql` keeps every column when a generated name such as `kind_2` is also a real column name.
- `--request-id` tells non-UTF-8 parameters apart instead of replaying the wrong response.
- `mu3` exits non-zero, with an `OUTPUT_FAILED` envelope on stderr, when writing its result to
  the stdout it was given fails.

## 0.2.6

### Changed

- `mu3 next`, `mu3 status` and the Close Guard no longer scan whole tables for every unit.
  Existing databases gain three lookup indexes on open when writable (deferring gracefully if
  locked, read-only, or full); `user_version` is unchanged, so older `mu3` binaries keep working
  on the same database (#2).
- `mu3 status --section summary` and `--section dag` no longer load the full snapshot or the wide
  run list (with each run's `summary` and `evidence`). Output is unchanged (#2).
- `mu3 ws close` and `mu3 land check --record --close` batch git landing proofs across direct
  merges and share repo health checks in `mu3 doctor` (#3).
- `mu3 next`, `mu3 status` and the Close Guard compute the latest superseding verdict once per unit
  instead of once per failed verdict, so units with thousands of reviews no longer take quadratic
  time (#4).
- `mu3 next` and the `mu3 status` counts find in-flight runs, undisposed arms and `human_needed`
  events through three small partial indexes, added on open like the lookup indexes above (#4).
- `mu3 ws stats` and `mu3 wt prune` load only the run columns they use, not `summary` and
  `evidence`. Output is unchanged (#4).
- The DAG layout snippet in the visuals recipe looks up blockers in a null-prototype map built once
  instead of filtering all edges per node (#4).

### Fixed

- Read commands on indexed databases no longer take the write lock when no pending effect has
  expired, so they do not wait for, or fail behind, another writer. When one has expired, the
  startup sweep still writes (#2).

## 0.2.5

### Added

- Multi-channel release packaging and automated publishing for Homebrew, Debian/Ubuntu APT, Arch Linux Pacman, and Fedora/EPEL Copr (plus release `.deb` packages and `docs/INSTALL.md`).

## 0.2.4

### Changed

- Trim human-exposed `/mu3-*` slash prompts from 14 to the core 6 (`/mu3-ultracode`,
  `/mu3-review`, `/mu3-status`, `/mu3-next`, `/mu3-catch-up`, `/mu3-cleanup`),
  keeping all 14 underlying recipes and adding a terse `## Patterns` routing
  section in `SKILL.md` for tournament, debug, research, sweep, until, and
  on-demand split/join/land boards.
- `mu3 init`: prune the 8 retired prompt files and Grok/Muse prompt-skill
  directories via an explicit `RETIRED_PROMPTS` allowlist (preserving custom
  user `mu3-*` files), reporting `removed` / `would_remove`.
- `mu3 doctor`: detect leftover retired prompts/skills and flag
  `HARNESS_ASSETS_RETIRED` (or `HARNESS_ASSETS_STALE` when mixed) with a
  `mu3 init` hint.
- Fold debug (`PREDICTS:`), research (`CLAIM:` + separate `unverified` list),
  and loop upfront no-progress rules into `recipes/split.md` and
  `recipes/orchestrator-loop.md`.

### Fixed

- Fix `prompts/mu3-next.md` zero-arg placeholder expansion, `prompts/mu3-catch-up.md`
  cleanup wording, `prompts/mu3-review.md` duplication, `recipes/visuals.md`
  `log add` required flags, and CLI/doc drift in `recipes/{cleanup,recovery,remote-workers,course-correct}.md`
  and `docs/prompts.md`.

## 0.2.3

### Added

- `recipes/catch-up.md` + `/mu3-catch-up`: re-enter old work — still-needed check,
  DROP (close ours, notify teammate, recorded-handle clean, settle) or CONTINUE
  (stale-work gate via course-correct, then unsettled ELI5). Distinct from
  `cleanup` (post-`ws close` teardown).
  Provenance: adapted from [t3dotgg/tstack](https://github.com/t3dotgg/tstack)
  `skills/catch-up` @ `b4260d8` (MIT); mu3-shaped (ws/log/settle, links to
  course-correct + cleanup) rather than vendored as a skill.

### Changed

- `recipes/cleanup.md`: stop or remove task-started processes/resources only by a
  recorded handle (task id, PID after cmdline check, or named DB/branch — never
  port, process name, or pattern); points at catch-up for re-entry.
  Provenance: handle rule from tstack `catch-up` @ `b4260d8`.
- `recipes/adversarial-review.md` + `prompts/mu3-review.md`: anti-bloat reviewer
  brief, triage step (nits-only settles `pass`, early-stop on non-behavioral
  edits, `human_needed` if review fixes grow the diff), and parallel review-wave
  discipline (fix known issues before dispatch; hold edits until the wave settles).
  Provenance: review brakes from tstack `sol-loop` and wave discipline from
  `council` @ `b4260d8`.
- `recipes/test-health.md` + `recipes/brief.md`: separate fix proof from permanent
  CI tests (prove fixes directly, delete temporary repro tests unless they clear
  the repo's permanent CI bar).
  Provenance: adapted from tstack `1a1d7b0` (across `full-send`, `sol-loop`,
  `council`, `file-pr`, `babysit-pr`) @ `b4260d8`.
- `recipes/course-correct.md`: stale-work gate before a revive — four conceptual
  conflict questions, then MODERNIZE (pinned `--force-with-lease`) / REWORK /
  CLOSE (a clean rebase is not proof the work still belongs); CONTINUE handoff
  points at catch-up.
  Provenance: conceptual-conflict gate from tstack `modernize` @ `b4260d8`.

## 0.2.2

### Fixed

- `mu3 run reserve`: tailor `next` hints to the unit's placement (`remote_loop` / `remote_workspace` / `local`).
- `mu3 workspace remove --force --reason <why>`: allow clearing stuck `pending` workspaces locally once no unresolved effects remain (`EFFECT_UNRESOLVED` guard), logged as a `mutation` event, with regression tests and updated `docs/SPEC.md` / CLI help.

## 0.2.1

### Added

- `mu3 workspace remove --force`: forward `force: true` to workspace plugins when removing a remote workspace.
- Pass optional workstream `local_repo` in `workspace.prepare` plugin requests.

## 0.2.0

### Added

- **Managed worktrees (`mu3 wt add|rm|prune`):** hardened fallback worktree lifecycle for non-git project roots / external `--repo` targets, with clean-tree, live HEAD/landing SHA, main-worktree, and path-traversal guards.
- **Progressive-disclosure `mu3 status`:** compact default overview (`workstream`, `counts`, compact `units`, `sections`) with repeatable `--section <summary|units|dag|runs|waves|human|next|all>` slices and a consistent WAL read transaction.
- **Orchestrator ergonomics:**
  - `mu3 run reobserve <run_id>` to refresh `head_sha` after orchestrator-applied small review fixes.
  - Auto-inherited `--worktree` on follow-up local `work` runs in `mu3 run bind`.
  - Inline atomic DAG edges via `mu3 unit add --after <id> --before <id>`.
  - One-shot landing via `mu3 land check --record [--close]` (with pre-record Close Guard and `HEAD_MISMATCH` checks).
  - `mu3 ws stats <ws>` summary metrics.
  - Context-aware `next` hints after `review` `verdict: fail` on `deliverable: code` units.
- **Early repo health checks:** `SHALLOW_REPO` / `PARTIAL_REPO` rejection on `ws init --repo`, plus `repos` and `harness_assets` checks in `mu3 doctor`.
- **Grok & Muse prompt-skills** in `mu3 init` and new **`/mu3-cleanup`** slash prompt with expanded `recipes/cleanup.md`.

### Changed

- Split monolithic `src/ops.rs` into `src/ops/` domain submodules and `src/main.rs` into `src/cli/` submodules (preserving the public `mu3::ops::*` API).
- Updated embedded skills, recipes, prompts, `docs/SPEC.md`, `docs/prompts.md`, and `README.md` for `0.2.0` CLI surface.

### Fixed

- Allow non-writable `/nix` owned by `nobody` / Nix store UID in plugin security checks.

## 0.1.1

### Fixed

- Allow read-only (`mode & 0o222 == 0`) plugin binaries and ancestor directories strictly under `/nix/store/<drv>/...` owned by a dedicated Nix store UID, fixing `PLUGIN_UNSAFE` in `mu3 doctor` on NixOS / nix-darwin.

### Changed

- Added `[profile.release]` (`lto = "fat"`, `codegen-units = 1`, `strip = true`) to shrink release binaries (~20% smaller).

## 0.1.0

Initial release of **mu3**, the T3 Code-native Rust orchestrator for multi-agent workstreams.

### Highlights

- **11-table SQLite state machine** (`workstreams`, `units`, `unit_deps`, `runs`, `findings`, `landings`, `artifacts`, `events`, `plugins`, `hosts`, `workspaces`) with `BEGIN IMMEDIATE` transactions, `ON DELETE RESTRICT` integrity, and deterministic `mu3 next` scheduling.
- **100% JSON CLI** with actionable error hints and structured envelopes.
- **3-seam / 10-RPC JSON-RPC plugin protocol v1** (`host`, `workspace`, `link`) with SHA-256 `argv[0]` pinning and idempotent `effect_id` ledgering.
- **Embedded T3 Code Agent Skill** (`SKILL.md`), **13 workflow recipes**, and **12 slash prompts** (`/mu3-*`).
- **Distribution:** prebuilt binaries for macOS `arm64`, Linux `x86_64`, and Linux `arm64` via npm (`@mu-crew/mu3`), mise, and Nix flake.
