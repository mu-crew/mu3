use super::*;

// ===========================================================================
// Units & DAG
// ===========================================================================

pub(crate) fn unit_add(ctx: &Ctx, a: &UnitAddArgs) -> Result<Out> {
    let (u, edges) = ops::unit_add_with_edges(
        &ctx.conn,
        &a.ws,
        &a.local_id,
        &a.title,
        a.kind,
        a.deliverable,
        a.placement.map(|p| p.as_str()),
        &a.after,
        &a.before,
    )?;
    let mut next = vec![hint!(
        "Make another unit wait for this one";
        "unit", "edge", "--ws", &a.ws, &u.local_id, "<blocked_local_id>"
    )];
    if u.kind != UnitKind::Goal {
        next.push(hint!(
            "Reserve a run, then delegate it with clientRequestId = run id";
            "run", "reserve", "--ws", &a.ws, "--unit", &u.local_id
        ));
    }
    ok(json!({ "unit": u, "edges": edges }), next)
}

pub(crate) fn unit_get(ctx: &Ctx, a: &UnitGetArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let u = ops::unit_get(conn, &a.ws, &a.local_id)?;
    let edges = ops::edge_list(conn, &a.ws)?;
    let blockers: Vec<&str> = edges
        .iter()
        .filter(|e| e.blocked == u.local_id)
        .map(|e| e.blocker.as_str())
        .collect();
    let blocks: Vec<&str> = edges
        .iter()
        .filter(|e| e.blocker == u.local_id)
        .map(|e| e.blocked.as_str())
        .collect();
    let runs = ops::run_list(
        conn,
        &a.ws,
        &RunFilter {
            unit_local_id: Some(&u.local_id),
            ..Default::default()
        },
    )?;
    ok(
        json!({ "unit": u, "blockers": blockers, "blocks": blocks, "runs": runs }),
        vec![
            hint!("Landing status of the current run"; "land", "check", "--ws", &a.ws, &a.local_id),
        ],
    )
}

pub(crate) fn unit_list(ctx: &Ctx, a: &UnitListArgs) -> Result<Out> {
    let mut units = ops::unit_list(&ctx.conn, &a.ws, a.status)?;
    if let Some(k) = a.kind {
        units.retain(|u| u.kind == k);
    }
    ok(json!({ "units": units, "count": units.len() }), vec![])
}

pub(crate) fn unit_deliverable(ctx: &Ctx, a: &UnitDeliverableArgs) -> Result<Out> {
    let u = ops::unit_set_deliverable(
        &ctx.conn,
        &a.ws,
        &a.local_id,
        a.deliverable,
        a.reason.as_deref(),
    )?;
    ok(json!({ "unit": u }), vec![])
}

pub(crate) fn unit_edge(ctx: &Ctx, a: &UnitEdgeArgs) -> Result<Out> {
    let e = ops::unit_edge(&ctx.conn, &a.ws, &a.blocker, &a.blocked, a.reopen)?;
    ok(
        json!({ "edge": e }),
        vec![hint!("Review the DAG"; "ws", "show", &a.ws)],
    )
}

pub(crate) fn unit_unedge(ctx: &Ctx, a: &UnitUnedgeArgs) -> Result<Out> {
    let e = ops::unit_unedge(&ctx.conn, &a.ws, &a.blocker, &a.blocked, &a.reason)?;
    ok(json!({ "removed": e }), vec![])
}

pub(crate) fn unit_state(ctx: &Ctx, a: &UnitStateArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let ws = ops::ws_get(conn, &a.ws)?;
    let out = ops::unit_state(
        conn,
        &a.ws,
        &a.local_id,
        a.status,
        StateOpts {
            reason: a.reason.as_deref(),
            dry_run: a.dry_run,
            force: a.force,
        },
        |_u, r| live_solid(conn, &ws, r),
    )?;
    if out.dry_run && !out.would_pass {
        return Err(violations_refusal(
            "unit state done",
            &out.violations,
            json!({ "unit": out.unit.local_id }),
        ));
    }
    let next = if out.unit.status == UnitStatus::Done && out.changed {
        vec![hint!("What is unblocked now"; "next", "--ws", &a.ws)]
    } else {
        vec![]
    };
    ok(out, next)
}
