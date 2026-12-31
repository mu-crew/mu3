use super::*;

// ---------------------------------------------------------------------------
// Landings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LandingInput<'a> {
    pub run_id: &'a str,
    pub rung: LandingRung,
    /// The SHAs the rung was verified for. A `source_sha` that is no longer the run's `head_sha`
    /// is refused. Defaults to the run's `base_sha` / `head_sha` when `None`.
    pub base_sha: Option<&'a str>,
    pub source_sha: Option<&'a str>,
    pub landed_base_sha: Option<&'a str>,
    pub landed_sha: Option<&'a str>,
}

/// Appends a landing observation for a run that belongs to a unit. The
/// `target_ref` is always the workstream's fixed `target_ref`.
pub fn landing_record(conn: &Connection, input: &LandingInput<'_>) -> Result<Landing> {
    let tx = begin(conn)?;
    let landing = landing_insert(&tx, input)?;
    tx.commit()?;
    Ok(landing)
}

/// [`landing_record`] inside the caller's transaction.
pub(super) fn landing_insert(tx: &Transaction<'_>, input: &LandingInput<'_>) -> Result<Landing> {
    let run = require_run(tx, input.run_id)?;
    let Some(unit_id) = run.unit_id else {
        return Err(refuse(
            "RUN_NOT_ON_UNIT",
            format!("run {} has no unit; landings attach to unit runs", run.id),
            json!({ "run": run.id }),
        ));
    };
    let ws = ws_by_id(tx, run.workstream_id)?;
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
    if let Some(prev) = landing_latest(tx, unit_id, Some(&run.id))? {
        if prev.rung == input.rung
            && prev.target_ref == ws.target_ref
            && prev.source_sha == resolved_source
            && prev.landed_base_sha.as_deref() == input.landed_base_sha
            && prev.landed_sha.as_deref() == input.landed_sha
        {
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
    Ok(tx.query_row(
        &format!("SELECT {LANDING_COLS} FROM landings WHERE id = ?1"),
        [tx.last_insert_rowid()],
        landing_row,
    )?)
}

/// Most recent landing for a unit, optionally restricted to one run.
pub fn landing_latest(
    conn: &Connection,
    unit_id: i64,
    run_id: Option<&str>,
) -> Result<Option<Landing>> {
    Ok(conn
        // The unit's own `workstream_id` is redundant (composite FK) but lets this use
        // `idx_landings_unit` instead of walking the whole table.
        .prepare_cached(&format!(
            "SELECT {LANDING_COLS} FROM landings
             WHERE workstream_id = (SELECT workstream_id FROM units WHERE id = ?1)
               AND unit_id = ?1 AND (?2 IS NULL OR run_id = ?2)
             ORDER BY id DESC LIMIT 1"
        ))?
        .query_row(params![unit_id, run_id], landing_row)
        .optional()?)
}
