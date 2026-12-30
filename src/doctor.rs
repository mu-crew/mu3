//! `mu3 doctor`: health report over the toolchain, the database, registered plugins,
//! in-flight effects/runs, pending human decisions, installed skills, per-harness assets, and `mu` conflicts.
//!
//! The report never fails because of a *finding* — findings are listed under `issues` (or
//! non-blocking `warnings`) with repair hints — so agents can always parse `data.issues`.
//! Only an inability to run a check at all (e.g. the database cannot be queried) is an `Err`.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::assets::{self, FileState};
use crate::envelope::NextHint;
use crate::error::{Mu3Error, Result};
use crate::git;
use crate::model::now_utc;
use crate::ops::STUCK_RESERVED_SECS;
use crate::plugin;

/// At most this many repair hints per finding category (counts are always complete).
const MAX_HINTS: usize = 10;

#[derive(Debug, Default)]
pub struct Report {
    pub checks: Vec<Value>,
    pub issues: Vec<Value>,
    pub warnings: Vec<Value>,
    pub next: Vec<NextHint>,
}

impl Report {
    pub fn healthy(&self) -> bool {
        self.issues.is_empty()
    }

    fn check(&mut self, name: &str, ok: bool, detail: Value) {
        self.checks
            .push(json!({ "name": name, "ok": ok, "detail": detail }));
    }

    fn issue(&mut self, check: &str, code: &str, message: impl Into<String>, details: Value) {
        self.issues.push(json!({
            "check": check,
            "code": code,
            "message": message.into(),
            "details": details,
        }));
    }

    fn warning(&mut self, check: &str, code: &str, message: impl Into<String>, details: Value) {
        self.warnings.push(json!({
            "check": check,
            "code": code,
            "message": message.into(),
            "details": details,
        }));
    }
}

/// Run every check. `home` is `$HOME` when known (the `skills` check is skipped without it).
pub fn run(conn: &Connection, deep: bool, home: Option<&Path>) -> Result<Report> {
    let mut rep = Report::default();
    check_git(&mut rep);
    check_db(conn, deep, &mut rep)?;
    check_workstream_repos(conn, &mut rep)?;
    check_plugins(conn, &mut rep)?;
    check_effects(conn, &mut rep)?;
    check_runs(conn, &mut rep)?;
    check_human_needed(conn, &mut rep)?;
    check_skills(home, &mut rep)?;
    check_harness_assets(home, &mut rep)?;
    check_mu_conflicts(home, &mut rep);
    Ok(rep)
}

fn check_git(rep: &mut Report) {
    match git::git_version() {
        Ok(v) => rep.check("git", true, json!({ "version": v })),
        Err(e) => {
            rep.check("git", false, json!({ "error": e.to_string() }));
            rep.issue(
                "git",
                "GIT_UNAVAILABLE",
                format!("git is not usable: {e}"),
                json!({}),
            );
        }
    }
}

fn pragma_i64(conn: &Connection, name: &str) -> Result<i64> {
    Ok(conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))?)
}

fn check_db(conn: &Connection, deep: bool, rep: &mut Report) -> Result<()> {
    let user_version = pragma_i64(conn, "user_version")?;
    let foreign_keys = pragma_i64(conn, "foreign_keys")?;
    let mut ok = true;
    if user_version != i64::from(crate::db::SCHEMA_VERSION) {
        ok = false;
        rep.issue(
            "db",
            "DB_SCHEMA_VERSION",
            format!(
                "PRAGMA user_version is {user_version}, expected {}",
                crate::db::SCHEMA_VERSION
            ),
            json!({ "user_version": user_version, "expected": crate::db::SCHEMA_VERSION }),
        );
    }
    if foreign_keys != 1 {
        ok = false;
        rep.issue(
            "db",
            "DB_FOREIGN_KEYS_OFF",
            "PRAGMA foreign_keys is not enabled",
            json!({ "foreign_keys": foreign_keys }),
        );
    }
    let mut detail =
        json!({ "user_version": user_version, "foreign_keys": foreign_keys, "deep": deep });
    if deep {
        let mut stmt = conn.prepare("PRAGMA quick_check")?;
        let rows: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        let quick_ok = rows.len() == 1 && rows[0] == "ok";
        detail["quick_check"] = json!(if quick_ok { json!("ok") } else { json!(rows) });
        if !quick_ok {
            ok = false;
            rep.issue(
                "db",
                "DB_QUICK_CHECK",
                "PRAGMA quick_check reported problems",
                json!({ "rows": rows.iter().take(20).collect::<Vec<_>>(), "count": rows.len() }),
            );
        }

        let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
        let violations = stmt.query_map([], |_| Ok(()))?.count();
        detail["foreign_key_violations"] = json!(violations);
        if violations > 0 {
            ok = false;
            rep.issue(
                "db",
                "DB_FOREIGN_KEY_CHECK",
                format!("PRAGMA foreign_key_check returned {violations} row(s)"),
                json!({ "violations": violations }),
            );
        }
    }
    rep.check("db", ok, detail);
    Ok(())
}

fn check_plugins(conn: &Connection, rep: &mut Report) -> Result<()> {
    let plugins = plugin::list_plugins(conn)?;
    let mut ok = true;
    let mut per_plugin = Vec::new();
    for p in &plugins {
        let state = match plugin::verify_plugin_executable(Path::new(&p.resolved_path)) {
            Ok((_, digest)) if digest == p.digest_sha256 => "ok",
            Ok((_, digest)) => {
                ok = false;
                let mut argv: Vec<String> =
                    ["mu3", "plugin", "add", p.name.as_str(), "--update", "--"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                argv.extend(p.argv.iter().cloned());
                rep.issue(
                    "plugins",
                    "PLUGIN_DIGEST_CHANGED",
                    format!(
                        "plugin '{}' executable {} changed since registration",
                        p.name, p.resolved_path
                    ),
                    json!({
                        "plugin": p.name,
                        "path": p.resolved_path,
                        "expected_sha256": p.digest_sha256,
                        "actual_sha256": digest,
                    }),
                );
                rep.next.push(NextHint::new(
                    argv,
                    "Review the changed binary, then re-pin it explicitly with --update",
                ));
                "digest_changed"
            }
            Err(Mu3Error::GuardRefused { code, message, .. }) => {
                ok = false;
                rep.issue(
                    "plugins",
                    code,
                    message,
                    json!({ "plugin": p.name, "path": p.resolved_path }),
                );
                "unsafe"
            }
            Err(e) => {
                ok = false;
                rep.issue(
                    "plugins",
                    "PLUGIN_UNAVAILABLE",
                    format!(
                        "plugin '{}' executable {} is unavailable: {e}",
                        p.name, p.resolved_path
                    ),
                    json!({ "plugin": p.name, "path": p.resolved_path }),
                );
                rep.next.push(NextHint::new(
                    ["mu3", "plugin", "list"],
                    format!("Plugin '{}' is registered but its executable is gone; restore it or re-register", p.name),
                ));
                "unavailable"
            }
        };
        per_plugin.push(json!({ "name": p.name, "state": state }));
    }
    rep.check(
        "plugins",
        ok,
        json!({ "count": plugins.len(), "plugins": per_plugin }),
    );
    Ok(())
}

fn check_effects(conn: &Connection, rep: &mut Report) -> Result<()> {
    // `unknown` effects, plus any `pending` one already past its deadline (the startup sweep
    // normally converts those, so a non-zero count here means something raced it).
    let mut stmt = conn.prepare(
        "SELECT effect_id, plugin_name, method, status FROM effects
         WHERE status = 'unknown' OR (status = 'pending' AND deadline_at < ?1)
         ORDER BY created_at, effect_id",
    )?;
    let rows: Vec<(String, String, String, String)> = stmt
        .query_map(params![now_utc()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let unknown = rows.iter().filter(|r| r.3 == "unknown").count();
    let expired_pending = rows.len() - unknown;
    if !rows.is_empty() {
        rep.issue(
            "effects",
            "EFFECTS_UNRESOLVED",
            format!("{unknown} unknown and {expired_pending} expired pending effect(s) need reconciling"),
            json!({
                "unknown": unknown,
                "expired_pending": expired_pending,
                "effects": rows.iter().take(MAX_HINTS).map(|r| json!({
                    "effect_id": r.0, "plugin": r.1, "method": r.2, "status": r.3,
                })).collect::<Vec<_>>(),
            }),
        );
        for r in rows.iter().take(MAX_HINTS) {
            rep.next.push(NextHint::new(
                ["mu3", "plugin", "reconcile", r.0.as_str()],
                format!(
                    "Ask plugin '{}' what happened to {} effect {}",
                    r.1, r.2, r.0
                ),
            ));
        }
    }
    rep.check(
        "effects",
        rows.is_empty(),
        json!({ "unknown": unknown, "expired_pending": expired_pending }),
    );
    Ok(())
}

fn check_runs(conn: &Connection, rep: &mut Report) -> Result<()> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::seconds(STUCK_RESERVED_SECS))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let mut stmt = conn.prepare(
        "SELECT id, status FROM runs
         WHERE status = 'unknown' OR (status = 'reserved' AND created_at < ?1)
         ORDER BY created_at, rowid",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let unknown = rows.iter().filter(|r| r.1 == "unknown").count();
    let stuck = rows.len() - unknown;
    if !rows.is_empty() {
        rep.issue(
            "runs",
            "RUNS_UNRESOLVED",
            format!("{unknown} unknown and {stuck} stuck reserved (> {STUCK_RESERVED_SECS}s) run(s)"),
            json!({
                "unknown": unknown,
                "stuck_reserved": stuck,
                "runs": rows.iter().take(MAX_HINTS).map(|r| json!({ "run_id": r.0, "status": r.1 })).collect::<Vec<_>>(),
            }),
        );
        for (id, status) in rows.iter().take(MAX_HINTS) {
            let why = if status == "unknown" {
                "Run outcome is unknown; inspect the T3 thread and settle it explicitly"
            } else {
                "Run was reserved but never bound; bind it or cancel it"
            };
            rep.next.push(NextHint::new(
                ["mu3", "run", "settle", id.as_str(), "--status", "cancelled"],
                why,
            ));
        }
    }
    rep.check(
        "runs",
        rows.is_empty(),
        json!({ "unknown": unknown, "stuck_reserved": stuck, "stuck_after_secs": STUCK_RESERVED_SECS }),
    );
    Ok(())
}

/// Pending human decisions are work to do, not damage: counted and pointed at `mu3 next`,
/// but they do not make the installation unhealthy.
fn check_human_needed(conn: &Connection, rep: &mut Report) -> Result<()> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events e JOIN workstreams w ON w.id = e.workstream_id
         WHERE w.status = 'open' AND e.kind = 'human_needed'
           AND NOT EXISTS (SELECT 1 FROM events r WHERE r.kind = 'human_resolved' AND r.ref_seq = e.seq)",
        [],
        |r| r.get(0),
    )?;
    if count > 0 {
        rep.next.push(NextHint::new(
            ["mu3", "next"],
            format!("{count} human_needed event(s) await a decision"),
        ));
    }
    rep.check("human_needed", true, json!({ "unresolved": count }));
    Ok(())
}

fn check_skills(home: Option<&Path>, rep: &mut Report) -> Result<()> {
    let Some(home) = home else {
        rep.check("skills", true, json!({ "skipped": "$HOME is not set" }));
        return Ok(());
    };
    let mut missing = Vec::new();
    let mut outdated = Vec::new();
    let files = assets::shared_skill_files(home);
    for f in &files {
        match assets::classify(&f.path, &f.content)? {
            FileState::Current => {}
            FileState::Missing => missing.push(f.path.display().to_string()),
            FileState::Outdated => outdated.push(f.path.display().to_string()),
        }
    }
    let dir = home.join(assets::SHARED_SKILL_DIR);
    let ok = missing.is_empty() && outdated.is_empty();
    if !ok {
        let (code, msg) = if missing.len() == files.len() {
            (
                "SKILLS_MISSING",
                format!("mu3 skill is not installed at {}", dir.display()),
            )
        } else if !missing.is_empty() {
            (
                "SKILLS_INCOMPLETE",
                format!(
                    "{} skill file(s) missing under {}",
                    missing.len(),
                    dir.display()
                ),
            )
        } else {
            (
                "SKILLS_OUTDATED",
                format!(
                    "{} skill file(s) under {} differ from this binary",
                    outdated.len(),
                    dir.display()
                ),
            )
        };
        rep.issue(
            "skills",
            code,
            msg,
            json!({ "dir": dir.display().to_string(), "missing": missing, "outdated": outdated }),
        );
        rep.next.push(NextHint::new(
            ["mu3", "init"],
            "Install the skill and prompts embedded in this binary",
        ));
    }
    rep.check(
        "skills",
        ok,
        json!({ "dir": dir.display().to_string(), "files": files.len(), "missing": missing.len(), "outdated": outdated.len() }),
    );
    Ok(())
}

/// Per-harness copies from `mu3 init` for every detected harness config dir.
fn check_harness_assets(home: Option<&Path>, rep: &mut Report) -> Result<()> {
    let Some(home) = home else {
        rep.check(
            "harness_assets",
            true,
            json!({ "skipped": "$HOME is not set" }),
        );
        return Ok(());
    };
    let detected = assets::detect_harnesses(home);
    let mut harnesses: Vec<Value> = Vec::new();
    let mut missing_total = 0usize;
    let mut outdated_total = 0usize;
    let mut retired_total = 0usize;
    for h in &detected {
        let files = assets::harness_install_files(home, h);
        let mut missing = Vec::new();
        let mut outdated = Vec::new();
        for f in &files {
            match assets::classify(&f.path, &f.content)? {
                FileState::Current => {}
                FileState::Missing => missing.push(f.path.display().to_string()),
                FileState::Outdated => outdated.push(f.path.display().to_string()),
            }
        }
        let retired: Vec<String> = assets::harness_retired_paths(home, h)
            .into_iter()
            .filter(|p| p.symlink_metadata().is_ok())
            .map(|p| p.display().to_string())
            .collect();
        missing_total += missing.len();
        outdated_total += outdated.len();
        retired_total += retired.len();
        harnesses.push(json!({
            "harness": h,
            "files": files.len(),
            "missing": missing.len(),
            "outdated": outdated.len(),
            "retired": retired.len(),
            "missing_paths": missing,
            "outdated_paths": outdated,
            "retired_paths": retired,
        }));
    }
    let ok = missing_total == 0 && outdated_total == 0 && retired_total == 0;
    if !ok {
        let (code, msg) = if missing_total > 0 && outdated_total == 0 && retired_total == 0 {
            (
                "HARNESS_ASSETS_INCOMPLETE",
                format!(
                    "{missing_total} harness file(s) missing for detected harness(es): {}",
                    detected.join(", ")
                ),
            )
        } else if outdated_total > 0 && missing_total == 0 && retired_total == 0 {
            (
                "HARNESS_ASSETS_OUTDATED",
                format!(
                    "{outdated_total} harness file(s) differ from this binary ({})",
                    detected.join(", ")
                ),
            )
        } else if retired_total > 0 && missing_total == 0 && outdated_total == 0 {
            (
                "HARNESS_ASSETS_RETIRED",
                format!(
                    "{retired_total} retired prompt(s) still installed for detected harness(es): {}",
                    detected.join(", ")
                ),
            )
        } else {
            (
                "HARNESS_ASSETS_STALE",
                format!(
                    "{missing_total} missing, {outdated_total} outdated, and {retired_total} retired harness file(s) ({})",
                    detected.join(", ")
                ),
            )
        };
        rep.issue(
            "harness_assets",
            code,
            msg,
            json!({ "detected": detected, "harnesses": harnesses }),
        );
        rep.next.push(NextHint::new(
            ["mu3", "init"],
            "Install, refresh, or prune harness skill copies and slash prompts",
        ));
    }
    rep.check(
        "harness_assets",
        ok,
        json!({
            "detected": detected,
            "harnesses": harnesses,
            "missing": missing_total,
            "outdated": outdated_total,
            "retired": retired_total,
        }),
    );
    Ok(())
}

/// True when `text` references the `@mu-crew/mu` package specifically (and not siblings
/// like `@mu-crew/museum`, `@mu-crew/muzzle`, `@mu-crew/murmur`, or `@mu-crew/mule`).
fn contains_mu_pkg(text: &str) -> bool {
    const NEEDLE: &str = "@mu-crew/mu";
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(rel) = text[start..].find(NEEDLE) {
        let end = start + rel + NEEDLE.len();
        let next = bytes.get(end).copied();
        if !matches!(
            next,
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_')
        ) {
            return true;
        }
        start = end;
    }
    false
}

/// Non-destructive check for terminal `mu` Stop hooks or Pi extension that can conflict
/// with `mu3` inside T3 Code (injecting `mu_delegate` or bouncing turns on `mu next`).
/// Leaves `muzzle`, `museum`, and `murmur` untouched.
fn check_mu_conflicts(home: Option<&Path>, rep: &mut Report) {
    let Some(home) = home else {
        rep.check(
            "mu_conflicts",
            true,
            json!({ "skipped": "$HOME is not set" }),
        );
        return;
    };
    let mut found: Vec<Value> = Vec::new();
    let hook_files = [
        ("claude", ".claude/settings.json"),
        ("codex", ".codex/hooks.json"),
        ("grok", ".grok/settings.json"),
    ];
    for (harness, rel) in hook_files {
        let p = home.join(rel);
        if let Ok(text) = std::fs::read_to_string(&p) {
            if text.contains("mu hook") {
                found.push(json!({ "harness": harness, "path": p.display().to_string(), "kind": "mu hook" }));
            }
        }
    }
    let pi_settings = home.join(".pi/agent/settings.json");
    if let Ok(text) = std::fs::read_to_string(&pi_settings) {
        if contains_mu_pkg(&text) {
            found.push(json!({ "harness": "pi", "path": pi_settings.display().to_string(), "kind": "@mu-crew/mu" }));
        }
    }
    let pi_ext = home.join(".pi/agent/npm/node_modules/@mu-crew/mu");
    if pi_ext.exists() && !found.iter().any(|v| v["harness"] == "pi") {
        found.push(json!({ "harness": "pi", "path": pi_ext.display().to_string(), "kind": "mu-pi extension" }));
    }
    if !found.is_empty() {
        rep.warning(
            "mu_conflicts",
            "MU_HOOKS_OR_EXTENSION_DETECTED",
            "Detected terminal `mu` Stop hook or Pi extension; in T3 Code this may inject `mu_delegate` or `mu` turn nudges alongside `mu3` (leave as-is if you also use terminal `mu`)",
            json!({ "detected": found }),
        );
    }
    rep.check("mu_conflicts", true, json!({ "detected": found.len() }));
}

/// Check open workstreams' configured `--repo` paths for missing dirs or shallow/partial clones.
fn check_workstream_repos(conn: &Connection, rep: &mut Report) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT name, repo FROM workstreams WHERE status = 'open' AND repo IS NOT NULL ORDER BY id",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut checked = 0usize;
    let mut ok_count = 0usize;
    let mut issues_found = 0usize;
    let mut repo_checks = HashMap::new();
    for (ws_name, repo_str) in &rows {
        checked += 1;
        let p = Path::new(repo_str);
        if !p.is_dir() {
            issues_found += 1;
            rep.issue(
                "repos",
                "REPO_MISSING",
                format!("workstream '{ws_name}' repo {repo_str} does not exist"),
                json!({ "workstream": ws_name, "repo": repo_str }),
            );
            continue;
        }
        let result = repo_checks
            .entry(repo_str)
            .or_insert_with(|| git::is_git_repo(p).then(|| git::ensure_complete_repo(p)));
        match result {
            None => rep.warning(
                "repos",
                "REPO_NOT_GIT",
                format!("workstream '{ws_name}' repo {repo_str} is not a git repository"),
                json!({ "workstream": ws_name, "repo": repo_str }),
            ),
            Some(Ok(())) => ok_count += 1,
            Some(Err(Mu3Error::GuardRefused { code, message, .. })) => {
                issues_found += 1;
                rep.issue(
                    "repos",
                    code,
                    format!("workstream '{ws_name}': {message}"),
                    json!({ "workstream": ws_name, "repo": repo_str }),
                );
            }
            Some(Err(e)) => {
                rep.warning(
                    "repos",
                    "REPO_CHECK_ERROR",
                    format!("workstream '{ws_name}' repo check failed: {e}"),
                    json!({ "workstream": ws_name, "repo": repo_str }),
                );
            }
        }
    }
    rep.check(
        "repos",
        issues_found == 0,
        json!({ "checked": checked, "complete": ok_count, "issues": issues_found }),
    );
    Ok(())
}
