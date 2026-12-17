# Changelog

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
