//! `mu3` CLI — 100% JSON, agent-only (SPEC §1.3 and §6).
//!
//! Every invocation emits exactly one JSON envelope on stdout and exits with
//! `0` ok · `1` runtime/plugin/unknown-effect · `2` guard refused · `3` human needed ·
//! `5` CLI usage/parse error (clap's own exit code `2` is overridden).
//!
//! All coordination state lives in `mu3::ops`; all git observation in `mu3::git`;
//! all plugin RPC in `mu3::plugin`. This file only wires them together, runs every
//! external call (git / plugin) *outside* the `BEGIN IMMEDIATE` transactions that
//! `ops` opens, and shapes the JSON.

use std::cell::Cell;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::{Arg, ArgAction, ArgGroup, Args, Command, CommandFactory, Parser, Subcommand};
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
    self, EventFilter, GuardOpts, LandingInput, NewEvent, ReceiptBegin, RunBind, RunFilter,
    RunReserve, RunSettle, StateOpts, Violation,
};
use mu3::plugin;

// ===========================================================================
// CLI definition
// ===========================================================================

macro_rules! enum_parser {
    ($f:ident, $t:ty, $expect:literal) => {
        fn $f(s: &str) -> std::result::Result<$t, String> {
            <$t>::parse(&s.trim().replace('-', "_"))
                .ok_or_else(|| format!("invalid value '{s}' (expected one of: {})", $expect))
        }
    };
}

enum_parser!(p_unit_kind, UnitKind, "goal|work|finding|merge");
enum_parser!(p_deliverable, Deliverable, "code|none");
enum_parser!(
    p_unit_status,
    UnitStatus,
    "open|active|parked|done|rejected|wontfix"
);
enum_parser!(p_run_kind, RunKind, "work|review|refute|explore");
enum_parser!(p_placement, Placement, "local|remote_workspace|remote_loop");
enum_parser!(p_harness, Harness, "pi|claude|codex|muse|grok");
enum_parser!(
    p_run_status,
    RunStatus,
    "reserved|running|done|failed|cancelled|unknown"
);
enum_parser!(p_verdict, Verdict, "pass|fail|confirmed|refuted|unverified");
enum_parser!(p_disposition, Disposition, "kept|dropped|deferred");
enum_parser!(
    p_event_kind,
    EventKind,
    "brief|note|human_needed|human_resolved|mutation|log"
);

#[derive(Parser, Debug)]
#[command(
    name = "mu3",
    version,
    about = "mu3: durable crew-coordination state machine (100% JSON CLI; one envelope per invocation)",
    propagate_version = true
)]
struct Cli {
    /// SQLite database path (default: $MU3_DB, else $XDG_STATE_HOME/mu3/mu3.db, else ~/.local/state/mu3/mu3.db)
    #[arg(long, global = true, value_name = "PATH")]
    db: Option<PathBuf>,
    /// Idempotency key for mutating verbs (replays the stored response; params mismatch is refused)
    #[arg(long = "request-id", global = true, value_name = "ID")]
    request_id: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Cmd {
    /// Workstreams
    #[command(subcommand)]
    Ws(WsCmd),
    /// Units & the dependency DAG
    #[command(subcommand)]
    Unit(UnitCmd),
    /// Runs & waves
    #[command(subcommand)]
    Run(RunCmd),
    /// Landing ladder
    #[command(subcommand)]
    Land(LandCmd),
    /// Event log
    #[command(subcommand)]
    Log(LogCmd),
    /// Plugin registry
    #[command(subcommand)]
    Plugin(PluginCmd),
    /// Effects (write-ahead plugin calls)
    #[command(subcommand)]
    Effect(EffectCmd),
    /// Hosts
    #[command(subcommand)]
    Host(HostCmd),
    /// Workspaces
    #[command(subcommand)]
    Workspace(WorkspaceCmd),
    /// Priority queue of what needs attention
    Next(NextArgs),
    /// Full structured snapshot of a workstream
    Status(StatusArgs),
    /// Read-only SQL over the mu3 database
    Sql(SqlArgs),
    /// Print the compact CLI cheat sheet (verbs, flags, exit codes; no DB required)
    Guide,
    /// Install the embedded skill + prompts for detected harnesses (no DB, no hooks)
    Init(InitArgs),
    /// Health report: git, database, plugins, effects, runs, human_needed, skills, `mu` conflicts
    Doctor(DoctorArgs),
}

#[derive(Args, Debug, Serialize)]
struct InitArgs {
    /// Harnesses to install for in addition to the detected ones: pi,claude,codex,muse,grok,all (comma-separated)
    #[arg(long, value_delimiter = ',', value_name = "LIST")]
    harness: Vec<String>,
    /// Report what would be written without touching the filesystem
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args, Debug, Serialize)]
struct DoctorArgs {
    /// Also run PRAGMA quick_check and PRAGMA foreign_key_check
    #[arg(long)]
    deep: bool,
}

// ---- ws ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum WsCmd {
    /// Create a workstream
    Init(WsInitArgs),
    /// List workstreams
    List(WsListArgs),
    /// Show one workstream with its units and edges
    Show(WsNameArgs),
    /// Close a workstream (Close Guard)
    Close(WsCloseArgs),
    /// Reopen a closed workstream
    Reopen(WsReopenArgs),
    /// Archive a workstream
    Archive(WsNameArgs),
}

#[derive(Args, Debug, Serialize)]
struct WsInitArgs {
    name: String,
    #[arg(long)]
    repo: Option<PathBuf>,
    #[arg(long)]
    base_ref: Option<String>,
    #[arg(long)]
    target_ref: Option<String>,
    #[arg(long)]
    stop_rule: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct WsListArgs {
    /// Include archived workstreams
    #[arg(long)]
    all: bool,
}

#[derive(Args, Debug, Serialize)]
struct WsNameArgs {
    name: String,
}

#[derive(Args, Debug, Serialize)]
struct WsCloseArgs {
    name: String,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    force: bool,
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct WsReopenArgs {
    name: String,
    #[arg(long)]
    reason: String,
}

// ---- unit ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum UnitCmd {
    /// Add a unit
    Add(UnitAddArgs),
    /// Show one unit with its blockers
    Get(UnitGetArgs),
    /// List units
    List(UnitListArgs),
    /// Change a unit's deliverable
    Deliverable(UnitDeliverableArgs),
    /// Add a blocker edge
    Edge(UnitEdgeArgs),
    /// Remove a blocker edge
    Unedge(UnitUnedgeArgs),
    /// Transition a unit's status (Close Guard on `done`)
    State(UnitStateArgs),
}

#[derive(Args, Debug, Serialize)]
struct UnitAddArgs {
    #[arg(long)]
    ws: String,
    local_id: String,
    title: String,
    /// Unit kind: goal|work|finding|merge
    #[arg(long, value_parser = p_unit_kind, default_value = "work", value_name = "goal|work|finding|merge")]
    kind: UnitKind,
    /// Deliverable: code|none (default: code for work/merge, none for goal/finding)
    #[arg(long, value_parser = p_deliverable, value_name = "code|none")]
    deliverable: Option<Deliverable>,
    /// Target placement: local|remote_workspace|remote_loop
    #[arg(long, value_parser = p_placement, value_name = "local|remote_workspace|remote_loop")]
    placement: Option<Placement>,
}

#[derive(Args, Debug, Serialize)]
struct UnitGetArgs {
    #[arg(long)]
    ws: String,
    local_id: String,
}

#[derive(Args, Debug, Serialize)]
struct UnitListArgs {
    #[arg(long)]
    ws: String,
    /// Status filter: open|active|parked|done|rejected|wontfix
    #[arg(long, value_parser = p_unit_status, value_name = "open|active|parked|done|rejected|wontfix")]
    status: Option<UnitStatus>,
    /// Kind filter: goal|work|finding|merge
    #[arg(long, value_parser = p_unit_kind, value_name = "goal|work|finding|merge")]
    kind: Option<UnitKind>,
}

#[derive(Args, Debug, Serialize)]
struct UnitDeliverableArgs {
    #[arg(long)]
    ws: String,
    local_id: String,
    #[arg(value_parser = p_deliverable)]
    deliverable: Deliverable,
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct UnitEdgeArgs {
    #[arg(long)]
    ws: String,
    blocker: String,
    blocked: String,
    #[arg(long)]
    reopen: bool,
}

#[derive(Args, Debug, Serialize)]
struct UnitUnedgeArgs {
    #[arg(long)]
    ws: String,
    blocker: String,
    blocked: String,
    #[arg(long)]
    reason: String,
}

#[derive(Args, Debug, Serialize)]
struct UnitStateArgs {
    #[arg(long)]
    ws: String,
    local_id: String,
    /// Target status: open|active|parked|done|rejected|wontfix
    #[arg(value_parser = p_unit_status, value_name = "open|active|parked|done|rejected|wontfix")]
    status: UnitStatus,
    #[arg(long)]
    reason: Option<String>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    force: bool,
}

// ---- run ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum RunCmd {
    /// Reserve a run (mints the UUID used as `clientRequestId`)
    Reserve(RunReserveArgs),
    /// Bind a run to its external identity; mu3 observes the SHAs itself
    Bind(RunBindArgs),
    /// Settle a run; mu3 observes `head_sha` and the diff itself
    Settle(RunSettleArgs),
    /// Record a disposition for a work/explore arm
    Dispose(RunDisposeArgs),
    /// Collect a remote run head into `refs/mu3/<run_id>` via `link.fetch`
    Fetch(RunIdArgs),
    /// List runs
    List(RunListArgs),
}

#[derive(Args, Debug, Serialize)]
struct RunReserveArgs {
    #[arg(long)]
    ws: String,
    #[arg(long)]
    unit: Option<String>,
    #[arg(long)]
    wave: Option<String>,
    /// Run kind: work|review|refute|explore
    #[arg(long, value_parser = p_run_kind, default_value = "work", value_name = "work|review|refute|explore")]
    kind: RunKind,
    /// Placement: local|remote_workspace|remote_loop
    #[arg(long, value_parser = p_placement, default_value = "local", value_name = "local|remote_workspace|remote_loop")]
    placement: Placement,
    /// Harness: pi|claude|codex|muse|grok
    #[arg(long, value_parser = p_harness, default_value = "pi", value_name = "pi|claude|codex|muse|grok")]
    harness: Harness,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    env_id: Option<String>,
    /// Pre-attach a workspace (extension; `run bind --workspace-id` also attaches one)
    #[arg(long)]
    workspace_id: Option<String>,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    subject_sha: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct RunBindArgs {
    run_id: String,
    #[arg(long)]
    external_run_id: Option<String>,
    #[arg(long)]
    external_thread_id: Option<String>,
    #[arg(long)]
    session_ref: Option<String>,
    #[arg(long)]
    worktree: Option<PathBuf>,
    #[arg(long)]
    workspace_id: Option<String>,
    /// Update harness once delegated: pi|claude|codex|muse|grok
    #[arg(long, value_parser = p_harness, value_name = "pi|claude|codex|muse|grok")]
    harness: Option<Harness>,
    /// Update provider once delegated (e.g. claudeAgent, muse, codex)
    #[arg(long)]
    provider: Option<String>,
    /// Update actual delegated/executed model id
    #[arg(long)]
    model: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct RunSettleArgs {
    run_id: String,
    /// Terminal status: done|failed|cancelled|unknown
    #[arg(long, value_parser = p_run_status, value_name = "done|failed|cancelled|unknown")]
    status: RunStatus,
    /// Typed verdict (review: pass|fail; refute: confirmed|refuted|unverified)
    #[arg(long, value_parser = p_verdict, value_name = "pass|fail|confirmed|refuted|unverified")]
    verdict: Option<Verdict>,
    #[arg(long)]
    summary: Option<String>,
    #[arg(long)]
    evidence: Option<String>,
    #[arg(long)]
    session_ref: Option<String>,
    #[arg(long)]
    worktree: Option<PathBuf>,
}

#[derive(Args, Debug, Serialize)]
struct RunDisposeArgs {
    run_id: String,
    /// Arm disposition: kept|dropped|deferred
    #[arg(value_parser = p_disposition, value_name = "kept|dropped|deferred")]
    disposition: Disposition,
    #[arg(long)]
    reason: String,
    #[arg(long)]
    redispose: bool,
    #[arg(long)]
    allow_dirty: bool,
}

#[derive(Args, Debug, Serialize)]
struct RunIdArgs {
    run_id: String,
}

#[derive(Args, Debug, Serialize)]
struct RunListArgs {
    #[arg(long)]
    ws: String,
    #[arg(long)]
    unit: Option<String>,
    #[arg(long)]
    wave: Option<String>,
    #[arg(long, value_parser = p_run_kind)]
    kind: Option<RunKind>,
    #[arg(long, value_parser = p_run_status)]
    status: Option<RunStatus>,
}

// ---- land ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum LandCmd {
    /// Evaluate the live landing rung of a unit's current run
    Check(LandCheckArgs),
    /// Evaluate and persist the landing rung (optionally attesting a landed commit)
    Record(LandRecordArgs),
}

#[derive(Args, Debug, Serialize)]
struct LandCheckArgs {
    #[arg(long)]
    ws: String,
    local_id: String,
}

#[derive(Args, Debug, Serialize)]
struct LandRecordArgs {
    #[arg(long)]
    ws: String,
    local_id: String,
    #[arg(long, requires = "landed_base_sha")]
    landed_sha: Option<String>,
    #[arg(long, requires = "landed_sha")]
    landed_base_sha: Option<String>,
}

// ---- log ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum LogCmd {
    /// Append an event
    Add(LogAddArgs),
    /// List events
    List(LogListArgs),
}

#[derive(Args, Debug, Serialize)]
struct LogAddArgs {
    #[arg(long)]
    ws: String,
    #[arg(long, value_parser = p_event_kind)]
    kind: EventKind,
    #[arg(long)]
    body: String,
    #[arg(long)]
    unit: Option<String>,
    #[arg(long)]
    run: Option<String>,
    #[arg(long)]
    ref_seq: Option<i64>,
    #[arg(long, default_value = "agent")]
    actor: String,
}

#[derive(Args, Debug, Serialize)]
struct LogListArgs {
    #[arg(long)]
    ws: String,
    #[arg(long)]
    unit: Option<String>,
    #[arg(long)]
    run: Option<String>,
    #[arg(long, value_parser = p_event_kind)]
    kind: Option<EventKind>,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    since_seq: Option<i64>,
}

// ---- plugin / effect ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum PluginCmd {
    /// Register (or re-pin with --update) a plugin executable
    Add(PluginAddArgs),
    /// List registered plugins
    List(Empty),
    /// Remove a plugin registration
    Rm(PluginNameArgs),
    /// Reconcile an effect with its plugin and repair pending host/workspace rows
    Reconcile(EffectIdArgs),
}

#[derive(Args, Debug, Serialize)]
struct Empty {}

#[derive(Args, Debug, Serialize)]
struct PluginAddArgs {
    name: String,
    #[arg(long)]
    update: bool,
    /// Plugin argv after `--`: absolute executable path followed by its arguments
    #[arg(last = true, required = true, num_args = 1..)]
    argv: Vec<String>,
}

#[derive(Args, Debug, Serialize)]
struct PluginNameArgs {
    name: String,
}

#[derive(Args, Debug, Serialize)]
struct EffectIdArgs {
    effect_id: String,
}

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum EffectCmd {
    /// Manually resolve a permanently-unknown effect
    Resolve(EffectResolveArgs),
}

#[derive(Args, Debug, Serialize)]
#[command(group(ArgGroup::new("outcome").required(true).multiple(false).args(["applied", "not_applied"])))]
struct EffectResolveArgs {
    effect_id: String,
    #[arg(long)]
    applied: bool,
    #[arg(long)]
    not_applied: bool,
    #[arg(long)]
    reason: String,
}

// ---- host / workspace ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum HostCmd {
    /// Register an already-existing host
    Add(HostAddArgs),
    /// Acquire a host through its plugin (write-ahead effect)
    Acquire(HostAcquireArgs),
    /// Check a host (host.status + link.check)
    Check(HostNameArgs),
    /// Mark a host as draining
    Drain(HostNameArgs),
    /// Release a host through its plugin (write-ahead effect)
    Release(HostNameArgs),
    /// List hosts
    List(Empty),
}

#[derive(Args, Debug, Serialize)]
struct HostAddArgs {
    name: String,
    #[arg(long)]
    plugin: String,
    #[arg(long)]
    host_ref: String,
    #[arg(long)]
    repo: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct HostAcquireArgs {
    name: String,
    #[arg(long)]
    plugin: String,
    #[arg(long)]
    repo: Option<String>,
    #[arg(long)]
    params_json: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct HostNameArgs {
    name: String,
}

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum WorkspaceCmd {
    /// Prepare a remote workspace through its plugin (write-ahead effect)
    Prepare(WorkspacePrepareArgs),
    /// Observe a workspace
    Status(WorkspaceIdArgs),
    /// Remove a workspace through its plugin (write-ahead effect)
    Remove(WorkspaceIdArgs),
    /// List workspaces of a workstream
    List(WorkspaceListArgs),
}

#[derive(Args, Debug, Serialize)]
struct WorkspacePrepareArgs {
    #[arg(long)]
    ws: String,
    #[arg(long)]
    plugin: String,
    #[arg(long)]
    repo: String,
    #[arg(long)]
    base_sha: String,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    branch: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct WorkspaceIdArgs {
    workspace_id: String,
}

#[derive(Args, Debug, Serialize)]
struct WorkspaceListArgs {
    #[arg(long)]
    ws: String,
}

// ---- queries ----

#[derive(Args, Debug, Serialize)]
struct NextArgs {
    #[arg(long)]
    ws: Option<String>,
}

#[derive(Args, Debug, Serialize)]
struct StatusArgs {
    #[arg(long)]
    ws: String,
}

#[derive(Args, Debug, Serialize)]
struct SqlArgs {
    query: String,
    /// Raise the row cap from 500 to 10,000
    #[arg(long)]
    all: bool,
}

impl Cmd {
    /// `Some(verb)` for mutating verbs (these honour `--request-id`).
    fn mutating_verb(&self) -> Option<&'static str> {
        Some(match self {
            Cmd::Ws(c) => match c {
                WsCmd::Init(_) => "ws.init",
                // `--dry-run` is a pure read: never cached in `request_receipts`.
                WsCmd::Close(a) if a.dry_run => return None,
                WsCmd::Close(_) => "ws.close",
                WsCmd::Reopen(_) => "ws.reopen",
                WsCmd::Archive(_) => "ws.archive",
                WsCmd::List(_) | WsCmd::Show(_) => return None,
            },
            Cmd::Unit(c) => match c {
                UnitCmd::Add(_) => "unit.add",
                UnitCmd::Deliverable(_) => "unit.deliverable",
                UnitCmd::Edge(_) => "unit.edge",
                UnitCmd::Unedge(_) => "unit.unedge",
                UnitCmd::State(a) if a.dry_run => return None,
                UnitCmd::State(_) => "unit.state",
                UnitCmd::Get(_) | UnitCmd::List(_) => return None,
            },
            Cmd::Run(c) => match c {
                RunCmd::Reserve(_) => "run.reserve",
                RunCmd::Bind(_) => "run.bind",
                RunCmd::Settle(_) => "run.settle",
                RunCmd::Dispose(_) => "run.dispose",
                RunCmd::Fetch(_) => "run.fetch",
                RunCmd::List(_) => return None,
            },
            Cmd::Land(c) => match c {
                LandCmd::Record(_) => "land.record",
                LandCmd::Check(_) => return None,
            },
            Cmd::Log(c) => match c {
                LogCmd::Add(_) => "log.add",
                LogCmd::List(_) => return None,
            },
            Cmd::Plugin(c) => match c {
                PluginCmd::Add(_) => "plugin.add",
                PluginCmd::Rm(_) => "plugin.rm",
                PluginCmd::Reconcile(_) => "plugin.reconcile",
                PluginCmd::List(_) => return None,
            },
            Cmd::Effect(_) => "effect.resolve",
            Cmd::Host(c) => match c {
                HostCmd::Add(_) => "host.add",
                HostCmd::Acquire(_) => "host.acquire",
                HostCmd::Drain(_) => "host.drain",
                HostCmd::Release(_) => "host.release",
                HostCmd::Check(_) | HostCmd::List(_) => return None,
            },
            Cmd::Workspace(c) => match c {
                WorkspaceCmd::Prepare(_) => "workspace.prepare",
                WorkspaceCmd::Remove(_) => "workspace.remove",
                WorkspaceCmd::Status(_) | WorkspaceCmd::List(_) => return None,
            },
            Cmd::Next(_)
            | Cmd::Status(_)
            | Cmd::Sql(_)
            | Cmd::Guide
            | Cmd::Init(_)
            | Cmd::Doctor(_) => return None,
        })
    }
}

// ===========================================================================
// Output plumbing
// ===========================================================================

struct Out {
    data: Value,
    next: Vec<NextHint>,
}

macro_rules! hint {
    ($why:expr; $($a:expr),+ $(,)?) => {
        NextHint::new(vec!["mu3".to_string(), $(($a).to_string()),+], $why)
    };
}

fn ok<T: Serialize>(data: T, next: Vec<NextHint>) -> Result<Out> {
    Ok(Out {
        data: serde_json::to_value(data)?,
        next,
    })
}

fn guard(code: &'static str, message: impl Into<String>, details: Value) -> Mu3Error {
    Mu3Error::GuardRefused {
        code,
        message: message.into(),
        details,
        next: vec![],
    }
}

fn emit(env: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{env}");
    let _ = out.flush();
}

fn finish(env: Value, code: i32) -> ! {
    emit(&env);
    std::process::exit(code);
}

fn envelope_of(res: Result<Out>) -> (Value, i32) {
    match res {
        Ok(o) => (ok_json(o.data, o.next), 0),
        Err(e) => (err_json(&e), e.exit_code()),
    }
}

// ===========================================================================
// Context
// ===========================================================================

struct Ctx {
    conn: Connection,
    db_path: PathBuf,
    /// Set only for mutating verbs that carry `--request-id`.
    request_id: Option<String>,
    /// An effect id was attached to the receipt (so a failure must keep it `pending`).
    attached: Cell<bool>,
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

    let params = serde_json::to_value(&cli.cmd).unwrap_or(Value::Null);
    let hash = ops::receipt_params_hash(&params);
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
            RunCmd::Fetch(a) => run_fetch(ctx, a),
            RunCmd::List(a) => run_list(ctx, a),
        },
        Cmd::Land(c) => match c {
            LandCmd::Check(a) => land_check(ctx, a),
            LandCmd::Record(a) => land_record(ctx, a),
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

// ===========================================================================
// Shared helpers
// ===========================================================================

fn ws_by_row_id(conn: &Connection, id: i64) -> Result<Workstream> {
    ops::ws_list(conn, true)?
        .into_iter()
        .find(|w| w.id == id)
        .ok_or_else(|| Mu3Error::NotFound(format!("workstream id {id} not found")))
}

fn unit_by_row_id(conn: &Connection, ws: &Workstream, id: i64) -> Result<Option<Unit>> {
    Ok(ops::unit_list(conn, &ws.name, None)?
        .into_iter()
        .find(|u| u.id == id))
}

fn ws_repo(ws: &Workstream) -> Result<PathBuf> {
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

fn host_ref_of(conn: &Connection, host_id: Option<i64>) -> Result<Option<String>> {
    match host_id {
        Some(id) => Ok(Some(ops::host_get_by_id(conn, id)?.host_ref)),
        None => Ok(None),
    }
}

fn require_plugin(conn: &Connection, name: &str) -> Result<()> {
    plugin::get_plugin(conn, name).map(|_| ())
}

fn path_string(p: &Path) -> String {
    std::fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .display()
        .to_string()
}

/// `(landed_base_sha, landed_sha)` of the most recent *attested* landing of a run.
fn recorded_attestation(conn: &Connection, run_id: &str) -> Result<Option<(String, String)>> {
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

/// Live landing evaluation of `run` against the workstream's `target_ref`.
fn eval_landing(
    conn: &Connection,
    ws: &Workstream,
    run: &Run,
    attestation: Option<(String, String)>,
) -> Result<LandingCheck> {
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
    let att = match attestation {
        Some(a) => Some(a),
        None => recorded_attestation(conn, &run.id)?,
    };
    git::evaluate_landing(
        &repo,
        &ws.target_ref,
        base,
        head,
        att.as_ref().map(|(b, l)| (b.as_str(), l.as_str())),
    )
}

/// Closure body for `ops::unit_state` / `ops::ws_close`.
fn live_solid(conn: &Connection, ws: &Workstream, run: &Run) -> Result<bool> {
    Ok(eval_landing(conn, ws, run, None)?.rung.is_solid())
}

fn violations_refusal(what: &str, violations: &[Violation], extra: Value) -> Mu3Error {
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

// ===========================================================================
// Workstreams
// ===========================================================================

fn ws_init(ctx: &Ctx, a: &WsInitArgs) -> Result<Out> {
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

fn ws_list(ctx: &Ctx, a: &WsListArgs) -> Result<Out> {
    let list = ops::ws_list(&ctx.conn, a.all)?;
    ok(
        json!({ "workstreams": list, "count": list.len() }),
        vec![hint!("What needs attention across workstreams"; "next")],
    )
}

fn ws_show(ctx: &Ctx, a: &WsNameArgs) -> Result<Out> {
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

fn ws_close(ctx: &Ctx, a: &WsCloseArgs) -> Result<Out> {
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

fn ws_reopen(ctx: &Ctx, a: &WsReopenArgs) -> Result<Out> {
    let ws = ops::ws_reopen(&ctx.conn, &a.name, &a.reason)?;
    ok(
        json!({ "workstream": ws }),
        vec![hint!("Continue"; "next", "--ws", &ws.name)],
    )
}

fn ws_archive(ctx: &Ctx, a: &WsNameArgs) -> Result<Out> {
    let ws = ops::ws_archive(&ctx.conn, &a.name)?;
    ok(json!({ "workstream": ws }), vec![])
}

// ===========================================================================
// Units & DAG
// ===========================================================================

fn unit_add(ctx: &Ctx, a: &UnitAddArgs) -> Result<Out> {
    let u = ops::unit_add(
        &ctx.conn,
        &a.ws,
        &a.local_id,
        &a.title,
        a.kind,
        a.deliverable,
        a.placement.map(|p| p.as_str()),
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
    ok(json!({ "unit": u }), next)
}

fn unit_get(ctx: &Ctx, a: &UnitGetArgs) -> Result<Out> {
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

fn unit_list(ctx: &Ctx, a: &UnitListArgs) -> Result<Out> {
    let mut units = ops::unit_list(&ctx.conn, &a.ws, a.status)?;
    if let Some(k) = a.kind {
        units.retain(|u| u.kind == k);
    }
    ok(json!({ "units": units, "count": units.len() }), vec![])
}

fn unit_deliverable(ctx: &Ctx, a: &UnitDeliverableArgs) -> Result<Out> {
    let u = ops::unit_set_deliverable(
        &ctx.conn,
        &a.ws,
        &a.local_id,
        a.deliverable,
        a.reason.as_deref(),
    )?;
    ok(json!({ "unit": u }), vec![])
}

fn unit_edge(ctx: &Ctx, a: &UnitEdgeArgs) -> Result<Out> {
    let e = ops::unit_edge(&ctx.conn, &a.ws, &a.blocker, &a.blocked, a.reopen)?;
    ok(
        json!({ "edge": e }),
        vec![hint!("Review the DAG"; "ws", "show", &a.ws)],
    )
}

fn unit_unedge(ctx: &Ctx, a: &UnitUnedgeArgs) -> Result<Out> {
    let e = ops::unit_unedge(&ctx.conn, &a.ws, &a.blocker, &a.blocked, &a.reason)?;
    ok(json!({ "removed": e }), vec![])
}

fn unit_state(ctx: &Ctx, a: &UnitStateArgs) -> Result<Out> {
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

// ===========================================================================
// Runs & waves
// ===========================================================================

fn run_reserve(ctx: &Ctx, a: &RunReserveArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let host_id = match &a.host {
        Some(h) => {
            let rec = ops::host_get(conn, h)?;
            if rec.state != HostState::Ready {
                return Err(guard(
                    "HOST_NOT_READY",
                    format!(
                        "host '{h}' is {}; it must be ready to take new runs",
                        rec.state
                    ),
                    json!({ "host": h, "state": rec.state }),
                ));
            }
            Some(rec.id)
        }
        None => None,
    };
    let workspace_base_sha = if let Some(w) = &a.workspace_id {
        ops::workspace_get(conn, w)?.base_sha
    } else {
        None
    };
    // Do NOT pin base_sha to target_ref at reserve time: if target_ref moves before
    // worktree creation, no-op work would have a non-empty base..head diff and appear
    // landed. Local runs compute merge-base(target_ref, HEAD) at bind/settle; plugin
    // workspace runs inherit workspace.base_sha.
    let base_sha = workspace_base_sha;
    // A review/refute of a code unit judges its current run's head: pin it by default.
    let mut subject_sha = a.subject_sha.clone();
    if subject_sha.is_none() && matches!(a.kind, RunKind::Review | RunKind::Refute) {
        if let Some(local) = &a.unit {
            let u = ops::unit_get(conn, &a.ws, local)?;
            if u.deliverable == Deliverable::Code {
                if let Some(rid) = &u.current_run_id {
                    subject_sha = ops::run_get(conn, rid)?.head_sha;
                }
            }
        }
    }
    let mut r = RunReserve::new(&a.ws, a.kind);
    r.base_sha = base_sha.as_deref();
    r.unit_local_id = a.unit.as_deref();
    r.wave = a.wave.as_deref();
    r.placement = a.placement;
    r.harness = a.harness;
    r.host_id = host_id;
    r.env_id = a.env_id.as_deref();
    r.workspace_id = a.workspace_id.as_deref();
    r.provider = a.provider.as_deref();
    r.model = a.model.as_deref();
    r.subject_sha = subject_sha.as_deref();
    let run = ops::run_reserve(conn, &r)?;
    let bind_hint = if matches!(run.kind, RunKind::Review | RunKind::Refute) {
        hint!(
            "After T3 delegate_task (clientRequestId = this run id), bind the read-only run";
            "run", "bind", &run.id, "--external-thread-id", "<thread>"
        )
    } else {
        hint!(
            "After T3 delegate_task (clientRequestId = this run id), bind the run so mu3 observes base/head";
            "run", "bind", &run.id, "--external-thread-id", "<thread>", "--worktree", "<path>"
        )
    };
    let next = vec![
        bind_hint,
        hint!("Or cancel a reservation that will never start"; "run", "settle", &run.id, "--status", "cancelled"),
    ];
    ok(json!({ "run": run }), next)
}

/// What `mu3` observed about a run's checkout.
#[derive(Debug, Serialize)]
struct Observed {
    source: &'static str,
    head_sha: String,
    branch: Option<String>,
    /// Workspace-recorded base (plugin workspaces only).
    base_sha: Option<String>,
    path: Option<String>,
    dirty: bool,
    untracked_count: usize,
}

fn observe_workspace(conn: &Connection, w: &WorkspaceRecord) -> Result<Observed> {
    match &w.plugin_name {
        Some(pn) => {
            let host_ref = host_ref_of(conn, w.host_id)?;
            let st = plugin::workspace_status(conn, pn, host_ref.as_deref(), &w.path)?;
            Ok(Observed {
                source: "workspace_plugin",
                head_sha: st.head_sha,
                branch: st.branch,
                base_sha: w.base_sha.clone(),
                path: Some(w.path.clone()),
                dirty: st.dirty,
                untracked_count: st.untracked_count.max(0) as usize,
            })
        }
        None => {
            let o = git::observe_worktree(Path::new(&w.path))?;
            Ok(Observed {
                source: "git",
                head_sha: o.head_sha,
                branch: o.branch,
                base_sha: w.base_sha.clone(),
                path: Some(path_string(Path::new(&w.path))),
                dirty: o.dirty,
                untracked_count: o.untracked_count,
            })
        }
    }
}

/// Base to record for an observed checkout that has none yet. For a local git checkout this
/// is `merge-base(target_ref, HEAD)` (if HEAD is already an ancestor of `target_ref`, bind
/// before merging or pass `--base-sha` explicitly); plugin workspaces report their recorded base.
fn observed_base(ws: &Workstream, o: &Observed) -> Option<String> {
    if o.source == "git" {
        let checkout = o.path.as_deref()?;
        git::merge_base(Path::new(checkout), &ws.target_ref, &o.head_sha)
            .ok()
            .flatten()
    } else {
        o.base_sha.clone()
    }
}

/// Observe the run's checkout: its workspace (plugin or local) first, else the local
/// worktree of a `local` run. `Ok(None)` when nothing is observable.
fn observe_run(
    conn: &Connection,
    run: &Run,
    worktree: Option<&Path>,
    workspace: Option<&WorkspaceRecord>,
) -> Result<Option<Observed>> {
    let attached;
    let workspace = match workspace {
        Some(w) => Some(w),
        None => match &run.workspace_id {
            Some(id) => {
                attached = ops::workspace_get(conn, id)?;
                Some(&attached)
            }
            None => None,
        },
    };
    if let Some(w) = workspace {
        return observe_workspace(conn, w).map(Some);
    }
    if run.placement == Placement::Local {
        let path = worktree
            .map(Path::to_path_buf)
            .or_else(|| run.worktree_path.as_ref().map(PathBuf::from));
        if let Some(p) = path {
            let o = git::observe_worktree(&p)?;
            return Ok(Some(Observed {
                source: "git",
                head_sha: o.head_sha,
                branch: o.branch,
                base_sha: None,
                path: Some(path_string(&p)),
                dirty: o.dirty,
                untracked_count: o.untracked_count,
            }));
        }
    }
    Ok(None)
}

fn run_bind(ctx: &Ctx, a: &RunBindArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let run = ops::run_get(conn, &a.run_id)?;
    let ws = ws_by_row_id(conn, run.workstream_id)?;

    let workspace = match &a.workspace_id {
        Some(id) => {
            let w = ops::workspace_get(conn, id)?;
            if w.workstream_id != run.workstream_id {
                return Err(guard(
                    "CROSS_WORKSTREAM",
                    format!("workspace {id} belongs to another workstream"),
                    json!({ "workspace": id }),
                ));
            }
            if w.state != WorkspaceState::Active {
                return Err(guard(
                    "WORKSPACE_NOT_ACTIVE",
                    format!("workspace {id} is {}", w.state),
                    json!({ "workspace": id, "state": w.state }),
                ));
            }
            if let Some(existing) = &run.workspace_id {
                if existing != id {
                    return Err(guard(
                        "RUN_WORKSPACE_CONFLICT",
                        format!("run {} is already attached to workspace {existing}", run.id),
                        json!({ "run": run.id, "workspace": existing }),
                    ));
                }
            }
            Some(w)
        }
        None => None,
    };

    // External observation first (outside any transaction).
    let obs = observe_run(conn, &run, a.worktree.as_deref(), workspace.as_ref())?;
    let raw_worktree = a.worktree.as_ref().map(|p| path_string(p));
    // First write wins: the base recorded at `run reserve` is never replaced.
    let base_to_set = if run.base_sha.is_none() {
        obs.as_ref().and_then(|o| observed_base(&ws, o))
    } else {
        None
    };
    let worktree_path = obs.as_ref().and_then(|o| o.path.clone()).or(raw_worktree);
    let bind = RunBind {
        external_run_id: a.external_run_id.as_deref(),
        external_thread_id: a.external_thread_id.as_deref(),
        session_ref: a.session_ref.as_deref(),
        workspace_id: workspace.as_ref().map(|w| w.id.as_str()),
        worktree_path: worktree_path.as_deref(),
        branch: obs.as_ref().and_then(|o| o.branch.as_deref()),
        base_sha: base_to_set.as_deref(),
        head_sha: obs.as_ref().map(|o| o.head_sha.as_str()),
        harness: a.harness,
        provider: a.provider.as_deref(),
        model: a.model.as_deref(),
    };
    ops::run_bind(conn, &a.run_id, &bind)?;
    let run = ops::run_get(conn, &a.run_id)?;
    let next = vec![hint!(
        "When the agent finishes, settle the run (mu3 observes head_sha and the diff)";
        "run", "settle", &run.id, "--status", "done"
    )];
    ok(json!({ "run": run, "observed": obs }), next)
}

/// Ensure `head` exists in the workstream repo, collecting it through `link.fetch`
/// when the run's host/workspace is plugin-backed.
fn ensure_head_local(conn: &Connection, run: &Run, ws: &Workstream, head: &str) -> Result<()> {
    let repo = ws_repo(ws)?;
    if git::commit_exists(&repo, head)? {
        return Ok(());
    }
    fetch_head(conn, run, ws, head).map(|_| ())
}

fn fetch_head(conn: &Connection, run: &Run, ws: &Workstream, head: &str) -> Result<Value> {
    let repo = ws_repo(ws)?;
    let workspace = match &run.workspace_id {
        Some(id) => Some(ops::workspace_get(conn, id)?),
        None => None,
    };
    let host_id = run
        .host_id
        .or_else(|| workspace.as_ref().and_then(|w| w.host_id));
    let host = match host_id {
        Some(id) => ops::host_get_by_id(conn, id)?,
        None => {
            return Err(guard(
                "NO_HOST",
                format!("run {} has no host to fetch from", run.id),
                json!({ "run": run.id }),
            ))
        }
    };
    let plugin_name = workspace
        .as_ref()
        .and_then(|w| w.plugin_name.clone())
        .unwrap_or_else(|| host.plugin_name.clone());
    let remote_repo = workspace
        .as_ref()
        .map(|w| w.path.clone())
        .or_else(|| run.worktree_path.clone())
        .or_else(|| host.repo.clone())
        .ok_or_else(|| {
            guard(
                "NO_REMOTE_REPO",
                "no remote repo path known (workspace path, worktree path or host repo)",
                json!({ "run": run.id }),
            )
        })?;
    let target = format!("refs/mu3/{}", run.id);
    // The fetch may only write `refs/mu3/*`; a plugin that moves the target ref is refused.
    let target_before = git::resolve_ref(&repo, &ws.target_ref)?;
    let rep = plugin::link_fetch(
        conn,
        &plugin_name,
        &host.host_ref,
        &remote_repo,
        &repo.display().to_string(),
        head,
        &target,
        head,
    )?;
    let target_after = git::resolve_ref(&repo, &ws.target_ref)?;
    if target_before != target_after {
        return Err(guard(
            "TARGET_REF_MOVED",
            format!(
                "link.fetch moved {} ({target_before:?} -> {target_after:?}); refusing",
                ws.target_ref
            ),
            json!({ "target_ref": ws.target_ref, "before": target_before, "after": target_after }),
        ));
    }
    let local = git::resolve_ref(&repo, &target)?;
    if rep.fetched_sha != head || local.as_deref() != Some(head) {
        return Err(guard(
            "FETCH_VERIFY_FAILED",
            format!("link.fetch did not leave {head} at {target}"),
            json!({ "expected": head, "fetched_sha": rep.fetched_sha, "local_ref": local, "ref": target }),
        ));
    }
    Ok(json!({ "ref": target, "sha": head, "host": host.name }))
}

fn run_fetch(ctx: &Ctx, a: &RunIdArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let run = ops::run_get(conn, &a.run_id)?;
    let ws = ws_by_row_id(conn, run.workstream_id)?;
    let Some(head) = run.head_sha.clone() else {
        return Err(guard(
            "RUN_SHAS_MISSING",
            format!(
                "run {} has no head_sha to fetch; bind or settle it first",
                run.id
            ),
            json!({ "run": run.id }),
        ));
    };
    let fetched = fetch_head(conn, &run, &ws, &head)?;
    let mut next = vec![];
    if let Some(u) = run
        .unit_id
        .and_then(|id| unit_by_row_id(conn, &ws, id).ok().flatten())
    {
        next.push(
            hint!("Re-run the landing ladder"; "land", "check", "--ws", &ws.name, &u.local_id),
        );
    }
    ok(json!({ "fetched": fetched, "run_id": run.id }), next)
}

fn run_settle(ctx: &Ctx, a: &RunSettleArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let run = ops::run_get(conn, &a.run_id)?;
    let ws = ws_by_row_id(conn, run.workstream_id)?;
    let must_observe = a.status == RunStatus::Done && run.kind == RunKind::Work;
    if let (Some(bound), Some(given)) = (&run.worktree_path, &a.worktree) {
        if path_string(given) != path_string(Path::new(bound)) {
            return Err(guard(
                "WORKTREE_MISMATCH",
                format!(
                    "run {} is bound to worktree {bound}; --worktree {} differs",
                    run.id,
                    given.display()
                ),
                json!({ "run": run.id, "bound": bound, "given": path_string(given) }),
            ));
        }
    }

    // 1. Observe head_sha (never accepted from flags).
    let mut observed: Option<Observed> = None;
    let mut observe_error: Option<Mu3Error> = None;
    match observe_run(conn, &run, a.worktree.as_deref(), None) {
        Ok(o) => observed = o,
        Err(e) if must_observe => return Err(e),
        Err(e) => observe_error = Some(e),
    }
    let head: Option<String> = observed.as_ref().map(|o| o.head_sha.clone());
    let base_to_set = match (&run.base_sha, &observed) {
        (None, Some(o)) => observed_base(&ws, o),
        _ => None,
    };
    let base = run.base_sha.clone().or(base_to_set.clone());

    // 2. Non-empty diff (only meaningful for `done` work runs).
    let mut has_diff: Option<bool> = None;
    let mut diff_err: Option<String> = None;
    if must_observe {
        if let (Some(b), Some(h)) = (base.as_deref(), head.as_deref()) {
            let diff_repo = match &observed {
                Some(o) if o.source == "git" => o.path.clone().map(PathBuf::from),
                _ => {
                    if let Err(e) = ensure_head_local(conn, &run, &ws, h) {
                        diff_err = Some(e.to_string());
                    }
                    ws.repo.clone().map(PathBuf::from)
                }
            };
            if let Some(repo) = diff_repo {
                match git::has_non_empty_diff(&repo, b, h) {
                    Ok(v) => has_diff = Some(v),
                    Err(e) => {
                        if diff_err.is_none() {
                            diff_err = Some(e.to_string());
                        }
                    }
                }
            }
        }
    }

    // 3. Settle.
    let settle = RunSettle {
        status: a.status,
        verdict: a.verdict,
        evidence: a.evidence.as_deref(),
        summary: a.summary.as_deref(),
        session_ref: a.session_ref.as_deref(),
        base_sha: base_to_set.as_deref(),
        head_sha: head.as_deref(),
        has_non_empty_diff: has_diff,
    };
    let settled = ops::run_settle(conn, &a.run_id, &settle).map_err(|e| match e {
        Mu3Error::GuardRefused {
            code: "DIFF_UNVERIFIED",
            message,
            mut details,
            next,
        } if diff_err.is_some() => {
            if let Some(obj) = details.as_object_mut() {
                obj.insert("cause".into(), json!(diff_err));
            }
            Mu3Error::GuardRefused {
                code: "DIFF_UNVERIFIED",
                message,
                details,
                next,
            }
        }
        other => other,
    })?;
    let run = ops::run_get(conn, &settled.id)?;

    let mut next = vec![];
    if run.status == RunStatus::Done && run.kind == RunKind::Work {
        if let Some(u) = run
            .unit_id
            .and_then(|id| unit_by_row_id(conn, &ws, id).ok().flatten())
        {
            if run.wave.is_some() {
                next.push(hint!(
                    "Waved arm: record an explicit disposition";
                    "run", "dispose", &run.id, "kept|dropped|deferred", "--reason", "<why>"
                ));
            } else if u.deliverable == Deliverable::Code {
                next.push(hint!("Verify landing on the target ref"; "land", "check", "--ws", &ws.name, &u.local_id));
            }
        }
    } else if run.status == RunStatus::Done
        && run.kind == RunKind::Review
        && run.verdict == Some(Verdict::Fail)
    {
        next.push(hint!(
            "Review failed: record each surviving issue as a finding unit blocking the goal";
            "unit", "add", "--ws", &ws.name, "<finding_id>", "<severity: summary>", "--kind", "finding", "--deliverable", "none"
        ));
    }
    ok(
        json!({
            "run": run,
            "observed": observed,
            "has_non_empty_diff": has_diff,
            "observe_error": observe_error.map(|e| json!({ "code": e.code(), "message": e.to_string() })),
        }),
        next,
    )
}

fn judge_clean(
    run: &Run,
    head: &str,
    dirty: bool,
    untracked: usize,
    dirty_paths: &[String],
    allow_dirty: bool,
    source: &str,
) -> Result<Value> {
    if run.head_sha.as_deref() != Some(head) {
        return Err(guard(
            "HEAD_MISMATCH",
            format!(
                "checkout HEAD {head} differs from the settled run head {}",
                run.head_sha.as_deref().unwrap_or("<none>")
            ),
            json!({ "run": run.id, "observed_head": head, "run_head": run.head_sha }),
        ));
    }
    if (dirty || untracked > 0) && !allow_dirty {
        return Err(guard(
            "WORKTREE_DIRTY",
            "checkout has uncommitted or untracked changes; commit/clean them or pass --allow-dirty",
            json!({ "run": run.id, "dirty": dirty, "untracked_count": untracked, "dirty_paths": dirty_paths }),
        ));
    }
    Ok(
        json!({ "source": source, "head_sha": head, "dirty": dirty, "untracked_count": untracked, "allow_dirty": allow_dirty }),
    )
}

/// External cleanliness check for `kept|deferred` on a code unit's work run.
fn check_dispose_clean(conn: &Connection, run: &Run, allow_dirty: bool) -> Result<Value> {
    if let Some(wid) = &run.workspace_id {
        let w = ops::workspace_get(conn, wid)?;
        let o = observe_workspace(conn, &w)?;
        return judge_clean(
            run,
            &o.head_sha,
            o.dirty,
            o.untracked_count,
            &[],
            allow_dirty,
            o.source,
        );
    }
    if run.placement == Placement::Local {
        let Some(path) = run.worktree_path.as_deref() else {
            return Err(guard(
                "STATUS_UNOBSERVABLE",
                "local run has no bound worktree; bind one with `run bind --worktree` before keeping it",
                json!({ "run": run.id }),
            ));
        };
        let o = git::observe_worktree(Path::new(path))?;
        return judge_clean(
            run,
            &o.head_sha,
            o.dirty,
            o.untracked_count,
            &o.dirty_paths,
            allow_dirty,
            "git",
        );
    }
    Err(guard(
        "STATUS_UNOBSERVABLE",
        format!(
            "{} run has no workspace plugin to observe cleanliness (Linked Env); attach a workspace or verify out of band",
            run.placement
        ),
        json!({ "run": run.id, "placement": run.placement }),
    ))
}

fn run_dispose(ctx: &Ctx, a: &RunDisposeArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let run = ops::run_get(conn, &a.run_id)?;
    let ws = ws_by_row_id(conn, run.workstream_id)?;
    let mut clean = Value::Null;
    if matches!(a.disposition, Disposition::Kept | Disposition::Deferred)
        && run.kind == RunKind::Work
        && run.status == RunStatus::Done
    {
        if let Some(u) = run
            .unit_id
            .and_then(|id| unit_by_row_id(conn, &ws, id).ok().flatten())
        {
            if u.deliverable == Deliverable::Code {
                clean = check_dispose_clean(conn, &run, a.allow_dirty)?;
            }
        }
    }
    let r = ops::run_dispose(conn, &a.run_id, a.disposition, &a.reason, a.redispose)?;
    let mut next = vec![];
    if r.disposition == Some(Disposition::Kept) {
        if let Some(u) = r
            .unit_id
            .and_then(|id| unit_by_row_id(conn, &ws, id).ok().flatten())
        {
            next.push(
                hint!("Land the winning arm"; "land", "check", "--ws", &ws.name, &u.local_id),
            );
        }
    }
    ok(json!({ "run": r, "cleanliness": clean }), next)
}

fn run_list(ctx: &Ctx, a: &RunListArgs) -> Result<Out> {
    let runs = ops::run_list(
        &ctx.conn,
        &a.ws,
        &RunFilter {
            unit_local_id: a.unit.as_deref(),
            wave: a.wave.as_deref(),
            kind: a.kind,
            status: a.status,
        },
    )?;
    ok(json!({ "runs": runs, "count": runs.len() }), vec![])
}

// ===========================================================================
// Landings
// ===========================================================================

struct LandCtx {
    ws: Workstream,
    unit: Unit,
    run: Run,
}

fn land_ctx(conn: &Connection, ws_name: &str, local_id: &str) -> Result<LandCtx> {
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

fn land_check(ctx: &Ctx, a: &LandCheckArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let lc = land_ctx(conn, &a.ws, &a.local_id)?;
    let check = eval_landing(conn, &lc.ws, &lc.run, None)?;
    let last = ops::landing_latest(conn, lc.unit.id, Some(&lc.run.id))?;
    let mut data = serde_json::to_value(&check)?;
    if let Value::Object(m) = &mut data {
        m.insert("check".into(), json!({ "rung": check.rung, "remote_uncollected": check.remote_uncollected, "detail": check.detail }));
        m.insert("solid".into(), json!(check.rung.is_solid()));
        m.insert("unit".into(), json!(lc.unit.local_id));
        m.insert("run_id".into(), json!(lc.run.id));
        m.insert("target_ref".into(), json!(lc.ws.target_ref));
        m.insert("base_sha".into(), json!(lc.run.base_sha));
        m.insert("source_sha".into(), json!(lc.run.head_sha));
        m.insert("last_recorded".into(), json!(last));
    }
    let mut next = vec![];
    if check.remote_uncollected {
        next.push(hint!(
            "Source commit is not local: collect it via the plugin's link.fetch into refs/mu3/<run_id>";
            "run", "fetch", &lc.run.id
        ));
    }
    match check.rung {
        LandingRung::Landed | LandingRung::Attested => {
            let already_recorded = last.as_ref().is_some_and(|l| l.rung.is_solid());
            if !already_recorded {
                next.push(hint!(
                    "Solid landing: record it in mu3 before closing";
                    "land", "record", "--ws", &a.ws, &a.local_id
                ));
            }
            next.push(
                hint!("Then close the unit"; "unit", "state", "--ws", &a.ws, &a.local_id, "done"),
            );
        }
        _ if !check.remote_uncollected => {
            next.push(hint!(
                "Not landed yet: merge/squash onto the target ref, then attest the landed commit";
                "land", "record", "--ws", &a.ws, &a.local_id, "--landed-sha", "<sha>", "--landed-base-sha", "<sha>"
            ));
        }
        _ => {}
    }
    ok(data, next)
}

fn land_record(ctx: &Ctx, a: &LandRecordArgs) -> Result<Out> {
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

// ===========================================================================
// Events
// ===========================================================================

fn log_add(ctx: &Ctx, a: &LogAddArgs) -> Result<Out> {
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

fn log_list(ctx: &Ctx, a: &LogListArgs) -> Result<Out> {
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

fn plugin_add(ctx: &Ctx, a: &PluginAddArgs) -> Result<Out> {
    let rec = plugin::register_plugin(&ctx.conn, &a.name, &a.argv, a.update)?;
    ok(
        json!({ "plugin": rec }),
        vec![hint!("Registered plugins"; "plugin", "list")],
    )
}

fn plugin_list(ctx: &Ctx) -> Result<Out> {
    let list = plugin::list_plugins(&ctx.conn)?;
    ok(json!({ "plugins": list, "count": list.len() }), vec![])
}

fn plugin_rm(ctx: &Ctx, a: &PluginNameArgs) -> Result<Out> {
    plugin::remove_plugin(&ctx.conn, &a.name)?;
    ok(json!({ "removed": a.name }), vec![])
}

/// After an effect settles as applied/not_applied, bring its pending subject row in line.
///
/// Only a subject row that is still waiting on this effect is touched: a host that was
/// meanwhile re-acquired (a newer `ready` incarnation) must not be clobbered by an old effect.
fn repair_subject(conn: &Connection, eff: &EffectRecord) -> Result<Option<String>> {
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
                "workspace.remove" => w.state == WorkspaceState::Active,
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

fn effect_outcome(conn: &Connection, eff: EffectRecord) -> Result<Out> {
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

fn plugin_reconcile(ctx: &Ctx, a: &EffectIdArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let eff = plugin::reconcile_effect(conn, &a.effect_id)?;
    effect_outcome(conn, eff)
}

fn effect_resolve(ctx: &Ctx, a: &EffectResolveArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let eff = plugin::resolve_effect_manual(conn, &a.effect_id, a.applied, &a.reason)?;
    effect_outcome(conn, eff)
}

// ===========================================================================
// Hosts
// ===========================================================================

fn host_add(ctx: &Ctx, a: &HostAddArgs) -> Result<Out> {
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

fn host_acquire(ctx: &Ctx, a: &HostAcquireArgs) -> Result<Out> {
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

fn host_check(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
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

fn host_drain(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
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

fn host_release(ctx: &Ctx, a: &HostNameArgs) -> Result<Out> {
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

fn host_list(ctx: &Ctx) -> Result<Out> {
    let hosts = ops::host_list(&ctx.conn)?;
    ok(json!({ "hosts": hosts, "count": hosts.len() }), vec![])
}

// ===========================================================================
// Workspaces
// ===========================================================================

fn workspace_prepare(ctx: &Ctx, a: &WorkspacePrepareArgs) -> Result<Out> {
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

fn workspace_status(ctx: &Ctx, a: &WorkspaceIdArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let w = ops::workspace_get(conn, &a.workspace_id)?;
    if w.state != WorkspaceState::Active {
        return ok(json!({ "workspace": w, "observed": null }), vec![]);
    }
    let o = observe_workspace(conn, &w)?;
    ok(json!({ "workspace": w, "observed": o }), vec![])
}

fn workspace_remove(ctx: &Ctx, a: &WorkspaceIdArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let w = ops::workspace_get(conn, &a.workspace_id)?;
    if w.state != WorkspaceState::Active {
        return Err(guard(
            "WORKSPACE_NOT_ACTIVE",
            format!(
                "workspace {} is {}; only active workspaces can be removed",
                w.id, w.state
            ),
            json!({ "workspace": w.id, "state": w.state }),
        ));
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
    let host_ref = host_ref_of(conn, w.host_id)?;
    let mut p = json!({ "path": w.path });
    if let Some(h) = host_ref {
        p["host_ref"] = json!(h);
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

fn workspace_list(ctx: &Ctx, a: &WorkspaceListArgs) -> Result<Out> {
    let list = ops::workspace_list(&ctx.conn, Some(&a.ws))?;
    ok(json!({ "workspaces": list, "count": list.len() }), vec![])
}

// ===========================================================================
// Queries
// ===========================================================================

fn next_cmd(ctx: &Ctx, a: &NextArgs) -> Result<Out> {
    let items = ops::next_queue(&ctx.conn, a.ws.as_deref())?;
    let next: Vec<NextHint> = items.iter().take(20).map(|i| i.hint.clone()).collect();
    ok(json!({ "items": items, "count": items.len() }), next)
}

fn status_cmd(ctx: &Ctx, a: &StatusArgs) -> Result<Out> {
    let mut snap = ops::status_snapshot(&ctx.conn, &a.ws)?;
    let items = ops::next_queue(&ctx.conn, Some(&a.ws))?;
    let next: Vec<NextHint> = items.iter().take(20).map(|i| i.hint.clone()).collect();
    if let Value::Object(m) = &mut snap {
        m.insert("next_items".into(), json!(items));
    }
    ok(snap, next)
}

fn sql_cmd(ctx: &Ctx, a: &SqlArgs) -> Result<Out> {
    let out = db::query_readonly_sql(&ctx.db_path, &a.query, a.all)?;
    let count = out.rows.len();
    let next = if out.truncated && !a.all {
        vec![hint!("Row cap hit; raise it to 10,000"; "sql", &a.query, "--all")]
    } else {
        vec![]
    };
    ok(
        json!({ "rows": out.rows, "row_count": count, "truncated": out.truncated }),
        next,
    )
}

fn init_cmd(a: &InitArgs) -> Result<Out> {
    let home = assets::home_dir()?;
    let detected = assets::detect_harnesses(&home);
    let requested = assets::parse_harnesses(&a.harness)?;
    // Detected harnesses plus explicitly requested ones, in canonical order.
    let harnesses: Vec<&str> = assets::HARNESSES
        .iter()
        .copied()
        .filter(|h| detected.contains(h) || requested.contains(h))
        .collect();
    let files = assets::plan(&home, &harnesses);
    let rep = assets::install(&files, a.dry_run)?;
    let paths = |v: &[PathBuf]| {
        v.iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
    };
    let mut next = Vec::new();
    if detected.is_empty() && requested.is_empty() {
        next.push(hint!("No harness config dir found under $HOME; install for every harness"; "init", "--harness", "all"));
    }
    if a.dry_run {
        if !rep.would_write.is_empty() || !rep.would_update.is_empty() {
            let mut argv = vec!["init".to_string()];
            if !a.harness.is_empty() {
                argv.push("--harness".into());
                argv.push(a.harness.join(","));
            }
            next.push(NextHint::new(
                std::iter::once("mu3".to_string()).chain(argv),
                "Apply the planned changes",
            ));
        }
    } else {
        next.push(hint!("Verify the installation"; "doctor"));
    }
    ok(
        json!({
            "dry_run": a.dry_run,
            "home": home.display().to_string(),
            "detected_harnesses": detected,
            "harnesses": harnesses,
            "written": paths(&rep.written),
            "updated": paths(&rep.updated),
            "would_write": paths(&rep.would_write),
            "would_update": paths(&rep.would_update),
            "unchanged_count": rep.unchanged,
        }),
        next,
    )
}

fn doctor_cmd(ctx: &Ctx, a: &DoctorArgs) -> Result<Out> {
    let home = assets::home_dir().ok();
    let rep = doctor::run(&ctx.conn, a.deep, home.as_deref())?;
    ok(
        json!({
            "healthy": rep.healthy(),
            "deep": a.deep,
            "checks": rep.checks,
            "issues": rep.issues,
            "warnings": rep.warnings,
        }),
        rep.next,
    )
}

fn format_arg(arg: &Arg) -> String {
    let vals: Vec<String> = arg
        .get_possible_values()
        .into_iter()
        .filter(|v| !v.is_hide_set())
        .map(|v| v.get_name().to_string())
        .collect();
    let placeholder = if !vals.is_empty() {
        vals.join("|")
    } else if let Some(names) = arg.get_value_names() {
        names
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        arg.get_id().as_str().to_uppercase()
    };
    let is_flag_only = matches!(
        arg.get_action(),
        ArgAction::SetTrue | ArgAction::SetFalse | ArgAction::Count
    );
    let inner = if let Some(long) = arg.get_long() {
        if is_flag_only {
            format!("--{long}")
        } else {
            format!("--{long} <{placeholder}>")
        }
    } else if let Some(short) = arg.get_short() {
        if is_flag_only {
            format!("-{short}")
        } else {
            format!("-{short} <{placeholder}>")
        }
    } else if arg.is_last_set() {
        format!("-- <{placeholder}...>")
    } else {
        format!("<{placeholder}>")
    };
    if arg.is_required_set() {
        inner
    } else {
        format!("[{inner}]")
    }
}

fn collect_commands(cmd: &Command, prefix: &[String], out: &mut Vec<(String, String, String)>) {
    let subs: Vec<&Command> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help" && !s.is_hide_set())
        .collect();
    if subs.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if id == "help" || id == "version" || arg.is_global_set() || arg.is_hide_set() {
                continue;
            }
            parts.push(format_arg(arg));
        }
        let path = prefix.join(" ");
        let usage = if parts.is_empty() {
            path.clone()
        } else {
            format!("{path} {}", parts.join(" "))
        };
        let about = cmd.get_about().map(|a| a.to_string()).unwrap_or_default();
        out.push((path, usage, about));
        return;
    }
    for sub in subs {
        let mut next = prefix.to_vec();
        next.push(sub.get_name().to_string());
        collect_commands(sub, &next, out);
    }
}

fn guide_payload() -> Value {
    let root = Cli::command();
    let global_flags: Vec<String> = root
        .get_arguments()
        .filter(|a| a.is_global_set() && !a.is_hide_set())
        .map(format_arg)
        .collect();
    let mut cmds = Vec::new();
    collect_commands(&root, &[], &mut cmds);
    let cheatsheet = cmds
        .iter()
        .map(|(_, usage, _)| usage.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let commands: Vec<Value> = cmds
        .into_iter()
        .map(|(cmd, usage, about)| json!({ "command": cmd, "usage": usage, "about": about }))
        .collect();
    json!({
        "global_flags": global_flags,
        "db_default": "$MU3_DB else $XDG_STATE_HOME/mu3/mu3.db else ~/.local/state/mu3/mu3.db",
        "exit_codes": {
            "0": "ok",
            "1": "runtime / plugin / unknown-effect error",
            "2": "guard or invariant refused",
            "3": "human action required (human_needed)",
            "5": "CLI usage / parse error"
        },
        "cheatsheet": cheatsheet,
        "commands": commands
    })
}
