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
    let waiting = match eff.subject_kind.as_deref() {
        Some("host") => match ops::host_get(conn, sid) {
            Ok(h) => match eff.method.as_str() {
                "host.acquire" => matches!(h.state, HostState::Pending | HostState::Unknown),
                "host.release" => {
                    h.state != HostState::Released
                        && eff.params.get("host_ref").and_then(Value::as_str)
                            == Some(h.host_ref.as_str())
                }
                _ => matches!(h.state, HostState::Pending | HostState::Unknown),
            },
            Err(Mu3Error::NotFound(_)) => false,
            Err(e) => return Err(e),
        },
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
        ("host.acquire", true) => match r.get("host_ref").and_then(Value::as_str) {
            Some(hr) => {
                ops::host_mark_state(conn, sid, HostState::Ready, Some(hr), r.get("meta"))?;
                Ok(Some(format!("host '{sid}' -> ready")))
            }
            None => Ok(None),
        },
        ("host.acquire", false) => {
            ops::host_mark_state(conn, sid, HostState::Released, None, None)?;
            Ok(Some(format!(
                "host '{sid}' -> released (acquire did not happen)"
            )))
        }
        ("host.release", true) => {
            ops::host_mark_state(conn, sid, HostState::Released, None, None)?;
            Ok(Some(format!("host '{sid}' -> released")))
        }
        ("host.release", false) => {
            ops::host_mark_state(conn, sid, HostState::Ready, None, None)?;
            Ok(Some(format!(
                "host '{sid}' -> ready (release did not happen)"
            )))
        }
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

pub(crate) fn effect_outcome(conn: &Connection, eff: EffectRecord) -> Result<Out> {
    // Repair even when the effect was already settled earlier (a previous run may have
    // crashed between settling the effect and fixing its subject row).
    let repaired = repair_subject(conn, &eff)?;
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
    let eff = plugin::reconcile_effect(conn, &a.effect_id)?;
    effect_outcome(conn, eff)
}

pub(crate) fn effect_resolve(ctx: &Ctx, a: &EffectResolveArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let eff = plugin::resolve_effect_manual(conn, &a.effect_id, a.applied, &a.reason)?;
    effect_outcome(conn, eff)
}

// ===========================================================================
// Hosts
// ===========================================================================

pub(crate) fn host_add(ctx: &Ctx, a: &HostAddArgs) -> Result<Out> {
    let conn = &ctx.conn;
    require_plugin(conn, &a.plugin)?;
    ops::host_upsert_pending(
        conn,
        &a.name,
        &a.plugin,
        Some(&a.host_ref),
        a.repo.as_deref(),
        &json!({}),
    )?;
    let h = ops::host_mark_state(conn, &a.name, HostState::Ready, Some(&a.host_ref), None)?;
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
    ops::host_upsert_pending(
        conn,
        &a.name,
        &a.plugin,
        None,
        a.repo.as_deref(),
        &json!({}),
    )?;
    let p = json!({ "name": a.name, "params": extra });
    let (effect_id, res) = match ctx.mutating(&a.plugin, "host.acquire", None, "host", &a.name, p) {
        Ok(x) => x,
        Err(e) => {
            match &e {
                Mu3Error::EffectOutcomeUnknown { .. } => {
                    let _ = ops::host_mark_state(conn, &a.name, HostState::Unknown, None, None);
                }
                _ => {
                    let _ = ops::host_mark_state(conn, &a.name, HostState::Released, None, None);
                }
            }
            return Err(e);
        }
    };
    let Some(host_ref) = res.get("host_ref").and_then(Value::as_str) else {
        let _ = plugin::mark_effect_unknown(conn, &effect_id, &res);
        let _ = ops::host_mark_state(conn, &a.name, HostState::Unknown, None, None);
        return Err(Mu3Error::Plugin {
            code: "PLUGIN_BAD_RESPONSE",
            message: "host.acquire did not return host_ref".into(),
            details: json!({ "plugin": a.plugin, "result": res, "effect_id": effect_id }),
            next: vec![
                hint!("Resolve the effect by hand"; "effect", "resolve", &effect_id, "--applied|--not-applied", "--reason", "<why>"),
            ],
        });
    };
    let h = ops::host_mark_state(
        conn,
        &a.name,
        HostState::Ready,
        Some(host_ref),
        res.get("meta"),
    )?;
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
    let mut host = h.clone();
    if matches!(
        h.state,
        HostState::Ready | HostState::Degraded | HostState::Unknown
    ) {
        if let Some(s) = HostState::parse(&status.state) {
            if s != h.state
                && matches!(
                    s,
                    HostState::Ready
                        | HostState::Degraded
                        | HostState::Unknown
                        | HostState::Draining
                )
            {
                host = ops::host_mark_state(conn, &a.name, s, None, status.meta.as_ref())?;
            }
        }
    }
    ok(
        json!({ "host": host, "status": status, "link": link }),
        vec![],
    )
}

pub(crate) fn host_drain(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let h = ops::host_get(conn, &a.name)?;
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
    let h = ops::host_mark_state(conn, &a.name, HostState::Draining, None, None)?;
    ok(
        json!({ "host": h }),
        vec![hint!("Release once no runs remain"; "host", "release", &a.name)],
    )
}

pub(crate) fn host_release(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let h = ops::host_get(conn, &a.name)?;
    if matches!(h.state, HostState::Released | HostState::Pending) {
        return Err(guard(
            "HOST_STATE",
            format!("host '{}' is {}; nothing to release", a.name, h.state),
            json!({ "host": a.name, "state": h.state }),
        ));
    }
    let busy_runs: i64 = conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE host_id = ?1 AND status IN ('reserved','running','unknown')",
        params![h.id],
        |r| r.get(0),
    )?;
    let busy_ws: i64 = conn.query_row(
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
    let (effect_id, _res) = match ctx.mutating(
        &h.plugin_name,
        "host.release",
        None,
        "host",
        &a.name,
        json!({ "host_ref": h.host_ref }),
    ) {
        Ok(x) => x,
        Err(e) => {
            if matches!(e, Mu3Error::EffectOutcomeUnknown { .. }) {
                let _ = ops::host_mark_state(conn, &a.name, HostState::Unknown, None, None);
            }
            return Err(e);
        }
    };
    let h = ops::host_mark_state(conn, &a.name, HostState::Released, None, None)?;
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
