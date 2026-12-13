# Changelog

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
