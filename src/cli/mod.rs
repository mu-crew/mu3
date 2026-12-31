macro_rules! hint {
    ($why:expr; $($a:expr),+ $(,)?) => {
        NextHint::new(vec!["mu3".to_string(), $(($a).to_string()),+], $why)
    };
}

pub(crate) mod args;
pub(crate) mod land;
pub(crate) mod plugins;
pub(crate) mod queries;
pub(crate) mod runs;
pub(crate) mod units;
pub(crate) mod ws;
pub(crate) mod wt;

use std::cell::Cell;
use std::io::Write as _;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use clap::{Arg, ArgAction, Command, CommandFactory};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Map, Value};

use mu3::assets;
use mu3::db;
use mu3::doctor;
use mu3::envelope::{err_json, ok_json, NextHint};
use mu3::error::{Mu3Error, Result};
use mu3::git::{self, LandingCheck};
use mu3::model::*;
use mu3::ops::{
    self, EventFilter, GuardOpts, LandingInput, NewEvent, RunBind, RunFilter, RunReserve,
    RunSettle, StateOpts, StatusSection, Violation,
};
use mu3::plugin;

pub(crate) use args::*;

// ===========================================================================
// Output plumbing
// ===========================================================================

pub(crate) struct Out {
    pub(crate) data: Value,
    pub(crate) next: Vec<NextHint>,
}

pub(crate) fn ok<T: Serialize>(data: T, next: Vec<NextHint>) -> Result<Out> {
    Ok(Out {
        data: serde_json::to_value(data)?,
        next,
    })
}

pub(crate) fn guard(code: &'static str, message: impl Into<String>, details: Value) -> Mu3Error {
    Mu3Error::GuardRefused {
        code,
        message: message.into(),
        details,
        next: vec![],
    }
}

/// Writes one envelope line straight to the descriptor: `std::io::Stdout` reports success when
/// the descriptor is not writable (`EBADF`).
fn emit(fd: impl AsFd, env: &Value) -> std::io::Result<()> {
    let mut out = std::fs::File::from(fd.as_fd().try_clone_to_owned()?);
    out.write_all(format!("{env}\n").as_bytes())
}

/// Emits the envelope and exits. Exit `0` promises that the caller got the envelope, so a failed
/// write turns it into a failure, reported on stderr. A mutation is already committed by then,
/// which is why the error carries the command's own exit code. A stdout that was closed at startup
/// goes unnoticed: the Rust runtime has replaced it with `/dev/null` by now.
pub(crate) fn finish(env: Value, code: i32) -> ! {
    if let Err(source) = emit(std::io::stdout(), &env) {
        let err = Mu3Error::OutputFailed {
            exit_code: code,
            source,
        };
        let _ = emit(std::io::stderr(), &err_json(&err));
        std::process::exit(if code == 0 { err.exit_code() } else { code });
    }
    std::process::exit(code);
}

pub(crate) fn envelope_of(res: Result<Out>) -> (Value, i32) {
    match res {
        Ok(o) => (ok_json(o.data, o.next), 0),
        Err(e) => (err_json(&e), e.exit_code()),
    }
}

// ===========================================================================
// Context
// ===========================================================================

pub(crate) struct Ctx {
    pub(crate) conn: Connection,
    pub(crate) db_path: PathBuf,
    /// Set only for mutating verbs that carry `--request-id`.
    pub(crate) request_id: Option<String>,
    /// An effect id was attached to the receipt (so a failure must keep it `pending`).
    pub(crate) attached: Cell<bool>,
}

impl Ctx {
    fn attach(&self, effect_id: &str) -> Result<()> {
        if let Some(rid) = &self.request_id {
            ops::receipt_attach_effect(&self.conn, rid, effect_id)?;
            self.attached.set(true);
        }
        Ok(())
    }

    /// Write-ahead plugin call; the resulting effect is attached to the request receipt.
    fn mutating(
        &self,
        plugin_name: &str,
        method: &str,
        ws_id: Option<i64>,
        subject_kind: &str,
        subject_id: &str,
        params: Value,
    ) -> Result<(String, Value)> {
        // The effect id is attached to the request receipt right after the write-ahead
        // `effects` row is inserted and *before* the plugin child is spawned, so a crash at
        // any later point is recoverable from the receipt alone.
        let attach = |eid: &str| self.attach(eid);
        plugin::call_mutating_rpc_with(
            &self.conn,
            plugin_name,
            method,
            ws_id,
            Some(subject_kind),
            Some(subject_id),
            params,
            None,
            Some(&attach),
        )
    }
}

// ===========================================================================
// Shared helpers
// ===========================================================================

pub(crate) fn ws_by_row_id(conn: &Connection, id: i64) -> Result<Workstream> {
    ops::ws_list(conn, true)?
        .into_iter()
        .find(|w| w.id == id)
        .ok_or_else(|| Mu3Error::NotFound(format!("workstream id {id} not found")))
}

pub(crate) fn unit_by_row_id(conn: &Connection, ws: &Workstream, id: i64) -> Result<Option<Unit>> {
    Ok(ops::unit_list(conn, &ws.name, None)?
        .into_iter()
        .find(|u| u.id == id))
}

pub(crate) fn ws_repo(ws: &Workstream) -> Result<PathBuf> {
    match &ws.repo {
        Some(r) => Ok(PathBuf::from(r)),
        None => Err(guard(
            "NO_REPO",
            format!(
                "workstream '{}' has no --repo; git observation and landing checks need one",
                ws.name
            ),
            json!({ "workstream": ws.name }),
        )),
    }
}

pub(crate) fn host_ref_of(conn: &Connection, host_id: Option<i64>) -> Result<Option<String>> {
    match host_id {
        Some(id) => Ok(Some(ops::host_get_by_id(conn, id)?.host_ref)),
        None => Ok(None),
    }
}

pub(crate) fn require_plugin(conn: &Connection, name: &str) -> Result<()> {
    plugin::get_plugin(conn, name).map(|_| ())
}

pub(crate) fn path_string(p: &Path) -> String {
    std::fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .display()
        .to_string()
}

/// `(landed_base_sha, landed_sha)` of the most recent *attested* landing of a run.
pub(crate) fn recorded_attestation(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT landed_base_sha, landed_sha FROM landings
             WHERE run_id = ?1 AND rung = 'attested' AND landed_sha IS NOT NULL AND landed_base_sha IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            params![run_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?)
}

struct LandingInputs<'a> {
    repo: PathBuf,
    base: &'a str,
    head: &'a str,
    attestation: Option<(String, String)>,
}

impl LandingInputs<'_> {
    fn evaluate(&self, target_ref: &str) -> Result<LandingCheck> {
        git::evaluate_landing(
            &self.repo,
            target_ref,
            self.base,
            self.head,
            self.attestation_refs(),
        )
    }

    fn attestation_refs(&self) -> Option<(&str, &str)> {
        self.attestation
            .as_ref()
            .map(|(b, l)| (b.as_str(), l.as_str()))
    }
}

fn landing_inputs<'a>(
    conn: &Connection,
    ws: &Workstream,
    run: &'a Run,
    attestation: Option<(String, String)>,
) -> Result<LandingInputs<'a>> {
    let repo = ws_repo(ws)?;
    let (Some(base), Some(head)) = (run.base_sha.as_deref(), run.head_sha.as_deref()) else {
        return Err(guard(
            "RUN_SHAS_MISSING",
            format!(
                "run {} has no observed base_sha/head_sha; bind and settle it first",
                run.id
            ),
            json!({ "run": run.id, "base_sha": run.base_sha, "head_sha": run.head_sha }),
        ));
    };
    let attestation = match attestation {
        Some(a) => Some(a),
        None => recorded_attestation(conn, &run.id)?,
    };
    Ok(LandingInputs {
        repo,
        base,
        head,
        attestation,
    })
}

/// Closure body for `ops::unit_state` / `ops::ws_close`.
pub(crate) fn live_solid(conn: &Connection, ws: &Workstream, run: &Run) -> Result<bool> {
    let check = landing_inputs(conn, ws, run, None)?.evaluate(&ws.target_ref)?;
    Ok(check.rung.is_solid())
}

pub(crate) fn violations_refusal(what: &str, violations: &[Violation], extra: Value) -> Mu3Error {
    let mut details = Map::new();
    details.insert("dry_run".into(), json!(true));
    details.insert("would_pass".into(), json!(false));
    details.insert("violations".into(), json!(violations));
    if let Value::Object(m) = extra {
        details.extend(m);
    }
    guard(
        "CLOSE_GUARD",
        format!(
            "dry-run: {what} would be refused by Close Guard ({} violation(s))",
            violations.len()
        ),
        Value::Object(details),
    )
}
