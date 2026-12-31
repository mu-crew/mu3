use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{
    types::ValueRef, Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior,
};
use serde_json::{json, Map, Value};

use crate::error::{Mu3Error, Result};

pub const SCHEMA_VERSION: i32 = 1;
pub const DEFAULT_SQL_LIMIT: usize = 500;
pub const MAX_SQL_LIMIT: usize = 10_000;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS workstreams (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  name       TEXT NOT NULL UNIQUE,
  repo       TEXT,
  base_ref   TEXT NOT NULL DEFAULT 'main',
  target_ref TEXT NOT NULL DEFAULT 'refs/heads/main',
  stop_rule  TEXT,
  status     TEXT NOT NULL DEFAULT 'open'
             CHECK (status IN ('open', 'closed', 'archived')),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS units (
  id               INTEGER PRIMARY KEY AUTOINCREMENT,
  workstream_id    INTEGER NOT NULL REFERENCES workstreams(id) ON DELETE CASCADE,
  local_id         TEXT NOT NULL,
  title            TEXT NOT NULL,
  kind             TEXT NOT NULL DEFAULT 'work'
                   CHECK (kind IN ('goal', 'work', 'finding', 'merge')),
  deliverable      TEXT NOT NULL DEFAULT 'code'
                   CHECK (deliverable IN ('code', 'none')),
  status           TEXT NOT NULL DEFAULT 'open'
                   CHECK (status IN ('open', 'active', 'parked', 'done', 'rejected', 'wontfix')),
  current_run_id   TEXT,
  target_placement TEXT,
  created_at       TEXT NOT NULL,
  updated_at       TEXT NOT NULL,
  UNIQUE (workstream_id, local_id),
  UNIQUE (workstream_id, id),
  FOREIGN KEY (workstream_id, current_run_id) REFERENCES runs(workstream_id, id) ON DELETE RESTRICT DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE IF NOT EXISTS edges (
  workstream_id INTEGER NOT NULL,
  blocker_id    INTEGER NOT NULL,
  blocked_id    INTEGER NOT NULL,
  PRIMARY KEY (workstream_id, blocker_id, blocked_id),
  CHECK (blocker_id <> blocked_id),
  FOREIGN KEY (workstream_id, blocker_id) REFERENCES units(workstream_id, id) ON DELETE CASCADE,
  FOREIGN KEY (workstream_id, blocked_id) REFERENCES units(workstream_id, id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS plugins (
  name             TEXT PRIMARY KEY,
  argv_json        TEXT NOT NULL,
  resolved_path    TEXT NOT NULL,
  digest_sha256    TEXT NOT NULL,
  protocol_version INTEGER NOT NULL DEFAULT 1,
  seams_json       TEXT NOT NULL,
  registered_at    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS hosts (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  name        TEXT NOT NULL UNIQUE,
  plugin_name TEXT NOT NULL REFERENCES plugins(name) ON DELETE RESTRICT,
  host_ref    TEXT NOT NULL,
  repo        TEXT,
  state       TEXT NOT NULL DEFAULT 'ready'
              CHECK (state IN ('pending', 'ready', 'draining', 'released', 'degraded', 'unknown')),
  meta_json   TEXT NOT NULL DEFAULT '{}',
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS workspaces (
  id            TEXT PRIMARY KEY,
  workstream_id INTEGER NOT NULL REFERENCES workstreams(id) ON DELETE CASCADE,
  host_id       INTEGER REFERENCES hosts(id) ON DELETE RESTRICT,
  plugin_name   TEXT REFERENCES plugins(name) ON DELETE RESTRICT,
  path          TEXT NOT NULL,
  branch        TEXT,
  base_sha      TEXT,
  head_sha      TEXT,
  state         TEXT NOT NULL DEFAULT 'active'
                CHECK (state IN ('pending', 'active', 'removed')),
  created_at    TEXT NOT NULL,
  updated_at    TEXT NOT NULL,
  UNIQUE (workstream_id, id)
);

CREATE TABLE IF NOT EXISTS runs (
  id                 TEXT PRIMARY KEY,
  workstream_id      INTEGER NOT NULL REFERENCES workstreams(id) ON DELETE CASCADE,
  unit_id            INTEGER,
  wave               TEXT,
  workspace_id       TEXT,
  kind               TEXT NOT NULL DEFAULT 'work'
                     CHECK (kind IN ('work', 'review', 'refute', 'explore')),
  placement          TEXT NOT NULL DEFAULT 'local'
                     CHECK (placement IN ('local', 'remote_workspace', 'remote_loop')),
  harness            TEXT NOT NULL DEFAULT 'pi'
                     CHECK (harness IN ('pi', 'claude', 'codex', 'muse', 'grok')),
  host_id            INTEGER REFERENCES hosts(id) ON DELETE RESTRICT,
  env_id             TEXT,
  external_run_id    TEXT,
  external_thread_id TEXT,
  session_ref        TEXT,
  provider           TEXT,
  model              TEXT,
  subject_sha        TEXT,
  status             TEXT NOT NULL DEFAULT 'reserved'
                     CHECK (status IN ('reserved', 'running', 'done', 'failed', 'cancelled', 'unknown')),
  verdict            TEXT
                     CHECK (
                       (kind IN ('work', 'explore') AND verdict IS NULL)
                       OR (kind = 'review' AND (verdict IS NULL OR verdict IN ('pass', 'fail')))
                       OR (kind = 'refute' AND (verdict IS NULL OR verdict IN ('confirmed', 'refuted', 'unverified')))
                     ),
  disposition        TEXT
                     CHECK (
                       (kind IN ('review', 'refute') AND disposition IS NULL)
                       OR (kind IN ('work', 'explore') AND (disposition IS NULL OR disposition IN ('kept', 'dropped', 'deferred')))
                     ),
  disposition_reason TEXT,
  evidence           TEXT,
  summary            TEXT,
  worktree_path      TEXT,
  branch             TEXT,
  base_sha           TEXT,
  head_sha           TEXT,
  settle_seq         INTEGER,
  created_at         TEXT NOT NULL,
  finished_at        TEXT,
  CHECK (disposition IS NULL OR disposition_reason IS NOT NULL),
  UNIQUE (workstream_id, id),
  FOREIGN KEY (workstream_id, unit_id) REFERENCES units(workstream_id, id) ON DELETE CASCADE,
  FOREIGN KEY (workstream_id, workspace_id) REFERENCES workspaces(workstream_id, id) ON DELETE RESTRICT
);

CREATE TABLE IF NOT EXISTS landings (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  workstream_id   INTEGER NOT NULL REFERENCES workstreams(id) ON DELETE CASCADE,
  unit_id         INTEGER NOT NULL,
  run_id          TEXT NOT NULL,
  target_ref      TEXT NOT NULL,
  base_sha        TEXT,
  source_sha      TEXT,
  landed_base_sha TEXT,
  landed_sha      TEXT,
  rung            TEXT NOT NULL
                  CHECK (rung IN ('landed', 'attested', 'patch', 'unverified')),
  verified_at     TEXT NOT NULL,
  FOREIGN KEY (workstream_id, unit_id) REFERENCES units(workstream_id, id) ON DELETE CASCADE,
  FOREIGN KEY (workstream_id, run_id) REFERENCES runs(workstream_id, id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS events (
  seq           INTEGER PRIMARY KEY AUTOINCREMENT,
  workstream_id INTEGER NOT NULL REFERENCES workstreams(id) ON DELETE CASCADE,
  unit_id       INTEGER,
  run_id        TEXT,
  ref_seq       INTEGER REFERENCES events(seq) ON DELETE RESTRICT,
  kind          TEXT NOT NULL
                CHECK (kind IN ('brief', 'note', 'human_needed', 'human_resolved', 'mutation', 'log')),
  actor         TEXT NOT NULL DEFAULT 'agent',
  body          TEXT NOT NULL,
  meta_json     TEXT NOT NULL DEFAULT '{}',
  created_at    TEXT NOT NULL,
  CHECK (kind <> 'human_resolved' OR ref_seq IS NOT NULL),
  FOREIGN KEY (workstream_id, unit_id) REFERENCES units(workstream_id, id) ON DELETE CASCADE,
  FOREIGN KEY (workstream_id, run_id) REFERENCES runs(workstream_id, id) ON DELETE CASCADE
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_events_human_resolved_once
  ON events(ref_seq) WHERE kind = 'human_resolved';

CREATE TABLE IF NOT EXISTS effects (
  effect_id     TEXT PRIMARY KEY,
  workstream_id INTEGER REFERENCES workstreams(id) ON DELETE SET NULL,
  plugin_name   TEXT NOT NULL REFERENCES plugins(name) ON DELETE RESTRICT,
  method        TEXT NOT NULL,
  subject_kind  TEXT,
  subject_id    TEXT,
  params_json   TEXT NOT NULL DEFAULT '{}',
  params_hash   TEXT NOT NULL,
  status        TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending', 'applied', 'not_applied', 'unknown')),
  result_json   TEXT NOT NULL DEFAULT '{}',
  deadline_at   TEXT NOT NULL,
  created_at    TEXT NOT NULL,
  updated_at    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS request_receipts (
  request_id    TEXT PRIMARY KEY,
  verb          TEXT NOT NULL,
  params_hash   TEXT NOT NULL,
  effect_id     TEXT REFERENCES effects(effect_id) ON DELETE RESTRICT,
  status        TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending', 'done')),
  exit_code     INTEGER,
  response_json TEXT,
  created_at    TEXT NOT NULL,
  updated_at    TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_units_ws ON units(workstream_id);
CREATE INDEX IF NOT EXISTS idx_runs_ws_unit ON runs(workstream_id, unit_id);
CREATE INDEX IF NOT EXISTS idx_runs_ws_wave ON runs(workstream_id, wave);
CREATE INDEX IF NOT EXISTS idx_landings_unit ON landings(workstream_id, unit_id, verified_at);
CREATE INDEX IF NOT EXISTS idx_events_ws_seq ON events(workstream_id, seq);
CREATE INDEX IF NOT EXISTS idx_effects_plugin_status ON effects(plugin_name, status, deadline_at);
"#;

/// Lookup indexes added after schema v1 shipped, as `(name, DDL)`.
///
/// They only affect speed, so they are created on open by [`ensure_indexes`] and do NOT bump
/// `user_version`: older binaries refuse a newer version but work fine with extra indexes.
const LOOKUP_INDEXES: &[(&str, &str)] = &[
    (
        "idx_runs_unit_lookup",
        "CREATE INDEX IF NOT EXISTS idx_runs_unit_lookup
           ON runs(unit_id, status, kind, disposition, wave)",
    ),
    (
        "idx_edges_blocked_blocker",
        "CREATE INDEX IF NOT EXISTS idx_edges_blocked_blocker ON edges(blocked_id, blocker_id)",
    ),
    (
        "idx_effects_pending_exp",
        "CREATE INDEX IF NOT EXISTS idx_effects_pending_exp
           ON effects(deadline_at) WHERE status = 'pending'",
    ),
    // Sparse attention rows for `next` / `status` counts. SQLite uses a partial index only when
    // the query repeats its WHERE terms verbatim, so keep them in sync with `ops`.
    (
        "idx_runs_ws_in_flight",
        "CREATE INDEX IF NOT EXISTS idx_runs_ws_in_flight
           ON runs(workstream_id) WHERE status IN ('reserved','running','unknown')",
    ),
    (
        "idx_runs_ws_undisposed",
        "CREATE INDEX IF NOT EXISTS idx_runs_ws_undisposed
           ON runs(workstream_id) WHERE status = 'done' AND disposition IS NULL
             AND (kind = 'explore' OR (kind = 'work' AND wave IS NOT NULL))",
    ),
    (
        "idx_events_ws_human_needed",
        "CREATE INDEX IF NOT EXISTS idx_events_ws_human_needed
           ON events(workstream_id) WHERE kind = 'human_needed'",
    ),
    (
        "idx_runs_worktree",
        "CREATE INDEX IF NOT EXISTS idx_runs_worktree
           ON runs(worktree_path) WHERE worktree_path IS NOT NULL",
    ),
];

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);
/// Creating a missing index is optional work, so it gives up quickly behind another writer.
const INDEX_BUSY_TIMEOUT: Duration = Duration::from_millis(100);
/// `next` / `status` / Close Guard cycle through more distinct statements than rusqlite's default 16.
const STATEMENT_CACHE_CAPACITY: usize = 64;

/// `$MU3_DB`, else `$XDG_STATE_HOME/mu3/mu3.db`, else `~/.local/state/mu3/mu3.db`. An empty
/// variable counts as unset (SQLite would open a throwaway database for an empty path), and
/// non-UTF-8 paths are used as they are.
pub fn default_db_path() -> PathBuf {
    let env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = env_path("MU3_DB") {
        return p;
    }
    if let Some(xdg) = env_path("XDG_STATE_HOME") {
        return xdg.join("mu3").join("mu3.db");
    }
    env_path("HOME")
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("state")
        .join("mu3")
        .join("mu3.db")
}

pub fn open_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
    let current_ver: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current_ver == 0 {
        conn.execute_batch(SCHEMA_SQL)?;
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    } else if current_ver != SCHEMA_VERSION {
        return Err(Mu3Error::GuardRefused {
            code: "SCHEMA_VERSION_MISMATCH",
            message: format!(
                "database schema user_version={current_ver} does not match expected {SCHEMA_VERSION}"
            ),
            details: json!({ "current": current_ver, "expected": SCHEMA_VERSION }),
            next: vec![],
        });
    }
    ensure_indexes(&conn)?;
    Ok(conn)
}

/// Creates any missing [`LOOKUP_INDEXES`]. Takes the write lock only when one is missing, so
/// opening an up-to-date database never writes.
///
/// If another connection holds the write lock, the database is read-only or the disk is full, the
/// indexes are skipped: queries stay correct without them and the next open tries again.
fn ensure_indexes(conn: &Connection) -> Result<()> {
    let missing = {
        let mut stmt = conn.prepare(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
        )?;
        let mut missing = Vec::new();
        for (name, ddl) in LOOKUP_INDEXES {
            if stmt.query_row([name], |r| r.get::<_, bool>(0))? {
                missing.push(*ddl);
            }
        }
        missing
    };
    if missing.is_empty() {
        return Ok(());
    }
    conn.busy_timeout(INDEX_BUSY_TIMEOUT)?;
    let created = create_indexes(conn, &missing);
    conn.busy_timeout(BUSY_TIMEOUT)?;
    match created {
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(
                    ErrorCode::DatabaseBusy
                        | ErrorCode::DatabaseLocked
                        | ErrorCode::ReadOnly
                        | ErrorCode::DiskFull
                )
            ) =>
        {
            Ok(())
        }
        other => Ok(other?),
    }
}

fn create_indexes(conn: &Connection, ddl: &[&str]) -> rusqlite::Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for sql in ddl {
        tx.execute_batch(sql)?;
    }
    tx.commit()
}

/// Suffixes duplicate column names (e.g. `SELECT u.kind, r.kind`) with `_2`, `_3`, ... so JSON
/// object keys never silently overwrite each other. A suffixed name that is also the real name of
/// any column is skipped.
fn unique_column_names(raw: &[&str]) -> Vec<String> {
    let real: HashSet<&str> = raw.iter().copied().collect();
    let mut used: HashSet<String> = HashSet::new();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    raw.iter()
        .map(|&name| {
            let n = seen.entry(name).or_insert(0);
            *n += 1;
            let mut unique = name.to_string();
            if *n > 1 {
                unique = format!("{name}_{n}");
                while real.contains(unique.as_str()) || used.contains(&unique) {
                    *n += 1;
                    unique = format!("{name}_{n}");
                }
            }
            used.insert(unique.clone());
            unique
        })
        .collect()
}

#[derive(Debug)]
pub struct SqlQueryOutput {
    pub rows: Vec<Value>,
    pub truncated: bool,
}

pub fn query_readonly_sql(path: &Path, sql: &str, all: bool) -> Result<SqlQueryOutput> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(Mu3Error::InvalidInput("empty SQL query".into()));
    }

    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(5000))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;

    // Strict read-only authorizer: denies ATTACH, DETACH, PRAGMA, writes, DDL, and extension loads.
    conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        // `WITH RECURSIVE` (read-only DAG walks); runaway recursion is bounded by the
        // progress-handler deadline below.
        | AuthAction::Recursive => Authorization::Allow,
        _ => Authorization::Deny,
    }));

    // 2-second progress-handler timeout to prevent runaway recursive CTE DoS.
    let deadline = Instant::now() + Duration::from_secs(2);
    conn.progress_handler(10_000, Some(move || Instant::now() >= deadline));

    let stmt = conn.prepare(trimmed).map_err(|e| Mu3Error::GuardRefused {
        code: "READONLY_SQL",
        message: format!("query rejected by read-only SQL guard: {e}"),
        details: json!({ "sql": trimmed }),
        next: vec![],
    })?;

    if !stmt.readonly() {
        return Err(Mu3Error::GuardRefused {
            code: "READONLY_SQL",
            message: "statement is not read-only".into(),
            details: json!({}),
            next: vec![],
        });
    }

    if stmt.parameter_count() > 0 {
        return Err(Mu3Error::InvalidInput(
            "SQL parameters are not supported in `mu3 sql`".into(),
        ));
    }
    // `prepare` compiles only the first statement. Reject anything but whitespace and
    // semicolons after it, so `SELECT 1; GARBAGE` is an error instead of being half-run.
    let first_len = stmt.expanded_sql().map_or(0, |s| s.len());
    let tail = trimmed.get(first_len..).unwrap_or("");
    if first_len == 0 || tail.chars().any(|c| c != ';' && !c.is_whitespace()) {
        return Err(Mu3Error::InvalidInput(
            "multiple SQL statements are not allowed; submit exactly one read-only statement"
                .into(),
        ));
    }
    let mut stmt = stmt;
    let col_names = unique_column_names(&stmt.column_names());
    let limit = if all {
        MAX_SQL_LIMIT
    } else {
        DEFAULT_SQL_LIMIT
    };

    let mut rows_cursor = stmt.query([]).map_err(|e| Mu3Error::GuardRefused {
        code: "SQL_QUERY_FAILED",
        message: format!("read-only SQL execution failed: {e}"),
        details: json!({}),
        next: vec![],
    })?;

    let mut rows = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows_cursor.next().map_err(|e| Mu3Error::GuardRefused {
        code: "SQL_QUERY_FAILED",
        message: format!("read-only SQL row read failed (possibly timed out): {e}"),
        details: json!({}),
        next: vec![],
    })? {
        if rows.len() >= limit {
            truncated = true;
            break;
        }
        let mut obj = Map::new();
        for (i, name) in col_names.iter().enumerate() {
            let val = match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => Value::from(n),
                ValueRef::Real(f) => Value::from(f),
                ValueRef::Text(b) => Value::from(String::from_utf8_lossy(b).into_owned()),
                ValueRef::Blob(b) => Value::from(format!("<blob {} bytes>", b.len())),
            };
            obj.insert(name.clone(), val);
        }
        rows.push(Value::Object(obj));
    }

    Ok(SqlQueryOutput { rows, truncated })
}
