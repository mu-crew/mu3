use super::*;

// ===========================================================================
// Workstreams
// ===========================================================================

pub(crate) fn ws_init(ctx: &Ctx, a: &WsInitArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let base_ref = a.base_ref.as_deref().unwrap_or("main");
    let base_ref = base_ref.strip_prefix("refs/heads/").unwrap_or(base_ref);
    let repo = match &a.repo {
        Some(p) => {
            let c = std::fs::canonicalize(p).map_err(|e| {
                Mu3Error::InvalidInput(format!("repo {} is not accessible: {e}", p.display()))
            })?;
            if !c.is_dir() {
                return Err(Mu3Error::InvalidInput(format!(
                    "repo {} is not a directory",
                    c.display()
                )));
            }
            if git::is_git_repo(&c) {
                git::ensure_complete_repo(&c)?;
            }
            Some(c)
        }
        None => None,
    };
    let target_ref = match (&a.target_ref, &repo) {
        (Some(t), _) => {
            git::validate_target_ref(t)?;
            t.clone()
        }
        (None, Some(r)) => git::default_target_ref(r, base_ref),
        (None, None) => format!("refs/heads/{base_ref}"),
    };
    let ws = ops::ws_init(
        conn,
        &a.name,
        repo.as_ref().map(|p| p.display().to_string()).as_deref(),
        base_ref,
        &target_ref,
        a.stop_rule.as_deref(),
    )?;
    let next = vec![hint!(
        "Add the first unit of work";
        "unit", "add", "--ws", &ws.name, "<local_id>", "<title>"
    )];
    ok(json!({ "workstream": ws }), next)
}

pub(crate) fn ws_list(ctx: &Ctx, a: &WsListArgs) -> Result<Out> {
    let list = ops::ws_list(&ctx.conn, a.all)?;
    ok(
        json!({ "workstreams": list, "count": list.len() }),
        vec![hint!("What needs attention across workstreams"; "next")],
    )
}

pub(crate) fn ws_show(ctx: &Ctx, a: &WsNameArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let ws = ops::ws_get(conn, &a.name)?;
    let units = ops::unit_list(conn, &ws.name, None)?;
    let edges = ops::edge_list(conn, &ws.name)?;
    let mut counts: Map<String, Value> = Map::new();
    for u in &units {
        let e = counts
            .entry(u.status.as_str().to_string())
            .or_insert(json!(0));
        *e = json!(e.as_i64().unwrap_or(0) + 1);
    }
    ok(
        json!({ "workstream": ws, "units": units, "edges": edges, "unit_counts": counts }),
        vec![
            hint!("Full structured snapshot"; "status", "--ws", &ws.name),
            hint!("Attention queue"; "next", "--ws", &ws.name),
        ],
    )
}

pub(crate) fn ws_stats(ctx: &Ctx, a: &WsNameArgs) -> Result<Out> {
    let stats = ops::ws_stats(&ctx.conn, &a.name)?;
    ok(
        stats,
        vec![hint!("Inspect compact workstream status"; "status", "--ws", &a.name)],
    )
}

pub(crate) fn ws_close(ctx: &Ctx, a: &WsCloseArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let ws = ops::ws_get(conn, &a.name)?;
    let outcome = ops::ws_close(
        conn,
        &a.name,
        GuardOpts {
            dry_run: a.dry_run,
            force: a.force,
            reason: a.reason.as_deref(),
        },
        |_u, r| live_solid(conn, &ws, r),
    )?;
    if outcome.dry_run && !outcome.would_pass {
        return Err(violations_refusal(
            "ws close",
            &outcome.violations,
            json!({ "workstream": outcome.workstream }),
        ));
    }
    let next = if outcome.closed {
        vec![hint!("Hide the finished workstream from default listings"; "ws", "archive", &a.name)]
    } else {
        vec![hint!("Close for real"; "ws", "close", &a.name)]
    };
    ok(outcome, next)
}

pub(crate) fn ws_reopen(ctx: &Ctx, a: &WsReopenArgs) -> Result<Out> {
    let ws = ops::ws_reopen(&ctx.conn, &a.name, &a.reason)?;
    ok(
        json!({ "workstream": ws }),
        vec![hint!("Continue"; "next", "--ws", &ws.name)],
    )
}

pub(crate) fn ws_archive(ctx: &Ctx, a: &WsNameArgs) -> Result<Out> {
    let ws = ops::ws_archive(&ctx.conn, &a.name)?;
    ok(json!({ "workstream": ws }), vec![])
}
