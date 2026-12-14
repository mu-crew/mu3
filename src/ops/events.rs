use super::*;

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
