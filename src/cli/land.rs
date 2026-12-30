use std::collections::HashMap;

use super::*;

// ===========================================================================
// Landings
// ===========================================================================

pub(crate) struct LandCtx {
    ws: Workstream,
    unit: Unit,
    run: Run,
}

pub(crate) fn land_ctx(conn: &Connection, ws_name: &str, local_id: &str) -> Result<LandCtx> {
    let ws = ops::ws_get(conn, ws_name)?;
    let unit = ops::unit_get(conn, ws_name, local_id)?;
    let Some(rid) = unit.current_run_id.clone() else {
        return Err(guard(
            "NO_CURRENT_RUN",
            format!("unit '{local_id}' has no current_run_id (settle a work run or keep a wave arm first)"),
            json!({ "unit": local_id }),
        ));
    };
    let run = ops::run_get(conn, &rid)?;
    Ok(LandCtx { ws, unit, run })
}

pub(crate) fn land_check(ctx: &Ctx, a: &LandCheckArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let lc = land_ctx(conn, &a.ws, &a.local_id)?;
    let input = landing_inputs(conn, &lc.ws, &lc.run, None)?;
    let target_ref = &lc.ws.target_ref;
    let (check, target) = if a.close {
        git::evaluate_landing_for_close(
            &input.repo,
            target_ref,
            input.base,
            input.head,
            input.attestation_refs(),
        )?
    } else {
        (
            git::evaluate_landing(
                &input.repo,
                target_ref,
                input.base,
                input.head,
                input.attestation_refs(),
            )?,
            None,
        )
    };
    let do_record = a.record || a.close;
    let mut recorded: Option<Landing> = None;
    let mut closed_outcome: Option<ops::UnitStateOutcome> = None;

    if do_record {
        if !check.rung.is_solid() {
            return Err(Mu3Error::GuardRefused {
                code: "NOT_LANDED",
                message: format!(
                    "unit '{}' is not solidly landed (rung={}): {}",
                    lc.unit.local_id, check.rung, check.detail
                ),
                details: json!({
                    "unit": lc.unit.local_id,
                    "run_id": lc.run.id,
                    "rung": check.rung,
                    "detail": check.detail,
                }),
                next: vec![hint!(
                    "Merge/squash onto the target ref, then attest if squashed";
                    "land", "record", "--ws", &a.ws, &a.local_id, "--landed-sha", "<sha>", "--landed-base-sha", "<sha>"
                )],
            });
        }
        let proof_key = |r: &Run| (r.id.clone(), r.base_sha.clone(), r.head_sha.clone());
        let mut verified = HashMap::new();
        if let Some(target) = target {
            verified.insert(proof_key(&lc.run), (input.attestation.clone(), target));
        }
        let mut live = |_: &Unit, run: &Run| {
            let key = proof_key(run);
            let input = landing_inputs(conn, &lc.ws, run, None)?;
            // Close Guard still verifies the current proof inputs, including the
            // tip of the target ref, at each call site.
            if let Some((att, target)) = verified.get(&key) {
                if *att == input.attestation
                    && git::resolve_ref(&input.repo, target_ref)
                        .ok()
                        .flatten()
                        .as_ref()
                        == Some(target)
                {
                    return Ok(true);
                }
            }
            let (check, target) = git::evaluate_landing_for_close(
                &input.repo,
                target_ref,
                input.base,
                input.head,
                input.attestation_refs(),
            )?;
            if let Some(target) = target.filter(|_| check.rung.is_solid()) {
                verified.insert(key, (input.attestation, target));
            }
            Ok(check.rung.is_solid())
        };
        if a.close {
            // Check Close Guard BEFORE writing a landing row so a refused `--close` never
            // leaves a partial landing mutation behind.
            let dry = ops::unit_state(
                conn,
                &a.ws,
                &a.local_id,
                UnitStatus::Done,
                StateOpts {
                    dry_run: true,
                    ..StateOpts::default()
                },
                &mut live,
            )?;
            if !dry.would_pass {
                return Err(violations_refusal(
                    "unit state done",
                    &dry.violations,
                    json!({ "unit": dry.unit.local_id }),
                ));
            }
        }
        let persist_att = if check.rung == LandingRung::Attested {
            input.attestation
        } else {
            None
        };
        recorded = Some(ops::landing_record(
            conn,
            &LandingInput {
                run_id: &lc.run.id,
                rung: check.rung,
                base_sha: lc.run.base_sha.as_deref(),
                source_sha: lc.run.head_sha.as_deref(),
                landed_base_sha: persist_att.as_ref().map(|(b, _)| b.as_str()),
                landed_sha: persist_att.as_ref().map(|(_, s)| s.as_str()),
            },
        )?);
        if a.close {
            let out = ops::unit_state(
                conn,
                &a.ws,
                &a.local_id,
                UnitStatus::Done,
                StateOpts::default(),
                live,
            )?;
            closed_outcome = Some(out);
        }
    }

    let last = recorded
        .clone()
        .or(ops::landing_latest(conn, lc.unit.id, Some(&lc.run.id))?);
    let mut data = serde_json::to_value(&check)?;
    if let Value::Object(m) = &mut data {
        m.insert(
            "check".into(),
            json!({ "rung": check.rung, "remote_uncollected": check.remote_uncollected, "detail": check.detail }),
        );
        m.insert("solid".into(), json!(check.rung.is_solid()));
        m.insert("unit".into(), json!(lc.unit.local_id));
        m.insert("run_id".into(), json!(lc.run.id));
        m.insert("target_ref".into(), json!(lc.ws.target_ref));
        m.insert("base_sha".into(), json!(lc.run.base_sha));
        m.insert("source_sha".into(), json!(lc.run.head_sha));
        m.insert("last_recorded".into(), json!(last));
        if let Some(rec) = &recorded {
            m.insert("landing".into(), json!(rec));
        }
        if let Some(co) = &closed_outcome {
            m.insert("closed".into(), json!(co.unit.status == UnitStatus::Done));
            m.insert("unit_state".into(), json!(co.unit.status));
        }
    }
    let mut next = vec![];
    if check.remote_uncollected {
        next.push(hint!(
            "Source commit is not local: collect it via the plugin's link.fetch into refs/mu3/<run_id>";
            "run", "fetch", &lc.run.id
        ));
    }
    if closed_outcome.is_some() {
        next.push(hint!("See what is ready next"; "next", "--ws", &a.ws));
    } else {
        match check.rung {
            LandingRung::Landed | LandingRung::Attested => {
                let already_recorded = last.as_ref().is_some_and(|l| l.rung.is_solid());
                if !already_recorded {
                    next.push(hint!(
                        "Solid landing: record it in mu3 before closing (or pass --record --close)";
                        "land", "check", "--ws", &a.ws, &a.local_id, "--record", "--close"
                    ));
                } else {
                    next.push(hint!(
                        "Then close the unit";
                        "unit", "state", "--ws", &a.ws, &a.local_id, "done"
                    ));
                }
            }
            _ if !check.remote_uncollected => {
                next.push(hint!(
                    "Not landed yet: merge/squash onto the target ref, then attest the landed commit";
                    "land", "record", "--ws", &a.ws, &a.local_id, "--landed-sha", "<sha>", "--landed-base-sha", "<sha>"
                ));
            }
            _ => {}
        }
    }
    ok(data, next)
}

pub(crate) fn land_record(ctx: &Ctx, a: &LandRecordArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let lc = land_ctx(conn, &a.ws, &a.local_id)?;
    let repo = ws_repo(&lc.ws)?;
    let supplied = match (&a.landed_base_sha, &a.landed_sha) {
        (Some(b), Some(s)) => {
            let rb = git::resolve_ref(&repo, b)?.ok_or_else(|| {
                Mu3Error::InvalidInput(format!(
                    "--landed-base-sha '{b}' does not resolve to a commit"
                ))
            })?;
            let rs = git::resolve_ref(&repo, s)?.ok_or_else(|| {
                Mu3Error::InvalidInput(format!("--landed-sha '{s}' does not resolve to a commit"))
            })?;
            Some((rb, rs))
        }
        _ => None,
    };
    let check = eval_landing(conn, &lc.ws, &lc.run, supplied.clone())?;
    if supplied.is_some() && !check.rung.is_solid() {
        return Err(guard(
            "ATTESTATION_REJECTED",
            format!(
                "attestation did not verify (rung={}): {}",
                check.rung, check.detail
            ),
            json!({ "rung": check.rung, "detail": check.detail, "landed_base_sha": a.landed_base_sha, "landed_sha": a.landed_sha }),
        ));
    }
    let persist_att = supplied.clone().or_else(|| {
        if check.rung == LandingRung::Attested {
            recorded_attestation(conn, &lc.run.id).ok().flatten()
        } else {
            None
        }
    });
    let landing = ops::landing_record(
        conn,
        &LandingInput {
            run_id: &lc.run.id,
            rung: check.rung,
            base_sha: None,
            source_sha: None,
            landed_base_sha: persist_att.as_ref().map(|(b, _)| b.as_str()),
            landed_sha: persist_att.as_ref().map(|(_, s)| s.as_str()),
        },
    )?;
    let next = if check.rung.is_solid() {
        vec![
            hint!("Solid landing recorded: close the unit"; "unit", "state", "--ws", &a.ws, &a.local_id, "done"),
        ]
    } else if check.remote_uncollected {
        vec![hint!("Collect the remote head first"; "run", "fetch", &lc.run.id)]
    } else {
        vec![hint!(
            "Merge onto the target ref, then attest";
            "land", "record", "--ws", &a.ws, &a.local_id, "--landed-sha", "<sha>", "--landed-base-sha", "<sha>"
        )]
    };
    ok(
        json!({ "landing": landing, "check": check, "solid": check.rung.is_solid() }),
        next,
    )
}
