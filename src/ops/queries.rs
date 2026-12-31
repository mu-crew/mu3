use super::units::{edge_views, unit_db_checks};
use super::ws::ws_db_checks;
use super::*;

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

/// Is the run's latest landing solid *for its current head*? `run reobserve` moves the head and
/// leaves the rows of earlier heads behind.
fn has_solid_landing(
    conn: &Connection,
    unit_id: i64,
    run_id: &str,
    head_sha: Option<&str>,
) -> Result<bool> {
    Ok(landing_latest(conn, unit_id, Some(run_id))?
        .is_some_and(|l| l.rung.is_solid() && l.source_sha.as_deref() == head_sha))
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
        let mut stmt = conn.prepare_cached(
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
        let mut stmt = conn.prepare_cached(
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
        let mut stmt = conn.prepare_cached(
            "SELECT r.id, u.local_id, r.status FROM runs r LEFT JOIN units u ON u.id = r.unit_id
             WHERE r.workstream_id = ?1 AND r.status IN ('reserved','running','unknown')
               AND (r.status = 'unknown' OR (r.status = 'reserved' AND r.created_at < ?2))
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
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND status IN ('open','active') ORDER BY id"
        ))?;
        let units = qall(&mut stmt, [ws.id], unit_row)?;
        for u in units {
            let (v, targets) = unit_db_checks(conn, &u)?;
            let has_done_run: bool = conn
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE unit_id = ?1 AND status = 'done')",
                )?
                .query_row([u.id], |r| r.get(0))?;
            let has_blockers: bool = conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM edges WHERE blocked_id = ?1)")?
                .query_row([u.id], |r| r.get(0))?;
            let evidence_of_work = u.deliverable == Deliverable::Code
                || has_done_run
                || (u.kind == UnitKind::Goal && has_blockers);
            if v.is_empty() && evidence_of_work {
                ready_close.insert(u.id);
                // A code unit that passes has its current run among the landing targets.
                let needs_landing = match targets.iter().find(|(t, _)| t.id == u.id) {
                    Some((_, run)) => {
                        !has_solid_landing(conn, u.id, &run.id, run.head_sha.as_deref())?
                    }
                    None => false,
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
        let total_units: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM units WHERE workstream_id = ?1")?
            .query_row([ws.id], |r| r.get(0))?;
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
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {UNIT_COLS} FROM units WHERE workstream_id = ?1 AND status = 'open'
               AND NOT EXISTS (SELECT 1 FROM edges e JOIN units b ON b.id = e.blocker_id
                               WHERE e.blocked_id = units.id AND b.status NOT IN ('done','rejected','wontfix'))
               AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.unit_id = units.id AND r.status IN ('reserved','running','unknown'))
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

/// The run columns `ws stats` aggregates (no `summary`/`evidence`).
struct StatsRun {
    id: String,
    unit_id: Option<i64>,
    kind: RunKind,
    status: RunStatus,
    verdict: Option<Verdict>,
    provider: Option<String>,
    model: Option<String>,
    head_sha: Option<String>,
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
    let runs = {
        let mut stmt = conn.prepare(
            "SELECT id, unit_id, kind, status, verdict, provider, model, head_sha
             FROM runs WHERE workstream_id = ?1 ORDER BY created_at, rowid",
        )?;
        qall(&mut stmt, [ws.id], |r| {
            Ok(StatsRun {
                id: r.get(0)?,
                unit_id: r.get(1)?,
                kind: en(&r.get::<_, String>(2)?, RunKind::parse)?,
                status: en(&r.get::<_, String>(3)?, RunStatus::parse)?,
                verdict: opt_en(r.get(4)?, Verdict::parse)?,
                provider: r.get(5)?,
                model: r.get(6)?,
                head_sha: r.get(7)?,
            })
        })?
    };
    let head_by_run: HashMap<&str, Option<&str>> = runs
        .iter()
        .map(|r| (r.id.as_str(), r.head_sha.as_deref()))
        .collect();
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
                let cur_head = head_by_run.get(cur_id).copied().flatten();
                if has_solid_landing(conn, u.id, cur_id, cur_head)? {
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

/// Compact overview (default `mu3 status`) and its `counts`: [`status_header`] plus
/// [`status_units`], with unit counts derived directly from the loaded `units` slice so
/// `counts.units_total` always agrees with `units.len()` even without an outer read transaction.
pub fn status_overview(
    conn: &Connection,
    ws_name: &str,
    next_items_count: usize,
) -> Result<(Value, Value)> {
    let mut overview = status_header(conn, ws_name, next_items_count)?;
    let units = status_units(conn, ws_name)?;
    let mut by_status: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for u in &units {
        if let Some(status) = u.get("status").and_then(|v| v.as_str()) {
            *by_status.entry(status.to_string()).or_insert(0) += 1;
        }
    }
    if let Some(counts_obj) = overview.get_mut("counts").and_then(|v| v.as_object_mut()) {
        counts_obj.insert("units_total".into(), json!(units.len() as i64));
        counts_obj.insert("units_by_status".into(), json!(by_status));
    }
    let counts = overview["counts"].clone();
    overview.insert("units".into(), json!(units));
    Ok((Value::Object(overview), counts))
}

/// `workstream`, `counts` and `sections` of `mu3 status`, computed with aggregate queries only.
pub fn status_header(
    conn: &Connection,
    ws_name: &str,
    next_items_count: usize,
) -> Result<serde_json::Map<String, Value>> {
    let ws = ws_get(conn, ws_name)?;
    let count =
        |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [ws.id], |r| r.get::<_, i64>(0))?) };

    let by_status: Vec<(String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT status, COUNT(*) FROM units WHERE workstream_id = ?1 GROUP BY status",
        )?;
        qall(&mut stmt, [ws.id], |r| Ok((r.get(0)?, r.get(1)?)))?
    };
    let units_total: i64 = by_status.iter().map(|(_, n)| n).sum();
    let units_by_status: serde_json::Map<String, Value> =
        by_status.into_iter().map(|(s, n)| (s, json!(n))).collect();
    let edges = count("SELECT COUNT(*) FROM edges WHERE workstream_id = ?1")?;
    let runs_total = count("SELECT COUNT(*) FROM runs WHERE workstream_id = ?1")?;
    let in_flight = count(
        "SELECT COUNT(*) FROM runs WHERE workstream_id = ?1
           AND status IN ('reserved','running','unknown')",
    )?;
    // `+wave` keeps SQLite off the dense `(workstream_id, wave)` index so each half uses its
    // sparse partial index. On a read-only/busy legacy DB where those indexes aren't present yet,
    // keep the original `wave IS NOT NULL` query so SQLite still uses `idx_runs_ws_wave`.
    let has_index = |name: &str| -> Result<bool> {
        let mut s = conn.prepare(&format!("PRAGMA index_info('{name}')"))?;
        Ok(s.exists([])?)
    };
    let open_waves = if has_index("idx_runs_ws_in_flight")? && has_index("idx_runs_ws_undisposed")?
    {
        count(
            "SELECT COUNT(*) FROM (
               SELECT unit_id, wave FROM runs
               WHERE workstream_id = ?1 AND +wave IS NOT NULL AND kind IN ('work','explore')
                 AND status IN ('reserved','running','unknown')
               UNION
               SELECT unit_id, wave FROM runs
               WHERE workstream_id = ?1 AND +wave IS NOT NULL AND status = 'done' AND disposition IS NULL
                 AND (kind = 'explore' OR (kind = 'work' AND wave IS NOT NULL)))",
        )?
    } else {
        count(
            "SELECT COUNT(*) FROM (
               SELECT DISTINCT unit_id, wave FROM runs
               WHERE workstream_id = ?1 AND wave IS NOT NULL AND kind IN ('work','explore')
                 AND (status IN ('reserved','running','unknown')
                      OR (status = 'done' AND disposition IS NULL)))",
        )?
    };
    let human = count(
        "SELECT COUNT(*) FROM events e WHERE workstream_id = ?1 AND kind = 'human_needed'
           AND NOT EXISTS (SELECT 1 FROM events r WHERE r.kind = 'human_resolved' AND r.ref_seq = e.seq)",
    )?;

    let mut out = serde_json::Map::new();
    out.insert(
        "workstream".into(),
        json!({
            "name": ws.name,
            "status": ws.status,
            "repo": ws.repo,
            "base_ref": ws.base_ref,
            "target_ref": ws.target_ref,
        }),
    );
    out.insert(
        "counts".into(),
        json!({
            "units_total": units_total,
            "units_by_status": units_by_status,
            "edges": edges,
            "runs_total": runs_total,
            "runs_in_flight": in_flight,
            "open_waves": open_waves,
            "human_needed": human,
            "next_items": next_items_count,
        }),
    );
    out.insert(
        "sections".into(),
        json!({
            "dag": { "edges": edges },
            "runs": { "total": runs_total, "in_flight": in_flight },
            "waves": { "open": open_waves },
            "human": { "open": human },
            "next": { "items": next_items_count },
        }),
    );
    Ok(out)
}

/// The run columns shown on compact `status` units (no `summary`/`evidence`).
struct CompactRun {
    id: String,
    unit_id: i64,
    kind: RunKind,
    status: RunStatus,
    verdict: Option<Verdict>,
    subject_sha: Option<String>,
    head_sha: Option<String>,
    worktree_path: Option<String>,
}

/// Compact units with blockers and latest work / review / landing (`status`, `--section units|dag`).
pub fn status_units(conn: &Connection, ws_name: &str) -> Result<Vec<Value>> {
    let ws = ws_get(conn, ws_name)?;
    let units = unit_list(conn, ws_name, None)?;
    let edges = edge_views(conn, ws.id)?;
    let blockers = blockers_by_unit(&edges);
    let runs = {
        let mut stmt = conn.prepare(
            "SELECT id, unit_id, kind, status, verdict, subject_sha, head_sha, worktree_path
             FROM runs
             WHERE workstream_id = ?1 AND unit_id IS NOT NULL AND kind IN ('work','review')
             ORDER BY created_at, rowid",
        )?;
        qall(&mut stmt, [ws.id], |r| {
            Ok(CompactRun {
                id: r.get(0)?,
                unit_id: r.get(1)?,
                kind: en(&r.get::<_, String>(2)?, RunKind::parse)?,
                status: en(&r.get::<_, String>(3)?, RunStatus::parse)?,
                verdict: opt_en(r.get(4)?, Verdict::parse)?,
                subject_sha: r.get(5)?,
                head_sha: r.get(6)?,
                worktree_path: r.get(7)?,
            })
        })?
    };
    let mut latest_work: HashMap<i64, &CompactRun> = HashMap::new();
    let mut latest_review: HashMap<i64, &CompactRun> = HashMap::new();
    for r in &runs {
        if r.kind == RunKind::Work {
            latest_work.insert(r.unit_id, r);
        } else {
            latest_review.insert(r.unit_id, r);
        }
    }

    let mut out = Vec::with_capacity(units.len());
    for u in &units {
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
        out.push(json!({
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
    Ok(out)
}

fn blockers_by_unit(edges: &[EdgeView]) -> HashMap<&str, Vec<&str>> {
    let mut blockers: HashMap<&str, Vec<&str>> = HashMap::new();
    for e in edges {
        blockers
            .entry(e.blocked.as_str())
            .or_default()
            .push(e.blocker.as_str());
    }
    blockers
}

/// Unresolved `human_needed` events, oldest first.
pub fn status_human_needed(conn: &Connection, ws_name: &str) -> Result<Vec<Event>> {
    let ws = ws_get(conn, ws_name)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {EVENT_COLS} FROM events e WHERE workstream_id = ?1 AND kind = 'human_needed'
           AND NOT EXISTS (SELECT 1 FROM events r WHERE r.kind = 'human_resolved' AND r.ref_seq = e.seq)
         ORDER BY seq"
    ))?;
    qall(&mut stmt, [ws.id], event_row)
}

/// The run columns shown on an open wave's arms, plus the wave they belong to.
struct WaveArm {
    unit_id: Option<i64>,
    unit: Option<String>,
    wave: String,
    run_id: String,
    kind: RunKind,
    status: RunStatus,
    disposition: Option<Disposition>,
    head_sha: Option<String>,
}

/// Waves with arms (work|explore) still in flight or awaiting disposition, with all their arms.
pub fn status_open_waves(conn: &Connection, ws_name: &str) -> Result<Vec<Value>> {
    let ws = ws_get(conn, ws_name)?;
    let mut stmt = conn.prepare(
        "SELECT r.unit_id, u.local_id, r.wave, r.id, r.kind, r.status, r.disposition, r.head_sha
         FROM runs r LEFT JOIN units u ON u.id = r.unit_id
         WHERE r.workstream_id = ?1 AND r.wave IS NOT NULL AND r.kind IN ('work','explore')
         ORDER BY r.created_at, r.rowid",
    )?;
    let arms = qall(&mut stmt, [ws.id], |r| {
        Ok(WaveArm {
            unit_id: r.get(0)?,
            unit: r.get(1)?,
            wave: r.get(2)?,
            run_id: r.get(3)?,
            kind: en(&r.get::<_, String>(4)?, RunKind::parse)?,
            status: en(&r.get::<_, String>(5)?, RunStatus::parse)?,
            disposition: opt_en(r.get(6)?, Disposition::parse)?,
            head_sha: r.get(7)?,
        })
    })?;
    Ok(group_open_waves(arms))
}

/// Groups arms by unit and wave (first-seen order), keeping waves with a pending arm.
fn group_open_waves(arms: impl IntoIterator<Item = WaveArm>) -> Vec<Value> {
    let mut waves: Vec<Vec<WaveArm>> = Vec::new();
    for arm in arms {
        match waves
            .iter_mut()
            .find(|w| w[0].unit_id == arm.unit_id && w[0].wave == arm.wave)
        {
            Some(wave) => wave.push(arm),
            None => waves.push(vec![arm]),
        }
    }
    waves
        .iter()
        .filter_map(|arms| {
            let pending = arms
                .iter()
                .filter(|a| {
                    a.status.is_blocking()
                        || (a.status == RunStatus::Done && a.disposition.is_none())
                })
                .count();
            (pending > 0).then(|| {
                json!({
                    "unit": arms[0].unit,
                    "wave": arms[0].wave,
                    "pending": pending,
                    "arms": arms.iter().map(|a| json!({
                        "run_id": a.run_id, "kind": a.kind, "status": a.status,
                        "disposition": a.disposition, "head_sha": a.head_sha,
                    })).collect::<Vec<_>>(),
                })
            })
        })
        .collect()
}

/// Full structured snapshot of one workstream (used by `status --section all` and tests).
pub fn status_snapshot(conn: &Connection, ws_name: &str) -> Result<Value> {
    let ws = ws_get(conn, ws_name)?;
    let units = unit_list(conn, ws_name, None)?;
    let edges = edge_views(conn, ws.id)?;
    let blockers = blockers_by_unit(&edges);
    let runs = run_list(conn, ws_name, &RunFilter::default())?;
    // Derived from `runs`, not queried again, so the two always agree.
    let local_by_id: HashMap<i64, &str> =
        units.iter().map(|u| (u.id, u.local_id.as_str())).collect();
    let open_waves = group_open_waves(runs.iter().filter_map(|r| {
        let wave = r.wave.clone()?;
        matches!(r.kind, RunKind::Work | RunKind::Explore).then(|| WaveArm {
            unit_id: r.unit_id,
            unit: r
                .unit_id
                .and_then(|id| local_by_id.get(&id))
                .map(|s| s.to_string()),
            wave,
            run_id: r.id.clone(),
            kind: r.kind,
            status: r.status,
            disposition: r.disposition,
            head_sha: r.head_sha.clone(),
        })
    }));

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

    Ok(json!({
        "workstream": ws,
        "units": units_json,
        "edges": edges,
        "runs": runs,
        "latest_landings": latest_landings,
        "human_needed": status_human_needed(conn, ws_name)?,
        "open_waves": open_waves,
    }))
}
