//! Pure SQLite coordination state machine for `mu3`.
//!
//! Everything in this module talks to SQLite only. It never shells out to `git`
//! and never spawns plugins: external observations (live landing rung, observed
//! SHAs, non-empty-diff checks, worktree cleanliness) are passed in by the CLI
//! layer through parameters or callbacks, always evaluated *outside* any
//! `BEGIN IMMEDIATE` transaction and re-validated inside it.
//!
//! All multi-statement mutations (and their audit `events` rows) run inside a
//! single `BEGIN IMMEDIATE` transaction.

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Value};

use crate::envelope::NextHint;
use crate::error::{Mu3Error, Result};
use crate::model::*;

/// A `reserved` run older than this many seconds is reported as "stuck" by
/// [`next_queue`].
pub const STUCK_RESERVED_SECS: i64 = 300;

mod events;
mod landings;
mod queries;
mod receipts;
mod remote;
mod runs;
mod units;
mod ws;

pub use events::*;
pub use landings::*;
pub use queries::*;
pub use receipts::*;
pub use remote::*;
pub use runs::*;
pub use units::*;
pub use ws::*;

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// A guard refusal without `next` hints.
pub fn refuse(code: &'static str, message: impl Into<String>, details: Value) -> Mu3Error {
    Mu3Error::GuardRefused {
        code,
        message: message.into(),
        details,
        next: vec![],
    }
}

fn begin(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

fn en<T>(s: &str, f: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    f(s).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unexpected enum value {s:?} in database").into(),
        )
    })
}

fn opt_en<T>(s: Option<String>, f: fn(&str) -> Option<T>) -> rusqlite::Result<Option<T>> {
    match s {
        None => Ok(None),
        Some(s) => en(&s, f).map(Some),
    }
}

fn parse_json(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or(Value::Null)
}

fn trimmed(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn need_reason(reason: Option<&str>, what: &str) -> Result<String> {
    match trimmed(reason) {
        Some(r) => Ok(r.to_string()),
        None => Err(refuse(
            "REASON_REQUIRED",
            format!("{what} requires a non-empty --reason"),
            json!({}),
        )),
    }
}

fn qall<T, P: rusqlite::Params>(
    stmt: &mut rusqlite::Statement<'_>,
    p: P,
    f: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut out = Vec::new();
    for r in stmt.query_map(p, f)? {
        out.push(r?);
    }
    Ok(out)
}

/// One failed guard condition (Close Guard / `ws close` guard).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Violation {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

fn viol(code: &'static str, message: impl Into<String>, details: Value) -> Violation {
    Violation {
        code,
        message: message.into(),
        details,
    }
}

fn guard_error(what: &str, violations: &[Violation]) -> Mu3Error {
    let codes: Vec<&str> = violations.iter().map(|v| v.code).collect();
    refuse(
        "CLOSE_GUARD",
        format!(
            "{what} refused by Close Guard: {} violation(s): {}",
            violations.len(),
            codes.join(", ")
        ),
        json!({ "violations": violations }),
    )
}

// ---------------------------------------------------------------------------
// Row mapping & primitive loaders
// ---------------------------------------------------------------------------

const WS_COLS: &str =
    "id, name, repo, base_ref, target_ref, stop_rule, status, created_at, updated_at";

fn ws_row(r: &Row<'_>) -> rusqlite::Result<Workstream> {
    Ok(Workstream {
        id: r.get(0)?,
        name: r.get(1)?,
        repo: r.get(2)?,
        base_ref: r.get(3)?,
        target_ref: r.get(4)?,
        stop_rule: r.get(5)?,
        status: en(&r.get::<_, String>(6)?, WorkstreamStatus::parse)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

const UNIT_COLS: &str = "id, workstream_id, local_id, title, kind, deliverable, status, current_run_id, target_placement, created_at, updated_at";

fn unit_row(r: &Row<'_>) -> rusqlite::Result<Unit> {
    Ok(Unit {
        id: r.get(0)?,
        workstream_id: r.get(1)?,
        local_id: r.get(2)?,
        title: r.get(3)?,
        kind: en(&r.get::<_, String>(4)?, UnitKind::parse)?,
        deliverable: en(&r.get::<_, String>(5)?, Deliverable::parse)?,
        status: en(&r.get::<_, String>(6)?, UnitStatus::parse)?,
        current_run_id: r.get(7)?,
        target_placement: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

const RUN_COLS: &str = "id, workstream_id, unit_id, wave, workspace_id, kind, placement, harness, host_id, env_id, external_run_id, external_thread_id, session_ref, provider, model, subject_sha, status, verdict, disposition, disposition_reason, evidence, summary, worktree_path, branch, base_sha, head_sha, settle_seq, created_at, finished_at";

fn run_row(r: &Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        id: r.get(0)?,
        workstream_id: r.get(1)?,
        unit_id: r.get(2)?,
        wave: r.get(3)?,
        workspace_id: r.get(4)?,
        kind: en(&r.get::<_, String>(5)?, RunKind::parse)?,
        placement: en(&r.get::<_, String>(6)?, Placement::parse)?,
        harness: en(&r.get::<_, String>(7)?, Harness::parse)?,
        host_id: r.get(8)?,
        env_id: r.get(9)?,
        external_run_id: r.get(10)?,
        external_thread_id: r.get(11)?,
        session_ref: r.get(12)?,
        provider: r.get(13)?,
        model: r.get(14)?,
        subject_sha: r.get(15)?,
        status: en(&r.get::<_, String>(16)?, RunStatus::parse)?,
        verdict: opt_en(r.get(17)?, Verdict::parse)?,
        disposition: opt_en(r.get(18)?, Disposition::parse)?,
        disposition_reason: r.get(19)?,
        evidence: r.get(20)?,
        summary: r.get(21)?,
        worktree_path: r.get(22)?,
        branch: r.get(23)?,
        base_sha: r.get(24)?,
        head_sha: r.get(25)?,
        settle_seq: r.get(26)?,
        created_at: r.get(27)?,
        finished_at: r.get(28)?,
    })
}

const LANDING_COLS: &str = "id, workstream_id, unit_id, run_id, target_ref, base_sha, source_sha, landed_base_sha, landed_sha, rung, verified_at";

fn landing_row(r: &Row<'_>) -> rusqlite::Result<Landing> {
    Ok(Landing {
        id: r.get(0)?,
        workstream_id: r.get(1)?,
        unit_id: r.get(2)?,
        run_id: r.get(3)?,
        target_ref: r.get(4)?,
        base_sha: r.get(5)?,
        source_sha: r.get(6)?,
        landed_base_sha: r.get(7)?,
        landed_sha: r.get(8)?,
        rung: en(&r.get::<_, String>(9)?, LandingRung::parse)?,
        verified_at: r.get(10)?,
    })
}

const EVENT_COLS: &str =
    "seq, workstream_id, unit_id, run_id, ref_seq, kind, actor, body, meta_json, created_at";

fn event_row(r: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        seq: r.get(0)?,
        workstream_id: r.get(1)?,
        unit_id: r.get(2)?,
        run_id: r.get(3)?,
        ref_seq: r.get(4)?,
        kind: en(&r.get::<_, String>(5)?, EventKind::parse)?,
        actor: r.get(6)?,
        body: r.get(7)?,
        meta: parse_json(&r.get::<_, String>(8)?),
        created_at: r.get(9)?,
    })
}

const HOST_COLS: &str =
    "id, name, plugin_name, host_ref, repo, state, meta_json, created_at, updated_at";

fn host_row(r: &Row<'_>) -> rusqlite::Result<HostRecord> {
    Ok(HostRecord {
        id: r.get(0)?,
        name: r.get(1)?,
        plugin_name: r.get(2)?,
        host_ref: r.get(3)?,
        repo: r.get(4)?,
        state: en(&r.get::<_, String>(5)?, HostState::parse)?,
        meta: parse_json(&r.get::<_, String>(6)?),
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

const WSP_COLS: &str =
    "id, workstream_id, host_id, plugin_name, path, branch, base_sha, head_sha, state, created_at, updated_at";

fn wsp_row(r: &Row<'_>) -> rusqlite::Result<WorkspaceRecord> {
    Ok(WorkspaceRecord {
        id: r.get(0)?,
        workstream_id: r.get(1)?,
        host_id: r.get(2)?,
        plugin_name: r.get(3)?,
        path: r.get(4)?,
        branch: r.get(5)?,
        base_sha: r.get(6)?,
        head_sha: r.get(7)?,
        state: en(&r.get::<_, String>(8)?, WorkspaceState::parse)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

pub fn ws_by_id(conn: &Connection, id: i64) -> Result<Workstream> {
    conn.prepare_cached(&format!("SELECT {WS_COLS} FROM workstreams WHERE id = ?1"))?
        .query_row([id], ws_row)
        .optional()?
        .ok_or_else(|| Mu3Error::NotFound(format!("workstream id {id} not found")))
}

pub fn unit_by_id(conn: &Connection, id: i64) -> Result<Unit> {
    conn.prepare_cached(&format!("SELECT {UNIT_COLS} FROM units WHERE id = ?1"))?
        .query_row([id], unit_row)
        .optional()?
        .ok_or_else(|| Mu3Error::NotFound(format!("unit id {id} not found")))
}

fn unit_by_local(conn: &Connection, ws_id: i64, local_id: &str) -> Result<Unit> {
    conn.prepare_cached(&format!(
        "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND local_id = ?2"
    ))?
    .query_row(params![ws_id, local_id], unit_row)
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("unit '{local_id}' not found in workstream")))
}

fn find_run(conn: &Connection, run_id: &str) -> Result<Option<Run>> {
    Ok(conn
        .prepare_cached(&format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1"))?
        .query_row([run_id], run_row)
        .optional()?)
}

pub fn run_get(conn: &Connection, run_id: &str) -> Result<Run> {
    find_run(conn, run_id)?.ok_or_else(|| Mu3Error::NotFound(format!("run '{run_id}' not found")))
}

pub fn require_ws_open(ws: &Workstream) -> Result<()> {
    match ws.status {
        WorkstreamStatus::Open => Ok(()),
        WorkstreamStatus::Closed => Err(refuse(
            "WORKSTREAM_CLOSED",
            format!("workstream '{}' is closed; reopen it first", ws.name),
            json!({ "workstream": ws.name, "status": "closed" }),
        )),
        WorkstreamStatus::Archived => require_ws_not_archived(ws),
    }
}

/// Archived workstreams take no more events, so nothing that logs one may start on them.
pub fn require_ws_not_archived(ws: &Workstream) -> Result<()> {
    if ws.status == WorkstreamStatus::Archived {
        return Err(refuse(
            "WORKSTREAM_ARCHIVED",
            format!(
                "workstream '{}' is archived; reopen it first (ws reopen)",
                ws.name
            ),
            json!({ "workstream": ws.name, "status": "archived" }),
        ));
    }
    Ok(())
}

pub fn require_unit_not_done(unit: &Unit, action: &str) -> Result<()> {
    if unit.status == UnitStatus::Done {
        return Err(refuse(
            "UNIT_DONE",
            format!(
                "unit '{}' is done; {action} refused until it is reopened (unit state <id> open)",
                unit.local_id
            ),
            json!({ "unit": unit.local_id, "action": action }),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn log_event(
    conn: &Connection,
    ws_id: i64,
    unit_id: Option<i64>,
    run_id: Option<&str>,
    kind: EventKind,
    actor: &str,
    body: &str,
    meta: &Value,
    ref_seq: Option<i64>,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO events (workstream_id, unit_id, run_id, ref_seq, kind, actor, body, meta_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            ws_id,
            unit_id,
            run_id,
            ref_seq,
            kind.as_str(),
            actor,
            body,
            serde_json::to_string(meta)?,
            now_utc()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn log_mutation(
    conn: &Connection,
    ws_id: i64,
    unit_id: Option<i64>,
    run_id: Option<&str>,
    body: &str,
    meta: Value,
) -> Result<i64> {
    log_event(
        conn,
        ws_id,
        unit_id,
        run_id,
        EventKind::Mutation,
        "mu3",
        body,
        &meta,
        None,
    )
}
