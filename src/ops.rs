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

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn refuse(code: &'static str, message: impl Into<String>, details: Value) -> Mu3Error {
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

fn ws_by_id(conn: &Connection, id: i64) -> Result<Workstream> {
    conn.query_row(
        &format!("SELECT {WS_COLS} FROM workstreams WHERE id = ?1"),
        [id],
        ws_row,
    )
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("workstream id {id} not found")))
}

fn unit_by_id(conn: &Connection, id: i64) -> Result<Unit> {
    conn.query_row(
        &format!("SELECT {UNIT_COLS} FROM units WHERE id = ?1"),
        [id],
        unit_row,
    )
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("unit id {id} not found")))
}

fn unit_by_local(conn: &Connection, ws_id: i64, local_id: &str) -> Result<Unit> {
    conn.query_row(
        &format!("SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND local_id = ?2"),
        params![ws_id, local_id],
        unit_row,
    )
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("unit '{local_id}' not found in workstream")))
}

fn find_run(conn: &Connection, run_id: &str) -> Result<Option<Run>> {
    Ok(conn
        .query_row(
            &format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1"),
            [run_id],
            run_row,
        )
        .optional()?)
}

fn require_run(conn: &Connection, run_id: &str) -> Result<Run> {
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
        WorkstreamStatus::Archived => Err(refuse(
            "WORKSTREAM_ARCHIVED",
            format!(
                "workstream '{}' is archived; reopen it first (ws reopen)",
                ws.name
            ),
            json!({ "workstream": ws.name, "status": "archived" }),
        )),
    }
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

fn log_mutation(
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

// ---------------------------------------------------------------------------
// Workstreams
// ---------------------------------------------------------------------------

pub fn ws_init(
    conn: &Connection,
    name: &str,
    repo: Option<&str>,
    base_ref: &str,
    target_ref: &str,
    stop_rule: Option<&str>,
) -> Result<Workstream> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Mu3Error::InvalidInput(
            "workstream name must be non-empty and contain no whitespace".into(),
        ));
    }
    if base_ref.trim().is_empty() {
        return Err(Mu3Error::InvalidInput("base_ref must not be empty".into()));
    }
    crate::git::validate_target_ref(target_ref)?;
    let tx = begin(conn)?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM workstreams WHERE name = ?1)",
        [name],
        |r| r.get(0),
    )?;
    if exists {
        return Err(refuse(
            "WORKSTREAM_EXISTS",
            format!("workstream '{name}' already exists"),
            json!({ "workstream": name }),
        ));
    }
    let now = now_utc();
    tx.execute(
        "INSERT INTO workstreams (name, repo, base_ref, target_ref, stop_rule, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6, ?6)",
        params![name, repo, base_ref, target_ref, stop_rule, now],
    )?;
    let id = tx.last_insert_rowid();
    let ws = ws_by_id(&tx, id)?;
    tx.commit()?;
    Ok(ws)
}

pub fn ws_get(conn: &Connection, name: &str) -> Result<Workstream> {
    conn.query_row(
        &format!("SELECT {WS_COLS} FROM workstreams WHERE name = ?1"),
        [name],
        ws_row,
    )
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("workstream '{name}' not found")))
}

/// Lists workstreams ordered by id; `archived` ones are excluded unless
/// `include_archived`.
pub fn ws_list(conn: &Connection, include_archived: bool) -> Result<Vec<Workstream>> {
    let sql = if include_archived {
        format!("SELECT {WS_COLS} FROM workstreams ORDER BY id")
    } else {
        format!("SELECT {WS_COLS} FROM workstreams WHERE status <> 'archived' ORDER BY id")
    };
    let mut stmt = conn.prepare(&sql)?;
    qall(&mut stmt, [], ws_row)
}

fn set_ws_status(conn: &Connection, ws_id: i64, status: WorkstreamStatus) -> Result<()> {
    conn.execute(
        "UPDATE workstreams SET status = ?2, updated_at = ?3 WHERE id = ?1",
        params![ws_id, status.as_str(), now_utc()],
    )?;
    Ok(())
}

/// Options for guarded transitions (`ws close`, `unit state <id> done`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GuardOpts<'a> {
    pub dry_run: bool,
    pub force: bool,
    pub reason: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WsCloseOutcome {
    pub workstream: Workstream,
    pub dry_run: bool,
    pub forced: bool,
    pub closed: bool,
    pub would_pass: bool,
    pub violations: Vec<Violation>,
}

/// Collects `(unit, run)` landing targets and the violations that can be
/// derived from the database alone for `ws close`.
fn ws_db_checks(conn: &Connection, ws: &Workstream) -> Result<DbChecks> {
    let mut out = Vec::new();
    let mut targets = Vec::new();

    let mut stmt = conn.prepare(
        "SELECT local_id, status FROM units
         WHERE workstream_id = ?1 AND status NOT IN ('done','rejected','wontfix') ORDER BY id",
    )?;
    let open: Vec<Value> = qall(&mut stmt, [ws.id], |r| {
        Ok(json!({ "unit": r.get::<_, String>(0)?, "status": r.get::<_, String>(1)? }))
    })?;
    if !open.is_empty() {
        out.push(viol(
            "UNITS_NOT_TERMINAL",
            format!("{} unit(s) are not done/rejected/wontfix", open.len()),
            json!({ "units": open }),
        ));
    }

    let mut stmt = conn.prepare(&format!(
        "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND status = 'done' AND deliverable = 'code' ORDER BY id"
    ))?;
    let done_code = qall(&mut stmt, [ws.id], unit_row)?;
    for u in done_code {
        match valid_current_run(conn, &u)? {
            Ok(run) => targets.push((u, run)),
            Err(why) => out.push(viol(
                "LANDING_NOT_SOLID",
                format!(
                    "done code unit '{}' has no valid current run: {why}",
                    u.local_id
                ),
                json!({ "unit": u.local_id, "reason": why }),
            )),
        }
    }

    // Every in-flight run blocks close, whether or not it is attached to a unit (a unit that
    // was rejected/wontfix'd with a live run would otherwise escape the guard).
    let mut stmt = conn.prepare(
        "SELECT id, status, unit_id FROM runs WHERE workstream_id = ?1
         AND status IN ('reserved','running','unknown') ORDER BY created_at, id",
    )?;
    let inflight: Vec<(Value, bool)> = qall(&mut stmt, [ws.id], |r| {
        let unit_id: Option<i64> = r.get(2)?;
        Ok((
            json!({ "run": r.get::<_, String>(0)?, "status": r.get::<_, String>(1)?, "unit_id": unit_id }),
            unit_id.is_none(),
        ))
    })?;
    let (standalone, attached): (Vec<_>, Vec<_>) = inflight.into_iter().partition(|(_, s)| *s);
    if !standalone.is_empty() {
        out.push(viol(
            "STANDALONE_RUNS_IN_FLIGHT",
            format!(
                "{} standalone run(s) are reserved/running/unknown",
                standalone.len()
            ),
            json!({ "runs": standalone.into_iter().map(|(v, _)| v).collect::<Vec<_>>() }),
        ));
    }
    if !attached.is_empty() {
        out.push(viol(
            "RUNS_IN_FLIGHT",
            format!(
                "{} unit run(s) are reserved/running/unknown",
                attached.len()
            ),
            json!({ "runs": attached.into_iter().map(|(v, _)| v).collect::<Vec<_>>() }),
        ));
    }
    let mut stmt = conn.prepare(
        "SELECT id, kind, wave FROM runs WHERE workstream_id = ?1 AND unit_id IS NULL
         AND status = 'done' AND disposition IS NULL
         AND (kind = 'explore' OR (kind = 'work' AND wave IS NOT NULL)) ORDER BY created_at, id",
    )?;
    let undisposed: Vec<Value> = qall(&mut stmt, [ws.id], |r| {
        Ok(json!({
            "run": r.get::<_, String>(0)?,
            "kind": r.get::<_, String>(1)?,
            "wave": r.get::<_, Option<String>>(2)?,
        }))
    })?;
    if !undisposed.is_empty() {
        out.push(viol(
            "UNDISPOSED_ARMS",
            format!(
                "{} standalone arm run(s) have no disposition",
                undisposed.len()
            ),
            json!({ "runs": undisposed }),
        ));
    }
    Ok((out, targets))
}

/// Database-derived violations plus the `(unit, run)` landing targets to re-check live.
type DbChecks = (Vec<Violation>, Vec<(Unit, Run)>);

type TargetKey = (i64, String, Option<String>);

fn target_keys(targets: &[(Unit, Run)]) -> Vec<TargetKey> {
    targets
        .iter()
        .map(|(u, r)| (u.id, r.id.clone(), r.head_sha.clone()))
        .collect()
}

fn run_landing_checks<F>(targets: &[(Unit, Run)], f: &mut F) -> Vec<Violation>
where
    F: FnMut(&Unit, &Run) -> Result<bool>,
{
    let mut out = Vec::new();
    for (u, r) in targets {
        match f(u, r) {
            Ok(true) => {}
            Ok(false) => out.push(viol(
                "LANDING_NOT_SOLID",
                format!(
                    "live landing check for unit '{}' run {} is not solid (landed|attested)",
                    u.local_id, r.id
                ),
                json!({ "unit": u.local_id, "run": r.id, "head_sha": r.head_sha }),
            )),
            Err(e) => out.push(viol(
                "LANDING_CHECK_FAILED",
                format!(
                    "live landing check for unit '{}' run {} failed: {e}",
                    u.local_id, r.id
                ),
                json!({ "unit": u.local_id, "run": r.id, "error_code": e.code() }),
            )),
        }
    }
    out
}

fn stale_guard() -> Mu3Error {
    refuse(
        "STALE_GUARD",
        "coordination state changed while the guard was being evaluated; retry",
        json!({}),
    )
}

pub fn ws_close<F>(
    conn: &Connection,
    name: &str,
    opts: GuardOpts<'_>,
    mut live_landing_solid: F,
) -> Result<WsCloseOutcome>
where
    F: FnMut(&Unit, &Run) -> Result<bool>,
{
    let reason = trimmed(opts.reason);
    if opts.force && reason.is_none() {
        return Err(refuse(
            "REASON_REQUIRED",
            "ws close --force requires a non-empty --reason",
            json!({}),
        ));
    }
    let ws = ws_get(conn, name)?;
    require_ws_open(&ws)?;

    // External checks happen outside BEGIN IMMEDIATE.
    let (mut violations, targets) = ws_db_checks(conn, &ws)?;
    let keys = target_keys(&targets);
    violations.extend(run_landing_checks(&targets, &mut live_landing_solid));

    if opts.dry_run {
        return Ok(WsCloseOutcome {
            would_pass: violations.is_empty(),
            workstream: ws,
            dry_run: true,
            forced: false,
            closed: false,
            violations,
        });
    }
    if !violations.is_empty() && !opts.force {
        return Err(guard_error("ws close", &violations));
    }

    let tx = begin(conn)?;
    let ws = ws_by_id(&tx, ws.id)?;
    require_ws_open(&ws)?;
    let (db2, targets2) = ws_db_checks(&tx, &ws)?;
    if target_keys(&targets2) != keys {
        return Err(stale_guard());
    }
    // Landing violations observed earlier remain valid (targets are identical);
    // every other violation is recomputed from the transactionally-read state.
    let mut final_v = db2;
    final_v.extend(
        violations
            .iter()
            .filter(|v| {
                (v.code == "LANDING_NOT_SOLID" && v.details.get("run").is_some())
                    || v.code == "LANDING_CHECK_FAILED"
            })
            .cloned(),
    );
    if !final_v.is_empty() && !opts.force {
        return Err(guard_error("ws close", &final_v));
    }
    let forced = !final_v.is_empty();
    if forced {
        log_mutation(
            &tx,
            ws.id,
            None,
            None,
            &format!(
                "ws close forced past Close Guard: {}",
                reason.unwrap_or_default()
            ),
            json!({ "op": "ws_close_force", "reason": reason, "violations": final_v }),
        )?;
    }
    set_ws_status(&tx, ws.id, WorkstreamStatus::Closed)?;
    log_mutation(
        &tx,
        ws.id,
        None,
        None,
        "workstream closed",
        json!({ "op": "ws_close", "forced": forced }),
    )?;
    let ws = ws_by_id(&tx, ws.id)?;
    tx.commit()?;
    Ok(WsCloseOutcome {
        workstream: ws,
        dry_run: false,
        forced,
        closed: true,
        would_pass: !forced,
        violations: final_v,
    })
}

/// Reopens a `closed` or `archived` workstream (required before any mutation of it).
pub fn ws_reopen(conn: &Connection, name: &str, reason: &str) -> Result<Workstream> {
    let reason = need_reason(Some(reason), "ws reopen")?;
    let tx = begin(conn)?;
    let ws = ws_get(&tx, name)?;
    if !matches!(
        ws.status,
        WorkstreamStatus::Closed | WorkstreamStatus::Archived
    ) {
        return Err(refuse(
            "WORKSTREAM_NOT_CLOSED",
            format!(
                "workstream '{name}' is {}, not closed or archived",
                ws.status
            ),
            json!({ "workstream": name, "status": ws.status }),
        ));
    }
    set_ws_status(&tx, ws.id, WorkstreamStatus::Open)?;
    log_mutation(
        &tx,
        ws.id,
        None,
        None,
        &format!("workstream reopened: {reason}"),
        json!({ "op": "ws_reopen", "reason": reason }),
    )?;
    let ws = ws_by_id(&tx, ws.id)?;
    tx.commit()?;
    Ok(ws)
}

pub fn ws_archive(conn: &Connection, name: &str) -> Result<Workstream> {
    let tx = begin(conn)?;
    let ws = ws_get(&tx, name)?;
    if ws.status == WorkstreamStatus::Archived {
        return Err(refuse(
            "WORKSTREAM_ARCHIVED",
            format!("workstream '{name}' is already archived"),
            json!({ "workstream": name }),
        ));
    }
    if ws.status != WorkstreamStatus::Closed {
        // Archiving is only for completed (closed) workstreams; an open one must pass the
        // Close Guard via `ws close` first so it cannot be hidden with work outstanding.
        return Err(refuse(
            "WORKSTREAM_NOT_CLOSED",
            format!(
                "workstream '{name}' is {}; close it (ws close) before archiving",
                ws.status
            ),
            json!({ "workstream": name, "status": ws.status }),
        ));
    }
    set_ws_status(&tx, ws.id, WorkstreamStatus::Archived)?;
    log_mutation(
        &tx,
        ws.id,
        None,
        None,
        &format!("workstream archived (was {})", ws.status),
        json!({ "op": "ws_archive", "from": ws.status }),
    )?;
    let ws = ws_by_id(&tx, ws.id)?;
    tx.commit()?;
    Ok(ws)
}

// ---------------------------------------------------------------------------
// Units & DAG
// ---------------------------------------------------------------------------

pub fn unit_add(
    conn: &Connection,
    ws_name: &str,
    local_id: &str,
    title: &str,
    kind: UnitKind,
    deliverable: Option<Deliverable>,
    target_placement: Option<&str>,
) -> Result<Unit> {
    let (unit, _) = unit_add_with_edges(
        conn,
        ws_name,
        local_id,
        title,
        kind,
        deliverable,
        target_placement,
        &[],
        &[],
    )?;
    Ok(unit)
}

/// Atomically adds a unit plus optional `--after` (`blocker -> new`) and `--before`
/// (`new -> blocked`) edges in a single `BEGIN IMMEDIATE` transaction.
#[allow(clippy::too_many_arguments)]
pub fn unit_add_with_edges(
    conn: &Connection,
    ws_name: &str,
    local_id: &str,
    title: &str,
    kind: UnitKind,
    deliverable: Option<Deliverable>,
    target_placement: Option<&str>,
    after: &[String],
    before: &[String],
) -> Result<(Unit, Vec<EdgeOutcome>)> {
    let local_id = local_id.trim();
    if local_id.is_empty()
        || local_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Mu3Error::InvalidInput(
            "unit id must be non-empty and contain no whitespace".into(),
        ));
    }
    if title.trim().is_empty() {
        return Err(Mu3Error::InvalidInput(
            "unit title must not be empty".into(),
        ));
    }
    if let Some(p) = target_placement {
        if Placement::parse(p).is_none() {
            return Err(Mu3Error::InvalidInput(format!(
                "invalid target_placement '{p}' (local|remote_workspace|remote_loop)"
            )));
        }
    }
    let deliverable = deliverable.unwrap_or_else(|| kind.default_deliverable());
    let tx = begin(conn)?;
    let ws = ws_get(&tx, ws_name)?;
    require_ws_open(&ws)?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM units WHERE workstream_id = ?1 AND local_id = ?2)",
        params![ws.id, local_id],
        |r| r.get(0),
    )?;
    if exists {
        return Err(refuse(
            "UNIT_EXISTS",
            format!("unit '{local_id}' already exists in workstream '{ws_name}'"),
            json!({ "unit": local_id }),
        ));
    }
    let now = now_utc();
    tx.execute(
        "INSERT INTO units (workstream_id, local_id, title, kind, deliverable, status, target_placement, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6, ?7, ?7)",
        params![ws.id, local_id, title, kind.as_str(), deliverable.as_str(), target_placement, now],
    )?;
    let unit = unit_by_id(&tx, tx.last_insert_rowid())?;
    let mut edges = Vec::with_capacity(after.len() + before.len());
    for blocker in after {
        edges.push(add_edge_in_tx(&tx, &ws, blocker, &unit.local_id, false)?);
    }
    for blocked in before {
        edges.push(add_edge_in_tx(&tx, &ws, &unit.local_id, blocked, false)?);
    }
    tx.commit()?;
    Ok((unit, edges))
}

pub fn unit_get(conn: &Connection, ws_name: &str, local_id: &str) -> Result<Unit> {
    let ws = ws_get(conn, ws_name)?;
    unit_by_local(conn, ws.id, local_id)
}

pub fn unit_list(
    conn: &Connection,
    ws_name: &str,
    status: Option<UnitStatus>,
) -> Result<Vec<Unit>> {
    let ws = ws_get(conn, ws_name)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND (?2 IS NULL OR status = ?2) ORDER BY id"
    ))?;
    qall(
        &mut stmt,
        params![ws.id, status.map(|s| s.as_str())],
        unit_row,
    )
}

/// A DAG edge expressed with unit `local_id`s.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EdgeView {
    pub blocker: String,
    pub blocked: String,
}

pub fn edge_list(conn: &Connection, ws_name: &str) -> Result<Vec<EdgeView>> {
    let ws = ws_get(conn, ws_name)?;
    edge_views(conn, ws.id)
}

fn edge_views(conn: &Connection, ws_id: i64) -> Result<Vec<EdgeView>> {
    let mut stmt = conn.prepare(
        "SELECT b.local_id, d.local_id FROM edges e
         JOIN units b ON b.id = e.blocker_id JOIN units d ON d.id = e.blocked_id
         WHERE e.workstream_id = ?1 ORDER BY e.blocker_id, e.blocked_id",
    )?;
    qall(&mut stmt, [ws_id], |r| {
        Ok(EdgeView {
            blocker: r.get(0)?,
            blocked: r.get(1)?,
        })
    })
}

pub fn unit_set_deliverable(
    conn: &Connection,
    ws_name: &str,
    local_id: &str,
    deliverable: Deliverable,
    reason: Option<&str>,
) -> Result<Unit> {
    let tx = begin(conn)?;
    let ws = ws_get(&tx, ws_name)?;
    require_ws_open(&ws)?;
    let unit = unit_by_local(&tx, ws.id, local_id)?;
    require_unit_not_done(&unit, "changing deliverable")?;
    if unit.deliverable != deliverable {
        tx.execute(
            "UPDATE units SET deliverable = ?2, updated_at = ?3 WHERE id = ?1",
            params![unit.id, deliverable.as_str(), now_utc()],
        )?;
        log_mutation(
            &tx,
            ws.id,
            Some(unit.id),
            None,
            &format!(
                "unit '{}' deliverable {} -> {}{}",
                unit.local_id,
                unit.deliverable,
                deliverable,
                trimmed(reason)
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ),
            json!({
                "op": "set_deliverable",
                "from": unit.deliverable,
                "to": deliverable,
                "reason": trimmed(reason),
            }),
        )?;
    }
    let unit = unit_by_id(&tx, unit.id)?;
    tx.commit()?;
    Ok(unit)
}

/// Local ids of `done` units directly blocked by `unit_id`.
fn done_dependents(conn: &Connection, unit_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT local_id FROM units WHERE status = 'done'
         AND id IN (SELECT blocked_id FROM edges WHERE blocker_id = ?1) ORDER BY id",
    )?;
    qall(&mut stmt, [unit_id], |r| r.get(0))
}

fn refuse_dependent_done(unit: &Unit, deps: Vec<String>) -> Mu3Error {
    refuse(
        "DEPENDENT_DONE",
        format!(
            "unit '{}' is a blocker of done unit(s) {:?}; reopen those dependents first",
            unit.local_id, deps
        ),
        json!({ "unit": unit.local_id, "done_dependents": deps }),
    )
}

#[derive(Debug, Clone, Serialize)]
pub struct EdgeOutcome {
    pub blocker: String,
    pub blocked: String,
    /// `false` when the edge already existed (idempotent no-op).
    pub created: bool,
    /// `true` when `reopen` moved a `done` blocked unit back to `open`.
    pub reopened: bool,
}

fn add_edge_in_tx(
    tx: &rusqlite::Transaction<'_>,
    ws: &Workstream,
    blocker_local_id: &str,
    blocked_local_id: &str,
    reopen: bool,
) -> Result<EdgeOutcome> {
    let blocker = unit_by_local(tx, ws.id, blocker_local_id)?;
    let blocked = unit_by_local(tx, ws.id, blocked_local_id)?;
    if blocker.id == blocked.id {
        return Err(refuse(
            "EDGE_SELF_LOOP",
            "a unit cannot block itself",
            json!({ "unit": blocker.local_id }),
        ));
    }
    if blocker.workstream_id != blocked.workstream_id {
        return Err(refuse(
            "EDGE_CROSS_WORKSTREAM",
            "edges must stay within one workstream",
            json!({}),
        ));
    }
    let existing: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM edges WHERE workstream_id=?1 AND blocker_id=?2 AND blocked_id=?3)",
        params![ws.id, blocker.id, blocked.id],
        |r| r.get(0),
    )?;
    if existing {
        return Ok(EdgeOutcome {
            blocker: blocker.local_id,
            blocked: blocked.local_id,
            created: false,
            reopened: false,
        });
    }

    // Cycle detection: adding blocker->blocked closes a cycle iff `blocker` is
    // already reachable from `blocked` following blocker->blocked edges.
    let mut seen: HashSet<i64> = HashSet::new();
    let mut queue: VecDeque<i64> = VecDeque::new();
    queue.push_back(blocked.id);
    seen.insert(blocked.id);
    let mut stmt =
        tx.prepare("SELECT blocked_id FROM edges WHERE workstream_id = ?1 AND blocker_id = ?2")?;
    while let Some(cur) = queue.pop_front() {
        let next: Vec<i64> = qall(&mut stmt, params![ws.id, cur], |r| r.get(0))?;
        for n in next {
            if n == blocker.id {
                return Err(refuse(
                    "EDGE_CYCLE",
                    format!(
                        "edge '{}' -> '{}' would create a dependency cycle",
                        blocker.local_id, blocked.local_id
                    ),
                    json!({ "blocker": blocker.local_id, "blocked": blocked.local_id }),
                ));
            }
            if seen.insert(n) {
                queue.push_back(n);
            }
        }
    }
    drop(stmt);

    let mut reopened = false;
    if blocked.status == UnitStatus::Done {
        if !reopen {
            return Err(refuse(
                "UNIT_DONE",
                format!(
                    "unit '{}' is done; adding a blocker is refused (pass --reopen to reopen it)",
                    blocked.local_id
                ),
                json!({ "unit": blocked.local_id, "blocker": blocker.local_id }),
            ));
        }
        let deps = done_dependents(tx, blocked.id)?;
        if !deps.is_empty() {
            return Err(refuse_dependent_done(&blocked, deps));
        }
        tx.execute(
            "UPDATE units SET status = 'open', updated_at = ?2 WHERE id = ?1",
            params![blocked.id, now_utc()],
        )?;
        log_mutation(
            tx,
            ws.id,
            Some(blocked.id),
            None,
            &format!(
                "unit '{}' reopened to add blocker '{}'",
                blocked.local_id, blocker.local_id
            ),
            json!({ "op": "edge_reopen", "blocker": blocker.local_id, "blocked": blocked.local_id }),
        )?;
        reopened = true;
    }
    tx.execute(
        "INSERT INTO edges (workstream_id, blocker_id, blocked_id) VALUES (?1, ?2, ?3)",
        params![ws.id, blocker.id, blocked.id],
    )?;
    Ok(EdgeOutcome {
        blocker: blocker.local_id,
        blocked: blocked.local_id,
        created: true,
        reopened,
    })
}

/// Adds `blocker -> blocked` (`blocked` waits for `blocker`).
pub fn unit_edge(
    conn: &Connection,
    ws_name: &str,
    blocker_local_id: &str,
    blocked_local_id: &str,
    reopen: bool,
) -> Result<EdgeOutcome> {
    let tx = begin(conn)?;
    let ws = ws_get(&tx, ws_name)?;
    require_ws_open(&ws)?;
    let outcome = add_edge_in_tx(&tx, &ws, blocker_local_id, blocked_local_id, reopen)?;
    tx.commit()?;
    Ok(outcome)
}

pub fn unit_unedge(
    conn: &Connection,
    ws_name: &str,
    blocker_local_id: &str,
    blocked_local_id: &str,
    reason: &str,
) -> Result<EdgeView> {
    let reason = need_reason(Some(reason), "unit unedge")?;
    let tx = begin(conn)?;
    let ws = ws_get(&tx, ws_name)?;
    require_ws_open(&ws)?;
    let blocker = unit_by_local(&tx, ws.id, blocker_local_id)?;
    let blocked = unit_by_local(&tx, ws.id, blocked_local_id)?;
    require_unit_not_done(&blocked, "removing a blocker edge")?;
    let n = tx.execute(
        "DELETE FROM edges WHERE workstream_id=?1 AND blocker_id=?2 AND blocked_id=?3",
        params![ws.id, blocker.id, blocked.id],
    )?;
    if n == 0 {
        return Err(Mu3Error::NotFound(format!(
            "edge '{}' -> '{}' does not exist",
            blocker.local_id, blocked.local_id
        )));
    }
    log_mutation(
        &tx,
        ws.id,
        Some(blocked.id),
        None,
        &format!(
            "edge '{}' -> '{}' removed: {reason}",
            blocker.local_id, blocked.local_id
        ),
        json!({
            "op": "unedge",
            "blocker": blocker.local_id,
            "blocked": blocked.local_id,
            "blocker_status": blocker.status,
            "reason": reason,
        }),
    )?;
    tx.commit()?;
    Ok(EdgeView {
        blocker: blocker.local_id,
        blocked: blocked.local_id,
    })
}

/// Returns the unit's `current_run_id` run if it satisfies the invariant
/// (`done`, `kind='work'`, same unit, disposition not `dropped`/`deferred`);
/// otherwise a human-readable reason.
fn valid_current_run(conn: &Connection, unit: &Unit) -> Result<std::result::Result<Run, String>> {
    let Some(rid) = unit.current_run_id.as_deref() else {
        return Ok(Err("current_run_id is NULL".into()));
    };
    let Some(run) = find_run(conn, rid)? else {
        return Ok(Err(format!("current run {rid} does not exist")));
    };
    if run.status != RunStatus::Done || run.kind != RunKind::Work || run.unit_id != Some(unit.id) {
        return Ok(Err(format!(
            "current run {rid} is not a done work run of this unit (status={}, kind={})",
            run.status, run.kind
        )));
    }
    if matches!(
        run.disposition,
        Some(Disposition::Dropped) | Some(Disposition::Deferred)
    ) {
        return Ok(Err(format!(
            "current run {rid} was dispositioned {}",
            run.disposition.map(|d| d.as_str()).unwrap_or("")
        )));
    }
    Ok(Ok(run))
}

/// Close Guard conditions 1-5 (database only) plus the `(unit, run)` landing
/// targets for condition 6.
fn unit_db_checks(conn: &Connection, unit: &Unit) -> Result<DbChecks> {
    let mut out = Vec::new();
    let mut targets = Vec::new();

    // 1. direct blockers must be satisfied (parked still blocks).
    let mut stmt = conn.prepare(
        "SELECT local_id, status FROM units WHERE status NOT IN ('done','rejected','wontfix')
         AND id IN (SELECT blocker_id FROM edges WHERE blocked_id = ?1) ORDER BY id",
    )?;
    let blockers: Vec<Value> = qall(&mut stmt, [unit.id], |r| {
        Ok(json!({ "unit": r.get::<_, String>(0)?, "status": r.get::<_, String>(1)? }))
    })?;
    if !blockers.is_empty() {
        out.push(viol(
            "BLOCKERS_UNSATISFIED",
            format!(
                "{} direct blocker(s) are not done/rejected/wontfix",
                blockers.len()
            ),
            json!({ "blockers": blockers }),
        ));
    }

    // 2. no in-flight runs.
    let mut stmt = conn.prepare(
        "SELECT id, status FROM runs WHERE unit_id = ?1 AND status IN ('reserved','running','unknown') ORDER BY created_at, id",
    )?;
    let inflight: Vec<Value> = qall(&mut stmt, [unit.id], |r| {
        Ok(json!({ "run": r.get::<_, String>(0)?, "status": r.get::<_, String>(1)? }))
    })?;
    if !inflight.is_empty() {
        out.push(viol(
            "RUNS_IN_FLIGHT",
            format!("{} run(s) are reserved/running/unknown", inflight.len()),
            json!({ "runs": inflight }),
        ));
    }

    // 3. no implicit drops.
    let mut stmt = conn.prepare(
        "SELECT id, kind, wave FROM runs WHERE unit_id = ?1 AND status = 'done' AND disposition IS NULL
         AND (kind = 'explore' OR (kind = 'work' AND wave IS NOT NULL)) ORDER BY created_at, id",
    )?;
    let undisposed: Vec<Value> = qall(&mut stmt, [unit.id], |r| {
        Ok(json!({
            "run": r.get::<_, String>(0)?,
            "kind": r.get::<_, String>(1)?,
            "wave": r.get::<_, Option<String>>(2)?,
        }))
    })?;
    if !undisposed.is_empty() {
        out.push(viol(
            "UNDISPOSED_ARMS",
            format!(
                "{} done arm run(s) have no disposition (no implicit drops)",
                undisposed.len()
            ),
            json!({ "runs": undisposed }),
        ));
    }

    // 4. code units need a valid current run.
    let mut subject_scope: Option<Option<String>> = None;
    if unit.deliverable == Deliverable::Code {
        match valid_current_run(conn, unit)? {
            Ok(run) => {
                subject_scope = Some(run.head_sha.clone());
                targets.push((unit.clone(), run));
            }
            Err(why) => out.push(viol(
                "NO_VALID_CURRENT_RUN",
                format!("code unit '{}': {why}", unit.local_id),
                json!({ "unit": unit.local_id, "current_run_id": unit.current_run_id, "reason": why }),
            )),
        }
    } else {
        subject_scope = Some(None);
    }

    // 5. un-superseded fail/refuted verdicts, scoped by subject_sha.
    if let Some(scope) = subject_scope {
        let mut stmt = conn.prepare(
            // A verdict with `subject_sha IS NULL` is not pinned to any commit, so for a code
            // unit it counts against the current run too (it must not silently escape).
            // A pass only supersedes a fail of the *same kind* (review pass <-> review fail,
            // refute confirmed <-> refute refuted) and of the same subject.
            "SELECT f.id, f.kind, f.verdict, f.settle_seq FROM runs f
             WHERE f.unit_id = ?1 AND (f.subject_sha IS ?2 OR f.subject_sha IS NULL)
               AND ((f.kind = 'review' AND f.verdict = 'fail') OR (f.kind = 'refute' AND f.verdict = 'refuted'))
               AND NOT EXISTS (
                 SELECT 1 FROM runs p WHERE p.unit_id = f.unit_id
                   AND (p.subject_sha IS ?2 OR (p.subject_sha IS NULL AND f.subject_sha IS NULL))
                   AND ((f.kind = 'review' AND p.kind = 'review' AND p.verdict = 'pass')
                     OR (f.kind = 'refute' AND p.kind = 'refute' AND p.verdict = 'confirmed'))
                   AND p.settle_seq > f.settle_seq)
             ORDER BY f.settle_seq, f.id",
        )?;
        let failing: Vec<Value> = qall(&mut stmt, params![unit.id, scope], |r| {
            Ok(json!({
                "run": r.get::<_, String>(0)?,
                "kind": r.get::<_, String>(1)?,
                "verdict": r.get::<_, String>(2)?,
                "settle_seq": r.get::<_, Option<i64>>(3)?,
            }))
        })?;
        if !failing.is_empty() {
            out.push(viol(
                "UNSUPERSEDED_FAIL_VERDICT",
                format!(
                    "{} fail/refuted verdict(s) not superseded by a later pass",
                    failing.len()
                ),
                json!({ "runs": failing, "subject_sha": scope }),
            ));
        }
    }

    // 6 (goal part). done code blockers of goal units must be solidly landed.
    if unit.kind == UnitKind::Goal {
        let mut stmt = conn.prepare(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE status = 'done' AND deliverable = 'code'
             AND id IN (SELECT blocker_id FROM edges WHERE blocked_id = ?1) ORDER BY id"
        ))?;
        let code_blockers = qall(&mut stmt, [unit.id], unit_row)?;
        for b in code_blockers {
            match valid_current_run(conn, &b)? {
                Ok(run) => targets.push((b, run)),
                Err(why) => out.push(viol(
                    "LANDING_NOT_SOLID",
                    format!(
                        "done code blocker '{}' has no valid current run: {why}",
                        b.local_id
                    ),
                    json!({ "unit": b.local_id, "reason": why }),
                )),
            }
        }
    }
    Ok((out, targets))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StateOpts<'a> {
    pub reason: Option<&'a str>,
    pub dry_run: bool,
    pub force: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnitStateOutcome {
    pub unit: Unit,
    pub from: UnitStatus,
    pub changed: bool,
    pub dry_run: bool,
    pub forced: bool,
    pub would_pass: bool,
    pub violations: Vec<Violation>,
}

/// Transitions a unit's status.
///
/// Transition to `done` runs the Close Guard (default-on; `dry_run` reports,
/// `force` + non-empty `reason` bypasses and is logged as a `mutation` event).
/// `live_landing_solid` is called outside any transaction for every
/// `(unit, run)` landing target (a `deliverable='code'` unit's
/// `current_run_id`, and for goals each `done` code blocker's current run).
pub fn unit_state<F>(
    conn: &Connection,
    ws_name: &str,
    local_id: &str,
    target: UnitStatus,
    opts: StateOpts<'_>,
    mut live_landing_solid: F,
) -> Result<UnitStateOutcome>
where
    F: FnMut(&Unit, &Run) -> Result<bool>,
{
    let reason = trimmed(opts.reason);
    let ws = ws_get(conn, ws_name)?;
    require_ws_open(&ws)?;
    let unit = unit_by_local(conn, ws.id, local_id)?;
    let from = unit.status;

    if matches!(target, UnitStatus::Rejected | UnitStatus::Wontfix) && reason.is_none() {
        return Err(refuse(
            "REASON_REQUIRED",
            format!("unit state {target} requires a non-empty --reason"),
            json!({ "unit": local_id, "status": target }),
        ));
    }
    if target == UnitStatus::Done && opts.force && reason.is_none() {
        return Err(refuse(
            "REASON_REQUIRED",
            "unit state done --force requires a non-empty --reason",
            json!({ "unit": local_id }),
        ));
    }
    // `--dry-run` on an already-done unit still evaluates the Close Guard below.
    if from == target && !(target == UnitStatus::Done && opts.dry_run) {
        return Ok(UnitStateOutcome {
            unit,
            from,
            changed: false,
            dry_run: opts.dry_run,
            forced: false,
            would_pass: true,
            violations: vec![],
        });
    }

    if target != UnitStatus::Done {
        let tx = begin(conn)?;
        let ws = ws_by_id(&tx, ws.id)?;
        require_ws_open(&ws)?;
        let unit = unit_by_id(&tx, unit.id)?;
        // Moving a blocker away from `done` (even to rejected/wontfix) would let done
        // dependents keep standing on a blocker that skipped the Close Guard.
        if !target.is_terminal() || unit.status == UnitStatus::Done {
            let deps = done_dependents(&tx, unit.id)?;
            if !deps.is_empty() {
                return Err(refuse_dependent_done(&unit, deps));
            }
        }
        if opts.dry_run {
            return Ok(UnitStateOutcome {
                unit,
                from,
                changed: false,
                dry_run: true,
                forced: false,
                would_pass: true,
                violations: vec![],
            });
        }
        tx.execute(
            "UPDATE units SET status = ?2, updated_at = ?3 WHERE id = ?1",
            params![unit.id, target.as_str(), now_utc()],
        )?;
        if matches!(target, UnitStatus::Rejected | UnitStatus::Wontfix)
            || unit.status == UnitStatus::Done
        {
            log_mutation(
                &tx,
                ws.id,
                Some(unit.id),
                None,
                &format!(
                    "unit '{}' {} -> {}{}",
                    unit.local_id,
                    unit.status,
                    target,
                    reason.map(|r| format!(": {r}")).unwrap_or_default()
                ),
                json!({ "op": "unit_state", "from": unit.status, "to": target, "reason": reason }),
            )?;
        }
        let unit = unit_by_id(&tx, unit.id)?;
        tx.commit()?;
        return Ok(UnitStateOutcome {
            unit,
            from,
            changed: true,
            dry_run: false,
            forced: false,
            would_pass: true,
            violations: vec![],
        });
    }

    // ---- target == Done: Close Guard ----
    // External (git) checks run outside BEGIN IMMEDIATE.
    let (mut violations, targets) = unit_db_checks(conn, &unit)?;
    let keys = target_keys(&targets);
    violations.extend(run_landing_checks(&targets, &mut live_landing_solid));

    if opts.dry_run {
        return Ok(UnitStateOutcome {
            unit,
            from,
            changed: false,
            dry_run: true,
            forced: false,
            would_pass: violations.is_empty(),
            violations,
        });
    }
    if !violations.is_empty() && !opts.force {
        return Err(guard_error("unit state done", &violations));
    }

    let tx = begin(conn)?;
    let ws = ws_by_id(&tx, ws.id)?;
    require_ws_open(&ws)?;
    let unit = unit_by_id(&tx, unit.id)?;
    if unit.status != from {
        return Err(stale_guard());
    }
    let (db2, targets2) = unit_db_checks(&tx, &unit)?;
    if target_keys(&targets2) != keys {
        return Err(stale_guard());
    }
    let mut final_v = db2;
    final_v.extend(violations.into_iter().filter(|v| {
        v.code == "LANDING_CHECK_FAILED"
            || (v.code == "LANDING_NOT_SOLID" && v.details.get("run").is_some())
    }));
    if !final_v.is_empty() && !opts.force {
        return Err(guard_error("unit state done", &final_v));
    }
    let forced = !final_v.is_empty();
    if forced {
        log_mutation(
            &tx,
            ws.id,
            Some(unit.id),
            None,
            &format!(
                "unit '{}' forced to done past Close Guard: {}",
                unit.local_id,
                reason.unwrap_or_default()
            ),
            json!({ "op": "unit_done_force", "reason": reason, "violations": final_v }),
        )?;
    }
    tx.execute(
        "UPDATE units SET status = 'done', updated_at = ?2 WHERE id = ?1",
        params![unit.id, now_utc()],
    )?;
    let unit = unit_by_id(&tx, unit.id)?;
    tx.commit()?;
    Ok(UnitStateOutcome {
        unit,
        from,
        changed: true,
        dry_run: false,
        forced,
        would_pass: !forced,
        violations: final_v,
    })
}

// ---------------------------------------------------------------------------
// Runs & waves
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RunReserve<'a> {
    pub ws_name: &'a str,
    pub unit_local_id: Option<&'a str>,
    pub wave: Option<&'a str>,
    pub kind: RunKind,
    pub placement: Placement,
    pub harness: Harness,
    pub host_id: Option<i64>,
    pub env_id: Option<&'a str>,
    pub workspace_id: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub subject_sha: Option<&'a str>,
    /// Observed by the caller at reserve time (resolved `target_ref`); never from user flags.
    pub base_sha: Option<&'a str>,
}

impl<'a> RunReserve<'a> {
    pub fn new(ws_name: &'a str, kind: RunKind) -> Self {
        Self {
            ws_name,
            unit_local_id: None,
            wave: None,
            kind,
            placement: Placement::Local,
            harness: Harness::Pi,
            host_id: None,
            env_id: None,
            workspace_id: None,
            provider: None,
            model: None,
            subject_sha: None,
            base_sha: None,
        }
    }
}

pub fn run_reserve(conn: &Connection, args: &RunReserve<'_>) -> Result<Run> {
    let tx = begin(conn)?;
    let ws = ws_get(&tx, args.ws_name)?;
    require_ws_open(&ws)?;
    let unit_id = match args.unit_local_id {
        Some(l) => {
            let u = unit_by_local(&tx, ws.id, l)?;
            require_unit_not_done(&u, "run reserve")?;
            Some(u.id)
        }
        None => None,
    };
    let id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO runs (id, workstream_id, unit_id, wave, workspace_id, kind, placement, harness, host_id, env_id,
                           provider, model, subject_sha, base_sha, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'reserved', ?15)",
        params![
            id,
            ws.id,
            unit_id,
            args.wave,
            args.workspace_id,
            args.kind.as_str(),
            args.placement.as_str(),
            args.harness.as_str(),
            args.host_id,
            args.env_id,
            args.provider,
            args.model,
            args.subject_sha,
            args.base_sha,
            now_utc()
        ],
    )?;
    let run = require_run(&tx, &id)?;
    tx.commit()?;
    Ok(run)
}

pub fn run_get(conn: &Connection, run_id: &str) -> Result<Run> {
    require_run(conn, run_id)
}

#[derive(Debug, Clone, Default)]
pub struct RunFilter<'a> {
    pub unit_local_id: Option<&'a str>,
    pub wave: Option<&'a str>,
    pub kind: Option<RunKind>,
    pub status: Option<RunStatus>,
}

pub fn run_list(conn: &Connection, ws_name: &str, filter: &RunFilter<'_>) -> Result<Vec<Run>> {
    let ws = ws_get(conn, ws_name)?;
    let unit_id = match filter.unit_local_id {
        Some(l) => Some(unit_by_local(conn, ws.id, l)?.id),
        None => None,
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {RUN_COLS} FROM runs WHERE workstream_id = ?1
           AND (?2 IS NULL OR unit_id = ?2) AND (?3 IS NULL OR wave = ?3)
           AND (?4 IS NULL OR kind = ?4) AND (?5 IS NULL OR status = ?5)
         ORDER BY created_at, rowid"
    ))?;
    qall(
        &mut stmt,
        params![
            ws.id,
            unit_id,
            filter.wave,
            filter.kind.map(|k| k.as_str()),
            filter.status.map(|s| s.as_str())
        ],
        run_row,
    )
}

/// Loads a run plus its workstream/unit and enforces the shared
/// "closed workstream / done unit" refusals for run mutations.
fn load_run_ctx(
    conn: &Connection,
    run_id: &str,
    action: &str,
) -> Result<(Workstream, Option<Unit>, Run)> {
    let run = require_run(conn, run_id)?;
    let ws = ws_by_id(conn, run.workstream_id)?;
    require_ws_open(&ws)?;
    let unit = match run.unit_id {
        Some(uid) => {
            let u = unit_by_id(conn, uid)?;
            require_unit_not_done(&u, action)?;
            Some(u)
        }
        None => None,
    };
    Ok((ws, unit, run))
}

#[derive(Debug, Clone, Default)]
pub struct RunBind<'a> {
    pub external_run_id: Option<&'a str>,
    pub external_thread_id: Option<&'a str>,
    pub session_ref: Option<&'a str>,
    /// Attached only while the run has no workspace yet (never rebinds).
    pub workspace_id: Option<&'a str>,
    pub worktree_path: Option<&'a str>,
    pub branch: Option<&'a str>,
    /// Observed by the caller (never taken from user flags). First write wins: a base
    /// already recorded (e.g. at `run reserve`) is never overwritten by a later bind.
    pub base_sha: Option<&'a str>,
    pub head_sha: Option<&'a str>,
    /// Optional actual harness/provider/model recorded once delegated.
    pub harness: Option<Harness>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
}

/// Binds a reserved run to its external identity and marks it `running`.
/// `None` fields keep their previous value. Allowed from `reserved|running|unknown`.
pub fn run_bind(conn: &Connection, run_id: &str, bind: &RunBind<'_>) -> Result<Run> {
    let tx = begin(conn)?;
    let (_ws, _unit, run) = load_run_ctx(&tx, run_id, "run bind")?;
    if !matches!(
        run.status,
        RunStatus::Reserved | RunStatus::Running | RunStatus::Unknown
    ) {
        return Err(refuse(
            "RUN_NOT_BINDABLE",
            format!(
                "run {run_id} is {}; only reserved|running|unknown runs can be bound",
                run.status
            ),
            json!({ "run": run_id, "status": run.status }),
        ));
    }
    let harness_str = bind.harness.as_ref().map(Harness::as_str);
    tx.execute(
        "UPDATE runs SET
           external_run_id = COALESCE(?2, external_run_id),
           external_thread_id = COALESCE(?3, external_thread_id),
           session_ref = COALESCE(?4, session_ref),
           worktree_path = COALESCE(?5, worktree_path),
           branch = COALESCE(?6, branch),
           base_sha = COALESCE(base_sha, ?7),
           head_sha = COALESCE(?8, head_sha),
           workspace_id = COALESCE(workspace_id, ?9),
           harness = COALESCE(?10, harness),
           provider = COALESCE(?11, provider),
           model = COALESCE(?12, model),
           status = 'running'
         WHERE id = ?1",
        params![
            run_id,
            bind.external_run_id,
            bind.external_thread_id,
            bind.session_ref,
            bind.worktree_path,
            bind.branch,
            bind.base_sha,
            bind.head_sha,
            bind.workspace_id,
            harness_str,
            bind.provider,
            bind.model
        ],
    )?;
    let run = require_run(&tx, run_id)?;
    tx.commit()?;
    Ok(run)
}

#[derive(Debug, Clone)]
pub struct RunSettle<'a> {
    /// One of `done|failed|cancelled|unknown`.
    pub status: RunStatus,
    pub verdict: Option<Verdict>,
    pub evidence: Option<&'a str>,
    pub summary: Option<&'a str>,
    /// Session/transcript locator (T3 thread id or `.jsonl` path) for `museum`.
    pub session_ref: Option<&'a str>,
    /// Observed by the caller at settle time.
    pub base_sha: Option<&'a str>,
    pub head_sha: Option<&'a str>,
    /// Result of the caller's `git diff base..head` non-emptiness check.
    /// Required (`Some(true)`) when settling a `kind='work'` run as `done` on a
    /// `deliverable='code'` unit.
    pub has_non_empty_diff: Option<bool>,
}

impl<'a> RunSettle<'a> {
    pub fn new(status: RunStatus) -> Self {
        Self {
            status,
            verdict: None,
            evidence: None,
            summary: None,
            session_ref: None,
            base_sha: None,
            head_sha: None,
            has_non_empty_diff: None,
        }
    }
}

fn verdict_allowed(kind: RunKind, v: Verdict) -> bool {
    match kind {
        RunKind::Work | RunKind::Explore => false,
        RunKind::Review => matches!(v, Verdict::Pass | Verdict::Fail),
        RunKind::Refute => matches!(
            v,
            Verdict::Confirmed | Verdict::Refuted | Verdict::Unverified
        ),
    }
}

pub fn run_settle(conn: &Connection, run_id: &str, s: &RunSettle<'_>) -> Result<Run> {
    if !matches!(
        s.status,
        RunStatus::Done | RunStatus::Failed | RunStatus::Cancelled | RunStatus::Unknown
    ) {
        return Err(Mu3Error::InvalidInput(format!(
            "run settle --status must be done|failed|cancelled|unknown, got '{}'",
            s.status
        )));
    }
    let tx = begin(conn)?;
    let (ws, unit, run) = load_run_ctx(&tx, run_id, "run settle")?;
    if !matches!(
        run.status,
        RunStatus::Reserved | RunStatus::Running | RunStatus::Unknown
    ) {
        return Err(refuse(
            "RUN_ALREADY_SETTLED",
            format!("run {run_id} is already {}", run.status),
            json!({ "run": run_id, "status": run.status }),
        ));
    }
    if let Some(v) = s.verdict {
        if !verdict_allowed(run.kind, v) {
            return Err(refuse(
                "VERDICT_KIND_MISMATCH",
                format!("verdict '{v}' is not valid for a {} run", run.kind),
                json!({ "run": run_id, "kind": run.kind, "verdict": v }),
            ));
        }
        if s.status != RunStatus::Done {
            return Err(refuse(
                "VERDICT_REQUIRES_DONE",
                "a verdict can only be recorded on a run settled as done",
                json!({ "run": run_id, "status": s.status }),
            ));
        }
    }
    if s.status == RunStatus::Done && run.kind == RunKind::Work {
        if let Some(u) = &unit {
            if u.deliverable == Deliverable::Code {
                match s.has_non_empty_diff {
                    Some(true) => {}
                    Some(false) => {
                        return Err(refuse(
                            "EMPTY_DIFF",
                            format!(
                                "work run {run_id} on code unit '{}' has an empty base..head diff",
                                u.local_id
                            ),
                            json!({ "run": run_id, "unit": u.local_id }),
                        ))
                    }
                    None => {
                        return Err(refuse(
                            "DIFF_UNVERIFIED",
                            format!(
                                "settling work run {run_id} as done on code unit '{}' requires the caller's non-empty-diff check",
                                u.local_id
                            ),
                            json!({ "run": run_id, "unit": u.local_id }),
                        ))
                    }
                }
            }
        }
    }

    if s.status == RunStatus::Done && run.kind == RunKind::Work && run.wave.is_none() {
        if let Some(u) = &unit {
            // A non-wave work run becomes the unit's `current_run_id`; never silently displace
            // an arm that was explicitly kept as the winner.
            let kept: Option<String> = tx
                .query_row(
                    "SELECT id FROM runs WHERE unit_id = ?1 AND kind = 'work' AND disposition = 'kept' AND id <> ?2 LIMIT 1",
                    params![u.id, run_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(k) = kept {
                return Err(refuse(
                    "WINNER_EXISTS",
                    format!(
                        "unit '{}' already has kept work run {k}; move it to dropped/deferred before settling another work run as done",
                        u.local_id
                    ),
                    json!({ "unit": u.local_id, "winner": k, "run": run_id }),
                ));
            }
        }
    }

    let terminal = s.status != RunStatus::Unknown;
    let settle_seq = if terminal {
        Some(log_event(
            &tx,
            ws.id,
            run.unit_id,
            Some(run_id),
            EventKind::Log,
            "mu3",
            &format!("run {run_id} settled as {}", s.status),
            &json!({ "op": "run_settle", "status": s.status, "verdict": s.verdict }),
            None,
        )?)
    } else {
        None
    };
    tx.execute(
        "UPDATE runs SET status = ?2, verdict = ?3, evidence = COALESCE(?4, evidence), summary = COALESCE(?5, summary),
           base_sha = COALESCE(?6, base_sha), head_sha = COALESCE(?7, head_sha),
           settle_seq = COALESCE(?8, settle_seq), finished_at = CASE WHEN ?8 IS NULL THEN finished_at ELSE ?9 END,
           session_ref = COALESCE(?10, session_ref)
         WHERE id = ?1",
        params![
            run_id,
            s.status.as_str(),
            s.verdict.map(|v| v.as_str()),
            s.evidence,
            s.summary,
            s.base_sha,
            s.head_sha,
            settle_seq,
            now_utc(),
            s.session_ref
        ],
    )?;
    if s.status == RunStatus::Done && run.kind == RunKind::Work && run.wave.is_none() {
        if let Some(uid) = run.unit_id {
            tx.execute(
                "UPDATE units SET current_run_id = ?2, updated_at = ?3 WHERE id = ?1",
                params![uid, run_id, now_utc()],
            )?;
        }
    }
    let run = require_run(&tx, run_id)?;
    tx.commit()?;
    Ok(run)
}

/// Most recent non-null `worktree_path` recorded on a local `work` run for `unit_id`
/// (excluding dropped/deferred arms and unrelated waves) for auto-carrying `--worktree`.
pub fn unit_latest_worktree(
    conn: &Connection,
    unit_id: i64,
    exclude_run_id: Option<&str>,
    wave: Option<&str>,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT worktree_path FROM runs
         WHERE unit_id = ?1
           AND kind = 'work'
           AND placement = 'local'
           AND worktree_path IS NOT NULL
           AND (disposition IS NULL OR disposition = 'kept')
           AND (?2 IS NULL OR id <> ?2)
           AND ((?3 IS NOT NULL AND wave = ?3)
                OR (?3 IS NULL AND (wave IS NULL OR disposition = 'kept')))
         ORDER BY rowid DESC LIMIT 1",
        params![unit_id, exclude_run_id, wave],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Re-observe a settled `work` run after an orchestrator-applied small fix in its worktree.
/// Keeps `base_sha` immutable, enforces the code-unit non-empty-diff invariant, updates
/// `head_sha` (and `branch`), and logs an audit event.
pub fn run_reobserve(
    conn: &Connection,
    run_id: &str,
    head_sha: &str,
    branch: Option<&str>,
    has_non_empty_diff: Option<bool>,
) -> Result<(Run, Option<String>)> {
    let tx = begin(conn)?;
    let (ws, unit, run) = load_run_ctx(&tx, run_id, "run reobserve")?;
    if run.kind != RunKind::Work {
        return Err(refuse(
            "REOBSERVE_NOT_WORK",
            format!(
                "only work runs can be reobserved (run {run_id} is {})",
                run.kind
            ),
            json!({ "run": run_id, "kind": run.kind }),
        ));
    }
    if run.status != RunStatus::Done {
        return Err(refuse(
            "RUN_NOT_DONE",
            format!(
                "only settled done work runs can be reobserved (run {run_id} is {})",
                run.status
            ),
            json!({ "run": run_id, "status": run.status }),
        ));
    }
    if let Some(u) = &unit {
        if u.deliverable == Deliverable::Code {
            match has_non_empty_diff {
                Some(true) => {}
                Some(false) => {
                    return Err(refuse(
                        "EMPTY_DIFF",
                        format!(
                            "reobserving work run {run_id} on code unit '{}' would leave an empty diff against base_sha",
                            u.local_id
                        ),
                        json!({
                            "run": run_id,
                            "unit": u.local_id,
                            "base_sha": run.base_sha,
                            "head_sha": head_sha,
                        }),
                    ));
                }
                None => {
                    return Err(refuse(
                        "DIFF_UNVERIFIED",
                        format!(
                            "reobserving work run {run_id} on code unit '{}' requires a non-empty-diff check",
                            u.local_id
                        ),
                        json!({ "run": run_id, "unit": u.local_id }),
                    ));
                }
            }
        }
    }
    let prev = run.head_sha.clone();
    tx.execute(
        "UPDATE runs SET head_sha = ?2, branch = COALESCE(?3, branch)
         WHERE id = ?1",
        params![run_id, head_sha, branch],
    )?;
    log_event(
        &tx,
        ws.id,
        run.unit_id,
        Some(run_id),
        EventKind::Log,
        "mu3",
        &format!(
            "run {run_id} reobserved head_sha {} -> {head_sha}",
            prev.as_deref().unwrap_or("<none>")
        ),
        &json!({ "op": "run_reobserve", "previous_head_sha": prev, "head_sha": head_sha }),
        None,
    )?;
    let updated = require_run(&tx, run_id)?;
    tx.commit()?;
    Ok((updated, prev))
}

/// Records a disposition for a `work|explore` run.
///
/// Callers run any worktree-cleanliness checks (`WORKTREE_GONE`,
/// `STATUS_UNOBSERVABLE`, dirty/untracked) *before* calling this.
pub fn run_dispose(
    conn: &Connection,
    run_id: &str,
    disposition: Disposition,
    reason: &str,
    redispose: bool,
) -> Result<Run> {
    let reason = need_reason(Some(reason), "run dispose")?;
    let tx = begin(conn)?;
    let (ws, unit, run) = load_run_ctx(&tx, run_id, "run dispose")?;
    if !matches!(run.kind, RunKind::Work | RunKind::Explore) {
        return Err(refuse(
            "DISPOSITION_NOT_APPLICABLE",
            format!(
                "{} runs do not take dispositions (only work|explore)",
                run.kind
            ),
            json!({ "run": run_id, "kind": run.kind }),
        ));
    }
    match disposition {
        Disposition::Kept if run.status != RunStatus::Done => {
            return Err(refuse(
                "DISPOSITION_STATUS",
                format!(
                    "'kept' requires status=done, run {run_id} is {}",
                    run.status
                ),
                json!({ "run": run_id, "status": run.status }),
            ))
        }
        Disposition::Dropped | Disposition::Deferred
            if !matches!(
                run.status,
                RunStatus::Done | RunStatus::Failed | RunStatus::Cancelled
            ) =>
        {
            return Err(refuse(
                "DISPOSITION_STATUS",
                format!(
                    "'{disposition}' requires status done|failed|cancelled, run {run_id} is {}",
                    run.status
                ),
                json!({ "run": run_id, "status": run.status }),
            ))
        }
        _ => {}
    }
    if let Some(prev) = run.disposition {
        if !redispose {
            return Err(refuse(
                "ALREADY_DISPOSED",
                format!(
                    "run {run_id} already has disposition '{prev}'; pass --redispose to change it"
                ),
                json!({ "run": run_id, "disposition": prev }),
            ));
        }
    }

    if run.kind == RunKind::Work {
        if let Some(u) = &unit {
            match disposition {
                Disposition::Kept => {
                    let winner: Option<String> = tx
                        .query_row(
                            "SELECT id FROM runs WHERE unit_id = ?1 AND kind = 'work' AND disposition = 'kept' AND id <> ?2 LIMIT 1",
                            params![u.id, run_id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(w) = winner {
                        return Err(refuse(
                            "WINNER_EXISTS",
                            format!(
                                "unit '{}' already has kept work run {w}; move it to dropped/deferred first",
                                u.local_id
                            ),
                            json!({ "unit": u.local_id, "winner": w }),
                        ));
                    }
                    tx.execute(
                        "UPDATE units SET current_run_id = ?2, updated_at = ?3 WHERE id = ?1",
                        params![u.id, run_id, now_utc()],
                    )?;
                }
                Disposition::Dropped | Disposition::Deferred => {
                    if u.current_run_id.as_deref() == Some(run_id) {
                        tx.execute(
                            "UPDATE units SET current_run_id = NULL, updated_at = ?2 WHERE id = ?1",
                            params![u.id, now_utc()],
                        )?;
                    }
                }
            }
        }
    }
    tx.execute(
        "UPDATE runs SET disposition = ?2, disposition_reason = ?3 WHERE id = ?1",
        params![run_id, disposition.as_str(), reason],
    )?;
    log_mutation(
        &tx,
        ws.id,
        run.unit_id,
        Some(run_id),
        &format!(
            "run {run_id} disposition {} -> {disposition}: {reason}",
            run.disposition.map(|d| d.as_str()).unwrap_or("none")
        ),
        json!({
            "op": "run_dispose",
            "from": run.disposition,
            "to": disposition,
            "reason": reason,
            "redispose": redispose,
        }),
    )?;
    let run = require_run(&tx, run_id)?;
    tx.commit()?;
    Ok(run)
}

// ---------------------------------------------------------------------------
// Landings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LandingInput<'a> {
    pub run_id: &'a str,
    pub rung: LandingRung,
    /// Defaults to the run's `base_sha` / `head_sha` when `None`.
    pub base_sha: Option<&'a str>,
    pub source_sha: Option<&'a str>,
    pub landed_base_sha: Option<&'a str>,
    pub landed_sha: Option<&'a str>,
}

/// Appends a landing observation for a run that belongs to a unit. The
/// `target_ref` is always the workstream's fixed `target_ref`.
pub fn landing_record(conn: &Connection, input: &LandingInput<'_>) -> Result<Landing> {
    let tx = begin(conn)?;
    let run = require_run(&tx, input.run_id)?;
    let Some(unit_id) = run.unit_id else {
        return Err(refuse(
            "RUN_NOT_ON_UNIT",
            format!("run {} has no unit; landings attach to unit runs", run.id),
            json!({ "run": run.id }),
        ));
    };
    let ws = ws_by_id(&tx, run.workstream_id)?;
    if let Some(expected_source) = input.source_sha {
        if let Some(actual_head) = run.head_sha.as_deref() {
            if actual_head != expected_source {
                return Err(refuse(
                    "HEAD_MISMATCH",
                    format!(
                        "run {} head_sha changed concurrently ({expected_source} -> {actual_head}); re-run `land check`",
                        run.id
                    ),
                    json!({
                        "run": run.id,
                        "verified_source_sha": expected_source,
                        "current_head_sha": actual_head,
                    }),
                ));
            }
        }
    }
    let resolved_base = input.base_sha.map(str::to_string).or(run.base_sha.clone());
    let resolved_source = input
        .source_sha
        .map(str::to_string)
        .or(run.head_sha.clone());
    if let Some(prev) = landing_latest(&tx, unit_id, Some(&run.id))? {
        if prev.rung == input.rung
            && prev.target_ref == ws.target_ref
            && prev.source_sha == resolved_source
            && prev.landed_base_sha.as_deref() == input.landed_base_sha
            && prev.landed_sha.as_deref() == input.landed_sha
        {
            tx.commit()?;
            return Ok(prev);
        }
    }
    tx.execute(
        "INSERT INTO landings (workstream_id, unit_id, run_id, target_ref, base_sha, source_sha, landed_base_sha, landed_sha, rung, verified_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            ws.id,
            unit_id,
            run.id,
            ws.target_ref,
            resolved_base,
            resolved_source,
            input.landed_base_sha,
            input.landed_sha,
            input.rung.as_str(),
            now_utc()
        ],
    )?;
    let landing = tx.query_row(
        &format!("SELECT {LANDING_COLS} FROM landings WHERE id = ?1"),
        [tx.last_insert_rowid()],
        landing_row,
    )?;
    tx.commit()?;
    Ok(landing)
}

/// Most recent landing for a unit, optionally restricted to one run.
pub fn landing_latest(
    conn: &Connection,
    unit_id: i64,
    run_id: Option<&str>,
) -> Result<Option<Landing>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {LANDING_COLS} FROM landings WHERE unit_id = ?1 AND (?2 IS NULL OR run_id = ?2)
                 ORDER BY id DESC LIMIT 1"
            ),
            params![unit_id, run_id],
            landing_row,
        )
        .optional()?)
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NewEvent<'a> {
    pub unit_local_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub kind: EventKind,
    pub actor: &'a str,
    pub body: &'a str,
    /// Required for `human_resolved` (must reference a `human_needed` event of the same workstream).
    pub ref_seq: Option<i64>,
    pub meta: Value,
}

impl<'a> NewEvent<'a> {
    pub fn new(kind: EventKind, body: &'a str) -> Self {
        Self {
            unit_local_id: None,
            run_id: None,
            kind,
            actor: "agent",
            body,
            ref_seq: None,
            meta: json!({}),
        }
    }
}

pub fn event_add(conn: &Connection, ws_name: &str, e: &NewEvent<'_>) -> Result<Event> {
    if e.kind == EventKind::Mutation {
        return Err(Mu3Error::InvalidInput(
            "mutation events are written by mu3 itself".into(),
        ));
    }
    if e.body.trim().is_empty() {
        return Err(Mu3Error::InvalidInput(
            "event body must not be empty".into(),
        ));
    }
    let tx = begin(conn)?;
    let ws = ws_get(&tx, ws_name)?;
    if ws.status == WorkstreamStatus::Archived {
        return Err(refuse(
            "WORKSTREAM_ARCHIVED",
            format!("workstream '{ws_name}' is archived"),
            json!({}),
        ));
    }
    let unit_id = match e.unit_local_id {
        Some(l) => Some(unit_by_local(&tx, ws.id, l)?.id),
        None => None,
    };
    if let Some(rid) = e.run_id {
        let run = require_run(&tx, rid)?;
        if run.workstream_id != ws.id {
            return Err(refuse(
                "CROSS_WORKSTREAM",
                format!("run {rid} belongs to another workstream"),
                json!({ "run": rid }),
            ));
        }
    }
    if let Some(rs) = e.ref_seq {
        let referenced: Option<(i64, String)> = tx
            .query_row(
                "SELECT workstream_id, kind FROM events WHERE seq = ?1",
                [rs],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match referenced {
            None => return Err(Mu3Error::NotFound(format!("event seq {rs} not found"))),
            Some((wid, _)) if wid != ws.id => {
                return Err(refuse(
                    "CROSS_WORKSTREAM",
                    format!("event {rs} belongs to another workstream"),
                    json!({ "ref_seq": rs }),
                ))
            }
            Some((_, kind)) => {
                if e.kind == EventKind::HumanResolved && kind != "human_needed" {
                    return Err(refuse(
                        "HUMAN_RESOLVED_BAD_REF",
                        format!("event {rs} is '{kind}', not a human_needed event"),
                        json!({ "ref_seq": rs, "kind": kind }),
                    ));
                }
            }
        }
    }
    if e.kind == EventKind::HumanResolved {
        let Some(rs) = e.ref_seq else {
            return Err(refuse(
                "HUMAN_RESOLVED_BAD_REF",
                "human_resolved requires --ref-seq pointing to a human_needed event",
                json!({}),
            ));
        };
        let already: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE kind = 'human_resolved' AND ref_seq = ?1)",
            [rs],
            |r| r.get(0),
        )?;
        if already {
            return Err(refuse(
                "ALREADY_RESOLVED",
                format!("human_needed event {rs} is already resolved"),
                json!({ "ref_seq": rs }),
            ));
        }
    }
    let seq = log_event(
        &tx, ws.id, unit_id, e.run_id, e.kind, e.actor, e.body, &e.meta, e.ref_seq,
    )
    .map_err(|err| match err {
        Mu3Error::Db(rusqlite::Error::SqliteFailure(f, _))
            if f.code == rusqlite::ErrorCode::ConstraintViolation
                && e.kind == EventKind::HumanResolved =>
        {
            refuse(
                "ALREADY_RESOLVED",
                "human_needed event is already resolved",
                json!({ "ref_seq": e.ref_seq }),
            )
        }
        other => other,
    })?;
    let ev = tx.query_row(
        &format!("SELECT {EVENT_COLS} FROM events WHERE seq = ?1"),
        [seq],
        event_row,
    )?;
    tx.commit()?;
    Ok(ev)
}

#[derive(Debug, Clone, Default)]
pub struct EventFilter<'a> {
    pub since_seq: Option<i64>,
    pub kind: Option<EventKind>,
    pub unit_local_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub limit: Option<usize>,
}

/// Events of a workstream in ascending `seq` order (the *last* `limit` when limited).
pub fn event_list(conn: &Connection, ws_name: &str, f: &EventFilter<'_>) -> Result<Vec<Event>> {
    let ws = ws_get(conn, ws_name)?;
    let unit_id = match f.unit_local_id {
        Some(l) => Some(unit_by_local(conn, ws.id, l)?.id),
        None => None,
    };
    let limit: i64 = f.limit.map(|l| l as i64).unwrap_or(-1);
    let mut stmt = conn.prepare(&format!(
        "SELECT * FROM (
           SELECT {EVENT_COLS} FROM events WHERE workstream_id = ?1 AND (?2 IS NULL OR seq > ?2)
             AND (?3 IS NULL OR kind = ?3) AND (?4 IS NULL OR unit_id = ?4) AND (?5 IS NULL OR run_id = ?5)
           ORDER BY seq DESC LIMIT ?6) ORDER BY seq"
    ))?;
    qall(
        &mut stmt,
        params![
            ws.id,
            f.since_seq,
            f.kind.map(|k| k.as_str()),
            unit_id,
            f.run_id,
            limit
        ],
        event_row,
    )
}

// ---------------------------------------------------------------------------
// Hosts & workspaces (plugin-backed records; plugin calls are made by the CLI layer)
// ---------------------------------------------------------------------------

pub fn host_get(conn: &Connection, name: &str) -> Result<HostRecord> {
    conn.query_row(
        &format!("SELECT {HOST_COLS} FROM hosts WHERE name = ?1"),
        [name],
        host_row,
    )
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("host '{name}' not found")))
}

pub fn host_get_by_id(conn: &Connection, id: i64) -> Result<HostRecord> {
    conn.query_row(
        &format!("SELECT {HOST_COLS} FROM hosts WHERE id = ?1"),
        [id],
        host_row,
    )
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("host id {id} not found")))
}

pub fn host_list(conn: &Connection) -> Result<Vec<HostRecord>> {
    let mut stmt = conn.prepare(&format!("SELECT {HOST_COLS} FROM hosts ORDER BY id"))?;
    qall(&mut stmt, [], host_row)
}

/// Reserves (write-ahead) a `pending` host row before `host.acquire`. Only a `released` host
/// of the same name is recycled; any other state (`pending|unknown|ready|draining|degraded`)
/// is refused, as is a name with an unresolved (`pending|unknown`) host effect: recycling
/// then could orphan or double-acquire a machine.
pub fn host_upsert_pending(
    conn: &Connection,
    name: &str,
    plugin_name: &str,
    host_ref: Option<&str>,
    repo: Option<&str>,
    meta: &Value,
) -> Result<HostRecord> {
    if name.trim().is_empty() {
        return Err(Mu3Error::InvalidInput("host name must not be empty".into()));
    }
    let tx = begin(conn)?;
    let now = now_utc();
    let meta_s = serde_json::to_string(meta)?;
    let existing: Option<(i64, String)> = tx
        .query_row("SELECT id, state FROM hosts WHERE name = ?1", [name], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    if let Some((_, state)) = &existing {
        if matches!(
            state.as_str(),
            "pending" | "unknown" | "ready" | "draining" | "degraded"
        ) {
            return Err(refuse(
                "HOST_EXISTS",
                format!("host '{name}' already exists in state {state}"),
                json!({ "host": name, "state": state }),
            ));
        }
    }
    let unresolved: Option<(String, String)> = tx
        .query_row(
            "SELECT effect_id, status FROM effects
             WHERE subject_kind = 'host' AND subject_id = ?1 AND status IN ('pending','unknown')
             ORDER BY created_at LIMIT 1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((effect_id, status)) = unresolved {
        return Err(refuse(
            "HOST_EFFECT_UNRESOLVED",
            format!("host '{name}' has an unresolved ({status}) effect {effect_id}; reconcile or resolve it first"),
            json!({ "host": name, "effect_id": effect_id, "status": status }),
        ));
    }
    let id = match existing {
        Some((id, _)) => {
            tx.execute(
                "UPDATE hosts SET plugin_name = ?2, host_ref = ?3, repo = ?4, state = 'pending', meta_json = ?5, updated_at = ?6 WHERE id = ?1",
                params![id, plugin_name, host_ref.unwrap_or(""), repo, meta_s, now],
            )?;
            id
        }
        None => {
            tx.execute(
                "INSERT INTO hosts (name, plugin_name, host_ref, repo, state, meta_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?6)",
                params![name, plugin_name, host_ref.unwrap_or(""), repo, meta_s, now],
            )?;
            tx.last_insert_rowid()
        }
    };
    let rec = host_get_by_id(&tx, id)?;
    tx.commit()?;
    Ok(rec)
}

pub fn host_mark_state(
    conn: &Connection,
    name: &str,
    state: HostState,
    host_ref: Option<&str>,
    meta: Option<&Value>,
) -> Result<HostRecord> {
    let tx = begin(conn)?;
    let host = host_get(&tx, name)?;
    let meta_s = match meta {
        Some(m) => Some(serde_json::to_string(m)?),
        None => None,
    };
    tx.execute(
        "UPDATE hosts SET state = ?2, host_ref = COALESCE(?3, host_ref), meta_json = COALESCE(?4, meta_json), updated_at = ?5 WHERE id = ?1",
        params![host.id, state.as_str(), host_ref, meta_s, now_utc()],
    )?;
    let rec = host_get_by_id(&tx, host.id)?;
    tx.commit()?;
    Ok(rec)
}

pub fn workspace_get(conn: &Connection, id: &str) -> Result<WorkspaceRecord> {
    conn.query_row(
        &format!("SELECT {WSP_COLS} FROM workspaces WHERE id = ?1"),
        [id],
        wsp_row,
    )
    .optional()?
    .ok_or_else(|| Mu3Error::NotFound(format!("workspace '{id}' not found")))
}

pub fn workspace_list(conn: &Connection, ws_name: Option<&str>) -> Result<Vec<WorkspaceRecord>> {
    let ws_id = match ws_name {
        Some(n) => Some(ws_get(conn, n)?.id),
        None => None,
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {WSP_COLS} FROM workspaces WHERE (?1 IS NULL OR workstream_id = ?1) ORDER BY created_at, rowid"
    ))?;
    qall(&mut stmt, [ws_id], wsp_row)
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceInput<'a> {
    /// Caller-chosen id (e.g. the effect id); a UUID is minted when `None`.
    pub id: Option<&'a str>,
    pub host_id: Option<i64>,
    pub plugin_name: Option<&'a str>,
    pub path: &'a str,
    pub branch: Option<&'a str>,
    pub base_sha: Option<&'a str>,
}

/// Reserves (write-ahead) a `pending` workspace row before `workspace.prepare`.
pub fn workspace_upsert_pending(
    conn: &Connection,
    ws_name: &str,
    input: &WorkspaceInput<'_>,
) -> Result<WorkspaceRecord> {
    let tx = begin(conn)?;
    let ws = ws_get(&tx, ws_name)?;
    require_ws_open(&ws)?;
    let id = input
        .id
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let now = now_utc();
    let existing: Option<(String, i64)> = tx
        .query_row(
            "SELECT state, workstream_id FROM workspaces WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match existing {
        Some((state, wid)) => {
            if state != "pending" || wid != ws.id {
                return Err(refuse(
                    "WORKSPACE_EXISTS",
                    format!("workspace '{id}' already exists in state {state}"),
                    json!({ "workspace": id, "state": state }),
                ));
            }
            tx.execute(
                "UPDATE workspaces SET host_id = ?2, plugin_name = ?3, path = ?4, branch = ?5, base_sha = ?6, updated_at = ?7 WHERE id = ?1",
                params![id, input.host_id, input.plugin_name, input.path, input.branch, input.base_sha, now],
            )?;
        }
        None => {
            tx.execute(
                "INSERT INTO workspaces (id, workstream_id, host_id, plugin_name, path, branch, base_sha, state, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8)",
                params![id, ws.id, input.host_id, input.plugin_name, input.path, input.branch, input.base_sha, now],
            )?;
        }
    }
    let rec = workspace_get(&tx, &id)?;
    tx.commit()?;
    Ok(rec)
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceUpdate<'a> {
    pub path: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub base_sha: Option<&'a str>,
    pub head_sha: Option<&'a str>,
}

pub fn workspace_mark_state(
    conn: &Connection,
    id: &str,
    state: WorkspaceState,
    update: &WorkspaceUpdate<'_>,
) -> Result<WorkspaceRecord> {
    let tx = begin(conn)?;
    workspace_get(&tx, id)?;
    tx.execute(
        "UPDATE workspaces SET state = ?2, path = COALESCE(?3, path), branch = COALESCE(?4, branch),
           base_sha = COALESCE(?5, base_sha), head_sha = COALESCE(?6, head_sha), updated_at = ?7 WHERE id = ?1",
        params![id, state.as_str(), update.path, update.branch, update.base_sha, update.head_sha, now_utc()],
    )?;
    let rec = workspace_get(&tx, id)?;
    tx.commit()?;
    Ok(rec)
}

// ---------------------------------------------------------------------------
// Queries: `next` and `status`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct NextItem {
    /// 1 human_needed · 2 undisposed arms · 3 stale/unknown runs · 4 ready to land/close · 5 ready work
    pub priority: u8,
    pub category: &'static str,
    pub workstream: String,
    pub unit: Option<String>,
    pub run_id: Option<String>,
    pub event_seq: Option<i64>,
    pub summary: String,
    pub hint: NextHint,
}

fn target_workstreams(conn: &Connection, ws_name: Option<&str>) -> Result<Vec<Workstream>> {
    match ws_name {
        Some(n) => Ok(vec![ws_get(conn, n)?]),
        None => {
            let mut stmt = conn.prepare(&format!(
                "SELECT {WS_COLS} FROM workstreams WHERE status = 'open' ORDER BY id"
            ))?;
            qall(&mut stmt, [], ws_row)
        }
    }
}

fn stuck_cutoff() -> String {
    (chrono::Utc::now() - chrono::Duration::seconds(STUCK_RESERVED_SECS))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Priority-ordered actionable items: (1) unresolved `human_needed`, (2)
/// undisposed `done` explore / waved work runs, (3) `unknown` or stuck
/// `reserved` runs, (4) units/workstreams ready to land/close (database-side
/// Close Guard conditions pass; live landing is checked at `unit state done`),
/// (5) `open` units whose blockers are all satisfied.
pub fn next_queue(conn: &Connection, ws_name: Option<&str>) -> Result<Vec<NextItem>> {
    let wss = target_workstreams(conn, ws_name)?;
    let cutoff = stuck_cutoff();
    let mut items: Vec<NextItem> = Vec::new();

    // 1. unresolved human_needed
    for ws in &wss {
        let mut stmt = conn.prepare(
            "SELECT e.seq, u.local_id, e.body FROM events e LEFT JOIN units u ON u.id = e.unit_id
             WHERE e.workstream_id = ?1 AND e.kind = 'human_needed'
               AND NOT EXISTS (SELECT 1 FROM events r WHERE r.kind = 'human_resolved' AND r.ref_seq = e.seq)
             ORDER BY e.seq",
        )?;
        let rows: Vec<(i64, Option<String>, String)> = qall(&mut stmt, [ws.id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        for (seq, unit, body) in rows {
            items.push(NextItem {
                priority: 1,
                category: "human_needed",
                workstream: ws.name.clone(),
                unit,
                run_id: None,
                event_seq: Some(seq),
                summary: body,
                hint: NextHint::new(
                    ["mu3", "log", "list", "--ws", ws.name.as_str(), "--kind", "human_needed"],
                    "A human decision is pending; resolve with `log add human_resolved --ref-seq <seq>`",
                ),
            });
        }
    }

    // 2. undisposed arms
    for ws in &wss {
        let mut stmt = conn.prepare(
            "SELECT r.id, u.local_id, r.kind, r.wave FROM runs r LEFT JOIN units u ON u.id = r.unit_id
             WHERE r.workstream_id = ?1 AND r.status = 'done' AND r.disposition IS NULL
               AND (r.kind = 'explore' OR (r.kind = 'work' AND r.wave IS NOT NULL))
             ORDER BY r.created_at, r.rowid",
        )?;
        let rows: Vec<(String, Option<String>, String, Option<String>)> =
            qall(&mut stmt, [ws.id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
        for (rid, unit, kind, wave) in rows {
            items.push(NextItem {
                priority: 2,
                category: "undisposed_arm",
                workstream: ws.name.clone(),
                unit,
                run_id: Some(rid.clone()),
                event_seq: None,
                summary: format!(
                    "done {kind} arm (wave {}) has no disposition",
                    wave.unwrap_or_default()
                ),
                hint: NextHint::new(
                    [
                        "mu3",
                        "run",
                        "dispose",
                        rid.as_str(),
                        "kept|dropped|deferred",
                        "--reason",
                        "<why>",
                    ],
                    "Every finished arm needs an explicit disposition (no implicit drops)",
                ),
            });
        }
    }

    // 3. unknown / stuck reserved runs
    for ws in &wss {
        let mut stmt = conn.prepare(
            "SELECT r.id, u.local_id, r.status FROM runs r LEFT JOIN units u ON u.id = r.unit_id
             WHERE r.workstream_id = ?1 AND (r.status = 'unknown' OR (r.status = 'reserved' AND r.created_at < ?2))
             ORDER BY r.created_at, r.rowid",
        )?;
        let rows: Vec<(String, Option<String>, String)> =
            qall(&mut stmt, params![ws.id, cutoff], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        for (rid, unit, status) in rows {
            let hint = if status == "unknown" {
                NextHint::new(
                    ["mu3", "run", "settle", rid.as_str(), "--status", "cancelled"],
                    "Run outcome is unknown; observe it (run fetch / T3 thread) and settle it explicitly",
                )
            } else {
                NextHint::new(
                    [
                        "mu3",
                        "run",
                        "settle",
                        rid.as_str(),
                        "--status",
                        "cancelled",
                    ],
                    "Run was reserved but never bound; bind it or cancel it",
                )
            };
            items.push(NextItem {
                priority: 3,
                category: if status == "unknown" {
                    "unknown_run"
                } else {
                    "stuck_reserved_run"
                },
                workstream: ws.name.clone(),
                unit,
                run_id: Some(rid),
                event_seq: None,
                summary: format!("run is {status}"),
                hint,
            });
        }
    }

    // 4 & 5. ready to close / ready to start
    let mut ready_close: HashSet<i64> = HashSet::new();
    let mut ready_items: Vec<NextItem> = Vec::new();
    for ws in &wss {
        if ws.status != WorkstreamStatus::Open {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND status IN ('open','active') ORDER BY id"
        ))?;
        let units = qall(&mut stmt, [ws.id], unit_row)?;
        for u in units {
            let (v, _targets) = unit_db_checks(conn, &u)?;
            let has_done_run: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE unit_id = ?1 AND status = 'done')",
                [u.id],
                |r| r.get(0),
            )?;
            let has_blockers: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM edges WHERE blocked_id = ?1)",
                [u.id],
                |r| r.get(0),
            )?;
            let evidence_of_work = u.deliverable == Deliverable::Code
                || has_done_run
                || (u.kind == UnitKind::Goal && has_blockers);
            if v.is_empty() && evidence_of_work {
                ready_close.insert(u.id);
                let needs_landing = if u.deliverable == Deliverable::Code {
                    let has_landed: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM landings
                         WHERE unit_id = ?1 AND run_id = ?2 AND rung IN ('landed','attested'))",
                        params![u.id, u.current_run_id],
                        |r| r.get(0),
                    )?;
                    !has_landed
                } else {
                    false
                };
                if needs_landing {
                    items.push(NextItem {
                        priority: 4,
                        category: "needs_landing",
                        workstream: ws.name.clone(),
                        unit: Some(u.local_id.clone()),
                        run_id: u.current_run_id.clone(),
                        event_seq: None,
                        summary: format!(
                            "code unit '{}' has a settled work run; verify landing before closing",
                            u.local_id
                        ),
                        hint: NextHint::new(
                            [
                                "mu3",
                                "land",
                                "check",
                                "--ws",
                                ws.name.as_str(),
                                u.local_id.as_str(),
                            ],
                            "Merge onto the target ref and verify landing before `unit state done`",
                        ),
                    });
                } else {
                    items.push(NextItem {
                        priority: 4,
                        category: "ready_to_close",
                        workstream: ws.name.clone(),
                        unit: Some(u.local_id.clone()),
                        run_id: u.current_run_id.clone(),
                        event_seq: None,
                        summary: format!(
                            "unit '{}' passes the database-side Close Guard conditions",
                            u.local_id
                        ),
                        hint: NextHint::new(
                            [
                                "mu3",
                                "unit",
                                "state",
                                "--ws",
                                ws.name.as_str(),
                                u.local_id.as_str(),
                                "done",
                            ],
                            "Close the unit",
                        ),
                    });
                }
            }
        }
        let total_units: i64 = conn.query_row(
            "SELECT COUNT(*) FROM units WHERE workstream_id = ?1",
            [ws.id],
            |r| r.get(0),
        )?;
        if total_units > 0 {
            let (v, _t) = ws_db_checks(conn, ws)?;
            if v.is_empty() {
                items.push(NextItem {
                    priority: 4,
                    category: "ws_ready_to_close",
                    workstream: ws.name.clone(),
                    unit: None,
                    run_id: None,
                    event_seq: None,
                    summary: "every unit is terminal; workstream can be closed".into(),
                    hint: NextHint::new(
                        ["mu3", "ws", "close", ws.name.as_str()],
                        "All units are done/rejected/wontfix",
                    ),
                });
            }
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND status = 'open'
               AND NOT EXISTS (SELECT 1 FROM edges e JOIN units b ON b.id = e.blocker_id
                               WHERE e.blocked_id = units.id AND b.status NOT IN ('done','rejected','wontfix'))
               AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.unit_id = units.id AND r.status IN ('reserved','running'))
               AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.unit_id = units.id AND r.status = 'done' AND r.disposition IS NULL
                               AND (r.kind = 'explore' OR (r.kind = 'work' AND r.wave IS NOT NULL)))
             ORDER BY id"
        ))?;
        let open_ready = qall(&mut stmt, [ws.id], unit_row)?;
        for u in open_ready {
            if ready_close.contains(&u.id) {
                continue;
            }
            let hint = if u.kind == UnitKind::Finding {
                NextHint::new(
                    [
                        "mu3",
                        "run",
                        "reserve",
                        "--ws",
                        ws.name.as_str(),
                        "--unit",
                        u.local_id.as_str(),
                        "--kind",
                        "refute",
                    ],
                    "Finding is open; reserve a refute run to verify or disprove it",
                )
            } else {
                NextHint::new(
                    [
                        "mu3",
                        "run",
                        "reserve",
                        "--ws",
                        ws.name.as_str(),
                        "--unit",
                        u.local_id.as_str(),
                    ],
                    "Unit is unblocked; reserve a run and delegate it",
                )
            };
            ready_items.push(NextItem {
                priority: 5,
                category: "ready_unit",
                workstream: ws.name.clone(),
                unit: Some(u.local_id.clone()),
                run_id: None,
                event_seq: None,
                summary: format!(
                    "{} '{}' is open and all blockers are satisfied",
                    u.kind, u.title
                ),
                hint,
            });
        }
    }
    items.extend(ready_items);
    items.sort_by_key(|i| i.priority); // stable: keeps ws/unit/seq order within a priority
    Ok(items)
}

type WaveKey = (Option<i64>, String);

/// Sections selectable via `mu3 status --section <name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSection {
    Summary,
    Units,
    Dag,
    Runs,
    Waves,
    Human,
    Next,
    All,
}

impl StatusSection {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "summary" => Some(Self::Summary),
            "units" => Some(Self::Units),
            "dag" => Some(Self::Dag),
            "runs" => Some(Self::Runs),
            "waves" => Some(Self::Waves),
            "human" => Some(Self::Human),
            "next" => Some(Self::Next),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Units => "units",
            Self::Dag => "dag",
            Self::Runs => "runs",
            Self::Waves => "waves",
            Self::Human => "human",
            Self::Next => "next",
            Self::All => "all",
        }
    }
}

/// Pre-aggregated workstream metrics (review rounds, first-pass rate, model breakdown, landings).
pub fn ws_stats(conn: &Connection, ws_name: &str) -> Result<Value> {
    let ws = ws_get(conn, ws_name)?;
    let units = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 ORDER BY id"
        ))?;
        qall(&mut stmt, [ws.id], unit_row)?
    };
    let runs = run_list(conn, ws_name, &RunFilter::default())?;
    let local_by_id: HashMap<i64, &str> =
        units.iter().map(|u| (u.id, u.local_id.as_str())).collect();

    let mut units_by_status: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut units_by_kind: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut code_units = 0usize;
    let mut solid_units = 0usize;
    for u in &units {
        let sc = units_by_status
            .entry(u.status.as_str().to_string())
            .or_insert_with(|| json!(0));
        *sc = json!(sc.as_u64().unwrap_or(0) + 1);
        let kc = units_by_kind
            .entry(u.kind.as_str().to_string())
            .or_insert_with(|| json!(0));
        *kc = json!(kc.as_u64().unwrap_or(0) + 1);
        if u.deliverable == Deliverable::Code {
            code_units += 1;
            if let Some(cur_id) = u.current_run_id.as_deref() {
                let cur_head = runs
                    .iter()
                    .find(|r| r.id == cur_id)
                    .and_then(|r| r.head_sha.as_deref());
                if landing_latest(conn, u.id, Some(cur_id))?
                    .is_some_and(|l| l.rung.is_solid() && l.source_sha.as_deref() == cur_head)
                {
                    solid_units += 1;
                }
            }
        }
    }

    let mut runs_by_kind: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut runs_by_status: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut review_total = 0usize;
    let mut unit_review_total = 0usize;
    let mut review_pass = 0usize;
    let mut review_fail = 0usize;
    // Per-unit ordered review verdicts for first-pass rate & round counts.
    let mut unit_reviews: HashMap<&str, Vec<Option<Verdict>>> = HashMap::new();
    type KindCounts = HashMap<&'static str, usize>;
    // (provider, model) -> (total, by_kind)
    let mut model_counts: HashMap<(String, String), (usize, KindCounts)> = HashMap::new();

    for r in &runs {
        let kc = runs_by_kind
            .entry(r.kind.as_str().to_string())
            .or_insert_with(|| json!(0));
        *kc = json!(kc.as_u64().unwrap_or(0) + 1);
        let sc = runs_by_status
            .entry(r.status.as_str().to_string())
            .or_insert_with(|| json!(0));
        *sc = json!(sc.as_u64().unwrap_or(0) + 1);

        if r.kind == RunKind::Review && r.status == RunStatus::Done {
            review_total += 1;
            match r.verdict {
                Some(Verdict::Pass) => review_pass += 1,
                Some(Verdict::Fail) => review_fail += 1,
                _ => {}
            }
            if let Some(lid) = r.unit_id.and_then(|id| local_by_id.get(&id).copied()) {
                unit_review_total += 1;
                unit_reviews.entry(lid).or_default().push(r.verdict);
            }
        }

        let prov = r.provider.clone().unwrap_or_else(|| "unknown".into());
        let model = r.model.clone().unwrap_or_else(|| "unknown".into());
        let entry = model_counts
            .entry((prov, model))
            .or_insert_with(|| (0, HashMap::new()));
        entry.0 += 1;
        *entry.1.entry(r.kind.as_str()).or_insert(0) += 1;
    }

    let units_reviewed = unit_reviews.len();
    let first_pass_units = unit_reviews
        .values()
        .filter(|vs| vs.first() == Some(&Some(Verdict::Pass)))
        .count();
    let first_pass_rate = if units_reviewed > 0 {
        Some((first_pass_units as f64) / (units_reviewed as f64))
    } else {
        None
    };
    let avg_rounds = if units_reviewed > 0 {
        Some((unit_review_total as f64) / (units_reviewed as f64))
    } else {
        None
    };
    let mut rounds_by_unit: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut unit_keys: Vec<&str> = unit_reviews.keys().copied().collect();
    unit_keys.sort_unstable();
    for k in unit_keys {
        rounds_by_unit.insert(k.to_string(), json!(unit_reviews[k].len()));
    }

    let mut models_vec: Vec<_> = model_counts.into_iter().collect();
    models_vec.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
    let models_json: Vec<Value> = models_vec
        .into_iter()
        .map(|((provider, model), (total, by_kind))| {
            json!({
                "provider": provider,
                "model": model,
                "runs": total,
                "by_kind": by_kind,
            })
        })
        .collect();

    Ok(json!({
        "workstream": {
            "name": ws.name,
            "status": ws.status,
            "repo": ws.repo,
            "base_ref": ws.base_ref,
            "target_ref": ws.target_ref,
        },
        "units": {
            "total": units.len(),
            "by_status": units_by_status,
            "by_kind": units_by_kind,
        },
        "runs": {
            "total": runs.len(),
            "by_kind": runs_by_kind,
            "by_status": runs_by_status,
        },
        "reviews": {
            "total": review_total,
            "pass": review_pass,
            "fail": review_fail,
            "units_reviewed": units_reviewed,
            "first_pass_units": first_pass_units,
            "first_pass_rate": first_pass_rate,
            "avg_rounds_per_unit": avg_rounds,
            "rounds_by_unit": rounds_by_unit,
        },
        "landings": {
            "code_units": code_units,
            "solid_units": solid_units,
        },
        "models": models_json,
    }))
}

/// Compact progressive-disclosure overview + section counts (default `mu3 status`).
pub fn status_overview(
    conn: &Connection,
    ws_name: &str,
    next_items_count: usize,
) -> Result<(Value, Value)> {
    let ws = ws_get(conn, ws_name)?;
    let units = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 ORDER BY id"
        ))?;
        qall(&mut stmt, [ws.id], unit_row)?
    };
    let edges = edge_views(conn, ws.id)?;
    let mut blockers: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in &edges {
        blockers
            .entry(e.blocked.as_str())
            .or_default()
            .push(e.blocker.as_str());
    }
    let runs = run_list(conn, ws_name, &RunFilter::default())?;
    let mut latest_work: HashMap<i64, &Run> = HashMap::new();
    let mut latest_review: HashMap<i64, &Run> = HashMap::new();
    let mut in_flight = 0usize;
    let mut open_waves_set: HashSet<(Option<i64>, &str)> = HashSet::new();
    for r in &runs {
        if r.status.is_blocking() {
            in_flight += 1;
        }
        if let Some(uid) = r.unit_id {
            match r.kind {
                RunKind::Work => {
                    latest_work.insert(uid, r);
                }
                RunKind::Review => {
                    latest_review.insert(uid, r);
                }
                _ => {}
            }
        }
        if matches!(r.kind, RunKind::Work | RunKind::Explore) {
            if let Some(w) = r.wave.as_deref() {
                if r.status.is_blocking()
                    || (r.status == RunStatus::Done && r.disposition.is_none())
                {
                    open_waves_set.insert((r.unit_id, w));
                }
            }
        }
    }

    let human_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events e WHERE workstream_id = ?1 AND kind = 'human_needed'
           AND NOT EXISTS (SELECT 1 FROM events r WHERE r.kind = 'human_resolved' AND r.ref_seq = e.seq)",
        [ws.id],
        |r| r.get(0),
    )?;

    let mut units_by_status: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut compact_units: Vec<Value> = Vec::with_capacity(units.len());
    for u in &units {
        let sc = units_by_status
            .entry(u.status.as_str().to_string())
            .or_insert_with(|| json!(0));
        *sc = json!(sc.as_u64().unwrap_or(0) + 1);

        let landing = landing_latest(conn, u.id, None)?;
        let lw = latest_work.get(&u.id).map(|r| {
            json!({
                "id": r.id,
                "status": r.status,
                "head_sha": r.head_sha,
                "worktree_path": r.worktree_path,
            })
        });
        let lr = latest_review.get(&u.id).map(|r| {
            json!({
                "id": r.id,
                "status": r.status,
                "verdict": r.verdict,
                "subject_sha": r.subject_sha,
            })
        });
        let ll = landing.as_ref().map(|l| {
            json!({
                "rung": l.rung,
                "solid": l.rung.is_solid(),
                "source_sha": l.source_sha,
            })
        });
        compact_units.push(json!({
            "local_id": u.local_id,
            "title": u.title,
            "kind": u.kind,
            "deliverable": u.deliverable,
            "status": u.status,
            "blockers": blockers.get(u.local_id.as_str()).cloned().unwrap_or_default(),
            "latest_work": lw,
            "latest_review": lr,
            "latest_landing": ll,
        }));
    }

    let counts = json!({
        "units_total": units.len(),
        "units_by_status": units_by_status,
        "edges": edges.len(),
        "runs_total": runs.len(),
        "runs_in_flight": in_flight,
        "open_waves": open_waves_set.len(),
        "human_needed": human_count,
        "next_items": next_items_count,
    });

    let overview = json!({
        "workstream": {
            "name": ws.name,
            "status": ws.status,
            "repo": ws.repo,
            "base_ref": ws.base_ref,
            "target_ref": ws.target_ref,
        },
        "counts": counts,
        "units": compact_units,
        "sections": {
            "dag": { "edges": edges.len() },
            "runs": { "total": runs.len(), "in_flight": in_flight },
            "waves": { "open": open_waves_set.len() },
            "human": { "open": human_count },
            "next": { "items": next_items_count },
        },
    });
    Ok((overview, counts))
}

/// Full structured snapshot of one workstream (used by `status --section all` and tests).
pub fn status_snapshot(conn: &Connection, ws_name: &str) -> Result<Value> {
    let ws = ws_get(conn, ws_name)?;
    let units = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 ORDER BY id"
        ))?;
        qall(&mut stmt, [ws.id], unit_row)?
    };
    let edges = edge_views(conn, ws.id)?;
    let mut blockers: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in &edges {
        blockers
            .entry(e.blocked.as_str())
            .or_default()
            .push(e.blocker.as_str());
    }
    let runs = run_list(conn, ws_name, &RunFilter::default())?;
    let local_by_id: HashMap<i64, &str> =
        units.iter().map(|u| (u.id, u.local_id.as_str())).collect();

    let mut latest_landings: Vec<Landing> = Vec::new();
    for u in &units {
        if let Some(l) = landing_latest(conn, u.id, None)? {
            latest_landings.push(l);
        }
    }
    let landing_by_unit: HashMap<i64, &Landing> =
        latest_landings.iter().map(|l| (l.unit_id, l)).collect();

    let units_json: Vec<Value> = units
        .iter()
        .map(|u| {
            let mut v = serde_json::to_value(u).unwrap_or(Value::Null);
            if let Value::Object(m) = &mut v {
                m.insert(
                    "blockers".into(),
                    json!(blockers
                        .get(u.local_id.as_str())
                        .cloned()
                        .unwrap_or_default()),
                );
                m.insert(
                    "latest_landing".into(),
                    landing_by_unit
                        .get(&u.id)
                        .map(|l| serde_json::to_value(l).unwrap_or(Value::Null))
                        .unwrap_or(Value::Null),
                );
            }
            v
        })
        .collect();

    let human_needed = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {EVENT_COLS} FROM events e WHERE workstream_id = ?1 AND kind = 'human_needed'
               AND NOT EXISTS (SELECT 1 FROM events r WHERE r.kind = 'human_resolved' AND r.ref_seq = e.seq)
             ORDER BY seq"
        ))?;
        qall(&mut stmt, [ws.id], event_row)?
    };

    // Open waves: arms (work|explore) still in flight or awaiting disposition.
    let mut waves: Vec<(WaveKey, Vec<&Run>)> = Vec::new();
    for r in &runs {
        if !matches!(r.kind, RunKind::Work | RunKind::Explore) {
            continue;
        }
        let Some(w) = &r.wave else { continue };
        let key = (r.unit_id, w.clone());
        match waves.iter_mut().find(|(k, _)| *k == key) {
            Some((_, arms)) => arms.push(r),
            None => waves.push((key, vec![r])),
        }
    }
    let open_waves: Vec<Value> = waves
        .into_iter()
        .filter_map(|((uid, wave), arms)| {
            let pending = arms
                .iter()
                .filter(|a| {
                    a.status.is_blocking()
                        || (a.status == RunStatus::Done && a.disposition.is_none())
                })
                .count();
            if pending == 0 {
                return None;
            }
            Some(json!({
                "unit": uid.and_then(|i| local_by_id.get(&i).copied()),
                "wave": wave,
                "pending": pending,
                "arms": arms.iter().map(|a| json!({
                    "run_id": a.id, "kind": a.kind, "status": a.status,
                    "disposition": a.disposition, "head_sha": a.head_sha,
                })).collect::<Vec<_>>(),
            }))
        })
        .collect();

    Ok(json!({
        "workstream": ws,
        "units": units_json,
        "edges": edges,
        "runs": runs,
        "latest_landings": latest_landings,
        "human_needed": human_needed,
        "open_waves": open_waves,
    }))
}

// ---------------------------------------------------------------------------
// Idempotency receipts (`request_receipts`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ReceiptBegin {
    /// First time this `request_id` is seen (or a prior attempt provably had no effect): proceed.
    New,
    /// The request already completed: return the stored response verbatim.
    Replay {
        exit_code: i32,
        response_json: Value,
    },
    /// Same `request_id` reused with a different verb or `params_hash` (exit 2).
    ParamsMismatch,
    /// A previous attempt crashed with a possibly-applied plugin effect: reconcile instead of retrying.
    PendingUnknown { effect_id: String },
}

/// Stable hash over a canonical (key-sorted) JSON rendering of `params`.
pub fn receipt_params_hash(params: &Value) -> String {
    sha256_hex(params.to_string().as_bytes())
}

pub fn receipt_begin(
    conn: &Connection,
    request_id: &str,
    verb: &str,
    params_hash: &str,
) -> Result<ReceiptBegin> {
    if request_id.trim().is_empty() {
        return Err(Mu3Error::InvalidInput(
            "request id must not be empty".into(),
        ));
    }
    let tx = begin(conn)?;
    type Row6 = (
        String,
        String,
        Option<String>,
        String,
        Option<i32>,
        Option<String>,
    );
    let row: Option<Row6> = tx
        .query_row(
            "SELECT verb, params_hash, effect_id, status, exit_code, response_json
             FROM request_receipts WHERE request_id = ?1",
            [request_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let now = now_utc();
    let outcome = match row {
        None => {
            tx.execute(
                "INSERT INTO request_receipts (request_id, verb, params_hash, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'pending', ?4, ?4)",
                params![request_id, verb, params_hash, now],
            )?;
            ReceiptBegin::New
        }
        Some((rverb, rhash, _, _, _, _)) if rverb != verb || rhash != params_hash => {
            ReceiptBegin::ParamsMismatch
        }
        Some((_, _, _, status, exit_code, response)) if status == "done" => ReceiptBegin::Replay {
            exit_code: exit_code.unwrap_or(1),
            response_json: response.map(|s| parse_json(&s)).unwrap_or(Value::Null),
        },
        Some((_, _, effect_id, _, _, _)) => {
            // Pending receipt: a previous attempt crashed mid-flight. The plugin effect (if
            // any) was attached to the receipt *before* its child was spawned, so an
            // unattached receipt provably never reached a plugin: no cross-request guessing.
            let suspect: Option<String> = match effect_id {
                Some(eid) => {
                    let st: Option<String> = tx
                        .query_row(
                            "SELECT status FROM effects WHERE effect_id = ?1",
                            [&eid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if st.as_deref() == Some("not_applied") {
                        None
                    } else {
                        Some(eid)
                    }
                }
                None => None,
            };
            match suspect {
                Some(effect_id) => ReceiptBegin::PendingUnknown { effect_id },
                None => {
                    tx.execute(
                        "UPDATE request_receipts SET effect_id = NULL, updated_at = ?2 WHERE request_id = ?1",
                        params![request_id, now],
                    )?;
                    ReceiptBegin::New
                }
            }
        }
    };
    tx.commit()?;
    Ok(outcome)
}

pub fn receipt_attach_effect(conn: &Connection, request_id: &str, effect_id: &str) -> Result<()> {
    let n = conn.execute(
        "UPDATE request_receipts SET effect_id = ?2, updated_at = ?3 WHERE request_id = ?1",
        params![request_id, effect_id, now_utc()],
    )?;
    if n == 0 {
        return Err(Mu3Error::NotFound(format!(
            "request receipt '{request_id}' not found"
        )));
    }
    Ok(())
}

pub fn receipt_finish(
    conn: &Connection,
    request_id: &str,
    exit_code: i32,
    response_json: &Value,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE request_receipts SET status = 'done', exit_code = ?2, response_json = ?3, updated_at = ?4
         WHERE request_id = ?1",
        params![request_id, exit_code, serde_json::to_string(response_json)?, now_utc()],
    )?;
    if n == 0 {
        return Err(Mu3Error::NotFound(format!(
            "request receipt '{request_id}' not found"
        )));
    }
    Ok(())
}
