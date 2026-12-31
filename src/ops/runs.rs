use super::*;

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
    let workspace = args
        .workspace_id
        .map(|id| workspace_get(&tx, id))
        .transpose()?;
    let workspace_host = workspace.as_ref().and_then(|w| w.host_id);
    let host_id = args.host_id.or(workspace_host);
    for id in [
        args.host_id,
        workspace_host.filter(|id| Some(*id) != args.host_id),
    ]
    .into_iter()
    .flatten()
    {
        let host = host_get_by_id(&tx, id)?;
        require_host_not_releasing(&tx, &host)?;
        if host.state != HostState::Ready {
            return Err(refuse(
                "HOST_NOT_READY",
                format!(
                    "host '{}' is {}; it must be ready to take new runs",
                    host.name, host.state
                ),
                json!({ "host": host.name, "state": host.state, "release_in_progress": false }),
            ));
        }
    }
    let base_sha = args
        .base_sha
        .or_else(|| workspace.as_ref().and_then(|w| w.base_sha.as_deref()));
    let unit_id = match args.unit_local_id {
        Some(l) => {
            let u = unit_by_local(&tx, ws.id, l)?;
            require_unit_not_done(&u, "run reserve")?;
            Some(u.id)
        }
        None => None,
    };
    if let Some(id) = args.workspace_id {
        require_workspace_active(&workspace_get(&tx, id)?, ws.id)?;
    }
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
            host_id,
            args.env_id,
            args.provider,
            args.model,
            args.subject_sha,
            base_sha,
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

/// Where one run worked (no `summary`/`evidence`), for worktree ownership checks.
#[derive(Debug, Clone)]
pub struct RunWorktree {
    pub unit_id: Option<i64>,
    pub status: RunStatus,
    pub worktree_path: String,
}

/// The workstream's runs that recorded a worktree, in [`run_list`] order.
pub fn run_worktrees(conn: &Connection, ws_id: i64) -> Result<Vec<RunWorktree>> {
    let mut stmt = conn.prepare(
        "SELECT unit_id, status, worktree_path FROM runs
         WHERE workstream_id = ?1 AND worktree_path IS NOT NULL
         ORDER BY created_at, rowid",
    )?;
    qall(&mut stmt, [ws_id], |r| {
        Ok(RunWorktree {
            unit_id: r.get(0)?,
            status: en(&r.get::<_, String>(1)?, RunStatus::parse)?,
            worktree_path: r.get(2)?,
        })
    })
}

/// Every distinct worktree path recorded by a run of *any* workstream.
pub fn recorded_worktrees(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT DISTINCT worktree_path FROM runs WHERE worktree_path IS NOT NULL")?;
    qall(&mut stmt, [], |r| r.get(0))
}

/// Matches runs that recorded the directory `?1` or anything below it (`'0'` follows `'/'`), as
/// ranges that `idx_runs_worktree` can answer.
const WORKTREE_WITHIN: &str =
    "(worktree_path = ?1 OR (worktree_path > ?1 || '/' AND worktree_path < ?1 || '0'))";

/// IDs of the in-flight runs of *any* workstream (a checkout can be shared) in directory `path`.
pub fn in_flight_runs_within(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT id FROM runs
         WHERE status IN ('reserved','running','unknown') AND {WORKTREE_WITHIN}
         ORDER BY created_at, id"
    ))?;
    qall(&mut stmt, [path], |r| r.get(0))
}

/// The workstream's units with a run in directory `path`.
pub fn units_within(conn: &Connection, ws_id: i64, path: &str) -> Result<Vec<Unit>> {
    // The unary `+` keeps SQLite from walking all runs of the workstream instead.
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {UNIT_COLS} FROM units WHERE id IN (
           SELECT unit_id FROM runs WHERE +workstream_id = ?2 AND {WORKTREE_WITHIN})
         ORDER BY id"
    ))?;
    qall(&mut stmt, params![path, ws_id], unit_row)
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
    /// The workspace `worktree_path` / `branch` / `head_sha` were observed in, if any. Attached
    /// while the run has none yet; a run that is on another workspace refuses the bind.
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

pub fn run_workspace_conflict(run_id: &str, existing: &str) -> Mu3Error {
    refuse(
        "RUN_WORKSPACE_CONFLICT",
        format!("run {run_id} is already attached to workspace {existing}"),
        json!({ "run": run_id, "workspace": existing }),
    )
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
    match run.workspace_id.as_deref() {
        // The caller observed its SHAs outside this transaction: never mix them with a workspace
        // that another bind attached in the meantime.
        Some(existing) => {
            let observed_elsewhere = match bind.workspace_id {
                Some(id) => id != existing,
                None => bind.worktree_path.is_some() || bind.head_sha.is_some(),
            };
            if observed_elsewhere {
                return Err(run_workspace_conflict(run_id, existing));
            }
        }
        None => {
            if let Some(id) = bind.workspace_id {
                require_workspace_active(&workspace_get(&tx, id)?, run.workstream_id)?;
            }
        }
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

/// A `link.fetch` that put the run's head on the target ref instead of only at `refs/mu3/<run_id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRejection {
    pub head: String,
    /// Where the target ref was before that fetch.
    pub before: Option<String>,
}

/// The run's last rejected fetch, unless it was cleared since.
pub fn fetch_rejection(conn: &Connection, run: &Run) -> Result<Option<FetchRejection>> {
    let meta: Option<String> = conn
        .query_row(
            "SELECT meta_json FROM events
             WHERE workstream_id = ?1 AND run_id = ?2 AND kind = 'mutation'
               AND json_extract(meta_json, '$.op') IN ('fetch_rejected', 'fetch_rejection_cleared')
             ORDER BY seq DESC LIMIT 1",
            params![run.workstream_id, run.id],
            |r| r.get(0),
        )
        .optional()?;
    let meta = meta.map(|m| parse_json(&m)).unwrap_or_default();
    let text = |key: &str| meta[key].as_str().map(str::to_string);
    Ok(text("head").map(|head| FetchRejection {
        head,
        before: text("before"),
    }))
}

pub fn fetch_rejection_record(
    conn: &Connection,
    run: &Run,
    head: &str,
    before: Option<&str>,
) -> Result<()> {
    log_mutation(
        conn,
        run.workstream_id,
        run.unit_id,
        Some(&run.id),
        &format!(
            "link.fetch of run {} put {head} on the target ref; rejected",
            run.id
        ),
        json!({ "op": "fetch_rejected", "head": head, "before": before }),
    )?;
    Ok(())
}

pub fn fetch_rejection_clear(conn: &Connection, run: &Run) -> Result<()> {
    log_mutation(
        conn,
        run.workstream_id,
        run.unit_id,
        Some(&run.id),
        &format!(
            "target ref restored after the rejected link.fetch of run {}",
            run.id
        ),
        json!({ "op": "fetch_rejection_cleared" }),
    )?;
    Ok(())
}

/// Records a disposition for a `work|explore` run.
///
/// Keeping or deferring a `work` run of a code unit needs the worktree checks (`WORKTREE_GONE`,
/// `STATUS_UNOBSERVABLE`, dirty/untracked) that callers run *before* calling this. `verified_head`
/// is the head they checked; if it is not the run's head any more, the disposition is refused.
pub fn run_dispose(
    conn: &Connection,
    run_id: &str,
    disposition: Disposition,
    reason: &str,
    redispose: bool,
    verified_head: Option<&str>,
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
            if disposition != Disposition::Dropped
                && run.status == RunStatus::Done
                && u.deliverable == Deliverable::Code
                && (verified_head.is_none() || verified_head != run.head_sha.as_deref())
            {
                return Err(refuse(
                    "HEAD_MISMATCH",
                    format!(
                        "the checkout of run {run_id} was not checked at its current head {}; retry",
                        run.head_sha.as_deref().unwrap_or("<none>")
                    ),
                    json!({ "run": run_id, "verified_head": verified_head, "run_head": run.head_sha }),
                ));
            }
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
