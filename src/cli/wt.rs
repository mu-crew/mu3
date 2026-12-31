use std::collections::{BTreeMap, HashSet};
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

/// The lock file for `checkout`, which must be canonical. `run bind` holds the lock from observing
/// a checkout until the run is recorded, `wt rm` and `wt prune` from their checks until the checkout
/// is gone, so neither acts on what the other is changing. The kernel drops the lock when the
/// process ends. Lock files are never deleted: that would let two processes lock different files.
fn checkout_lock_file(ctx: &Ctx, checkout: &Path) -> Result<File> {
    let db = std::fs::canonicalize(&ctx.db_path)?;
    let dir = db
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .join("worktree-locks");
    std::fs::create_dir_all(&dir)?;
    let name = sha256_hex(checkout.as_os_str().as_bytes());
    Ok(File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(name))?)
}

/// Waits for the lock on the checkout at `path`; hold the returned file to keep it. `None` when
/// nothing is there. The checkout may be gone by the time the lock is granted.
pub(crate) fn lock_checkout(ctx: &Ctx, path: &Path) -> Result<Option<File>> {
    let Ok(canon) = std::fs::canonicalize(path) else {
        return Ok(None);
    };
    let file = checkout_lock_file(ctx, &canon)?;
    file.lock()?;
    Ok(Some(file))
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
    let wt_path = std::fs::canonicalize(&raw_wt_path).unwrap_or(raw_wt_path);
    if let Ok(main_wt) = git::main_worktree_path(&repo) {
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

/// Canonical path of every checkout an in-flight run of any workstream uses.
fn active_checkouts(conn: &Connection) -> Result<HashSet<PathBuf>> {
    Ok(ops::in_flight_worktrees(conn)?
        .iter()
        .filter_map(|p| abs_path(Path::new(p)).ok())
        .map(|abs| std::fs::canonicalize(&abs).unwrap_or(abs))
        .collect())
}

/// Canonical checkout path -> all units of `ws` referencing it (via runs or managed dir).
fn checkout_owners(ctx: &Ctx, ws: &Workstream) -> Result<BTreeMap<PathBuf, Vec<Unit>>> {
    let units = ops::unit_list(&ctx.conn, &ws.name, None)?;
    let mut owners: BTreeMap<PathBuf, Vec<Unit>> = BTreeMap::new();
    let mut add = |path: PathBuf, u: &Unit| {
        let canon = std::fs::canonicalize(&path).unwrap_or(path);
        let list = owners.entry(canon).or_default();
        if !list.iter().any(|x| x.id == u.id) {
            list.push(u.clone());
        }
    };
    let unit_by_id: std::collections::HashMap<i64, &Unit> =
        units.iter().map(|u| (u.id, u)).collect();
    for r in ops::run_worktrees(&ctx.conn, ws.id)? {
        let unit = r.unit_id.and_then(|id| unit_by_id.get(&id));
        if let (Some(u), Ok(abs)) = (unit, abs_path(Path::new(&r.worktree_path))) {
            add(abs, u);
        }
    }
    for u in &units {
        if let Ok(managed) = managed_wt_path(ctx, &ws.name, &u.local_id) {
            if managed.is_dir() {
                add(managed, u);
            }
        }
    }
    Ok(owners)
}

pub(crate) fn wt_prune(ctx: &Ctx, a: &WtPruneArgs) -> Result<Out> {
    let conn = &ctx.conn;
    let ws = ops::ws_get(conn, &a.ws)?;
    if !a.dry_run {
        ops::require_ws_not_archived(&ws)?;
    }
    let repo = ws_repo(&ws)?;
    let main_wt = git::main_worktree_path(&repo).ok();
    let managed_root_raw = managed_wt_root(ctx, &ws.name)?;
    let managed_root = std::fs::canonicalize(&managed_root_raw).unwrap_or(managed_root_raw);

    let mut removed: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();

    for (canon, first_owners) in checkout_owners(ctx, &ws)? {
        if !canon.exists() {
            continue;
        }
        let primary_unit = first_owners[0].local_id.as_str();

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
        if active_checkouts(conn)?.contains(&canon) {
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
        let Some(owners) = checkout_owners(ctx, &ws)?.remove(&canon) else {
            continue;
        };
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
