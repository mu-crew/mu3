use super::*;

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
pub(super) fn ws_db_checks(conn: &Connection, ws: &Workstream) -> Result<DbChecks> {
    let mut out = Vec::new();
    let mut targets = Vec::new();

    let mut stmt = conn.prepare_cached(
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

    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND status = 'done' AND deliverable = 'code' ORDER BY id"
    ))?;
    let done_code = qall(&mut stmt, [ws.id], unit_row)?;
    for u in done_code {
        match super::units::valid_current_run(conn, &u)? {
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
    let mut stmt = conn.prepare_cached(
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
    let mut stmt = conn.prepare_cached(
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
pub(super) type DbChecks = (Vec<Violation>, Vec<(Unit, Run)>);

type TargetKey = (i64, String, Option<String>, Option<String>);

pub(super) fn target_keys(targets: &[(Unit, Run)]) -> Vec<TargetKey> {
    targets
        .iter()
        .map(|(u, r)| (u.id, r.id.clone(), r.base_sha.clone(), r.head_sha.clone()))
        .collect()
}

pub(super) fn run_landing_checks<F>(targets: &[(Unit, Run)], f: &mut F) -> Vec<Violation>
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

pub(super) fn stale_guard() -> Mu3Error {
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
    live_landing_solid: F,
) -> Result<WsCloseOutcome>
where
    F: FnMut(&Unit, &Run) -> Result<bool>,
{
    ws_close_with_landing_checks(conn, name, opts, |_| live_landing_solid)
}

/// Like `ws_close`, with access to all landing targets before per-run checks.
pub fn ws_close_with_landing_checks<F>(
    conn: &Connection,
    name: &str,
    opts: GuardOpts<'_>,
    prepare_landing_checks: impl FnOnce(&[(Unit, Run)]) -> F,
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
    violations.extend(run_landing_checks(
        &targets,
        &mut prepare_landing_checks(&targets),
    ));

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
