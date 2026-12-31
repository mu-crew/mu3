use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::os::unix::ffi::OsStrExt;

use super::*;

// ===========================================================================
// Managed worktrees (`mu3 wt`)
// ===========================================================================

/// Resolve `p` to an absolute path relative to the current working directory so `mu3`'s
/// filesystem checks and `git -C <repo>` always operate on the exact same directory.
pub(crate) fn abs_path(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

/// Reject path separators, `.`/`..`, or absolute prefixes when embedding a workstream name
/// or unit id as a single path segment under `<state>/worktrees/`.
pub(crate) fn validate_wt_segment(label: &str, seg: &str) -> Result<()> {
    let bad = seg.is_empty()
        || seg == "."
        || seg == ".."
        || seg.contains('/')
        || seg.contains('\\')
        || seg.contains('\0')
        || Path::new(seg).is_absolute();
    if bad {
        return Err(guard(
            "UNSAFE_WORKTREE_PATH",
            format!("{label} '{seg}' cannot be used as a managed worktree path segment"),
            json!({ "label": label, "value": seg }),
        ));
    }
    Ok(())
}

pub(crate) fn managed_wt_root(ctx: &Ctx, ws_name: &str) -> Result<PathBuf> {
    validate_wt_segment("workstream", ws_name)?;
    let db_abs = abs_path(&ctx.db_path)?;
    let base = db_abs.parent().unwrap_or_else(|| Path::new("."));
    let wt_base = base.join("worktrees");
    let root = wt_base.join(ws_name);
    if !root.starts_with(&wt_base) {
        return Err(guard(
            "UNSAFE_WORKTREE_PATH",
            format!("workstream '{ws_name}' escapes managed worktree root"),
            json!({ "workstream": ws_name }),
        ));
    }
    Ok(root)
}

pub(crate) fn managed_wt_path(ctx: &Ctx, ws_name: &str, local_id: &str) -> Result<PathBuf> {
    validate_wt_segment("unit", local_id)?;
    let root = managed_wt_root(ctx, ws_name)?;
    let path = root.join(local_id);
    if !path.starts_with(&root) {
        return Err(guard(
            "UNSAFE_WORKTREE_PATH",
            format!("unit '{local_id}' escapes managed worktree root"),
            json!({ "unit": local_id }),
        ));
    }
    Ok(path)
}

/// A worktree at `observed_head` is safely removable for `u` iff:
/// - `u` is `rejected` or `wontfix`, OR
/// - `u.deliverable == Deliverable::None` and `u.status == Done`, OR
/// - `observed_head` is already an ancestor of `ws.target_ref`, OR
/// - the landing ladder, run now on `observed_head` with the attestation recorded for `u`'s
///   current run, is solid: the same patch is on the target as another commit. The recorded row
///   only says where to look. Its rung may come from an older version, and the target may have
///   been rewound since.
pub(crate) fn unit_is_safely_removable(
    conn: &Connection,
    repo: &Path,
    ws: &Workstream,
    u: &Unit,
    observed_head: &str,
) -> Result<bool> {
    if matches!(u.status, UnitStatus::Rejected | UnitStatus::Wontfix) {
        return Ok(true);
    }
    if u.deliverable == Deliverable::None && u.status == UnitStatus::Done {
        return Ok(true);
    }
    if git::is_ancestor(repo, observed_head, &ws.target_ref).unwrap_or(false) {
        return Ok(true);
    }
    if let Some(cur_id) = u.current_run_id.as_deref() {
        let run = ops::run_get(conn, cur_id)?;
        if let (Some(base), Some((landed_base, landed))) =
            (&run.base_sha, recorded_attestation(conn, cur_id)?)
        {
            let check = git::evaluate_landing(
                repo,
                &ws.target_ref,
                base,
                observed_head,
                Some((&landed_base, &landed)),
            );
            return Ok(check.is_ok_and(|c| c.rung.is_solid()));
        }
    }
    Ok(false)
}

/// The canonical root of the checkout that contains `path`, which is what checkouts are locked,
/// recorded and compared by. Just the canonical `path` when git finds no checkout there; `None` when
/// nothing is there at all.
pub(crate) fn checkout_root(path: &Path) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(path).ok()?;
    Some(git::worktree_root(&canon).unwrap_or(canon))
}

/// Do both paths lie in the same checkout? Paths that do not exist are compared as given.
pub(crate) fn same_checkout(a: &Path, b: &Path) -> bool {
    let root = |p: &Path| checkout_root(p).unwrap_or_else(|| p.to_path_buf());
    path_string(a) == path_string(b) || root(a) == root(b)
}

/// The advisory lock file for `key` in `<state>/<dir>`. The kernel drops a lock when the process
/// ends. Lock files are never deleted: that would let two processes lock different files.
pub(crate) fn lock_file(ctx: &Ctx, dir: &str, key: &[u8]) -> Result<File> {
    let db = std::fs::canonicalize(&ctx.db_path)?;
    let dir = db.parent().unwrap_or_else(|| Path::new("/")).join(dir);
    std::fs::create_dir_all(&dir)?;
    Ok(File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(sha256_hex(key)))?)
}

/// The lock file for the checkout at `root` (see [`checkout_root`]). `run bind` holds the lock from
/// observing a checkout until the run is recorded, `wt rm` and `wt prune` from their checks until the
/// checkout is gone, so neither acts on what the other is changing.
fn checkout_lock_file(ctx: &Ctx, root: &Path) -> Result<File> {
    lock_file(ctx, "worktree-locks", root.as_os_str().as_bytes())
}

/// Waits for the lock on the checkout at `root`; hold the returned file to keep it. The checkout may
/// be gone by the time the lock is granted.
pub(crate) fn lock_checkout(ctx: &Ctx, root: &Path) -> Result<File> {
    let file = checkout_lock_file(ctx, root)?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn wt_add(ctx: &Ctx, a: &WtAddArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let ws = ops::ws_get(conn, &a.ws)?;
    ops::require_ws_not_archived(&ws)?;
    let unit = ops::unit_get(conn, &a.ws, &a.local_id)?;
    let repo = ws_repo(&ws)?;
    let wt_path = match &a.dir {
        Some(p) => abs_path(p)?,
        None => managed_wt_path(ctx, &ws.name, &unit.local_id)?,
    };
    let from_ref = a.from.as_deref().unwrap_or(&ws.base_ref);
    let obs = git::worktree_add(&repo, &wt_path, from_ref)?;
    let canonical = std::fs::canonicalize(&wt_path).unwrap_or(wt_path);
    let path_str = path_string(&canonical);
    let body = format!("worktree created for '{}' at {path_str}", unit.local_id);
    let mut ev = NewEvent::new(EventKind::Log, &body);
    ev.unit_local_id = Some(&unit.local_id);
    ev.actor = "mu3";
    ev.meta = json!({ "op": "wt_add", "path": path_str, "from_ref": from_ref });
    ops::event_add(conn, &ws.name, &ev)?;
    let hint_msg = if a.dir.is_some() {
        format!("Reserve a work run, then pass `--worktree {path_str}` to `mu3 run bind`")
    } else {
        "Reserve a work run (`run bind` will pick up this managed worktree automatically)".into()
    };
    ok(
        json!({
            "unit": unit.local_id,
            "worktree_path": path_str,
            "from_ref": from_ref,
            "head_sha": obs.head_sha,
            "observed": obs,
        }),
        vec![hint!(
            hint_msg;
            "run", "reserve", "--ws", &ws.name, "--unit", &unit.local_id, "--kind", "work"
        )],
    )
}

pub(crate) fn wt_rm(ctx: &Ctx, a: &WtRmArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let ws = ops::ws_get(conn, &a.ws)?;
    ops::require_ws_not_archived(&ws)?;
    let unit = ops::unit_get(conn, &a.ws, &a.local_id)?;
    let repo = ws_repo(&ws)?;
    if a.force && a.reason.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return Err(guard(
            "REASON_REQUIRED",
            "`wt rm --force` requires a non-empty `--reason`",
            json!({ "unit": unit.local_id }),
        ));
    }
    let raw_wt_path = if let Some(p) = &a.path {
        abs_path(p)?
    } else if let Some(p) = ops::unit_latest_worktree(conn, unit.id, None, None)? {
        abs_path(Path::new(&p))?
    } else {
        managed_wt_path(ctx, &ws.name, &unit.local_id)?
    };
    if !raw_wt_path.exists() {
        return Err(Mu3Error::NotFound(format!(
            "worktree {} does not exist",
            raw_wt_path.display()
        )));
    }
    let wt_path = checkout_root(&raw_wt_path).unwrap_or(raw_wt_path);
    if let Ok(main_wt) = git::worktree_root(&repo) {
        if wt_path == main_wt {
            return Err(guard(
                "MAIN_WORKTREE",
                format!(
                    "refusing to remove the repository's main working tree {}",
                    wt_path.display()
                ),
                json!({ "unit": unit.local_id, "path": path_string(&wt_path) }),
            ));
        }
    }
    let _lock = lock_checkout(ctx, &wt_path)?;
    let unit = ops::unit_get(conn, &a.ws, &a.local_id)?;
    if !a.force {
        let spellings = recorded_spellings(&wt_path, &moved_worktrees(conn)?);
        let runs = in_flight_runs(conn, &spellings)?;
        if !runs.is_empty() {
            return Err(guard(
                "RUNS_IN_FLIGHT",
                format!(
                    "worktree {} is used by {} in-flight run(s) (settle them, or pass --force --reason to remove anyway)",
                    wt_path.display(),
                    runs.len()
                ),
                json!({
                    "unit": unit.local_id,
                    "path": path_string(&wt_path),
                    "runs": runs,
                }),
            ));
        }
        let obs = git::observe_worktree(&wt_path)?;
        if obs.dirty {
            return Err(guard(
                "WORKTREE_DIRTY",
                format!(
                    "worktree {} has uncommitted or untracked changes (pass --force --reason to remove anyway)",
                    wt_path.display()
                ),
                json!({
                    "unit": unit.local_id,
                    "path": path_string(&wt_path),
                    "dirty_paths": obs.dirty_paths,
                }),
            ));
        }
        if !unit_is_safely_removable(conn, &repo, &ws, &unit, &obs.head_sha)? {
            return Err(guard(
                "WORKTREE_UNLANDED",
                format!(
                    "unit '{}' worktree HEAD {} is not landed or closed (pass --force --reason to remove anyway)",
                    unit.local_id, obs.head_sha
                ),
                json!({
                    "unit": unit.local_id,
                    "status": unit.status,
                    "head_sha": obs.head_sha,
                    "path": path_string(&wt_path),
                }),
            ));
        }
    }
    git::worktree_remove(&repo, &wt_path, a.force)?;
    let path_str = path_string(&wt_path);
    let body = format!("worktree removed for '{}' at {path_str}", unit.local_id);
    let mut ev = NewEvent::new(EventKind::Log, &body);
    ev.unit_local_id = Some(&unit.local_id);
    ev.actor = "mu3";
    ev.meta = json!({
        "op": "wt_rm",
        "path": path_str,
        "forced": a.force,
        "reason": a.reason,
    });
    ops::event_add(conn, &ws.name, &ev)?;
    ok(
        json!({
            "unit": unit.local_id,
            "worktree_path": path_str,
            "removed": true,
            "forced": a.force,
            "reason": a.reason,
        }),
        vec![],
    )
}

/// Recorded worktree paths that now resolve to another path, e.g. because a parent directory was
/// moved and symlinked, grouped by canonical path so lookups per checkout root are O(log N + k).
fn moved_worktrees(conn: &Connection) -> Result<BTreeMap<PathBuf, Vec<String>>> {
    let mut moved: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    for p in ops::recorded_worktrees(conn)? {
        let Some(abs) = abs_path(Path::new(&p)).ok() else {
            continue;
        };
        let Some(canon) = std::fs::canonicalize(abs).ok() else {
            continue;
        };
        if canon != Path::new(&p) {
            moved.entry(canon).or_default().push(p);
        }
    }
    Ok(moved)
}

/// Every spelling under which runs may have recorded the checkout at `root` or a directory in it.
fn recorded_spellings(root: &Path, moved: &BTreeMap<PathBuf, Vec<String>>) -> Vec<String> {
    let mut spellings = vec![path_string(root)];
    for (canon, recorded) in moved.range(root.to_path_buf()..) {
        if !canon.starts_with(root) {
            break;
        }
        spellings.extend(recorded.iter().cloned());
    }
    spellings
}

/// The in-flight runs, of any workstream, that use one of `spellings`.
fn in_flight_runs(conn: &Connection, spellings: &[String]) -> Result<Vec<String>> {
    let mut runs = Vec::new();
    let mut seen = HashSet::new();
    for path in spellings {
        for run in ops::in_flight_runs_within(conn, path)? {
            // Spellings can overlap, e.g. a moved checkout and a directory in it.
            if seen.insert(run.clone()) {
                runs.push(run);
            }
        }
    }
    Ok(runs)
}

/// How the units of a workstream refer to one checkout.
struct CheckoutUse {
    /// The unit that `wt prune` reports the checkout under.
    primary_unit: String,
    /// Units whose managed directory this is, with or without a run.
    managed_by: Vec<String>,
}

/// The existing checkouts that units of `ws` refer to (via runs or managed dir), by root.
fn unit_checkouts(ctx: &Ctx, ws: &Workstream) -> Result<BTreeMap<PathBuf, CheckoutUse>> {
    let units = ops::unit_list(&ctx.conn, &ws.name, None)?;
    let local_ids: HashMap<i64, &str> = units.iter().map(|u| (u.id, u.local_id.as_str())).collect();
    let mut checkouts: BTreeMap<PathBuf, CheckoutUse> = BTreeMap::new();
    let new_use = |unit: &str| CheckoutUse {
        primary_unit: unit.to_string(),
        managed_by: vec![],
    };
    let mut seen = HashSet::new();
    for r in ops::run_worktrees(&ctx.conn, ws.id)? {
        let Some(unit) = r.unit_id.and_then(|id| local_ids.get(&id)) else {
            continue;
        };
        let Ok(path) = abs_path(Path::new(&r.worktree_path)) else {
            continue;
        };
        // Resolving a path runs git, so do it once per path.
        if !seen.insert(r.worktree_path) {
            continue;
        }
        if let Some(root) = checkout_root(&path) {
            checkouts.entry(root).or_insert_with(|| new_use(unit));
        }
    }
    for u in &units {
        let Ok(managed) = managed_wt_path(ctx, &ws.name, &u.local_id) else {
            continue;
        };
        if let Some(root) = checkout_root(&managed).filter(|_| managed.is_dir()) {
            let entry = checkouts
                .entry(root)
                .or_insert_with(|| new_use(&u.local_id));
            entry.managed_by.push(u.local_id.clone());
        }
    }
    Ok(checkouts)
}

pub(crate) fn wt_prune(ctx: &Ctx, a: &WtPruneArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let ws = ops::ws_get(conn, &a.ws)?;
    if !a.dry_run {
        ops::require_ws_not_archived(&ws)?;
    }
    let repo = ws_repo(&ws)?;
    let main_wt = git::worktree_root(&repo).ok();
    let managed_root_raw = managed_wt_root(ctx, &ws.name)?;
    let managed_root = std::fs::canonicalize(&managed_root_raw).unwrap_or(managed_root_raw);

    let mut removed: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();

    let moved = moved_worktrees(conn)?;
    for (canon, used) in unit_checkouts(ctx, &ws)? {
        let primary_unit = used.primary_unit.as_str();

        if main_wt.as_ref().is_some_and(|m| m == &canon) {
            skipped.push(json!({
                "unit": primary_unit,
                "path": path_string(&canon),
                "reason": "main_worktree",
            }));
            continue;
        }
        if !canon.starts_with(&managed_root) {
            skipped.push(json!({
                "unit": primary_unit,
                "path": path_string(&canon),
                "reason": "unmanaged_path",
            }));
            continue;
        }
        // Runs and units may have changed while earlier checkouts were handled. From here on they
        // are read under the lock, which keeps `run bind` away until this checkout is dealt with.
        let _lock = if a.dry_run {
            None
        } else {
            let file = checkout_lock_file(ctx, &canon)?;
            match file.try_lock() {
                Ok(()) => Some(file),
                Err(TryLockError::WouldBlock) => {
                    skipped.push(json!({
                        "unit": primary_unit,
                        "path": path_string(&canon),
                        "reason": "locked",
                    }));
                    continue;
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        };
        if !canon.exists() {
            continue;
        }
        let spellings = recorded_spellings(&canon, &moved);
        if !in_flight_runs(conn, &spellings)?.is_empty() {
            skipped.push(json!({
                "unit": primary_unit,
                "path": path_string(&canon),
                "reason": "in_flight_run",
            }));
            continue;
        }
        let obs = match git::observe_worktree(&canon) {
            Ok(o) => o,
            Err(e) => {
                skipped.push(json!({
                    "unit": primary_unit,
                    "path": path_string(&canon),
                    "reason": format!("unobservable: {e}"),
                }));
                continue;
            }
        };
        if obs.dirty {
            skipped.push(json!({
                "unit": primary_unit,
                "path": path_string(&canon),
                "reason": "dirty",
                "dirty_paths": obs.dirty_paths,
            }));
            continue;
        }
        let mut owners: Vec<Unit> = Vec::new();
        for path in &spellings {
            owners.extend(ops::units_within(conn, ws.id, path)?);
        }
        for local_id in &used.managed_by {
            owners.push(ops::unit_get(conn, &ws.name, local_id)?);
        }
        if owners.is_empty() {
            continue;
        }
        let mut blocking_owner: Option<&str> = None;
        for u in &owners {
            if !unit_is_safely_removable(conn, &repo, &ws, u, &obs.head_sha)? {
                blocking_owner = Some(u.local_id.as_str());
                break;
            }
        }
        if let Some(blocker) = blocking_owner {
            skipped.push(json!({
                "unit": blocker,
                "path": path_string(&canon),
                "reason": "unlanded",
            }));
            continue;
        }
        if !a.dry_run {
            if let Err(e) = git::worktree_remove(&repo, &canon, false) {
                skipped.push(json!({
                    "unit": primary_unit,
                    "path": path_string(&canon),
                    "reason": format!("remove_failed: {e}"),
                }));
                continue;
            }
            let path_str = path_string(&canon);
            let body = format!("worktree pruned for '{primary_unit}' at {path_str}");
            let mut ev = NewEvent::new(EventKind::Log, &body);
            ev.unit_local_id = Some(primary_unit);
            ev.actor = "mu3";
            ev.meta = json!({ "op": "wt_prune", "path": path_str });
            ops::event_add(conn, &ws.name, &ev)?;
        }
        removed.push(json!({
            "unit": primary_unit,
            "path": path_string(&canon),
        }));
    }
    if !a.dry_run {
        let _ = git::worktree_prune(&repo);
    }
    ok(
        json!({
            "workstream": ws.name,
            "dry_run": a.dry_run,
            "removed": removed,
            "skipped": skipped,
        }),
        vec![],
    )
}
