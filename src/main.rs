//! `mu3` CLI — 100% JSON, agent-only (SPEC §1.3 and §6).
//!
//! Every invocation emits exactly one JSON envelope on stdout and exits with
//! `0` ok · `1` runtime/plugin/unknown-effect · `2` guard refused · `3` human needed ·
//! `5` CLI usage/parse error (clap's own exit code `2` is overridden).

mod cli;

use std::cell::Cell;

use clap::error::ErrorKind;
use clap::Parser;
use rusqlite::params;
use serde_json::{json, Value};

use mu3::db;
use mu3::envelope::{err_json, ok_json};
use mu3::error::{Mu3Error, Result};
use mu3::ops::{self, ReceiptBegin};
use mu3::plugin;

use cli::args::*;
use cli::land::{land_check, land_record};
use cli::plugins::{
    effect_resolve, host_acquire, host_add, host_check, host_drain, host_list, host_release,
    log_add, log_list, plugin_add, plugin_list, plugin_reconcile, plugin_rm, workspace_list,
    workspace_prepare, workspace_remove, workspace_status,
};
use cli::queries::{doctor_cmd, guide_payload, init_cmd, next_cmd, sql_cmd, status_cmd};
use cli::runs::{
    run_bind, run_dispose, run_fetch, run_list, run_reobserve, run_reserve, run_settle,
};
use cli::units::{
    unit_add, unit_deliverable, unit_edge, unit_get, unit_list, unit_state, unit_unedge,
};
use cli::ws::{ws_archive, ws_close, ws_init, ws_list, ws_reopen, ws_show, ws_stats};
use cli::wt::{wt_add, wt_prune, wt_rm};
use cli::{envelope_of, finish, guard, ok, Ctx, Out};

// ===========================================================================
// main
// ===========================================================================

fn main() {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => match e.kind() {
            ErrorKind::DisplayHelp => finish(ok_json(json!({ "help": e.to_string() }), vec![]), 0),
            ErrorKind::DisplayVersion => finish(
                ok_json(json!({ "version": e.to_string().trim() }), vec![]),
                0,
            ),
            _ => {
                let err = Mu3Error::Usage {
                    message: e.to_string().trim().to_string(),
                };
                finish(err_json(&err), err.exit_code());
            }
        },
    };
    let (env, code) = dispatch(cli);
    finish(env, code);
}

fn dispatch(cli: Cli) -> (Value, i32) {
    if matches!(cli.cmd, Cmd::Guide) {
        return (ok_json(guide_payload(), vec![]), 0);
    }
    // `init` only touches harness dirs under $HOME: it never opens or creates the database.
    if let Cmd::Init(a) = &cli.cmd {
        return envelope_of(init_cmd(a));
    }
    let db_path = cli.db.clone().unwrap_or_else(db::default_db_path);
    let conn = match db::open_db(&db_path) {
        Ok(c) => c,
        Err(e) => return (err_json(&e), e.exit_code()),
    };
    // Startup sweep: expired `pending` effects become `unknown`.
    if let Err(e) = plugin::sweep_stale_effects(&conn) {
        return (err_json(&e), e.exit_code());
    }
    let verb = cli.cmd.mutating_verb();
    let request_id = match verb {
        Some(_) => cli.request_id.clone(),
        None => None,
    };
    let ctx = Ctx {
        conn,
        db_path,
        request_id: request_id.clone(),
        attached: Cell::new(false),
    };

    let (Some(rid), Some(verb)) = (request_id, verb) else {
        return envelope_of(execute(&ctx, &cli.cmd));
    };

    // JSON cannot carry a non-UTF-8 path. Fall back to the `Debug` form, which escapes the raw
    // bytes, so that different parameters never share a hash.
    let params = serde_json::to_value(&cli.cmd)
        .unwrap_or_else(|_| json!({ "debug": format!("{:?}", cli.cmd) }));
    let hash = ops::receipt_params_hash(&params);
    let _claim = match ops::receipt_claim(&ctx.conn, &rid, verb, &hash) {
        Ok(claim) => claim,
        Err(e) => return (err_json(&e), e.exit_code()),
    };
    match ops::receipt_begin(&ctx.conn, &rid, verb, &hash) {
        Err(e) => (err_json(&e), e.exit_code()),
        Ok(ReceiptBegin::Replay {
            exit_code,
            response_json,
        }) => (response_json, exit_code),
        Ok(ReceiptBegin::ParamsMismatch) => {
            let e = guard(
                "REQUEST_ID_PARAMS_MISMATCH",
                format!("request id '{rid}' was already used with a different verb or parameters"),
                json!({ "request_id": rid, "verb": verb }),
            );
            (err_json(&e), e.exit_code())
        }
        Ok(ReceiptBegin::PendingUnknown { effect_id }) => {
            let (plugin_name, method) = plugin::get_effect(&ctx.conn, &effect_id)
                .map(|ef| (ef.plugin_name, ef.method))
                .unwrap_or_default();
            let e = Mu3Error::EffectOutcomeUnknown {
                effect_id,
                plugin: plugin_name,
                method,
                message: format!("a previous attempt with request id '{rid}' did not finish"),
            };
            (err_json(&e), e.exit_code())
        }
        Ok(ReceiptBegin::New) => match execute(&ctx, &cli.cmd) {
            Ok(o) => {
                let env = ok_json(o.data, o.next);
                match ops::receipt_finish(&ctx.conn, &rid, 0, &env) {
                    Ok(()) => (env, 0),
                    Err(e) => (err_json(&e), e.exit_code()),
                }
            }
            Err(e) => {
                // A failure with no (possibly applied) effect leaves nothing to replay:
                // drop the receipt so the same request id can be retried afresh.
                let keep = matches!(e, Mu3Error::EffectOutcomeUnknown { .. }) || ctx.attached.get();
                if !keep {
                    let _ = ctx.conn.execute(
                        "DELETE FROM request_receipts WHERE request_id = ?1 AND status = 'pending'",
                        params![rid],
                    );
                }
                (err_json(&e), e.exit_code())
            }
        },
    }
}

fn execute(ctx: &Ctx, cmd: &Cmd) -> Result<Out> {
    match cmd {
        Cmd::Ws(c) => match c {
            WsCmd::Init(a) => ws_init(ctx, a),
            WsCmd::List(a) => ws_list(ctx, a),
            WsCmd::Show(a) => ws_show(ctx, a),
            WsCmd::Stats(a) => ws_stats(ctx, a),
            WsCmd::Close(a) => ws_close(ctx, a),
            WsCmd::Reopen(a) => ws_reopen(ctx, a),
            WsCmd::Archive(a) => ws_archive(ctx, a),
        },
        Cmd::Unit(c) => match c {
            UnitCmd::Add(a) => unit_add(ctx, a),
            UnitCmd::Get(a) => unit_get(ctx, a),
            UnitCmd::List(a) => unit_list(ctx, a),
            UnitCmd::Deliverable(a) => unit_deliverable(ctx, a),
            UnitCmd::Edge(a) => unit_edge(ctx, a),
            UnitCmd::Unedge(a) => unit_unedge(ctx, a),
            UnitCmd::State(a) => unit_state(ctx, a),
        },
        Cmd::Run(c) => match c {
            RunCmd::Reserve(a) => run_reserve(ctx, a),
            RunCmd::Bind(a) => run_bind(ctx, a),
            RunCmd::Settle(a) => run_settle(ctx, a),
            RunCmd::Dispose(a) => run_dispose(ctx, a),
            RunCmd::Reobserve(a) => run_reobserve(ctx, a),
            RunCmd::Fetch(a) => run_fetch(ctx, a),
            RunCmd::List(a) => run_list(ctx, a),
        },
        Cmd::Land(c) => match c {
            LandCmd::Check(a) => land_check(ctx, a),
            LandCmd::Record(a) => land_record(ctx, a),
        },
        Cmd::Wt(c) => match c {
            WtCmd::Add(a) => wt_add(ctx, a),
            WtCmd::Rm(a) => wt_rm(ctx, a),
            WtCmd::Prune(a) => wt_prune(ctx, a),
        },
        Cmd::Log(c) => match c {
            LogCmd::Add(a) => log_add(ctx, a),
            LogCmd::List(a) => log_list(ctx, a),
        },
        Cmd::Plugin(c) => match c {
            PluginCmd::Add(a) => plugin_add(ctx, a),
            PluginCmd::List(_) => plugin_list(ctx),
            PluginCmd::Rm(a) => plugin_rm(ctx, a),
            PluginCmd::Reconcile(a) => plugin_reconcile(ctx, a),
        },
        Cmd::Effect(EffectCmd::Resolve(a)) => effect_resolve(ctx, a),
        Cmd::Host(c) => match c {
            HostCmd::Add(a) => host_add(ctx, a),
            HostCmd::Acquire(a) => host_acquire(ctx, a),
            HostCmd::Check(a) => host_check(ctx, a),
            HostCmd::Drain(a) => host_drain(ctx, a),
            HostCmd::Release(a) => host_release(ctx, a),
            HostCmd::List(_) => host_list(ctx),
        },
        Cmd::Workspace(c) => match c {
            WorkspaceCmd::Prepare(a) => workspace_prepare(ctx, a),
            WorkspaceCmd::Status(a) => workspace_status(ctx, a),
            WorkspaceCmd::Remove(a) => workspace_remove(ctx, a),
            WorkspaceCmd::List(a) => workspace_list(ctx, a),
        },
        Cmd::Next(a) => next_cmd(ctx, a),
        Cmd::Status(a) => status_cmd(ctx, a),
        Cmd::Sql(a) => sql_cmd(ctx, a),
        Cmd::Guide => ok(guide_payload(), vec![]),
        Cmd::Init(a) => init_cmd(a),
        Cmd::Doctor(a) => doctor_cmd(ctx, a),
    }
}
