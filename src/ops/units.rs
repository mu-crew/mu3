use super::ws::{run_landing_checks, stale_guard, target_keys, DbChecks};
use super::*;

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

pub(super) fn edge_views(conn: &Connection, ws_id: i64) -> Result<Vec<EdgeView>> {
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
pub(super) fn valid_current_run(
    conn: &Connection,
    unit: &Unit,
) -> Result<std::result::Result<Run, String>> {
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
pub(super) fn unit_db_checks(conn: &Connection, unit: &Unit) -> Result<DbChecks> {
    let mut out = Vec::new();
    let mut targets = Vec::new();

    // 1. direct blockers must be satisfied (parked still blocks).
    let mut stmt = conn.prepare_cached(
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
    let mut stmt = conn.prepare_cached(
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
    let mut stmt = conn.prepare_cached(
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
        let mut stmt = conn.prepare_cached(
            // A verdict with `subject_sha IS NULL` is not pinned to any commit, so for a code
            // unit it counts against the current run too (it must not silently escape).
            // A pass only supersedes a fail of the *same kind* (review pass <-> review fail,
            // refute confirmed <-> refute refuted) and of the same subject: an unpinned pass
            // clears unpinned fails only, a pinned pass clears both.
            // `passes` holds the latest pass per kind, computed once instead of per fail.
            "WITH passes AS MATERIALIZED (
               SELECT kind,
                      MAX(settle_seq) AS any_seq,
                      MAX(CASE WHEN subject_sha IS ?2 THEN settle_seq END) AS pinned_seq
               FROM runs
               WHERE unit_id = ?1 AND (subject_sha IS ?2 OR subject_sha IS NULL)
                 AND ((kind = 'review' AND verdict = 'pass') OR (kind = 'refute' AND verdict = 'confirmed'))
               GROUP BY kind)
             SELECT f.id, f.kind, f.verdict, f.settle_seq FROM runs f
             WHERE f.unit_id = ?1 AND (f.subject_sha IS ?2 OR f.subject_sha IS NULL)
               AND ((f.kind = 'review' AND f.verdict = 'fail') OR (f.kind = 'refute' AND f.verdict = 'refuted'))
               AND NOT EXISTS (
                 SELECT 1 FROM passes p WHERE p.kind = f.kind
                   AND CASE WHEN f.subject_sha IS NULL THEN p.any_seq ELSE p.pinned_seq END > f.settle_seq)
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
        let mut stmt = conn.prepare_cached(&format!(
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
    live_landing_solid: F,
) -> Result<UnitStateOutcome>
where
    F: FnMut(&Unit, &Run) -> Result<bool>,
{
    transition(
        conn,
        ws_name,
        local_id,
        target,
        opts,
        None,
        live_landing_solid,
    )
    .map(|(outcome, _)| outcome)
}

/// Moves a unit to `done` under the Close Guard and records its landing proof in the same
/// transaction, so a refused close never leaves a landing row behind.
pub fn unit_close_with_landing<F>(
    conn: &Connection,
    ws_name: &str,
    local_id: &str,
    landing: &LandingInput<'_>,
    live_landing_solid: F,
) -> Result<(UnitStateOutcome, Option<Landing>)>
where
    F: FnMut(&Unit, &Run) -> Result<bool>,
{
    transition(
        conn,
        ws_name,
        local_id,
        UnitStatus::Done,
        StateOpts::default(),
        Some(landing),
        live_landing_solid,
    )
}

/// [`unit_state`], plus the landing to record if (and only if) the unit is `done` afterwards.
fn transition<F>(
    conn: &Connection,
    ws_name: &str,
    local_id: &str,
    target: UnitStatus,
    opts: StateOpts<'_>,
    landing: Option<&LandingInput<'_>>,
    mut live_landing_solid: F,
) -> Result<(UnitStateOutcome, Option<Landing>)>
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
        let Some(input) = landing else {
            return Ok((unchanged(unit, opts.dry_run), None));
        };
        let tx = begin(conn)?;
        let unit = unit_by_id(&tx, unit.id)?;
        if unit.status != target {
            return Err(stale_guard());
        }
        let landing = landing_insert_current(&tx, &unit, input)?;
        tx.commit()?;
        return Ok((unchanged(unit, opts.dry_run), Some(landing)));
    }

    if target != UnitStatus::Done {
        let tx = begin(conn)?;
        let ws = ws_by_id(&tx, ws.id)?;
        require_ws_open(&ws)?;
        let unit = unit_by_id(&tx, unit.id)?;
        // Another writer may have moved the unit since the read above.
        let from = unit.status;
        if from == target {
            return Ok((unchanged(unit, opts.dry_run), None));
        }
        // Moving a blocker away from `done` (even to rejected/wontfix) would let done
        // dependents keep standing on a blocker that skipped the Close Guard.
        if !target.is_terminal() || unit.status == UnitStatus::Done {
            let deps = done_dependents(&tx, unit.id)?;
            if !deps.is_empty() {
                return Err(refuse_dependent_done(&unit, deps));
            }
        }
        if opts.dry_run {
            return Ok((unchanged(unit, true), None));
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
        let outcome = UnitStateOutcome {
            unit,
            from,
            changed: true,
            dry_run: false,
            forced: false,
            would_pass: true,
            violations: vec![],
        };
        return Ok((outcome, None));
    }

    // ---- target == Done: Close Guard ----
    // External (git) checks run outside BEGIN IMMEDIATE.
    let (mut violations, targets) = unit_db_checks(conn, &unit)?;
    let keys = target_keys(&targets);
    violations.extend(run_landing_checks(&targets, &mut live_landing_solid));

    if opts.dry_run {
        let outcome = UnitStateOutcome {
            unit,
            from,
            changed: false,
            dry_run: true,
            forced: false,
            would_pass: violations.is_empty(),
            violations,
        };
        return Ok((outcome, None));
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
    let landing = landing
        .map(|l| landing_insert_current(&tx, &unit, l))
        .transpose()?;
    let unit = unit_by_id(&tx, unit.id)?;
    tx.commit()?;
    let outcome = UnitStateOutcome {
        unit,
        from,
        changed: true,
        dry_run: false,
        forced,
        would_pass: !forced,
        violations: final_v,
    };
    Ok((outcome, landing))
}

/// Records `landing` with the `done` state of `unit`, which it must prove: the unit may have moved
/// to another run since the landing was verified.
fn landing_insert_current(
    tx: &Transaction<'_>,
    unit: &Unit,
    landing: &LandingInput<'_>,
) -> Result<Landing> {
    if unit.current_run_id.as_deref() != Some(landing.run_id) {
        return Err(refuse(
            "CURRENT_RUN_CHANGED",
            format!(
                "the current run of unit '{}' is no longer {}; re-run `land check`",
                unit.local_id, landing.run_id
            ),
            json!({
                "unit": unit.local_id,
                "verified_run": landing.run_id,
                "current_run": unit.current_run_id,
            }),
        ));
    }
    landing_insert(tx, landing)
}

/// The outcome of a transition that wrote nothing.
fn unchanged(unit: Unit, dry_run: bool) -> UnitStateOutcome {
    UnitStateOutcome {
        from: unit.status,
        unit,
        changed: false,
        dry_run,
        forced: false,
        would_pass: true,
        violations: vec![],
    }
}
