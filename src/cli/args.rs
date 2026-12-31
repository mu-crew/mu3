use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand};
use serde::Serialize;

use mu3::model::*;
use mu3::ops::StatusSection;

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
enum_parser!(
    p_status_section,
    StatusSection,
    "summary|units|dag|runs|waves|human|next|all"
);

#[derive(Parser, Debug)]
#[command(
    name = "mu3",
    version,
    about = "mu3: durable crew-coordination state machine (100% JSON CLI; one envelope per invocation)",
    propagate_version = true
)]
pub(crate) struct Cli {
    /// SQLite database path (default: $MU3_DB, else $XDG_STATE_HOME/mu3/mu3.db, else ~/.local/state/mu3/mu3.db)
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) db: Option<PathBuf>,
    /// Idempotency key for mutating verbs (replays the stored response; params mismatch is refused)
    #[arg(long = "request-id", global = true, value_name = "ID")]
    pub(crate) request_id: Option<String>,
    #[command(subcommand)]
    pub(crate) cmd: Cmd,
}

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cmd {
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
    /// Managed git worktrees for external/nested `--repo` workstreams
    #[command(subcommand)]
    Wt(WtCmd),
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
    /// Progressive-disclosure status overview (or targeted `--section` chunks)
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
pub(crate) struct InitArgs {
    /// Harnesses to install for in addition to the detected ones: pi,claude,codex,muse,grok,all (comma-separated)
    #[arg(long, value_delimiter = ',', value_name = "LIST")]
    pub(crate) harness: Vec<String>,
    /// Report what would be written without touching the filesystem
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct DoctorArgs {
    /// Also run PRAGMA quick_check and PRAGMA foreign_key_check
    #[arg(long)]
    pub(crate) deep: bool,
}

// ---- ws ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WsCmd {
    /// Create a workstream
    Init(WsInitArgs),
    /// List workstreams
    List(WsListArgs),
    /// Show one workstream with its units and edges
    Show(WsNameArgs),
    /// Aggregated workstream metrics (review rounds, first-pass rate, model breakdown, landings)
    Stats(WsNameArgs),
    /// Close a workstream (Close Guard)
    Close(WsCloseArgs),
    /// Reopen a closed workstream
    Reopen(WsReopenArgs),
    /// Archive a workstream
    Archive(WsNameArgs),
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WsInitArgs {
    pub(crate) name: String,
    #[arg(long)]
    pub(crate) repo: Option<PathBuf>,
    #[arg(long)]
    pub(crate) base_ref: Option<String>,
    #[arg(long)]
    pub(crate) target_ref: Option<String>,
    #[arg(long)]
    pub(crate) stop_rule: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WsListArgs {
    /// Include archived workstreams
    #[arg(long)]
    pub(crate) all: bool,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WsNameArgs {
    pub(crate) name: String,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WsCloseArgs {
    pub(crate) name: String,
    #[arg(long)]
    pub(crate) dry_run: bool,
    #[arg(long)]
    pub(crate) force: bool,
    #[arg(long)]
    pub(crate) reason: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WsReopenArgs {
    pub(crate) name: String,
    #[arg(long)]
    pub(crate) reason: String,
}

// ---- unit ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnitCmd {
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
pub(crate) struct UnitAddArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
    pub(crate) title: String,
    /// Unit kind: goal|work|finding|merge
    #[arg(long, value_parser = p_unit_kind, default_value = "work", value_name = "goal|work|finding|merge")]
    pub(crate) kind: UnitKind,
    /// Deliverable: code|none (default: code for work/merge, none for goal/finding)
    #[arg(long, value_parser = p_deliverable, value_name = "code|none")]
    pub(crate) deliverable: Option<Deliverable>,
    /// Target placement: local|remote_workspace|remote_loop
    #[arg(long, value_parser = p_placement, value_name = "local|remote_workspace|remote_loop")]
    pub(crate) placement: Option<Placement>,
    /// Add blocker edge(s) `<blocker> -> <this_unit>` atomically (repeatable)
    #[arg(long = "after", value_name = "LOCAL_ID")]
    pub(crate) after: Vec<String>,
    /// Add dependent edge(s) `<this_unit> -> <blocked>` atomically (repeatable)
    #[arg(long = "before", value_name = "LOCAL_ID")]
    pub(crate) before: Vec<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct UnitGetArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct UnitListArgs {
    #[arg(long)]
    pub(crate) ws: String,
    /// Status filter: open|active|parked|done|rejected|wontfix
    #[arg(long, value_parser = p_unit_status, value_name = "open|active|parked|done|rejected|wontfix")]
    pub(crate) status: Option<UnitStatus>,
    /// Kind filter: goal|work|finding|merge
    #[arg(long, value_parser = p_unit_kind, value_name = "goal|work|finding|merge")]
    pub(crate) kind: Option<UnitKind>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct UnitDeliverableArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
    #[arg(value_parser = p_deliverable)]
    pub(crate) deliverable: Deliverable,
    #[arg(long)]
    pub(crate) reason: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct UnitEdgeArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) blocker: String,
    pub(crate) blocked: String,
    #[arg(long)]
    pub(crate) reopen: bool,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct UnitUnedgeArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) blocker: String,
    pub(crate) blocked: String,
    #[arg(long)]
    pub(crate) reason: String,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct UnitStateArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
    /// Target status: open|active|parked|done|rejected|wontfix
    #[arg(value_parser = p_unit_status, value_name = "open|active|parked|done|rejected|wontfix")]
    pub(crate) status: UnitStatus,
    #[arg(long)]
    pub(crate) reason: Option<String>,
    #[arg(long)]
    pub(crate) dry_run: bool,
    #[arg(long)]
    pub(crate) force: bool,
}

// ---- run ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunCmd {
    /// Reserve a run (mints the UUID used as `clientRequestId`)
    Reserve(RunReserveArgs),
    /// Bind a run to its external identity; mu3 observes the SHAs itself
    Bind(RunBindArgs),
    /// Settle a run; mu3 observes `head_sha` and the diff itself
    Settle(RunSettleArgs),
    /// Record a disposition for a work/explore arm
    Dispose(RunDisposeArgs),
    /// Re-observe a settled `work` run's worktree after an orchestrator-applied small fix
    Reobserve(RunReobserveArgs),
    /// Collect a remote run head into `refs/mu3/<run_id>` via `link.fetch`
    Fetch(RunIdArgs),
    /// List runs
    List(RunListArgs),
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct RunReserveArgs {
    #[arg(long)]
    pub(crate) ws: String,
    #[arg(long)]
    pub(crate) unit: Option<String>,
    #[arg(long)]
    pub(crate) wave: Option<String>,
    /// Run kind: work|review|refute|explore
    #[arg(long, value_parser = p_run_kind, default_value = "work", value_name = "work|review|refute|explore")]
    pub(crate) kind: RunKind,
    /// Placement: local|remote_workspace|remote_loop
    #[arg(long, value_parser = p_placement, default_value = "local", value_name = "local|remote_workspace|remote_loop")]
    pub(crate) placement: Placement,
    /// Harness: pi|claude|codex|muse|grok
    #[arg(long, value_parser = p_harness, default_value = "pi", value_name = "pi|claude|codex|muse|grok")]
    pub(crate) harness: Harness,
    #[arg(long)]
    pub(crate) host: Option<String>,
    #[arg(long)]
    pub(crate) env_id: Option<String>,
    /// Pre-attach a workspace (extension; `run bind --workspace-id` also attaches one)
    #[arg(long)]
    pub(crate) workspace_id: Option<String>,
    #[arg(long)]
    pub(crate) provider: Option<String>,
    #[arg(long)]
    pub(crate) model: Option<String>,
    #[arg(long)]
    pub(crate) subject_sha: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct RunBindArgs {
    pub(crate) run_id: String,
    #[arg(long)]
    pub(crate) external_run_id: Option<String>,
    #[arg(long)]
    pub(crate) external_thread_id: Option<String>,
    #[arg(long)]
    pub(crate) session_ref: Option<String>,
    #[arg(long)]
    pub(crate) worktree: Option<PathBuf>,
    #[arg(long)]
    pub(crate) workspace_id: Option<String>,
    /// Update harness once delegated: pi|claude|codex|muse|grok
    #[arg(long, value_parser = p_harness, value_name = "pi|claude|codex|muse|grok")]
    pub(crate) harness: Option<Harness>,
    /// Update provider once delegated (e.g. claudeAgent, muse, codex)
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Update actual delegated/executed model id
    #[arg(long)]
    pub(crate) model: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct RunSettleArgs {
    pub(crate) run_id: String,
    /// Terminal status: done|failed|cancelled|unknown
    #[arg(long, value_parser = p_run_status, value_name = "done|failed|cancelled|unknown")]
    pub(crate) status: RunStatus,
    /// Typed verdict (review: pass|fail; refute: confirmed|refuted|unverified)
    #[arg(long, value_parser = p_verdict, value_name = "pass|fail|confirmed|refuted|unverified")]
    pub(crate) verdict: Option<Verdict>,
    #[arg(long)]
    pub(crate) summary: Option<String>,
    #[arg(long)]
    pub(crate) evidence: Option<String>,
    #[arg(long)]
    pub(crate) session_ref: Option<String>,
    #[arg(long)]
    pub(crate) worktree: Option<PathBuf>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct RunDisposeArgs {
    pub(crate) run_id: String,
    /// Arm disposition: kept|dropped|deferred
    #[arg(value_parser = p_disposition, value_name = "kept|dropped|deferred")]
    pub(crate) disposition: Disposition,
    #[arg(long)]
    pub(crate) reason: String,
    #[arg(long)]
    pub(crate) redispose: bool,
    #[arg(long)]
    pub(crate) allow_dirty: bool,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct RunIdArgs {
    pub(crate) run_id: String,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct RunReobserveArgs {
    pub(crate) run_id: String,
    /// Optional worktree path override (defaults to the run's recorded `worktree_path`)
    #[arg(long)]
    pub(crate) worktree: Option<PathBuf>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct RunListArgs {
    #[arg(long)]
    pub(crate) ws: String,
    #[arg(long)]
    pub(crate) unit: Option<String>,
    #[arg(long)]
    pub(crate) wave: Option<String>,
    #[arg(long, value_parser = p_run_kind)]
    pub(crate) kind: Option<RunKind>,
    #[arg(long, value_parser = p_run_status)]
    pub(crate) status: Option<RunStatus>,
}

// ---- land ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LandCmd {
    /// Evaluate the live landing rung of a unit's current run
    Check(LandCheckArgs),
    /// Evaluate and persist the landing rung (optionally attesting a landed commit)
    Record(LandRecordArgs),
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct LandCheckArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
    /// Persist the landing when `solid: true` (refuses if not solid)
    #[arg(long)]
    pub(crate) record: bool,
    /// Also transition the unit to `done` via Close Guard (implies `--record`)
    #[arg(long)]
    pub(crate) close: bool,
}

// ---- wt ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WtCmd {
    /// Create a detached worktree for a unit (default: `<state_dir>/worktrees/<ws>/<unit>`)
    Add(WtAddArgs),
    /// Remove a unit's worktree (refuses if dirty or unlanded unless `--force --reason`)
    Rm(WtRmArgs),
    /// Remove worktrees for all clean, landed/closed units in a workstream
    Prune(WtPruneArgs),
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WtAddArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
    /// Custom worktree directory (default: `<db_dir>/worktrees/<ws>/<unit>`)
    #[arg(long)]
    pub(crate) dir: Option<PathBuf>,
    /// Git ref/commit to check out (default: the workstream's `base_ref`)
    #[arg(long)]
    pub(crate) from: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WtRmArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
    /// Explicit worktree path override
    #[arg(long)]
    pub(crate) path: Option<PathBuf>,
    /// Force removal even if dirty or unlanded (requires `--reason`)
    #[arg(long)]
    pub(crate) force: bool,
    #[arg(long)]
    pub(crate) reason: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WtPruneArgs {
    #[arg(long)]
    pub(crate) ws: String,
    /// Preview which worktrees would be removed or skipped without touching disk
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct LandRecordArgs {
    #[arg(long)]
    pub(crate) ws: String,
    pub(crate) local_id: String,
    #[arg(long, requires = "landed_base_sha")]
    pub(crate) landed_sha: Option<String>,
    #[arg(long, requires = "landed_sha")]
    pub(crate) landed_base_sha: Option<String>,
}

// ---- log ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LogCmd {
    /// Append an event
    Add(LogAddArgs),
    /// List events
    List(LogListArgs),
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct LogAddArgs {
    #[arg(long)]
    pub(crate) ws: String,
    #[arg(long, value_parser = p_event_kind)]
    pub(crate) kind: EventKind,
    #[arg(long)]
    pub(crate) body: String,
    #[arg(long)]
    pub(crate) unit: Option<String>,
    #[arg(long)]
    pub(crate) run: Option<String>,
    #[arg(long)]
    pub(crate) ref_seq: Option<i64>,
    #[arg(long, default_value = "agent")]
    pub(crate) actor: String,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct LogListArgs {
    #[arg(long)]
    pub(crate) ws: String,
    #[arg(long)]
    pub(crate) unit: Option<String>,
    #[arg(long)]
    pub(crate) run: Option<String>,
    #[arg(long, value_parser = p_event_kind)]
    pub(crate) kind: Option<EventKind>,
    #[arg(long)]
    pub(crate) limit: Option<usize>,
    #[arg(long)]
    pub(crate) since_seq: Option<i64>,
}

// ---- plugin / effect ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PluginCmd {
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
pub(crate) struct Empty {}

#[derive(Args, Debug, Serialize)]
pub(crate) struct PluginAddArgs {
    pub(crate) name: String,
    #[arg(long)]
    pub(crate) update: bool,
    /// Plugin argv after `--`: absolute executable path followed by its arguments
    #[arg(last = true, required = true, num_args = 1..)]
    pub(crate) argv: Vec<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct PluginNameArgs {
    pub(crate) name: String,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct EffectIdArgs {
    pub(crate) effect_id: String,
}

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EffectCmd {
    /// Manually resolve a permanently-unknown effect
    Resolve(EffectResolveArgs),
}

#[derive(Args, Debug, Serialize)]
#[command(group(ArgGroup::new("outcome").required(true).multiple(false).args(["applied", "not_applied"])))]
pub(crate) struct EffectResolveArgs {
    pub(crate) effect_id: String,
    #[arg(long)]
    pub(crate) applied: bool,
    #[arg(long)]
    pub(crate) not_applied: bool,
    /// Actual reference for an applied host.acquire when the plugin did not return it
    #[arg(long, requires = "applied")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) host_ref: Option<String>,
    #[arg(long)]
    pub(crate) reason: String,
}

// ---- host / workspace ----

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HostCmd {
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
pub(crate) struct HostAddArgs {
    pub(crate) name: String,
    #[arg(long)]
    pub(crate) plugin: String,
    #[arg(long)]
    pub(crate) host_ref: String,
    #[arg(long)]
    pub(crate) repo: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct HostAcquireArgs {
    pub(crate) name: String,
    #[arg(long)]
    pub(crate) plugin: String,
    #[arg(long)]
    pub(crate) repo: Option<String>,
    #[arg(long)]
    pub(crate) params_json: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct HostNameArgs {
    pub(crate) name: String,
}

#[derive(Subcommand, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkspaceCmd {
    /// Prepare a remote workspace through its plugin (write-ahead effect)
    Prepare(WorkspacePrepareArgs),
    /// Observe a workspace
    Status(WorkspaceIdArgs),
    /// Remove a workspace through its plugin (write-ahead effect)
    Remove(WorkspaceRemoveArgs),
    /// List workspaces of a workstream
    List(WorkspaceListArgs),
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WorkspacePrepareArgs {
    #[arg(long)]
    pub(crate) ws: String,
    #[arg(long)]
    pub(crate) plugin: String,
    #[arg(long)]
    pub(crate) repo: String,
    #[arg(long)]
    pub(crate) base_sha: String,
    #[arg(long)]
    pub(crate) host: Option<String>,
    #[arg(long)]
    pub(crate) branch: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WorkspaceIdArgs {
    pub(crate) workspace_id: String,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WorkspaceRemoveArgs {
    pub(crate) workspace_id: String,
    /// Force removal even when the worktree has modified/untracked files or is stuck pending (after resolving effects)
    #[arg(long)]
    pub(crate) force: bool,
    /// Required with --force when removing a stuck pending workspace (logged as a mutation event)
    #[arg(long)]
    pub(crate) reason: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct WorkspaceListArgs {
    #[arg(long)]
    pub(crate) ws: String,
}

// ---- queries ----

#[derive(Args, Debug, Serialize)]
pub(crate) struct NextArgs {
    #[arg(long)]
    pub(crate) ws: Option<String>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct StatusArgs {
    #[arg(long)]
    pub(crate) ws: String,
    /// Fetch specific chunk(s) instead of the compact overview: summary|units|dag|runs|waves|human|next|all (repeatable)
    #[arg(long = "section", value_parser = p_status_section, value_name = "summary|units|dag|runs|waves|human|next|all")]
    pub(crate) section: Vec<StatusSection>,
}

#[derive(Args, Debug, Serialize)]
pub(crate) struct SqlArgs {
    pub(crate) query: String,
    /// Raise the row cap from 500 to 10,000
    #[arg(long)]
    pub(crate) all: bool,
}

impl Cmd {
    /// `Some(verb)` for mutating verbs (these honour `--request-id`).
    pub(crate) fn mutating_verb(&self) -> Option<&'static str> {
        Some(match self {
            Cmd::Ws(c) => match c {
                WsCmd::Init(_) => "ws.init",
                // `--dry-run` is a pure read: never cached in `request_receipts`.
                WsCmd::Close(a) if a.dry_run => return None,
                WsCmd::Close(_) => "ws.close",
                WsCmd::Reopen(_) => "ws.reopen",
                WsCmd::Archive(_) => "ws.archive",
                WsCmd::List(_) | WsCmd::Show(_) | WsCmd::Stats(_) => return None,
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
                RunCmd::Reobserve(_) => "run.reobserve",
                RunCmd::Fetch(_) => "run.fetch",
                RunCmd::List(_) => return None,
            },
            Cmd::Land(c) => match c {
                LandCmd::Record(_) => "land.record",
                LandCmd::Check(a) if a.record || a.close => "land.check",
                LandCmd::Check(_) => return None,
            },
            Cmd::Wt(c) => match c {
                WtCmd::Add(_) => "wt.add",
                WtCmd::Rm(_) => "wt.rm",
                WtCmd::Prune(a) if a.dry_run => return None,
                WtCmd::Prune(_) => "wt.prune",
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
