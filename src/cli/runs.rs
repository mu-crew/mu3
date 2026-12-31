use std::fs::File;

use super::wt::{
    abs_path, checkout_root, lock_checkout, lock_file, managed_wt_path, same_checkout,
};
use super::*;

// ===========================================================================
// Runs & waves
// ===========================================================================

pub(crate) fn run_reserve(ctx: &Ctx, a: &RunReserveArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let host_id = a
        .host
        .as_deref()
        .map(|h| ops::host_get(conn, h).map(|rec| rec.id))
        .transpose()?;
    // A local run computes its base at bind/settle. Workspace runs inherit it at reserve.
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
    let bind_hint = match run.placement {
        Placement::RemoteLoop => hint!(
            "After starting the remote session, bind its external run/session id";
            "run", "bind", &run.id, "--external-run-id", "<remote_id>", "--session-ref", "<session>"
        ),
        Placement::RemoteWorkspace => hint!(
            "After committing in the remote workspace, settle the run so mu3 observes and fetches its head";
            "run", "settle", &run.id, "--status", "done", "--summary", "<summary>"
        ),
        Placement::Local if matches!(run.kind, RunKind::Review | RunKind::Refute) => hint!(
            "After T3 delegate_task (clientRequestId = this run id), bind the read-only run";
            "run", "bind", &run.id, "--external-thread-id", "<thread>"
        ),
        Placement::Local => hint!(
            "After T3 delegate_task (clientRequestId = this run id), bind the run so mu3 observes base/head";
            "run", "bind", &run.id, "--external-thread-id", "<thread>", "--worktree", "<path>"
        ),
    };
    let next = vec![
        bind_hint,
        hint!("Or cancel a reservation that will never start"; "run", "settle", &run.id, "--status", "cancelled"),
    ];
    ok(json!({ "run": run }), next)
}

/// What `mu3` observed about a run's checkout.
#[derive(Debug, Serialize)]
pub(crate) struct Observed {
    source: &'static str,
    head_sha: String,
    branch: Option<String>,
    /// Workspace-recorded base (plugin workspaces only).
    base_sha: Option<String>,
    path: Option<String>,
    dirty: bool,
    untracked_count: usize,
}

pub(crate) fn observe_workspace(conn: &Connection, w: &WorkspaceRecord) -> Result<Observed> {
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
                path: Some(path_string(&git::worktree_root(Path::new(&w.path))?)),
                dirty: o.dirty,
                untracked_count: o.untracked_count,
            })
        }
    }
}

/// Base to record for an observed checkout that has none yet. For a local git checkout this
/// is `merge-base(target_ref, HEAD)` (if HEAD is already an ancestor of `target_ref`, bind
/// before merging or pass `--base-sha` explicitly); plugin workspaces report their recorded base.
pub(crate) fn observed_base(ws: &Workstream, o: &Observed) -> Option<String> {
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
pub(crate) fn observe_run(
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
                path: Some(path_string(&git::worktree_root(&p)?)),
                dirty: o.dirty,
                untracked_count: o.untracked_count,
            }));
        }
    }
    Ok(None)
}

pub(crate) fn run_bind(ctx: &Ctx, a: &RunBindArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let run = ops::run_get(conn, &a.run_id)?;
    let ws = ws_by_row_id(conn, run.workstream_id)?;

    let workspace = match &a.workspace_id {
        Some(id) => {
            let w = ops::workspace_get(conn, id)?;
            ops::require_workspace_active(&w, run.workstream_id)?;
            if let Some(existing) = run.workspace_id.as_deref().filter(|e| e != id) {
                return Err(ops::run_workspace_conflict(&run.id, existing));
            }
            Some(w)
        }
        None => match &run.workspace_id {
            Some(id) => Some(ops::workspace_get(conn, id)?),
            None => None,
        },
    };

    // Auto-carry `--worktree` on follow-up local `work` runs (or pick up a managed `mu3 wt add`
    // dir) when neither `--worktree` nor `--workspace-id` was supplied.
    let mut worktree_inherited = false;
    let effective_worktree: Option<PathBuf> = if a.worktree.is_some() {
        a.worktree.clone()
    } else if workspace.is_none()
        && run.worktree_path.is_none()
        && run.kind == RunKind::Work
        && run.placement == Placement::Local
    {
        if let Some(uid) = run.unit_id {
            let from_prior =
                ops::unit_latest_worktree(conn, uid, Some(&run.id), run.wave.as_deref())?
                    .map(PathBuf::from)
                    .filter(|p| p.is_dir());
            let from_managed = if from_prior.is_none() {
                unit_by_row_id(conn, &ws, uid)?
                    .and_then(|u| managed_wt_path(ctx, &ws.name, &u.local_id).ok())
                    .filter(|p| p.is_dir())
            } else {
                None
            };
            let picked = from_prior.or(from_managed);
            if picked.is_some() {
                worktree_inherited = true;
            }
            picked
        } else {
            None
        }
    } else {
        None
    };

    // Held until the run is recorded, so `wt rm` / `wt prune` cannot delete the checkout between
    // its observation and the bind that marks it as in use.
    let checkout = match &workspace {
        Some(w) if w.plugin_name.is_some() => None,
        Some(w) => Some(PathBuf::from(&w.path)),
        None => effective_worktree
            .clone()
            .or_else(|| run.worktree_path.as_ref().map(PathBuf::from)),
    };
    let _lock = match checkout.and_then(|p| checkout_root(&p)) {
        Some(root) => Some(lock_checkout(ctx, &root)?),
        None => None,
    };

    // External observation first (outside any transaction).
    let obs = observe_run(
        conn,
        &run,
        effective_worktree.as_deref(),
        workspace.as_ref(),
    )?;
    let raw_worktree = effective_worktree.as_ref().map(|p| path_string(p));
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
    ok(
        json!({ "run": run, "observed": obs, "worktree_inherited": worktree_inherited }),
        next,
    )
}

/// `link.fetch` answered, but broke its contract: it moved the target ref, or did not leave the
/// head at `refs/mu3/<run_id>`. Unlike an unreachable host, this must never be worked around.
fn is_fetch_rejection(e: &Mu3Error) -> bool {
    matches!(e.code(), "TARGET_REF_MOVED" | "FETCH_VERIFY_FAILED")
}

/// Waits for the lock on fetching `run`; hold the returned file to keep it. `link.fetch` writes
/// `refs/mu3/<run_id>` before mu3 can check what else it moved, so whoever relies on that ref must
/// wait until the fetch is verified and a rejection is recorded.
fn lock_fetch(ctx: &Ctx, run: &Run) -> Result<File> {
    let file = lock_file(ctx, "run-locks", run.id.as_bytes())?;
    file.lock()?;
    Ok(file)
}

/// Ensure `head` exists in the workstream repo, collecting it through `link.fetch`
/// when the run's host/workspace is plugin-backed.
///
/// A rejected fetch can still leave the commit in the object store, or even on the target, so a
/// commit that is there but was not collected is fetched (and verified) again. That fetch is allowed
/// to fail for any other reason, because the commit may have arrived some other way.
///
/// The caller must hold [`lock_fetch`].
pub(crate) fn ensure_head_local(
    conn: &Connection,
    run: &Run,
    ws: &Workstream,
    head: &str,
) -> Result<()> {
    let repo = ws_repo(ws)?;
    require_target_restored(conn, run, ws, &repo)?;
    let present = git::commit_exists(&repo, head)?;
    if present && git::resolve_ref(&repo, &fetch_ref(run))?.as_deref() == Some(head) {
        return Ok(());
    }
    match fetch_head(conn, run, ws, head) {
        Err(e) if !present || is_fetch_rejection(&e) => Err(e),
        _ => Ok(()),
    }
}

/// Is `head` reachable from `tip`? `false` when either is missing.
fn contains(repo: &Path, tip: Option<&str>, head: &str) -> bool {
    tip.is_some_and(|t| git::is_ancestor(repo, head, t).unwrap_or(false))
}

/// Refuses while the target still contains the head that a rejected `link.fetch` put there: the
/// next fetch would not move the target any more, and the head would pass for landed. Once the
/// target was restored, the rejection is settled for good, so a real merge is never mistaken for it.
fn require_target_restored(
    conn: &Connection,
    run: &Run,
    ws: &Workstream,
    repo: &Path,
) -> Result<()> {
    let Some(rejected) = ops::fetch_rejection(conn, run)? else {
        return Ok(());
    };
    let now = git::resolve_ref(repo, &ws.target_ref)?;
    if !contains(repo, now.as_deref(), &rejected.head) {
        return ops::fetch_rejection_clear(conn, run);
    }
    Err(guard(
        "TARGET_REF_MOVED",
        format!(
            "{} still contains {}, put there by a rejected link.fetch; restore it to {} first, or cancel this run and reserve another",
            ws.target_ref,
            rejected.head,
            rejected.before.as_deref().unwrap_or("<missing>"),
        ),
        json!({
            "target_ref": ws.target_ref,
            "before": rejected.before,
            "after": now,
            "rejected_head": rejected.head,
        }),
    ))
}

/// The only ref `link.fetch` may write for `run`.
fn fetch_ref(run: &Run) -> String {
    format!("refs/mu3/{}", run.id)
}

/// The caller must hold [`lock_fetch`].
pub(crate) fn fetch_head(
    conn: &Connection,
    run: &Run,
    ws: &Workstream,
    head: &str,
) -> Result<Value> {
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
    let target = fetch_ref(run);
    // The fetch may only write `refs/mu3/*`; a plugin that moves the target ref is refused.
    require_target_restored(conn, run, ws, &repo)?;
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
    );
    // Even a failed call may have moved the target.
    let target_after = git::resolve_ref(&repo, &ws.target_ref)?;
    if target_before != target_after {
        // Best-effort drop the collection ref so even if recording the rejection fails,
        // a waiting `run settle` cannot trust `refs/mu3/<run_id>` as verified proof.
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["update-ref", "-d", &target])
            .output();
        // Remember a move that made `head` look landed. Any other move cannot vouch for it, and may
        // be someone else's concurrent update of the target.
        let recorded = if contains(&repo, target_after.as_deref(), head)
            && !contains(&repo, target_before.as_deref(), head)
        {
            ops::fetch_rejection_record(conn, run, head, target_before.as_deref())
        } else {
            Ok(())
        };
        return Err(guard(
            "TARGET_REF_MOVED",
            format!(
                "link.fetch moved {} ({target_before:?} -> {target_after:?}); refusing",
                ws.target_ref
            ),
            json!({ "target_ref": ws.target_ref, "before": target_before, "after": target_after, "record_error": recorded.err().map(|e| e.to_string()) }),
        ));
    }
    let rep = rep?;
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

pub(crate) fn run_reobserve(ctx: &Ctx, a: &RunReobserveArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let run = ops::run_get(conn, &a.run_id)?;
    if run.kind != RunKind::Work {
        return Err(guard(
            "REOBSERVE_NOT_WORK",
            format!(
                "only work runs can be reobserved (run {} is {})",
                run.id, run.kind
            ),
            json!({ "run": run.id, "kind": run.kind }),
        ));
    }
    if run.status != RunStatus::Done {
        return Err(guard(
            "RUN_NOT_DONE",
            format!(
                "only settled done work runs can be reobserved (run {} is {})",
                run.id, run.status
            ),
            json!({ "run": run.id, "status": run.status }),
        ));
    }
    if let (Some(passed), Some(bound)) = (&a.worktree, &run.worktree_path) {
        let passed_abs = abs_path(passed)?;
        let bound_abs = abs_path(Path::new(bound))?;
        if !same_checkout(&passed_abs, &bound_abs) {
            let p_canon = std::fs::canonicalize(&passed_abs).unwrap_or(passed_abs);
            let b_canon = std::fs::canonicalize(&bound_abs).unwrap_or(bound_abs);
            return Err(guard(
                "WORKTREE_MISMATCH",
                format!(
                    "--worktree {} does not match run {}'s bound worktree {}",
                    p_canon.display(),
                    run.id,
                    b_canon.display()
                ),
                json!({
                    "run": run.id,
                    "bound_worktree": b_canon.display().to_string(),
                    "passed_worktree": p_canon.display().to_string(),
                }),
            ));
        }
    }
    let ws = ws_by_row_id(conn, run.workstream_id)?;
    let workspace = match &run.workspace_id {
        Some(id) => Some(ops::workspace_get(conn, id)?),
        None => None,
    };
    let wt_override = match &a.worktree {
        Some(p) => Some(abs_path(p)?),
        None => None,
    };
    // Wait for any in-flight `run fetch` of this run to be verified, as `run settle` does.
    let _fetch_lock: Option<File> = if run.host_id.is_some() || run.workspace_id.is_some() {
        Some(lock_fetch(ctx, &run)?)
    } else {
        None
    };
    let obs =
        observe_run(conn, &run, wt_override.as_deref(), workspace.as_ref())?.ok_or_else(|| {
            guard(
                "NO_WORKTREE",
                format!("run {} has no worktree or workspace to reobserve", run.id),
                json!({ "run": run.id }),
            )
        })?;
    if run.disposition == Some(Disposition::Kept) && obs.dirty {
        return Err(guard(
            "WORKTREE_DIRTY",
            format!(
                "kept work run {} cannot be reobserved with a dirty worktree",
                run.id
            ),
            json!({
                "run": run.id,
                "dirty": obs.dirty,
                "untracked_count": obs.untracked_count,
            }),
        ));
    }
    let (diff_repo, diff_err) = if obs.source == "git" {
        (obs.path.as_deref().or(ws.repo.as_deref()), None)
    } else {
        match ensure_head_local(conn, &run, &ws, &obs.head_sha) {
            Ok(()) => (ws.repo.as_deref(), None),
            Err(e) if is_fetch_rejection(&e) => return Err(e),
            Err(e) => (None, Some(e.to_string())),
        }
    };
    let has_diff = match (run.base_sha.as_deref(), diff_repo) {
        (Some(base), Some(repo)) => Some(git::has_non_empty_diff(
            Path::new(repo),
            base,
            &obs.head_sha,
        )?),
        _ => None,
    };
    let (updated, prev) = ops::run_reobserve(
        conn,
        &run.id,
        &obs.head_sha,
        obs.branch.as_deref(),
        has_diff,
    )
    .map_err(|e| with_diff_cause(e, diff_err.as_deref()))?;
    let changed = prev.as_deref() != Some(obs.head_sha.as_str());
    let mut next = vec![];
    if let Some(u) = updated
        .unit_id
        .and_then(|id| unit_by_row_id(conn, &ws, id).ok().flatten())
    {
        next.push(hint!(
            "Reserve a re-review run against the updated head_sha";
            "run", "reserve", "--ws", &ws.name, "--unit", &u.local_id, "--kind", "review", "--subject-sha", &obs.head_sha
        ));
    }
    ok(
        json!({
            "run": updated,
            "observed": obs,
            "previous_head_sha": prev,
            "changed": changed,
            "has_non_empty_diff": has_diff,
            "diff_error": diff_err,
        }),
        next,
    )
}

pub(crate) fn run_fetch(ctx: &Ctx, a: &RunIdArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let _lock = lock_fetch(ctx, &ops::run_get(conn, &a.run_id)?)?;
    // Read under the lock: a settle that just finished may have changed the head.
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

pub(crate) fn run_settle(ctx: &Ctx, a: &RunSettleArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let run = ops::run_get(conn, &a.run_id)?;
    let ws = ws_by_row_id(conn, run.workstream_id)?;
    let must_observe = a.status == RunStatus::Done && run.kind == RunKind::Work;
    if let (Some(bound), Some(given)) = (&run.worktree_path, &a.worktree) {
        if !same_checkout(given, Path::new(bound)) {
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

    // Serialize settlement with any in-flight `run fetch` for this run (including non-`done` settles).
    let _fetch_lock: Option<File> = if run.host_id.is_some() || run.workspace_id.is_some() {
        Some(lock_fetch(ctx, &run)?)
    } else {
        None
    };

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
                _ => match ensure_head_local(conn, &run, &ws, h) {
                    Ok(()) => ws.repo.clone().map(PathBuf::from),
                    Err(e) if is_fetch_rejection(&e) => return Err(e),
                    Err(e) => {
                        diff_err = Some(e.to_string());
                        None
                    }
                },
            };
            if let Some(repo) = diff_repo {
                match git::has_non_empty_diff(&repo, b, h) {
                    Ok(v) => has_diff = Some(v),
                    Err(e) => diff_err = Some(e.to_string()),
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
    let settled = ops::run_settle(conn, &a.run_id, &settle)
        .map_err(|e| with_diff_cause(e, diff_err.as_deref()))?;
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
        if let Some(u) = run
            .unit_id
            .and_then(|id| unit_by_row_id(conn, &ws, id).ok().flatten())
        {
            if u.deliverable == Deliverable::Code {
                next.push(hint!(
                    "Iterative fix: reserve a follow-up work run on the same unit (or apply a small fix and run `mu3 run reobserve`)";
                    "run", "reserve", "--ws", &ws.name, "--unit", &u.local_id, "--kind", "work"
                ));
            }
        }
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

fn with_diff_cause(mut error: Mu3Error, cause: Option<&str>) -> Mu3Error {
    if let (
        Mu3Error::GuardRefused {
            code: "DIFF_UNVERIFIED",
            details: Value::Object(details),
            ..
        },
        Some(cause),
    ) = (&mut error, cause)
    {
        details.insert("cause".into(), json!(cause));
    }
    error
}

pub(crate) fn judge_clean(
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
pub(crate) fn check_dispose_clean(
    conn: &Connection,
    run: &Run,
    allow_dirty: bool,
) -> Result<Value> {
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

pub(crate) fn run_dispose(ctx: &Ctx, a: &RunDisposeArgs) -> Result<Out> {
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
    // `judge_clean` only passes when the checkout is at `run.head_sha`.
    let verified_head = run.head_sha.as_deref().filter(|_| !clean.is_null());
    let r = ops::run_dispose(
        conn,
        &a.run_id,
        a.disposition,
        &a.reason,
        a.redispose,
        verified_head,
    )?;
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

pub(crate) fn run_list(ctx: &Ctx, a: &RunListArgs) -> Result<Out> {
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
