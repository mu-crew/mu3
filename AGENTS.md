# mu3

T3-Code-native Rust orchestrator. Spec: `docs/SPEC.md`.

## Rules

- Keep the core 100% Rust, transport-free (no SSH, no tmux/Rex, no cloud SDKs, no local subagent spawning).
- CLI output is strictly 100% JSON (`{ v: 1, ok, data, next }` or `{ v: 1, ok, error, next }`).
- Preserve all invariants: acyclic DAG (`BEGIN IMMEDIATE`), wave arm dispositions (`kept|dropped|deferred`, no implicit drops), non-fakeable 4-rung read-only git landing verification (scrubbed `GIT_*`, `GIT_OPTIONAL_LOCKS=0`, `--no-replace-objects`, `-c core.fsmonitor=`), default-on Close Guard (`--force --reason`), owner/root-only digest-pinned plugin executables, and write-ahead `effects` with startup sweep.
- Never allow raw writes or `ATTACH` via `mu3 sql` (read-only authorizer + `query_only` + `sqlite3_stmt_readonly` + timeout).

## Gates

`cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, and `cargo test --locked` must exit 0.
