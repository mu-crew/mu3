use super::runs::observe_workspace;
use super::*;

// ===========================================================================
// Events
// ===========================================================================

pub(crate) fn log_add(ctx: &Ctx, a: &LogAddArgs) -> Result<Out> {
    let mut e = NewEvent::new(a.kind, &a.body);
    e.unit_local_id = a.unit.as_deref();
    e.run_id = a.run.as_deref();
    e.ref_seq = a.ref_seq;
    e.actor = &a.actor;
    let ev = ops::event_add(&ctx.conn, &a.ws, &e)?;
    let next = if ev.kind == EventKind::HumanNeeded {
        vec![hint!(
            "Surface this to the human; resolve with log add --kind human_resolved --ref-seq <seq>";
            "log", "list", "--ws", &a.ws, "--kind", "human_needed"
        )]
    } else {
        vec![]
    };
    ok(json!({ "event": ev }), next)
}

pub(crate) fn log_list(ctx: &Ctx, a: &LogListArgs) -> Result<Out> {
    let evs = ops::event_list(
        &ctx.conn,
        &a.ws,
        &EventFilter {
            since_seq: a.since_seq,
            kind: a.kind,
            unit_local_id: a.unit.as_deref(),
            run_id: a.run.as_deref(),
            limit: a.limit,
        },
    )?;
    ok(json!({ "events": evs, "count": evs.len() }), vec![])
}

// ===========================================================================
// Plugins & effects
// ===========================================================================

pub(crate) fn plugin_add(ctx: &Ctx, a: &PluginAddArgs) -> Result<Out> {
    let rec = plugin::register_plugin(&ctx.conn, &a.name, &a.argv, a.update)?;
    ok(
        json!({ "plugin": rec }),
        vec![hint!("Registered plugins"; "plugin", "list")],
    )
}

pub(crate) fn plugin_list(ctx: &Ctx) -> Result<Out> {
    let list = plugin::list_plugins(&ctx.conn)?;
    ok(json!({ "plugins": list, "count": list.len() }), vec![])
}

pub(crate) fn plugin_rm(ctx: &Ctx, a: &PluginNameArgs) -> Result<Out> {
    plugin::remove_plugin(&ctx.conn, &a.name)?;
    ok(json!({ "removed": a.name }), vec![])
}

/// After an effect settles as applied/not_applied, bring its pending subject row in line.
///
/// Only a subject row that is still waiting on this effect is touched: a host that was
/// meanwhile re-acquired (a newer `ready` incarnation) must not be clobbered by an old effect.
pub(crate) fn repair_subject(conn: &Connection, eff: &EffectRecord) -> Result<Option<String>> {
    let Some(sid) = eff.subject_id.as_deref() else {
        return Ok(None);
    };
    let applied = match eff.status {
        EffectStatus::Applied => true,
        EffectStatus::NotApplied => false,
        _ => return Ok(None),
    };
    if eff.subject_kind.as_deref() == Some("host") {
        return plugin::repair_settled_acquire(conn, eff);
    }
    let waiting = match eff.subject_kind.as_deref() {
        Some("workspace") => match ops::workspace_get(conn, sid) {
            Ok(w) => match eff.method.as_str() {
                "workspace.prepare" => w.state == WorkspaceState::Pending,
                "workspace.remove" => {
                    w.state == WorkspaceState::Active || w.state == WorkspaceState::Pending
                }
                _ => true,
            },
            Err(Mu3Error::NotFound(_)) => false,
            Err(e) => return Err(e),
        },
        _ => true,
    };
    if !waiting {
        return Ok(None);
    }
    let r = &eff.result;
    let res: Result<Option<String>> = (|| match (eff.method.as_str(), applied) {
        ("workspace.prepare", true) => {
            let s = |k: &str| r.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
            if s("path").is_none() {
                return Ok(None);
            }
            ops::workspace_mark_state(
                conn,
                sid,
                WorkspaceState::Active,
                &ops::WorkspaceUpdate {
                    path: s("path"),
                    branch: s("branch"),
                    base_sha: s("base_sha"),
                    head_sha: None,
                },
            )?;
            Ok(Some(format!("workspace '{sid}' -> active")))
        }
        ("workspace.prepare", false) => {
            ops::workspace_mark_state(conn, sid, WorkspaceState::Removed, &Default::default())?;
            Ok(Some(format!(
                "workspace '{sid}' -> removed (prepare did not happen)"
            )))
        }
        ("workspace.remove", true) => {
            ops::workspace_mark_state(conn, sid, WorkspaceState::Removed, &Default::default())?;
            Ok(Some(format!("workspace '{sid}' -> removed")))
        }
        ("workspace.remove", false) => {
            ops::workspace_mark_state(conn, sid, WorkspaceState::Active, &Default::default())?;
            Ok(Some(format!(
                "workspace '{sid}' -> active (remove did not happen)"
            )))
        }
        _ => Ok(None),
    })();
    match res {
        Err(Mu3Error::NotFound(_)) => Ok(None),
        other => other,
    }
}

fn effect_outcome(conn: &Connection, settled: plugin::EffectSettlement) -> Result<Out> {
    let plugin::EffectSettlement {
        effect: eff,
        repaired,
    } = settled;
    // Repair even when the effect was already settled earlier (a previous run may have
    // crashed between settling the effect and fixing its subject row).
    let repaired = match repaired {
        Some(repaired) => Some(repaired),
        None => repair_subject(conn, &eff)?,
    };
    let next = if eff.status == EffectStatus::Unknown {
        vec![hint!(
            "Still unknown: resolve manually once you know what happened";
            "effect", "resolve", &eff.effect_id, "--applied|--not-applied", "--reason", "<why>"
        )]
    } else {
        vec![]
    };
    ok(json!({ "effect": eff, "repaired": repaired }), next)
}

pub(crate) fn plugin_reconcile(ctx: &Ctx, a: &EffectIdArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let eff = plugin::reconcile_effect_with_repair(conn, &a.effect_id)?;
    effect_outcome(conn, eff)
}

pub(crate) fn effect_resolve(ctx: &Ctx, a: &EffectResolveArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let eff = plugin::resolve_effect_manual_with_repair(
        conn,
        &a.effect_id,
        a.applied,
        &a.reason,
        a.host_ref.as_deref(),
    )?;
    effect_outcome(conn, eff)
}

// ===========================================================================
// Hosts
// ===========================================================================

pub(crate) fn host_add(ctx: &Ctx, a: &HostAddArgs) -> Result<Out> {
    let conn = &ctx.conn;
    require_plugin(conn, &a.plugin)?;
    let h = ops::host_register(conn, &a.name, &a.plugin, &a.host_ref, a.repo.as_deref())?;
    ok(
        json!({ "host": h }),
        vec![hint!("Check it is reachable"; "host", "check", &a.name)],
    )
}

pub(crate) fn host_acquire(ctx: &Ctx, a: &HostAcquireArgs) -> Result<Out> {
    let conn = &ctx.conn;
    require_plugin(conn, &a.plugin)?;
    let extra: Value = match &a.params_json {
        Some(s) => serde_json::from_str(s)
            .map_err(|e| Mu3Error::InvalidInput(format!("--params-json is not valid JSON: {e}")))?,
        None => json!({}),
    };
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    ops::host_upsert_pending_in(&tx, &a.name, &a.plugin, None, a.repo.as_deref(), &json!({}))?;
    let pending = plugin::begin_mutating_rpc(
        &tx,
        &a.plugin,
        "host.acquire",
        None,
        Some("host"),
        Some(&a.name),
        json!({ "name": a.name, "params": extra }),
        None,
    )?;
    ctx.attach(pending.effect_id())?;
    tx.commit()?;
    let (effect_id, _) = pending.run(conn)?;
    let h = ops::host_get(conn, &a.name)?;
    ok(
        json!({ "host": h, "effect_id": effect_id }),
        vec![hint!("Check it is reachable"; "host", "check", &a.name)],
    )
}

pub(crate) fn host_check(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let h = ops::host_get(conn, &a.name)?;
    let status = plugin::host_status(conn, &h.plugin_name, &h.host_ref)?;
    let link = plugin::link_check(conn, &h.plugin_name, &h.host_ref)?;
    let eligible = !h.host_ref.is_empty()
        && matches!(
            h.state,
            HostState::Ready | HostState::Degraded | HostState::Unknown
        );
    let state = HostState::parse(&status.state).filter(|s| {
        eligible
            && *s != h.state
            && matches!(
                s,
                HostState::Ready | HostState::Degraded | HostState::Unknown | HostState::Draining
            )
    });
    let host = match state {
        Some(state) => ops::host_update(conn, &a.name, None, status.meta.as_ref(), |current| {
            Ok((current.state == h.state
                && current.updated_at == h.updated_at
                && current.plugin_name == h.plugin_name
                && current.host_ref == h.host_ref)
                .then_some(state))
        })?,
        None => ops::host_get(conn, &a.name)?,
    };
    ok(
        json!({ "host": host, "status": status, "link": link }),
        vec![],
    )
}

pub(crate) fn host_drain(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let h = ops::host_update(conn, &a.name, None, None, |h| {
        if !matches!(
            h.state,
            HostState::Ready | HostState::Degraded | HostState::Draining
        ) {
            return Err(guard(
                "HOST_STATE",
                format!(
                    "host '{}' is {}; only ready|degraded hosts can drain",
                    a.name, h.state
                ),
                json!({ "host": a.name, "state": h.state }),
            ));
        }
        Ok(Some(HostState::Draining))
    })?;
    ok(
        json!({ "host": h }),
        vec![hint!("Release once no runs remain"; "host", "release", &a.name)],
    )
}

pub(crate) fn host_release(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let h = ops::host_get(&tx, &a.name)?;
    if matches!(h.state, HostState::Released | HostState::Pending) || h.host_ref.is_empty() {
        return Err(guard(
            "HOST_STATE",
            format!(
                "host '{}' is {} or has no host reference; nothing to release",
                a.name, h.state
            ),
            json!({ "host": a.name, "state": h.state }),
        ));
    }
    let unresolved: Option<String> = tx
        .query_row(
            "SELECT effect_id FROM effects
         WHERE subject_kind = 'host' AND subject_id = ?1 AND status IN ('pending','unknown')
         ORDER BY rowid LIMIT 1",
            [&a.name],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(effect_id) = unresolved {
        return Err(Mu3Error::GuardRefused {
            code: "HOST_EFFECT_UNRESOLVED",
            message: format!("host '{}' has unresolved effect {effect_id}", a.name),
            details: json!({ "host": a.name, "effect_id": effect_id }),
            next: vec![hint!("Reconcile the unresolved effect"; "plugin", "reconcile", &effect_id)],
        });
    }
    let busy_runs: i64 = tx.query_row(
        "SELECT COUNT(*) FROM runs WHERE host_id = ?1 AND status IN ('reserved','running','unknown')",
        params![h.id],
        |r| r.get(0),
    )?;
    let busy_ws: i64 = tx.query_row(
        "SELECT COUNT(*) FROM workspaces WHERE host_id = ?1 AND state IN ('pending','active')",
        params![h.id],
        |r| r.get(0),
    )?;
    if busy_runs + busy_ws > 0 {
        return Err(guard(
            "HOST_IN_USE",
            format!(
                "host '{}' still has {busy_runs} in-flight run(s) and {busy_ws} workspace(s)",
                a.name
            ),
            json!({ "host": a.name, "runs": busy_runs, "workspaces": busy_ws }),
        ));
    }
    let pending = plugin::begin_mutating_rpc(
        &tx,
        &h.plugin_name,
        "host.release",
        None,
        Some("host"),
        Some(&a.name),
        json!({ "host_ref": h.host_ref }),
        None,
    )?;
    ctx.attach(pending.effect_id())?;
    tx.commit()?;
    let (effect_id, _) = pending.run(conn)?;
    let h = ops::host_get(conn, &a.name)?;
    ok(json!({ "host": h, "effect_id": effect_id }), vec![])
}

pub(crate) fn host_list(ctx: &Ctx) -> Result<Out> {
    let hosts = ops::host_list(&ctx.conn)?;
    ok(json!({ "hosts": hosts, "count": hosts.len() }), vec![])
}

// ===========================================================================
// Workspaces
// ===========================================================================

pub(crate) fn workspace_prepare(ctx: &Ctx, a: &WorkspacePrepareArgs) -> Result<Out> {
    let conn = &ctx.conn;
    if !git::is_valid_sha(&a.base_sha) {
        return Err(Mu3Error::InvalidInput(format!(
            "--base-sha must be a full 40- or 64-hex commit id, got {:?}",
            a.base_sha
        )));
    }
    require_plugin(conn, &a.plugin)?;
    let ws = ops::ws_get(conn, &a.ws)?;
    let host = match &a.host {
        Some(h) => {
            let rec = ops::host_get(conn, h)?;
            if rec.plugin_name != a.plugin {
                return Err(Mu3Error::InvalidInput(format!(
                    "host '{h}' belongs to plugin '{}', not '{}'",
                    rec.plugin_name, a.plugin
                )));
            }
            Some(rec)
        }
        None => None,
    };
    let pending = ops::workspace_upsert_pending(
        conn,
        &a.ws,
        &ops::WorkspaceInput {
            id: None,
            host_id: host.as_ref().map(|h| h.id),
            plugin_name: Some(&a.plugin),
            // The checkout path is unknown until the plugin answers; `repo` is the *source*.
            path: "",
            branch: a.branch.as_deref(),
            base_sha: Some(&a.base_sha),
        },
    )?;
    let mut p = json!({ "repo": a.repo, "base_sha": a.base_sha });
    if let Some(h) = &host {
        p["host_ref"] = json!(h.host_ref);
    }
    if let Some(b) = &a.branch {
        p["branch"] = json!(b);
    }
    if let Some(lr) = &ws.repo {
        p["local_repo"] = json!(lr);
    }
    let (effect_id, res) = match ctx.mutating(
        &a.plugin,
        "workspace.prepare",
        Some(ws.id),
        "workspace",
        &pending.id,
        p,
    ) {
        Ok(x) => x,
        Err(e) => {
            if !matches!(e, Mu3Error::EffectOutcomeUnknown { .. }) {
                let _ = ops::workspace_mark_state(
                    conn,
                    &pending.id,
                    WorkspaceState::Removed,
                    &Default::default(),
                );
            }
            return Err(e);
        }
    };
    let s = |k: &str| res.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let Some(path) = s("path") else {
        let _ = plugin::mark_effect_unknown(conn, &effect_id, &res);
        return Err(Mu3Error::Plugin {
            code: "PLUGIN_BAD_RESPONSE",
            message: "workspace.prepare did not return path".into(),
            details: json!({ "plugin": a.plugin, "result": res, "effect_id": effect_id }),
            next: vec![hint!("Reconcile the effect"; "plugin", "reconcile", &effect_id)],
        });
    };
    let mut warnings = vec![];
    if let Some(b) = s("base_sha") {
        if b != a.base_sha {
            warnings.push(format!(
                "plugin reported base_sha {b}, requested {}",
                a.base_sha
            ));
        }
    }
    let w = ops::workspace_mark_state(
        conn,
        &pending.id,
        WorkspaceState::Active,
        &ops::WorkspaceUpdate {
            path: Some(path),
            branch: s("branch").or(a.branch.as_deref()),
            base_sha: s("base_sha"),
            head_sha: None,
        },
    )?;
    ok(
        json!({ "workspace": w, "effect_id": effect_id, "warnings": warnings }),
        vec![hint!(
            "Attach it to a run";
            "run", "bind", "<run_id>", "--workspace-id", &w.id
        )],
    )
}

pub(crate) fn workspace_status(ctx: &Ctx, a: &WorkspaceIdArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let w = ops::workspace_get(conn, &a.workspace_id)?;
    if w.state != WorkspaceState::Active {
        return ok(json!({ "workspace": w, "observed": null }), vec![]);
    }
    let o = observe_workspace(conn, &w)?;
    ok(json!({ "workspace": w, "observed": o }), vec![])
}

pub(crate) fn workspace_remove(ctx: &Ctx, a: &WorkspaceRemoveArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let w = ops::workspace_get(conn, &a.workspace_id)?;
    if w.state == WorkspaceState::Removed || (!a.force && w.state != WorkspaceState::Active) {
        let hint = if w.state == WorkspaceState::Pending {
            "; resolve any pending/unknown effects first, then pass --force --reason <why> if still stuck"
        } else {
            "; only active workspaces can be removed"
        };
        return Err(guard(
            "WORKSPACE_NOT_ACTIVE",
            format!("workspace {} is {}{hint}", w.id, w.state),
            json!({ "workspace": w.id, "state": w.state }),
        ));
    }
    if w.state == WorkspaceState::Pending {
        let unresolved: i64 = conn.query_row(
            "SELECT COUNT(*) FROM effects WHERE subject_kind = 'workspace' AND subject_id = ?1 AND status IN ('pending','unknown')",
            params![w.id],
            |r| r.get(0),
        )?;
        if unresolved > 0 {
            return Err(guard(
                "EFFECT_UNRESOLVED",
                format!(
                    "workspace {} still has {unresolved} unresolved effect(s); run `mu3 plugin reconcile` or `mu3 effect resolve` first",
                    w.id
                ),
                json!({ "workspace": w.id, "unresolved_effects": unresolved }),
            ));
        }
        let reason = a.reason.as_deref().map(str::trim).unwrap_or("");
        if reason.is_empty() {
            return Err(guard(
                "REASON_REQUIRED",
                format!(
                    "removing pending workspace {} with --force requires --reason <why>",
                    w.id
                ),
                json!({ "workspace": w.id, "state": w.state }),
            ));
        }
    }
    let busy: i64 = conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE workspace_id = ?1 AND status IN ('reserved','running','unknown')",
        params![w.id],
        |r| r.get(0),
    )?;
    if busy > 0 {
        return Err(guard(
            "WORKSPACE_IN_USE",
            format!("workspace {} still has {busy} in-flight run(s)", w.id),
            json!({ "workspace": w.id, "runs": busy }),
        ));
    }
    let Some(pn) = w.plugin_name.clone() else {
        let w =
            ops::workspace_mark_state(conn, &w.id, WorkspaceState::Removed, &Default::default())?;
        return ok(json!({ "workspace": w, "effect_id": null }), vec![]);
    };
    if a.force && w.state == WorkspaceState::Pending && w.path.is_empty() {
        let reason = a.reason.as_deref().map(str::trim).unwrap_or("");
        let w =
            ops::workspace_mark_state(conn, &w.id, WorkspaceState::Removed, &Default::default())?;
        ops::log_mutation(
            conn,
            w.workstream_id,
            None,
            None,
            &format!("workspace {} force-removed from pending: {reason}", w.id),
            json!({ "workspace_id": w.id, "from": "pending", "reason": reason }),
        )?;
        return ok(json!({ "workspace": w, "effect_id": null }), vec![]);
    }
    let host_ref = host_ref_of(conn, w.host_id)?;
    let mut p = json!({ "path": w.path });
    if let Some(h) = host_ref {
        p["host_ref"] = json!(h);
    }
    if a.force {
        p["force"] = json!(true);
    }
    let (effect_id, _res) = ctx.mutating(
        &pn,
        "workspace.remove",
        Some(w.workstream_id),
        "workspace",
        &w.id,
        p,
    )?;
    let w = ops::workspace_mark_state(conn, &w.id, WorkspaceState::Removed, &Default::default())?;
    ok(json!({ "workspace": w, "effect_id": effect_id }), vec![])
}

pub(crate) fn workspace_list(ctx: &Ctx, a: &WorkspaceListArgs) -> Result<Out> {
    let list = ops::workspace_list(&ctx.conn, Some(&a.ws))?;
    ok(json!({ "workspaces": list, "count": list.len() }), vec![])
}
