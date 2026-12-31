use super::*;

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

/// Reserve a pending host in the same transaction as its acquire effect.
/// A host name can be reused after release once its effects have settled.
pub fn host_upsert_pending_in(
    tx: &Transaction<'_>,
    name: &str,
    plugin_name: &str,
    host_ref: Option<&str>,
    repo: Option<&str>,
    meta: &Value,
) -> Result<HostRecord> {
    host_upsert(
        tx,
        name,
        plugin_name,
        host_ref,
        repo,
        meta,
        HostState::Pending,
    )
}

/// Register a known host, including a reference missing from an older acquire resolution.
pub fn host_register(
    conn: &Connection,
    name: &str,
    plugin_name: &str,
    host_ref: &str,
    repo: Option<&str>,
) -> Result<HostRecord> {
    if host_ref.trim().is_empty() {
        return Err(Mu3Error::InvalidInput("host ref must not be empty".into()));
    }
    let tx = begin(conn)?;
    let host = host_upsert(
        &tx,
        name,
        plugin_name,
        Some(host_ref),
        repo,
        &json!({}),
        HostState::Ready,
    )?;
    tx.commit()?;
    Ok(host)
}

fn host_upsert(
    tx: &Transaction<'_>,
    name: &str,
    plugin_name: &str,
    host_ref: Option<&str>,
    repo: Option<&str>,
    meta: &Value,
    state: HostState,
) -> Result<HostRecord> {
    if name.trim().is_empty() {
        return Err(Mu3Error::InvalidInput("host name must not be empty".into()));
    }
    let now = now_utc();
    let meta_s = serde_json::to_string(meta)?;
    let existing: Option<(i64, String, String, String)> = tx
        .query_row(
            "SELECT id, state, plugin_name, host_ref FROM hosts WHERE name = ?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    if let Some((id, prior, plugin, reference)) = &existing {
        if state == HostState::Ready
            && matches!(prior.as_str(), "pending" | "unknown" | "ready")
            && plugin == plugin_name
            && reference.is_empty()
        {
            let applied_acquire: bool = tx.query_row(
                "SELECT COALESCE((
                    SELECT method = 'host.acquire' AND status = 'applied'
                    FROM effects WHERE subject_kind = 'host' AND subject_id = ?1
                    ORDER BY rowid DESC LIMIT 1
                ), 0)",
                [name],
                |r| r.get(0),
            )?;
            if applied_acquire {
                tx.execute(
                    "UPDATE hosts SET host_ref = ?2, repo = COALESCE(?3, repo), state = 'ready', updated_at = ?4 WHERE id = ?1",
                    params![id, host_ref, repo, now],
                )?;
                return host_get_by_id(tx, *id);
            }
        }
        if prior != "released" {
            return Err(refuse(
                "HOST_EXISTS",
                format!("host '{name}' already exists in state {prior}"),
                json!({ "host": name, "state": prior }),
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
        Some((id, ..)) => {
            tx.execute(
                "UPDATE hosts SET plugin_name = ?2, host_ref = ?3, repo = ?4, state = ?5, meta_json = ?6, updated_at = ?7 WHERE id = ?1",
                params![id, plugin_name, host_ref.unwrap_or(""), repo, state.as_str(), meta_s, now],
            )?;
            id
        }
        None => {
            tx.execute(
                "INSERT INTO hosts (name, plugin_name, host_ref, repo, state, meta_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![name, plugin_name, host_ref.unwrap_or(""), repo, state.as_str(), meta_s, now],
            )?;
            tx.last_insert_rowid()
        }
    };
    host_get_by_id(tx, id)
}

/// Compare and update a host under the same writer lock.
pub fn host_update(
    conn: &Connection,
    name: &str,
    host_ref: Option<&str>,
    meta: Option<&Value>,
    state: impl FnOnce(&HostRecord) -> Result<Option<HostState>>,
) -> Result<HostRecord> {
    let tx = begin(conn)?;
    let host = host_get(&tx, name)?;
    let Some(state) = state(&host)? else {
        tx.commit()?;
        return Ok(host);
    };
    let meta_s = meta.map(serde_json::to_string).transpose()?;
    tx.execute(
        "UPDATE hosts SET state = ?2, host_ref = COALESCE(?3, host_ref), meta_json = COALESCE(?4, meta_json), updated_at = ?5 WHERE id = ?1",
        params![host.id, state.as_str(), host_ref, meta_s, now_utc()],
    )?;
    let rec = host_get_by_id(&tx, host.id)?;
    tx.commit()?;
    Ok(rec)
}

pub(super) fn require_host_not_releasing(tx: &Transaction<'_>, host: &HostRecord) -> Result<()> {
    let release: Option<(String, String)> = tx
        .query_row(
            "SELECT effect_id, status FROM effects
             WHERE subject_kind = 'host' AND subject_id = ?1 AND method = 'host.release'
             AND status IN ('pending','unknown') ORDER BY rowid DESC LIMIT 1",
            [&host.name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((effect_id, status)) = release else {
        return Ok(());
    };
    let next = if status == "unknown" {
        vec![NextHint::new(
            ["mu3", "plugin", "reconcile", &effect_id],
            "Reconcile the unknown host release",
        )]
    } else {
        vec![]
    };
    Err(Mu3Error::GuardRefused {
        code: "HOST_NOT_READY",
        message: format!(
            "host '{}' has an unresolved release effect {effect_id}",
            host.name
        ),
        details: json!({
            "host": host.name, "state": host.state, "release_in_progress": true, "effect_id": effect_id,
        }),
        next,
    })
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

/// Runs may only attach to an `active` workspace of their own workstream.
pub fn require_workspace_active(w: &WorkspaceRecord, ws_id: i64) -> Result<()> {
    if w.workstream_id != ws_id {
        return Err(refuse(
            "CROSS_WORKSTREAM",
            format!("workspace {} belongs to another workstream", w.id),
            json!({ "workspace": w.id }),
        ));
    }
    if w.state != WorkspaceState::Active {
        return Err(refuse(
            "WORKSPACE_NOT_ACTIVE",
            format!("workspace {} is {}", w.id, w.state),
            json!({ "workspace": w.id, "state": w.state }),
        ));
    }
    Ok(())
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

/// Reserve a pending workspace in the same transaction as its prepare effect.
pub fn workspace_upsert_pending(
    tx: &Transaction<'_>,
    ws_name: &str,
    input: &WorkspaceInput<'_>,
) -> Result<WorkspaceRecord> {
    let ws = ws_get(tx, ws_name)?;
    require_ws_open(&ws)?;
    if let Some(id) = input.host_id {
        let host = host_get_by_id(tx, id)?;
        require_host_not_releasing(tx, &host)?;
        if host.state == HostState::Released {
            return Err(refuse(
                "HOST_NOT_READY",
                format!("host '{}' is released", host.name),
                json!({ "host": host.name, "state": host.state }),
            ));
        }
    }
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
    workspace_get(tx, &id)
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
