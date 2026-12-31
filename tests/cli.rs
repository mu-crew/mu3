//! End-to-end tests: spawn the compiled `mu3` binary against temp dirs and real temp git repos.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use tempfile::{tempdir, TempDir};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Env {
    _dir: TempDir,
    root: PathBuf,
    db: PathBuf,
}

fn env() -> Env {
    let dir = tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let db = root.join("state").join("mu3.db");
    Env {
        _dir: dir,
        root,
        db,
    }
}

struct Res {
    code: i32,
    json: Value,
    raw: String,
}

impl Res {
    fn data(&self) -> &Value {
        &self.json["data"]
    }
    fn err_code(&self) -> &str {
        self.json["error"]["code"].as_str().unwrap_or("")
    }
    fn violation_codes(&self) -> Vec<String> {
        self.json["error"]["details"]["violations"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|v| v["code"].as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn run_bin(env: &Env, args: &[&str]) -> Res {
    run_bin_in(env, None, args)
}

/// Like [`run_bin`], optionally with `$HOME` pointed at a temp dir.
fn run_bin_in(env: &Env, home: Option<&Path>, args: &[&str]) -> Res {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mu3"));
    cmd.env_remove("MU3_DB").env_remove("XDG_STATE_HOME");
    if let Some(h) = home {
        cmd.env("HOME", h);
    }
    run_command(cmd, env, args)
}

fn run_command(mut cmd: Command, env: &Env, args: &[&str]) -> Res {
    let out = cmd
        .arg("--db")
        .arg(&env.db)
        .args(args)
        .output()
        .expect("spawn mu3");
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let trimmed = raw.trim_end_matches('\n');
    assert!(
        !trimmed.contains('\n'),
        "stdout must be exactly one JSON line, got:\n{raw}\nstderr: {stderr}"
    );
    let json: Value = serde_json::from_str(trimmed)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {raw:?}\nstderr: {stderr}"));
    assert_eq!(json["v"], 1, "{raw}");
    assert!(json["ok"].is_boolean(), "{raw}");
    assert!(json["next"].is_array(), "{raw}");
    let code = out.status.code().expect("exit code");
    // ok <=> exit 0, and the envelope agrees with the exit code.
    assert_eq!(
        json["ok"].as_bool().unwrap(),
        code == 0,
        "{raw} (exit {code})"
    );
    Res { code, json, raw }
}

/// Count child Git invocations while running the real Git executable.
fn count_git_calls(env: &Env, home: Option<&Path>, args: &[&str]) -> (Res, usize) {
    run_with_git_wrapper(env, home, "exec \"$MU3_TEST_REAL_GIT\" \"$@\"", args)
}

fn run_with_git_wrapper(env: &Env, home: Option<&Path>, body: &str, args: &[&str]) -> (Res, usize) {
    let dir = tempdir().unwrap();
    let wrapper = dir.path().join("git");
    let log = dir.path().join("calls");
    let path = std::env::var_os("PATH").unwrap();
    let real_git = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git on PATH");
    fs::write(
        &wrapper,
        format!("#!/bin/sh\nprintf 'git\\n' >> \"$MU3_TEST_GIT_LOG\"\n{body}\n"),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mu3"));
    cmd.env_remove("MU3_DB").env_remove("XDG_STATE_HOME");
    cmd.env(
        "PATH",
        std::env::join_paths(
            [dir.path().to_path_buf()]
                .into_iter()
                .chain(std::env::split_paths(&path)),
        )
        .unwrap(),
    )
    .env("MU3_TEST_REAL_GIT", real_git)
    .env("MU3_TEST_GIT_LOG", &log);
    if let Some(home) = home {
        cmd.env("HOME", home);
    }
    let result = run_command(cmd, env, args);
    let calls = fs::read_to_string(log).unwrap().lines().count();
    (result, calls)
}

/// Run and require success.
fn ok(env: &Env, args: &[&str]) -> Res {
    let r = run_bin(env, args);
    assert_eq!(r.code, 0, "mu3 {args:?} failed: {}", r.raw);
    r
}

/// Run and require a specific exit code + error code.
fn refused(env: &Env, args: &[&str], code: i32, err_code: &str) -> Res {
    let r = run_bin(env, args);
    assert_eq!(r.code, code, "mu3 {args:?}: {}", r.raw);
    assert_eq!(r.err_code(), err_code, "mu3 {args:?}: {}", r.raw);
    r
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=mu3 test",
            "-c",
            "user.email=mu3@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(env: &Env) -> PathBuf {
    let repo = env.root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("base.txt"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "base"]);
    repo
}

/// `git worktree add -b <branch> <root>/<dir>`; returns the worktree path.
fn add_worktree(env: &Env, repo: &Path, dir: &str, branch: &str) -> PathBuf {
    let wt = env.root.join(dir);
    git(
        repo,
        &["worktree", "add", "-b", branch, wt.to_str().unwrap()],
    );
    fs::canonicalize(&wt).unwrap()
}

fn commit_file(wt: &Path, file: &str, content: &str) -> String {
    fs::write(wt.join(file), content).unwrap();
    git(wt, &["add", "."]);
    git(wt, &["commit", "-m", &format!("add {file}")]);
    git(wt, &["rev-parse", "HEAD"])
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap().to_string()
}

// ---------------------------------------------------------------------------
// 1. Parse errors are JSON and exit 5 (never clap's 2)
// ---------------------------------------------------------------------------

#[test]
fn parse_errors_emit_json_envelope_and_exit_5() {
    let e = env();
    for args in [
        vec!["bogus-verb"],
        vec!["ws"],
        vec!["unit", "state", "--ws", "w", "t1", "not-a-status"],
        vec!["ws", "init"],
        vec!["run", "dispose", "x", "kept"],
        vec!["effect", "resolve", "id", "--reason", "r"],
        vec![
            "effect",
            "resolve",
            "id",
            "--applied",
            "--not-applied",
            "--reason",
            "r",
        ],
        vec!["land", "record", "--ws", "w", "t1", "--landed-sha", "abc"],
    ] {
        let r = run_bin(&e, &args);
        assert_eq!(r.code, 5, "{args:?}: {}", r.raw);
        assert_eq!(r.json["ok"], false, "{args:?}");
        assert_eq!(r.err_code(), "CLI_USAGE", "{args:?}: {}", r.raw);
        assert!(r.json["error"]["message"].as_str().unwrap().len() > 3);
    }
    // No arguments at all is also a usage error.
    let out = Command::new(env!("CARGO_BIN_EXE_mu3")).output().unwrap();
    assert_eq!(out.status.code(), Some(5));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "CLI_USAGE");
}

#[test]
fn help_and_version_are_json_ok() {
    let e = env();
    let r = ok(&e, &["--version"]);
    assert!(r.data()["version"].as_str().unwrap().contains("mu3"));
    let r = ok(&e, &["--help"]);
    assert!(r.data()["help"].as_str().unwrap().contains("Usage"));
}

// ---------------------------------------------------------------------------
// 2. Full local coding lifecycle
// ---------------------------------------------------------------------------

#[test]
fn full_local_coding_lifecycle() {
    let e = env();
    let repo = init_repo(&e);
    let main0 = git(&repo, &["rev-parse", "HEAD"]);

    let r = ok(&e, &["ws", "init", "lc", "--repo", s(&repo)]);
    assert_eq!(r.data()["workstream"]["target_ref"], "refs/heads/main");
    ok(
        &e,
        &[
            "unit", "add", "--ws", "lc", "goal", "The goal", "--kind", "goal",
        ],
    );
    ok(&e, &["unit", "add", "--ws", "lc", "t1", "Implement it"]);
    ok(&e, &["unit", "edge", "--ws", "lc", "t1", "goal"]);

    let r = ok(&e, &["run", "reserve", "--ws", "lc", "--unit", "t1"]);
    let run_id = str_of(&r.data()["run"]["id"]);
    assert_eq!(r.data()["run"]["status"], "reserved");

    // Raw SHA flags do not exist: mu3 only ever observes them.
    let r = run_bin(&e, &["run", "bind", &run_id, "--base-sha", "deadbeef"]);
    assert_eq!(r.code, 5, "{}", r.raw);

    let wt = add_worktree(&e, &repo, "wt-t1", "feat-t1");
    let r = ok(
        &e,
        &[
            "run",
            "bind",
            &run_id,
            "--worktree",
            s(&wt),
            "--session-ref",
            "thread-1",
        ],
    );
    assert_eq!(r.data()["run"]["status"], "running");
    assert_eq!(
        r.data()["run"]["base_sha"],
        main0.as_str(),
        "base_sha is observed"
    );
    assert_eq!(r.data()["run"]["head_sha"], main0.as_str());
    assert_eq!(r.data()["run"]["branch"], "feat-t1");
    assert_eq!(r.data()["run"]["session_ref"], "thread-1");
    assert_eq!(r.data()["observed"]["source"], "git");

    // No commit yet: an empty diff cannot be settled as done.
    refused(
        &e,
        &["run", "settle", &run_id, "--status", "done"],
        2,
        "EMPTY_DIFF",
    );

    let head = commit_file(&wt, "feature.txt", "feature\n");
    let r = ok(
        &e,
        &[
            "run",
            "settle",
            &run_id,
            "--status",
            "done",
            "--summary",
            "did it",
        ],
    );
    assert_eq!(r.data()["run"]["status"], "done");
    assert_eq!(
        r.data()["run"]["head_sha"],
        head.as_str(),
        "head_sha is observed"
    );
    assert_eq!(r.data()["has_non_empty_diff"], true);
    assert_eq!(r.data()["run"]["summary"], "did it");

    let r = ok(&e, &["unit", "get", "--ws", "lc", "t1"]);
    assert_eq!(r.data()["unit"]["current_run_id"], run_id.as_str());

    // Not landed yet: the Close Guard refuses with LANDING_NOT_SOLID.
    let r = refused(
        &e,
        &["unit", "state", "--ws", "lc", "t1", "done"],
        2,
        "CLOSE_GUARD",
    );
    assert!(
        r.violation_codes()
            .contains(&"LANDING_NOT_SOLID".to_string()),
        "{}",
        r.raw
    );
    let r = ok(&e, &["land", "check", "--ws", "lc", "t1"]);
    assert_eq!(r.data()["solid"], false);
    assert!(
        ["unverified", "patch"].contains(&r.data()["rung"].as_str().unwrap()),
        "{}",
        r.raw
    );

    // Dry-run refusal is structured and exits 2.
    let r = refused(
        &e,
        &["unit", "state", "--ws", "lc", "t1", "done", "--dry-run"],
        2,
        "CLOSE_GUARD",
    );
    assert_eq!(r.json["error"]["details"]["would_pass"], false);

    // Attesting something that is not on the target is refused.
    let r = refused(
        &e,
        &[
            "land",
            "record",
            "--ws",
            "lc",
            "t1",
            "--landed-sha",
            &head,
            "--landed-base-sha",
            &main0,
        ],
        2,
        "ATTESTATION_REJECTED",
    );
    assert!(r.json["error"]["details"]["rung"].as_str().is_some());

    // Squash-merge onto main (primary checkout), then attest.
    git(&repo, &["merge", "--squash", "feat-t1"]);
    git(&repo, &["commit", "-m", "squash feat-t1"]);
    let landed = git(&repo, &["rev-parse", "HEAD"]);
    assert_ne!(landed, head, "squash produces a different commit");
    let r = ok(
        &e,
        &[
            "land",
            "record",
            "--ws",
            "lc",
            "t1",
            "--landed-sha",
            &landed,
            "--landed-base-sha",
            &main0,
        ],
    );
    assert_eq!(r.data()["landing"]["rung"], "attested", "{}", r.raw);
    assert_eq!(r.data()["solid"], true);
    let r = ok(&e, &["land", "check", "--ws", "lc", "t1"]);
    assert_eq!(r.data()["rung"], "attested");
    assert_eq!(r.data()["solid"], true);

    // Closing the workstream early is refused (goal still open) — dry-run shows why.
    let r = refused(&e, &["ws", "close", "lc", "--dry-run"], 2, "CLOSE_GUARD");
    assert_eq!(r.json["ok"], false);
    assert!(
        r.violation_codes()
            .contains(&"UNITS_NOT_TERMINAL".to_string()),
        "{}",
        r.raw
    );

    let (closed, calls) = count_git_calls(
        &e,
        None,
        &["land", "check", "--ws", "lc", "t1", "--record", "--close"],
    );
    assert_eq!(closed.code, 0, "{}", closed.raw);
    assert_eq!(closed.data()["rung"], "attested");
    assert_eq!(closed.data()["landing"]["landed_sha"], landed);
    assert_eq!(closed.data()["landing"]["landed_base_sha"], main0);
    assert_eq!(closed.data()["unit_state"], "done");
    assert!(
        calls <= 20,
        "closing an attested landing spawned {calls} Git processes"
    );
    let r = ok(&e, &["unit", "state", "--ws", "lc", "goal", "done"]);
    assert_eq!(r.data()["unit"]["status"], "done");

    let r = ok(&e, &["ws", "close", "lc", "--dry-run"]);
    assert_eq!(r.data()["would_pass"], true);
    let r = ok(&e, &["ws", "close", "lc"]);
    assert_eq!(r.data()["closed"], true);
    assert_eq!(r.data()["workstream"]["status"], "closed");

    // Everything mutating is refused on a closed workstream until reopened.
    refused(
        &e,
        &["unit", "add", "--ws", "lc", "late", "Late"],
        2,
        "WORKSTREAM_CLOSED",
    );
    let r = ok(&e, &["ws", "reopen", "lc", "--reason", "one more thing"]);
    assert_eq!(r.data()["workstream"]["status"], "open");

    // Query verbs.
    let r = ok(&e, &["status", "--ws", "lc"]);
    assert_eq!(r.data()["units"].as_array().unwrap().len(), 2);
    ok(&e, &["next", "--ws", "lc"]);
    let r = ok(&e, &["log", "list", "--ws", "lc", "--kind", "mutation"]);
    assert!(r.data()["count"].as_i64().unwrap() >= 2, "{}", r.raw);
    let r = ok(&e, &["run", "list", "--ws", "lc", "--unit", "t1"]);
    assert_eq!(r.data()["count"], 1);
}

// ---------------------------------------------------------------------------
// 3. Tournament wave
// ---------------------------------------------------------------------------

#[test]
fn tournament_wave_lifecycle() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "tw", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "tw", "t1", "Contested work"]);

    let mut arms = vec![];
    for (i, name) in ["arm1", "arm2"].iter().enumerate() {
        let r = ok(
            &e,
            &[
                "run",
                "reserve",
                "--ws",
                "tw",
                "--unit",
                "t1",
                "--wave",
                "w1",
                "--kind",
                "work",
                "--harness",
                "claude",
            ],
        );
        let id = str_of(&r.data()["run"]["id"]);
        let wt = add_worktree(&e, &repo, &format!("wt-{name}"), name);
        ok(&e, &["run", "bind", &id, "--worktree", s(&wt)]);
        let head = commit_file(&wt, &format!("{name}.txt"), &format!("{i}\n"));
        let r = ok(&e, &["run", "settle", &id, "--status", "done"]);
        assert_eq!(r.data()["run"]["head_sha"], head.as_str());
        arms.push((id, wt, head));
    }
    let (arm1, wt1, _head1) = &arms[0];
    let (arm2, _wt2, head2) = &arms[1];

    // Waved arms never become current implicitly.
    let r = ok(&e, &["unit", "get", "--ws", "tw", "t1"]);
    assert!(r.data()["unit"]["current_run_id"].is_null(), "{}", r.raw);

    // No implicit drops.
    let r = refused(
        &e,
        &["unit", "state", "--ws", "tw", "t1", "done"],
        2,
        "CLOSE_GUARD",
    );
    assert!(
        r.violation_codes().contains(&"UNDISPOSED_ARMS".to_string()),
        "{}",
        r.raw
    );

    // Dirty worktree refuses `kept` ...
    fs::write(wt1.join("scratch.txt"), "oops\n").unwrap();
    let r = refused(
        &e,
        &["run", "dispose", arm1, "kept", "--reason", "best"],
        2,
        "WORKTREE_DIRTY",
    );
    assert_eq!(r.json["error"]["details"]["untracked_count"], 1);
    // ... and `deferred`, but not `dropped`.
    refused(
        &e,
        &["run", "dispose", arm1, "deferred", "--reason", "later"],
        2,
        "WORKTREE_DIRTY",
    );
    // Clean again: kept succeeds and becomes current.
    fs::remove_file(wt1.join("scratch.txt")).unwrap();
    let r = ok(&e, &["run", "dispose", arm1, "kept", "--reason", "best"]);
    assert_eq!(r.data()["run"]["disposition"], "kept");
    let r = ok(&e, &["unit", "get", "--ws", "tw", "t1"]);
    assert_eq!(r.data()["unit"]["current_run_id"], arm1.as_str());

    // Changing a disposition needs --redispose.
    refused(
        &e,
        &["run", "dispose", arm1, "kept", "--reason", "again"],
        2,
        "ALREADY_DISPOSED",
    );
    // At most one kept arm.
    refused(
        &e,
        &["run", "dispose", arm2, "kept", "--reason", "also"],
        2,
        "WINNER_EXISTS",
    );
    let r = ok(
        &e,
        &[
            "run",
            "dispose",
            arm2,
            "dropped",
            "--reason",
            "lost the tournament",
        ],
    );
    assert_eq!(r.data()["run"]["disposition"], "dropped");

    // A judge failed the losing arm: scoped to subject_sha = arm2.head, so it never blocks the winner.
    let r = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "tw",
            "--unit",
            "t1",
            "--wave",
            "w1",
            "--kind",
            "review",
            "--subject-sha",
            head2,
        ],
    );
    let review = str_of(&r.data()["run"]["id"]);
    let r = ok(
        &e,
        &[
            "run",
            "settle",
            &review,
            "--status",
            "done",
            "--verdict",
            "fail",
            "--evidence",
            "ran tests: failed",
        ],
    );
    assert_eq!(r.data()["run"]["verdict"], "fail");
    // A settled run cannot be settled again (even with a verdict).
    refused(
        &e,
        &[
            "run",
            "settle",
            arm2,
            "--status",
            "done",
            "--verdict",
            "pass",
        ],
        2,
        "RUN_ALREADY_SETTLED",
    );

    let r = refused(
        &e,
        &["unit", "state", "--ws", "tw", "t1", "done"],
        2,
        "CLOSE_GUARD",
    );
    let codes = r.violation_codes();
    assert!(
        codes.contains(&"LANDING_NOT_SOLID".to_string()),
        "{}",
        r.raw
    );
    assert!(
        !codes.contains(&"UNSUPERSEDED_FAIL_VERDICT".to_string()),
        "losing arm's fail must not block: {}",
        r.raw
    );
    assert!(!codes.contains(&"UNDISPOSED_ARMS".to_string()), "{}", r.raw);

    // Land the winner by squash and attest.
    let main0 = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["merge", "--squash", "arm1"]);
    git(&repo, &["commit", "-m", "squash arm1"]);
    let landed = git(&repo, &["rev-parse", "HEAD"]);
    let r = ok(
        &e,
        &[
            "land",
            "record",
            "--ws",
            "tw",
            "t1",
            "--landed-sha",
            &landed,
            "--landed-base-sha",
            &main0,
        ],
    );
    assert_eq!(r.data()["landing"]["rung"], "attested", "{}", r.raw);

    ok(&e, &["unit", "state", "--ws", "tw", "t1", "done"]);
    let r = ok(&e, &["ws", "close", "tw"]);
    assert_eq!(r.data()["closed"], true);
    assert_eq!(r.data()["forced"], false);
}

// ---------------------------------------------------------------------------
// 4. --request-id idempotency
// ---------------------------------------------------------------------------

#[test]
fn request_id_replay_and_params_mismatch() {
    let e = env();
    let first = ok(&e, &["--request-id", "req-1", "ws", "init", "idem"]);
    // Replay returns the stored response verbatim and does not re-execute
    // (a re-execution would fail with WORKSTREAM_EXISTS).
    let second = ok(&e, &["--request-id", "req-1", "ws", "init", "idem"]);
    assert_eq!(first.raw, second.raw);
    assert_eq!(ok(&e, &["ws", "list"]).data()["count"], 1);

    // Same id, different params (or verb) is refused with exit 2.
    refused(
        &e,
        &["--request-id", "req-1", "ws", "init", "other"],
        2,
        "REQUEST_ID_PARAMS_MISMATCH",
    );
    refused(
        &e,
        &["--request-id", "req-1", "ws", "archive", "idem"],
        2,
        "REQUEST_ID_PARAMS_MISMATCH",
    );
    assert_eq!(
        ok(&e, &["ws", "list"]).data()["count"],
        1,
        "nothing was applied"
    );
    assert_eq!(
        ok(&e, &["ws", "show", "idem"]).data()["workstream"]["status"],
        "open"
    );

    // A refused/failed first attempt does not poison the request id: it can be retried.
    refused(
        &e,
        &[
            "--request-id",
            "req-2",
            "unit",
            "add",
            "--ws",
            "nope",
            "t1",
            "T",
        ],
        1,
        "NOT_FOUND",
    );
    ok(
        &e,
        &[
            "--request-id",
            "req-2",
            "unit",
            "add",
            "--ws",
            "idem",
            "t1",
            "T",
        ],
    );
    // (different params than the failed attempt would be a mismatch only if the receipt had stuck)

    // Receipts are visible through the read-only SQL verb.
    let r = ok(
        &e,
        &[
            "sql",
            "SELECT request_id, verb, status, exit_code FROM request_receipts ORDER BY request_id",
        ],
    );
    let rows = r.data()["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{}", r.raw);
    assert_eq!(rows[0]["request_id"], "req-1");
    assert_eq!(rows[0]["verb"], "ws.init");
    assert_eq!(rows[0]["status"], "done");
    assert_eq!(rows[0]["exit_code"], 0);

    // Read-only verbs ignore --request-id.
    ok(&e, &["--request-id", "req-ro", "ws", "list"]);
    let r = ok(
        &e,
        &[
            "sql",
            "SELECT COUNT(*) AS n FROM request_receipts WHERE request_id = 'req-ro'",
        ],
    );
    assert_eq!(r.data()["rows"][0]["n"], 0);
}

// ---------------------------------------------------------------------------
// 5. Read-only SQL
// ---------------------------------------------------------------------------

#[test]
fn sql_is_read_only() {
    let e = env();
    ok(&e, &["ws", "init", "q"]);
    let r = ok(&e, &["sql", "SELECT name, status FROM workstreams"]);
    assert_eq!(r.data()["rows"][0]["name"], "q");
    assert_eq!(r.data()["row_count"], 1);
    assert_eq!(r.data()["truncated"], false);
    ok(&e, &["sql", "SELECT 1 AS one", "--all"]);

    for bad in [
        "INSERT INTO workstreams (name, created_at, updated_at) VALUES ('x','t','t')",
        "UPDATE workstreams SET name = 'z'",
        "DELETE FROM workstreams",
        "DROP TABLE workstreams",
        "PRAGMA user_version = 7",
        "PRAGMA user_version",
        "ATTACH DATABASE ':memory:' AS evil",
        "CREATE TABLE t (x)",
    ] {
        let r = run_bin(&e, &["sql", bad]);
        assert!(
            r.code == 2 || r.code == 1,
            "write query must be refused, got exit {} for {bad}: {}",
            r.code,
            r.raw
        );
        assert_eq!(r.json["ok"], false, "{bad}");
        assert!(r.json["error"]["code"].is_string(), "{bad}");
    }
    // A smuggled second statement is rejected outright and never executed.
    let r = run_bin(&e, &["sql", "SELECT 1; DELETE FROM workstreams"]);
    assert_eq!(r.json["ok"], false, "{}", r.raw);
    assert_eq!(r.json["error"]["code"], "INVALID_INPUT", "{}", r.raw);
    let r = ok(&e, &["sql", "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<3) SELECT COUNT(*) AS c FROM n"]);
    assert_eq!(r.data()["rows"][0]["c"], 3);
    // The database is unchanged.
    let r = ok(&e, &["sql", "SELECT COUNT(*) AS n FROM workstreams"]);
    assert_eq!(r.data()["rows"][0]["n"], 1);
    let r = ok(&e, &["sql", "SELECT name FROM workstreams"]);
    assert_eq!(r.data()["rows"][0]["name"], "q");
    // Empty SQL is an error envelope, not a crash.
    let r = run_bin(&e, &["sql", "  "]);
    assert_ne!(r.code, 0);
}

// ---------------------------------------------------------------------------
// 6. Plugin CLI roundtrip with a mock plugin
// ---------------------------------------------------------------------------

const PLUGIN_TEMPLATE: &str = r#"#!/bin/sh
read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
eid=$(printf '%s' "$line" | sed -n 's/.*"effect_id":"\([^"]*\)".*/\1/p')
case "$line" in
  *'"method":"plugin.hello"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"protocol":1,"name":"fake","version":"0.1","seams":{"host":{"harnesses":["*"],"idempotent_effects":true},"link":{"harnesses":["*"],"idempotent_effects":true},"workspace":{"harnesses":["*"],"idempotent_effects":true}}}}\n' "$id" ;;
@ARMS@
  *)
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id" ;;
esac
"#;

const GOOD_ARMS: &str = r#"  *'"method":"host.acquire"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"host_ref":"h-%s","meta":{"region":"x"}}}\n' "$id" "$eid" ;;
  *'"method":"host.status"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"state":"ready","age_ms":5}}\n' "$id" ;;
  *'"method":"link.check"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"latency_ms":1.5}}\n' "$id" ;;
  *'"method":"host.release"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"released":true}}\n' "$id" ;;
  *'"method":"workspace.prepare"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"path":"/remote/ws/%s","branch":"mu3/remote"}}\n' "$id" "$eid" ;;
  *'"method":"workspace.status"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","branch":"mu3/remote","detached":false,"dirty":false,"untracked_count":0}}\n' "$id" ;;
  *'"method":"workspace.remove"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"removed":true}}\n' "$id" ;;"#;

/// `human` hosts need a human; everything else crashes without answering (unknown outcome);
/// `effect.reconcile` says the crashed acquire did apply.
const FLAKY_ARMS: &str = r#"  *'"method":"host.acquire"'*'"name":"human"'*)
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32002,"message":"tap your security key"}}\n' "$id" ;;
  *'"method":"host.acquire"'*)
    exit 3 ;;
  *'"method":"effect.reconcile"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"state":"applied","result":{"host_ref":"h-reconciled","meta":{}}}}\n' "$id" ;;"#;

fn write_plugin(env: &Env, name: &str, arms: &str) -> PathBuf {
    let bin_dir = env.root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let path = bin_dir.join(name);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&path)
        .unwrap();
    f.write_all(PLUGIN_TEMPLATE.replace("@ARMS@", arms).as_bytes())
        .unwrap();
    f.sync_all().unwrap();
    drop(f);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn plugin_host_roundtrip() {
    let e = env();
    let plug = write_plugin(&e, "fake", GOOD_ARMS);

    let r = ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    assert_eq!(r.data()["plugin"]["name"], "fake");
    assert_eq!(
        r.data()["plugin"]["digest_sha256"].as_str().unwrap().len(),
        64
    );
    // Registering again needs --update.
    refused(
        &e,
        &["plugin", "add", "fake", "--", s(&plug)],
        2,
        "PLUGIN_EXISTS",
    );
    // Relative executables are refused.
    let r = run_bin(&e, &["plugin", "add", "rel", "--", "relative/plugin"]);
    assert_ne!(r.code, 0);
    assert_eq!(r.json["ok"], false);

    let r = ok(&e, &["plugin", "list"]);
    assert_eq!(r.data()["count"], 1);

    let r = ok(
        &e,
        &[
            "host",
            "acquire",
            "h1",
            "--plugin",
            "fake",
            "--repo",
            "/srv/repo",
            "--params-json",
            r#"{"size":"m"}"#,
        ],
    );
    let eff = str_of(&r.data()["effect_id"]);
    assert_eq!(r.data()["host"]["state"], "ready");
    assert_eq!(r.data()["host"]["host_ref"], format!("h-{eff}").as_str());
    assert_eq!(r.data()["host"]["meta"]["region"], "x");
    let r = ok(
        &e,
        &[
            "sql",
            &format!("SELECT status, method FROM effects WHERE effect_id = '{eff}'"),
        ],
    );
    assert_eq!(r.data()["rows"][0]["status"], "applied");
    assert_eq!(r.data()["rows"][0]["method"], "host.acquire");

    // A live host name cannot be acquired twice.
    refused(
        &e,
        &["host", "acquire", "h1", "--plugin", "fake"],
        2,
        "HOST_EXISTS",
    );
    // Bad --params-json is an input error.
    let r = run_bin(
        &e,
        &[
            "host",
            "acquire",
            "h9",
            "--plugin",
            "fake",
            "--params-json",
            "{nope",
        ],
    );
    assert_eq!(r.code, 1);

    let r = ok(&e, &["host", "check", "h1"]);
    assert_eq!(r.data()["status"]["state"], "ready");
    assert_eq!(r.data()["link"]["ok"], true);

    let r = ok(&e, &["host", "list"]);
    assert_eq!(r.data()["count"], 1);

    // Draining blocks nothing but is visible; release goes through the plugin.
    let r = ok(&e, &["host", "drain", "h1"]);
    assert_eq!(r.data()["host"]["state"], "draining");
    let r = ok(&e, &["host", "release", "h1"]);
    assert_eq!(r.data()["host"]["state"], "released");
    refused(&e, &["host", "release", "h1"], 2, "HOST_STATE");

    // The plugin is still referenced by history: removal is refused.
    refused(&e, &["plugin", "rm", "fake"], 2, "PLUGIN_IN_USE");
    assert_eq!(ok(&e, &["plugin", "list"]).data()["count"], 1);

    // A released name can be reacquired; an externally-existing host can be added by ref.
    ok(&e, &["host", "acquire", "h1", "--plugin", "fake"]);
    let r = ok(
        &e,
        &[
            "host",
            "add",
            "ext",
            "--plugin",
            "fake",
            "--host-ref",
            "ssh://box",
        ],
    );
    assert_eq!(r.data()["host"]["host_ref"], "ssh://box");
    assert_eq!(r.data()["host"]["state"], "ready");
    assert_eq!(ok(&e, &["host", "list"]).data()["count"], 2);
}

#[test]
fn plugin_digest_change_is_refused_and_flaky_effects_reconcile() {
    let e = env();
    let plug = write_plugin(&e, "flaky", FLAKY_ARMS);
    ok(&e, &["plugin", "add", "flaky", "--", s(&plug)]);

    // exit 3: the plugin needs a human (hardware key tap).
    let r = refused(
        &e,
        &["host", "acquire", "human", "--plugin", "flaky"],
        3,
        "HUMAN_NEEDED",
    );
    assert!(r.json["error"]["message"]
        .as_str()
        .unwrap()
        .contains("security key"));

    // Crashing plugin => unknown outcome (exit 1), host row parked as `unknown`.
    let r = refused(
        &e,
        &[
            "--request-id",
            "rq-acq",
            "host",
            "acquire",
            "h2",
            "--plugin",
            "flaky",
        ],
        1,
        "EFFECT_OUTCOME_UNKNOWN",
    );
    let eff = str_of(&r.json["error"]["details"]["effect_id"]);
    assert_eq!(r.json["next"][0]["argv"][1], "plugin");
    assert_eq!(r.json["next"][0]["argv"][2], "reconcile");
    let r = ok(&e, &["host", "list"]);
    let hosts = r.data()["hosts"].as_array().unwrap();
    let h2 = hosts.iter().find(|h| h["name"] == "h2").unwrap();
    assert_eq!(h2["state"], "unknown");

    // Retrying the crashed request id does NOT mint a duplicate effect.
    let r = refused(
        &e,
        &[
            "--request-id",
            "rq-acq",
            "host",
            "acquire",
            "h2",
            "--plugin",
            "flaky",
        ],
        1,
        "EFFECT_OUTCOME_UNKNOWN",
    );
    assert_eq!(r.json["error"]["details"]["effect_id"], eff.as_str());
    let r = ok(
        &e,
        &[
            "sql",
            "SELECT COUNT(*) AS n FROM effects WHERE method = 'host.acquire' AND subject_id = 'h2'",
        ],
    );
    assert_eq!(r.data()["rows"][0]["n"], 1, "no duplicate effect");

    // Reconcile settles the effect and repairs the host row.
    let r = ok(&e, &["plugin", "reconcile", &eff]);
    assert_eq!(r.data()["effect"]["status"], "applied");
    assert!(
        r.data()["repaired"].as_str().unwrap().contains("ready"),
        "{}",
        r.raw
    );
    let r = ok(&e, &["host", "list"]);
    let h2 = r.data()["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "h2")
        .cloned()
        .unwrap();
    assert_eq!(h2["state"], "ready");
    assert_eq!(h2["host_ref"], "h-reconciled");

    // Manual resolution only applies to `unknown` effects.
    refused(
        &e,
        &["effect", "resolve", &eff, "--applied", "--reason", "x"],
        2,
        "EFFECT_NOT_UNKNOWN",
    );

    // A changed plugin binary is never executed.
    let mut f = fs::OpenOptions::new().append(true).open(&plug).unwrap();
    writeln!(f, "# tampered").unwrap();
    drop(f);
    refused(&e, &["host", "check", "h2"], 2, "PLUGIN_DIGEST_CHANGED");
    // Explicit re-pin lifts it.
    ok(&e, &["plugin", "add", "flaky", "--update", "--", s(&plug)]);
}

#[test]
fn effect_resolve_manual_and_startup_sweep() {
    let e = env();
    let plug = write_plugin(&e, "flaky", FLAKY_ARMS);
    ok(&e, &["plugin", "add", "flaky", "--", s(&plug)]);
    ok(&e, &["ws", "init", "w"]);
    // Crash an acquire to get an `unknown` effect with no plugin recovery used.
    let r = refused(
        &e,
        &["host", "acquire", "h3", "--plugin", "flaky"],
        1,
        "EFFECT_OUTCOME_UNKNOWN",
    );
    let eff = str_of(&r.json["error"]["details"]["effect_id"]);
    let r = ok(
        &e,
        &[
            "effect",
            "resolve",
            &eff,
            "--not-applied",
            "--reason",
            "operator confirmed nothing was created",
        ],
    );
    assert_eq!(r.data()["effect"]["status"], "not_applied");
    let r = ok(&e, &["host", "list"]);
    assert_eq!(r.data()["hosts"][0]["state"], "released");

    // Startup sweep: a stale `pending` effect becomes `unknown` on the next invocation.
    let db = rusqlite::Connection::open(&e.db).unwrap();
    db.execute(
        "INSERT INTO effects (effect_id, plugin_name, method, subject_kind, subject_id, params_json, params_hash, status, deadline_at, created_at, updated_at)
         VALUES ('stale-1', 'flaky', 'host.acquire', 'host', 'x', '{}', 'h', 'pending', '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    drop(db);
    ok(&e, &["ws", "list"]);
    let r = ok(
        &e,
        &[
            "sql",
            "SELECT status FROM effects WHERE effect_id = 'stale-1'",
        ],
    );
    assert_eq!(r.data()["rows"][0]["status"], "unknown");
}

// ---------------------------------------------------------------------------
// Misc invariants through the CLI
// ---------------------------------------------------------------------------

#[test]
fn dag_and_log_verbs() {
    let e = env();
    ok(&e, &["ws", "init", "d", "--stop-rule", "ship it"]);
    ok(&e, &["unit", "add", "--ws", "d", "a", "A"]);
    ok(
        &e,
        &[
            "unit",
            "add",
            "--ws",
            "d",
            "b",
            "B",
            "--kind",
            "finding",
            "--placement",
            "remote_loop",
        ],
    );
    ok(&e, &["unit", "edge", "--ws", "d", "a", "b"]);
    refused(
        &e,
        &["unit", "edge", "--ws", "d", "b", "a"],
        2,
        "EDGE_CYCLE",
    );
    let r = ok(&e, &["unit", "list", "--ws", "d", "--kind", "finding"]);
    assert_eq!(r.data()["count"], 1);
    assert_eq!(r.data()["units"][0]["deliverable"], "none");
    assert_eq!(r.data()["units"][0]["target_placement"], "remote_loop");
    ok(&e, &["unit", "deliverable", "--ws", "d", "b", "code"]);
    refused(
        &e,
        &["unit", "state", "--ws", "d", "a", "rejected"],
        2,
        "REASON_REQUIRED",
    );
    ok(
        &e,
        &[
            "unit",
            "state",
            "--ws",
            "d",
            "a",
            "wontfix",
            "--reason",
            "not needed",
        ],
    );
    ok(
        &e,
        &[
            "unit",
            "unedge",
            "--ws",
            "d",
            "a",
            "b",
            "--reason",
            "dropped dependency",
        ],
    );

    // human_needed shows up first in `next`, and resolves once.
    let r = ok(
        &e,
        &[
            "log",
            "add",
            "--ws",
            "d",
            "--kind",
            "human_needed",
            "--body",
            "tap the key",
        ],
    );
    let seq = r.data()["event"]["seq"].as_i64().unwrap();
    let r = ok(&e, &["next", "--ws", "d"]);
    assert_eq!(r.data()["items"][0]["category"], "human_needed");
    assert_eq!(r.json["next"][0]["argv"][0], "mu3");
    refused(
        &e,
        &[
            "log",
            "add",
            "--ws",
            "d",
            "--kind",
            "human_resolved",
            "--body",
            "done",
        ],
        2,
        "HUMAN_RESOLVED_BAD_REF",
    );
    ok(
        &e,
        &[
            "log",
            "add",
            "--ws",
            "d",
            "--kind",
            "human_resolved",
            "--body",
            "done",
            "--ref-seq",
            &seq.to_string(),
        ],
    );
    refused(
        &e,
        &[
            "log",
            "add",
            "--ws",
            "d",
            "--kind",
            "human_resolved",
            "--body",
            "again",
            "--ref-seq",
            &seq.to_string(),
        ],
        2,
        "ALREADY_RESOLVED",
    );
    let r = ok(
        &e,
        &[
            "log",
            "list",
            "--ws",
            "d",
            "--kind",
            "human_needed",
            "--limit",
            "5",
        ],
    );
    assert_eq!(r.data()["count"], 1);

    // Only a closed workstream can be archived.
    refused(&e, &["ws", "archive", "d"], 2, "WORKSTREAM_NOT_CLOSED");
    ok(
        &e,
        &["ws", "close", "d", "--force", "--reason", "test cleanup"],
    );
    ok(&e, &["ws", "archive", "d"]);
    assert_eq!(ok(&e, &["ws", "list"]).data()["count"], 0);
    assert_eq!(ok(&e, &["ws", "list", "--all"]).data()["count"], 1);
}

#[test]
fn run_dispose_unobservable_for_linked_env() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "le", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "le", "t1", "Remote work"]);
    // A Linked Env run (remote_loop, no plugin) can be bound/settled but its cleanliness is unobservable.
    let r = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "le",
            "--unit",
            "t1",
            "--wave",
            "w",
            "--placement",
            "remote_loop",
            "--env-id",
            "env-1",
            "--harness",
            "codex",
        ],
    );
    let id = str_of(&r.data()["run"]["id"]);
    ok(&e, &["run", "bind", &id, "--external-thread-id", "thr-1"]);
    // No observable head/base: a done code work run is refused rather than trusted.
    refused(
        &e,
        &["run", "settle", &id, "--status", "done"],
        2,
        "DIFF_UNVERIFIED",
    );
    ok(
        &e,
        &[
            "run",
            "settle",
            &id,
            "--status",
            "failed",
            "--summary",
            "gave up",
        ],
    );
    // failed arms can be dropped without any cleanliness check.
    ok(
        &e,
        &["run", "dispose", &id, "dropped", "--reason", "failed"],
    );

    // A settled `done` code work run whose worktree is no longer observable refuses `kept`
    // with STATUS_UNOBSERVABLE (never silently trusting an unverified checkout).
    let wt = add_worktree(&e, &repo, "wt-gone", "wt-gone");
    let r2 = ok(
        &e,
        &[
            "run", "reserve", "--ws", "le", "--unit", "t1", "--wave", "w2",
        ],
    );
    let id2 = str_of(&r2.data()["run"]["id"]);
    commit_file(&wt, "remote.txt", "done\n");
    ok(&e, &["run", "bind", &id2, "--worktree", s(&wt)]);
    ok(
        &e,
        &["run", "settle", &id2, "--status", "done", "--summary", "ok"],
    );
    fs::remove_dir_all(&wt).unwrap();
    refused(
        &e,
        &["run", "dispose", &id2, "kept", "--reason", "best"],
        2,
        "WORKTREE_GONE",
    );
}

// ---------------------------------------------------------------------------
// 7. Review-fix regressions (t5)
// ---------------------------------------------------------------------------

#[test]
fn late_run_bind_after_commit_never_poisons_base_sha() {
    let e = env();
    let repo = init_repo(&e);
    let main0 = git(&repo, &["rev-parse", "HEAD"]);
    ok(&e, &["ws", "init", "lb", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "lb", "t1", "Implement it"]);

    // base_sha is NOT pinned at reserve time (computed from merge-base at bind/settle).
    let r = ok(&e, &["run", "reserve", "--ws", "lb", "--unit", "t1"]);
    let run_id = str_of(&r.data()["run"]["id"]);
    assert!(r.data()["run"]["base_sha"].is_null(), "{}", r.raw);

    // The agent works and commits *before* the run is bound.
    let wt = add_worktree(&e, &repo, "wt-late", "feat-late");
    let head = commit_file(&wt, "late.txt", "late\n");
    let r = ok(&e, &["run", "bind", &run_id, "--worktree", s(&wt)]);
    assert_eq!(
        r.data()["run"]["base_sha"],
        main0.as_str(),
        "late bind must keep base != head"
    );
    assert_eq!(r.data()["run"]["head_sha"], head.as_str());

    let r = ok(&e, &["run", "settle", &run_id, "--status", "done"]);
    assert_eq!(r.data()["has_non_empty_diff"], true, "{}", r.raw);
    assert_eq!(r.data()["run"]["base_sha"], main0.as_str());

    // Re-settling the worktree path under a different path is refused.
    let other = add_worktree(&e, &repo, "wt-other", "feat-other");
    let r2 = ok(&e, &["run", "reserve", "--ws", "lb", "--unit", "t1"]);
    let run2 = str_of(&r2.data()["run"]["id"]);
    ok(&e, &["run", "bind", &run2, "--worktree", s(&wt)]);
    refused(
        &e,
        &[
            "run",
            "settle",
            &run2,
            "--status",
            "cancelled",
            "--worktree",
            s(&other),
        ],
        2,
        "WORKTREE_MISMATCH",
    );
    ok(
        &e,
        &[
            "run",
            "settle",
            &run2,
            "--status",
            "cancelled",
            "--worktree",
            s(&wt),
        ],
    );
}

#[test]
fn late_bind_without_reserved_base_uses_merge_base_not_head() {
    let e = env();
    let repo = init_repo(&e);
    let main0 = git(&repo, &["rev-parse", "HEAD"]);
    // No --repo: nothing can be captured at reserve time.
    ok(&e, &["ws", "init", "nb"]);
    ok(&e, &["unit", "add", "--ws", "nb", "t1", "Implement it"]);
    let r = ok(&e, &["run", "reserve", "--ws", "nb", "--unit", "t1"]);
    assert!(r.data()["run"]["base_sha"].is_null());
    let run_id = str_of(&r.data()["run"]["id"]);

    let wt = add_worktree(&e, &repo, "wt-nb", "feat-nb");
    let head = commit_file(&wt, "x.txt", "x\n");
    let r = ok(&e, &["run", "bind", &run_id, "--worktree", s(&wt)]);
    assert_eq!(
        r.data()["run"]["base_sha"],
        main0.as_str(),
        "merge-base(target_ref, HEAD), not HEAD"
    );
    assert_eq!(r.data()["run"]["head_sha"], head.as_str());
}

#[test]
fn target_moving_between_reserve_and_worktree_cannot_land_noop() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "mv", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "mv", "t1", "Implement it"]);

    let r = ok(&e, &["run", "reserve", "--ws", "mv", "--unit", "t1"]);
    let run_id = str_of(&r.data()["run"]["id"]);

    // Someone else commits to main before the worktree is created.
    let main1 = commit_file(&repo, "other.txt", "other\n");
    let wt = add_worktree(&e, &repo, "wt-noop", "feat-noop");

    // Agent makes zero commits; bind must observe base == head == main1 and settle must refuse EMPTY_DIFF.
    let b = ok(&e, &["run", "bind", &run_id, "--worktree", s(&wt)]);
    assert_eq!(b.data()["run"]["base_sha"], main1.as_str());
    assert_eq!(b.data()["run"]["head_sha"], main1.as_str());
    refused(
        &e,
        &["run", "settle", &run_id, "--status", "done"],
        2,
        "EMPTY_DIFF",
    );
}

#[test]
fn done_to_rejected_is_blocked_by_dependent_done() {
    let e = env();
    ok(&e, &["ws", "init", "dd"]);
    ok(
        &e,
        &[
            "unit", "add", "--ws", "dd", "f", "Finding", "--kind", "finding",
        ],
    );
    ok(
        &e,
        &["unit", "add", "--ws", "dd", "g", "Goal", "--kind", "goal"],
    );
    ok(&e, &["unit", "edge", "--ws", "dd", "f", "g"]);
    ok(&e, &["unit", "state", "--ws", "dd", "f", "done"]);
    ok(&e, &["unit", "state", "--ws", "dd", "g", "done"]);

    let r = refused(
        &e,
        &[
            "unit", "state", "--ws", "dd", "f", "rejected", "--reason", "x",
        ],
        2,
        "DEPENDENT_DONE",
    );
    assert_eq!(r.json["error"]["details"]["done_dependents"][0], "g");
    refused(
        &e,
        &[
            "unit", "state", "--ws", "dd", "f", "wontfix", "--reason", "x",
        ],
        2,
        "DEPENDENT_DONE",
    );
    assert_eq!(
        ok(&e, &["unit", "get", "--ws", "dd", "f"]).data()["unit"]["status"],
        "done"
    );

    // A dry run on the already-done goal still evaluates the guard.
    let r = ok(
        &e,
        &["unit", "state", "--ws", "dd", "g", "done", "--dry-run"],
    );
    assert_eq!(r.data()["would_pass"], true);
}

#[test]
fn fail_review_without_subject_sha_still_blocks_close() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "rv", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "rv", "t1", "Implement it"]);
    let r = ok(&e, &["run", "reserve", "--ws", "rv", "--unit", "t1"]);
    let work = str_of(&r.data()["run"]["id"]);
    let wt = add_worktree(&e, &repo, "wt-rv", "feat-rv");
    ok(&e, &["run", "bind", &work, "--worktree", s(&wt)]);
    let head = commit_file(&wt, "f.txt", "f\n");
    ok(&e, &["run", "settle", &work, "--status", "done"]);
    git(&repo, &["merge", "--ff-only", "feat-rv"]);

    // No --subject-sha: it defaults to the unit's current run head.
    let r = ok(
        &e,
        &[
            "run", "reserve", "--ws", "rv", "--unit", "t1", "--kind", "review",
        ],
    );
    assert_eq!(r.data()["run"]["subject_sha"], head.as_str(), "{}", r.raw);
    let review = str_of(&r.data()["run"]["id"]);
    ok(
        &e,
        &[
            "run",
            "settle",
            &review,
            "--status",
            "done",
            "--verdict",
            "fail",
        ],
    );

    let r = refused(
        &e,
        &["unit", "state", "--ws", "rv", "t1", "done"],
        2,
        "CLOSE_GUARD",
    );
    assert!(
        r.violation_codes()
            .contains(&"UNSUPERSEDED_FAIL_VERDICT".to_string()),
        "{}",
        r.raw
    );

    // A refute `confirmed` is the wrong kind to clear a review `fail`; a review `pass` clears it.
    let r = ok(
        &e,
        &[
            "run", "reserve", "--ws", "rv", "--unit", "t1", "--kind", "refute",
        ],
    );
    let refute = str_of(&r.data()["run"]["id"]);
    ok(
        &e,
        &[
            "run",
            "settle",
            &refute,
            "--status",
            "done",
            "--verdict",
            "confirmed",
        ],
    );
    refused(
        &e,
        &["unit", "state", "--ws", "rv", "t1", "done"],
        2,
        "CLOSE_GUARD",
    );
    let r = ok(
        &e,
        &[
            "run", "reserve", "--ws", "rv", "--unit", "t1", "--kind", "review",
        ],
    );
    let pass = str_of(&r.data()["run"]["id"]);
    ok(
        &e,
        &[
            "run",
            "settle",
            &pass,
            "--status",
            "done",
            "--verdict",
            "pass",
        ],
    );
    ok(&e, &["unit", "state", "--ws", "rv", "t1", "done"]);
}

const WS_PLUGIN_ARMS: &str = r#"  *'"method":"workspace.prepare"'*)
    exit 3 ;;"#;

#[test]
fn host_acquire_refused_while_unknown_and_workspace_remove_refused_while_pending() {
    let e = env();
    let plug = write_plugin(&e, "flaky", &format!("{FLAKY_ARMS}\n{WS_PLUGIN_ARMS}"));
    ok(&e, &["plugin", "add", "flaky", "--", s(&plug)]);
    ok(&e, &["ws", "init", "w"]);

    // A crashed acquire parks the host as `unknown`; acquiring the same name again is refused.
    refused(
        &e,
        &["host", "acquire", "h2", "--plugin", "flaky"],
        1,
        "EFFECT_OUTCOME_UNKNOWN",
    );
    refused(
        &e,
        &["host", "acquire", "h2", "--plugin", "flaky"],
        2,
        "HOST_EXISTS",
    );
    let r = ok(
        &e,
        &[
            "sql",
            "SELECT COUNT(*) AS n FROM effects WHERE method = 'host.acquire' AND subject_id = 'h2'",
        ],
    );
    assert_eq!(r.data()["rows"][0]["n"], 1, "no second acquire was spawned");

    // --base-sha must be a full object id.
    let sha = "a".repeat(40);
    let r = run_bin(
        &e,
        &[
            "workspace",
            "prepare",
            "--ws",
            "w",
            "--plugin",
            "flaky",
            "--repo",
            "/srv/repo",
            "--base-sha",
            "main",
        ],
    );
    assert_eq!(r.code, 1, "{}", r.raw);
    assert_eq!(r.err_code(), "INVALID_INPUT");

    // A crashed prepare leaves a `pending` workspace whose path is NOT the source repo.
    refused(
        &e,
        &[
            "workspace",
            "prepare",
            "--ws",
            "w",
            "--plugin",
            "flaky",
            "--repo",
            "/srv/repo",
            "--base-sha",
            &sha,
        ],
        1,
        "EFFECT_OUTCOME_UNKNOWN",
    );
    let r = ok(&e, &["workspace", "list", "--ws", "w"]);
    let w = &r.data()["workspaces"][0];
    assert_eq!(w["state"], "pending");
    assert_eq!(w["path"], "");
    let wid = str_of(&w["id"]);
    let r = refused(
        &e,
        &["workspace", "remove", &wid],
        2,
        "WORKSPACE_NOT_ACTIVE",
    );
    assert!(
        r.json["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("--force --reason"),
        "expected pending refusal hint, got: {}",
        r.json
    );

    // While the crashed prepare effect is still unknown, even --force is refused.
    refused(
        &e,
        &[
            "workspace",
            "remove",
            &wid,
            "--force",
            "--reason",
            "cleanup",
        ],
        2,
        "EFFECT_UNRESOLVED",
    );

    // Once the prepare effect is resolved (not_applied), workspace is already marked removed,
    // and removing an already-removed workspace even with --force is still refused.
    let eids = ok(
        &e,
        &[
            "sql",
            "SELECT effect_id FROM effects WHERE method = 'workspace.prepare'",
        ],
    );
    let prepare_eid = str_of(&eids.data()["rows"][0]["effect_id"]);
    ok(
        &e,
        &[
            "effect",
            "resolve",
            &prepare_eid,
            "--not-applied",
            "--reason",
            "crashed before creating worktree",
        ],
    );
    refused(
        &e,
        &["workspace", "remove", &wid, "--force", "--reason", "retry"],
        2,
        "WORKSPACE_NOT_ACTIVE",
    );

    // A stuck pending workspace with no unresolved effects requires --reason with --force,
    // then transitions to removed with effect_id: null and logs a mutation event.
    let conn = rusqlite::Connection::open(&e.db).unwrap();
    let stuck_wid = "00000000-0000-0000-0000-000000000099";
    let tx = conn.unchecked_transaction().unwrap();
    mu3::ops::workspace_upsert_pending(
        &tx,
        "w",
        &mu3::ops::WorkspaceInput {
            id: Some(stuck_wid),
            host_id: None,
            plugin_name: Some("flaky"),
            path: "",
            branch: None,
            base_sha: Some(&sha),
        },
    )
    .unwrap();
    tx.commit().unwrap();

    refused(
        &e,
        &["workspace", "remove", stuck_wid, "--force"],
        2,
        "REASON_REQUIRED",
    );
    let r = ok(
        &e,
        &[
            "workspace",
            "remove",
            stuck_wid,
            "--force",
            "--reason",
            "node vanished",
        ],
    );
    assert_eq!(r.data()["workspace"]["state"], "removed");
    assert!(r.data()["effect_id"].is_null());
    let ev = ok(
        &e,
        &[
            "sql",
            "SELECT kind, body FROM events WHERE kind = 'mutation' AND body LIKE '%force-removed from pending%'",
        ],
    );
    assert_eq!(ev.data()["rows"].as_array().unwrap().len(), 1);
}

#[test]
fn dry_run_is_never_cached_in_request_receipts() {
    let e = env();
    ok(&e, &["ws", "init", "dr"]);
    ok(
        &e,
        &["unit", "add", "--ws", "dr", "a", "A", "--kind", "finding"],
    );
    // (this dry run is refused with exit 2; a refused one must not be cached either)
    refused(
        &e,
        &["--request-id", "dry-1", "ws", "close", "dr", "--dry-run"],
        2,
        "CLOSE_GUARD",
    );
    let r = run_bin(
        &e,
        &[
            "--request-id",
            "dry-2",
            "unit",
            "state",
            "--ws",
            "dr",
            "a",
            "done",
            "--dry-run",
        ],
    );
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["would_pass"], true);
    let r = ok(&e, &["sql", "SELECT COUNT(*) AS n FROM request_receipts"]);
    assert_eq!(
        r.data()["rows"][0]["n"],
        0,
        "dry runs must not be replayed from the receipt cache"
    );
}

#[test]
fn plugin_reconcile_repairs_settled_effects_but_never_clobbers_newer_hosts() {
    let e = env();
    let plug = write_plugin(&e, "flaky", FLAKY_ARMS);
    ok(&e, &["plugin", "add", "flaky", "--", s(&plug)]);
    let r = refused(
        &e,
        &["host", "acquire", "h5", "--plugin", "flaky"],
        1,
        "EFFECT_OUTCOME_UNKNOWN",
    );
    let eff = str_of(&r.json["error"]["details"]["effect_id"]);

    // The effect was settled as applied earlier (e.g. a crash before the subject was repaired).
    let db = rusqlite::Connection::open(&e.db).unwrap();
    db.execute(
        "UPDATE effects SET status = 'applied', result_json = '{\"host_ref\":\"h-late\",\"meta\":{}}' WHERE effect_id = ?1",
        [&eff],
    )
    .unwrap();
    let r = ok(&e, &["plugin", "reconcile", &eff]);
    assert!(
        r.data()["repaired"].as_str().unwrap().contains("ready"),
        "{}",
        r.raw
    );
    let hosts = ok(&e, &["host", "list"]);
    assert_eq!(hosts.data()["hosts"][0]["host_ref"], "h-late");

    // A newer `ready` incarnation with a different ref is not touched by the stale effect.
    db.execute(
        "UPDATE hosts SET host_ref = 'h-newer', state = 'ready' WHERE name = 'h5'",
        [],
    )
    .unwrap();
    let r = ok(&e, &["plugin", "reconcile", &eff]);
    assert!(r.data()["repaired"].is_null(), "{}", r.raw);
    let hosts = ok(&e, &["host", "list"]);
    assert_eq!(hosts.data()["hosts"][0]["host_ref"], "h-newer");
}

#[test]
fn guide_returns_cheatsheet_without_db() {
    let e = env();
    assert!(!e.db.exists());
    let r = ok(&e, &["guide"]);
    let sheet = r.data()["cheatsheet"].as_str().unwrap();
    assert!(sheet.contains("run reserve --ws <WS>"), "{sheet}");
    assert!(sheet.contains("plugin add <NAME>"), "{sheet}");
    assert!(r.data()["commands"].as_array().unwrap().len() >= 40);
    assert_eq!(r.data()["exit_codes"]["5"], "CLI usage / parse error");
    assert!(
        !e.db.exists(),
        "mu3 guide must not create or open the SQLite DB"
    );
    let cmds: Vec<&str> = r.data()["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["command"].as_str().unwrap())
        .collect();
    assert!(
        cmds.contains(&"init") && cmds.contains(&"doctor"),
        "{cmds:?}"
    );
    assert!(
        sheet.contains("init [--harness <LIST>] [--dry-run]"),
        "{sheet}"
    );
    assert!(sheet.contains("doctor [--deep]"), "{sheet}");
}

fn home_with(env: &Env, dirs: &[&str]) -> PathBuf {
    let home = env.root.join("home");
    for d in dirs {
        fs::create_dir_all(home.join(d)).unwrap();
    }
    fs::create_dir_all(&home).unwrap();
    home
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn init_installs_embedded_skills_and_prompts_idempotently() {
    let e = env();
    let home = home_with(&e, &[".pi/agent", ".claude"]);
    let init = |args: &[&str]| {
        let mut a = vec!["init"];
        a.extend_from_slice(args);
        let r = run_bin_in(&e, Some(&home), &a);
        assert_eq!(r.code, 0, "{}", r.raw);
        r
    };

    // Dry run: plans everything, writes nothing.
    let r = init(&["--dry-run"]);
    // shared (15) + pi prompts (6) + claude skill (15) + claude commands (6)
    assert_eq!(r.data()["dry_run"], true);
    assert_eq!(
        r.data()["would_write"].as_array().unwrap().len(),
        42,
        "{}",
        r.raw
    );
    assert_eq!(r.data()["written"].as_array().unwrap().len(), 0);
    assert_eq!(
        r.data()["detected_harnesses"],
        serde_json::json!(["pi", "claude"])
    );
    assert!(!home.join(".agents").exists(), "dry run must not write");
    assert!(!home.join(".claude/skills").exists());

    // Real install.
    let r = init(&[]);
    assert_eq!(
        r.data()["written"].as_array().unwrap().len(),
        42,
        "{}",
        r.raw
    );
    assert_eq!(r.data()["updated"].as_array().unwrap().len(), 0);
    assert_eq!(r.data()["unchanged_count"], 0);
    assert_eq!(r.data()["harnesses"], serde_json::json!(["pi", "claude"]));
    assert!(
        !e.db.exists(),
        "mu3 init must not create or open the SQLite DB"
    );

    let skill = fs::read_to_string(env!("CARGO_MANIFEST_DIR").to_string() + "/skills/mu3/SKILL.md")
        .unwrap();
    for root in [".agents/skills/mu3", ".claude/skills/mu3"] {
        assert_eq!(
            fs::read_to_string(home.join(root).join("SKILL.md")).unwrap(),
            skill
        );
        let recipes = fs::read_dir(home.join(root).join("recipes"))
            .unwrap()
            .count();
        assert_eq!(recipes, 14, "{root}");
    }
    for dir in [".pi/agent/prompts", ".claude/commands"] {
        let n = fs::read_dir(home.join(dir))
            .unwrap()
            .filter(|f| {
                f.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("mu3-")
            })
            .count();
        assert_eq!(n, 6, "{dir}");
    }
    // Undetected harnesses are left alone; Pi gets prompts only; no stray temp files or hooks.
    assert!(
        !home.join(".codex").exists()
            && !home.join(".muse").exists()
            && !home.join(".grok").exists()
    );
    assert!(!home.join(".pi/agent/skills").exists());
    assert!(!home.join(".claude/settings.json").exists());

    // Second run: nothing to do.
    let r = init(&[]);
    assert_eq!(
        r.data()["written"].as_array().unwrap().len(),
        0,
        "{}",
        r.raw
    );
    assert_eq!(r.data()["updated"].as_array().unwrap().len(), 0);
    assert_eq!(r.data()["unchanged_count"], 42);

    // A drifted file is updated (and only that file); --dry-run reports it as would_update.
    let victim = home.join(".claude/commands/mu3-next.md");
    fs::write(&victim, "stale").unwrap();
    let r = init(&["--dry-run"]);
    assert_eq!(
        strings(&r.data()["would_update"]),
        vec![victim.display().to_string()]
    );
    assert_eq!(fs::read_to_string(&victim).unwrap(), "stale");
    let r = init(&[]);
    assert_eq!(
        strings(&r.data()["updated"]),
        vec![victim.display().to_string()]
    );
    assert_eq!(r.data()["unchanged_count"], 41);

    // Explicit --harness adds harnesses whose config dir does not exist yet.
    let r = init(&["--harness", "codex,muse"]);
    assert_eq!(
        r.data()["harnesses"],
        serde_json::json!(["pi", "claude", "codex", "muse"])
    );
    assert_eq!(
        r.data()["written"].as_array().unwrap().len(),
        15 + 6 + 15 + 6,
        "{}",
        r.raw
    );
    assert!(home.join(".codex/skills/mu3/recipes/brief.md").is_file());
    assert!(home.join(".codex/prompts/mu3-next.md").is_file());
    assert!(home.join(".muse/skills/mu3/SKILL.md").is_file());
    assert!(home.join(".muse/skills/mu3-status/SKILL.md").is_file());
    let muse_status = fs::read_to_string(home.join(".muse/skills/mu3-status/SKILL.md")).unwrap();
    assert!(muse_status.contains("disable-model-invocation: true"));
    let r = run_bin_in(&e, Some(&home), &["init", "--harness", "vim"]);
    assert_eq!(r.code, 1, "{}", r.raw);
    assert!(!e.db.exists());
}

#[test]
fn init_prunes_retired_prompts_and_doctor_flags_them() {
    let e = env();
    let home = home_with(&e, &[".pi/agent", ".claude", ".muse"]);
    let r = run_bin_in(&e, Some(&home), &["init"]);
    assert_eq!(r.code, 0, "{}", r.raw);

    // Seed retired prompts (slash files + Muse prompt-skill dir) and a custom user file.
    let retired_pi = home.join(".pi/agent/prompts/mu3-debug.md");
    let retired_claude = home.join(".claude/commands/mu3-land.md");
    let retired_muse_dir = home.join(".muse/skills/mu3-tournament");
    let custom_claude = home.join(".claude/commands/mu3-custom.md");
    fs::write(&retired_pi, "old debug").unwrap();
    fs::write(&retired_claude, "old land").unwrap();
    fs::create_dir_all(&retired_muse_dir).unwrap();
    fs::write(retired_muse_dir.join("SKILL.md"), "old tournament").unwrap();
    fs::write(&custom_claude, "user prompt").unwrap();

    // Doctor flags the retired prompts and hints `mu3 init`.
    let r = run_bin_in(&e, Some(&home), &["doctor"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["healthy"], false, "{}", r.raw);
    let issues = r.data()["issues"].as_array().unwrap();
    assert!(
        issues.iter().any(|i| i["code"] == "HARNESS_ASSETS_RETIRED"),
        "{}",
        r.raw
    );
    let harness_check = r.data()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "harness_assets")
        .unwrap();
    assert_eq!(harness_check["detail"]["retired"], 3, "{}", r.raw);

    // Dry-run plans removal without deleting anything.
    let r = run_bin_in(&e, Some(&home), &["init", "--dry-run"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(
        strings(&r.data()["would_remove"]),
        vec![
            retired_pi.display().to_string(),
            retired_claude.display().to_string(),
            retired_muse_dir.display().to_string(),
        ]
    );
    assert!(retired_pi.exists() && retired_claude.exists() && retired_muse_dir.exists());

    // Real init removes only the retired paths and preserves custom user files.
    let r = run_bin_in(&e, Some(&home), &["init"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(
        strings(&r.data()["removed"]),
        vec![
            retired_pi.display().to_string(),
            retired_claude.display().to_string(),
            retired_muse_dir.display().to_string(),
        ]
    );
    assert!(!retired_pi.exists());
    assert!(!retired_claude.exists());
    assert!(!retired_muse_dir.exists());
    assert_eq!(fs::read_to_string(&custom_claude).unwrap(), "user prompt");

    // Doctor is healthy again.
    let r = run_bin_in(&e, Some(&home), &["doctor"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["healthy"], true, "{}", r.raw);
}

#[test]
fn init_without_any_harness_installs_shared_skill_and_hints_all() {
    let e = env();
    let home = home_with(&e, &[]);
    let r = run_bin_in(&e, Some(&home), &["init"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["detected_harnesses"], serde_json::json!([]));
    assert_eq!(r.data()["written"].as_array().unwrap().len(), 15);
    assert!(home.join(".agents/skills/mu3/SKILL.md").is_file());
    assert_eq!(
        r.json["next"][0]["argv"],
        serde_json::json!(["mu3", "init", "--harness", "all"])
    );
}

#[test]
fn doctor_reports_healthy_and_detects_tampered_plugin_and_missing_skills() {
    let e = env();
    let home = home_with(&e, &[]);
    let doctor = |deep: bool| {
        let args: &[&str] = if deep {
            &["doctor", "--deep"]
        } else {
            &["doctor"]
        };
        let r = run_bin_in(&e, Some(&home), args);
        assert_eq!(r.code, 0, "{}", r.raw);
        r
    };
    let issue_codes = |r: &Res| -> Vec<String> {
        r.data()["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["code"].as_str().unwrap().to_string())
            .collect()
    };

    // No skills installed yet.
    let r = doctor(true);
    assert_eq!(r.data()["healthy"], false, "{}", r.raw);
    assert_eq!(issue_codes(&r), vec!["SKILLS_MISSING"]);
    assert_eq!(r.data()["issues"][0]["check"], "skills");
    assert_eq!(
        r.json["next"][0]["argv"],
        serde_json::json!(["mu3", "init"])
    );
    let names: Vec<&str> = r.data()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "git",
            "db",
            "repos",
            "plugins",
            "effects",
            "runs",
            "human_needed",
            "skills",
            "harness_assets",
            "mu_conflicts",
        ]
    );

    // After init the deep check is clean.
    assert_eq!(run_bin_in(&e, Some(&home), &["init"]).code, 0);
    let r = doctor(true);
    assert_eq!(r.data()["healthy"], true, "{}", r.raw);
    assert_eq!(r.data()["issues"].as_array().unwrap().len(), 0);
    assert_eq!(r.json["next"].as_array().unwrap().len(), 0);
    let db_check = &r.data()["checks"][1];
    assert_eq!(db_check["detail"]["user_version"], 1);
    assert_eq!(db_check["detail"]["quick_check"], "ok");
    assert_eq!(db_check["detail"]["foreign_key_violations"], 0);

    // An outdated SKILL.md is reported too.
    let skill = home.join(".agents/skills/mu3/SKILL.md");
    fs::write(&skill, "old").unwrap();
    assert_eq!(issue_codes(&doctor(false)), vec!["SKILLS_OUTDATED"]);
    assert_eq!(run_bin_in(&e, Some(&home), &["init"]).code, 0);

    // Per-harness assets when a config dir exists without harness-specific init.
    let e2 = env();
    let home_claude = home_with(&e2, &[".claude"]);
    let r = run_bin_in(&e2, Some(&home_claude), &["doctor"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["healthy"], false, "{}", r.raw);
    assert_eq!(
        issue_codes(&r),
        vec![
            "SKILLS_MISSING".to_string(),
            "HARNESS_ASSETS_INCOMPLETE".to_string()
        ]
    );
    assert_eq!(run_bin_in(&e2, Some(&home_claude), &["init"]).code, 0);
    let r = run_bin_in(&e2, Some(&home_claude), &["doctor"]);
    assert_eq!(r.data()["healthy"], true, "{}", r.raw);
    fs::write(home_claude.join(".claude/commands/mu3-next.md"), "stale").unwrap();
    assert_eq!(
        issue_codes(&run_bin_in(&e2, Some(&home_claude), &["doctor"])),
        vec!["HARNESS_ASSETS_OUTDATED"]
    );

    // A registered plugin whose executable is tampered with.
    let plug = write_plugin(&e, "fake", GOOD_ARMS);
    ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    let r = doctor(false);
    assert_eq!(r.data()["healthy"], true, "{}", r.raw);
    assert_eq!(r.data()["checks"][3]["detail"]["count"], 1);

    let mut f = fs::OpenOptions::new().append(true).open(&plug).unwrap();
    f.write_all(b"\n# tampered\n").unwrap();
    drop(f);
    let r = doctor(false);
    assert_eq!(r.data()["healthy"], false, "{}", r.raw);
    assert_eq!(issue_codes(&r), vec!["PLUGIN_DIGEST_CHANGED"]);
    assert_eq!(r.data()["issues"][0]["details"]["plugin"], "fake");
    let canonical = fs::canonicalize(&plug).unwrap();
    let argv: Vec<&str> = r.json["next"][0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(
        argv,
        vec!["mu3", "plugin", "add", "fake", "--update", "--", s(&plug)]
    );
    assert_eq!(
        r.data()["issues"][0]["details"]["path"],
        canonical.display().to_string()
    );

    // The hint repairs it.
    ok(&e, &["plugin", "add", "fake", "--update", "--", s(&plug)]);
    assert_eq!(doctor(true).data()["healthy"], true);
}

#[test]
fn doctor_flags_unknown_effects_and_stuck_runs_and_counts_human_needed() {
    let e = env();
    let home = home_with(&e, &[]);
    assert_eq!(run_bin_in(&e, Some(&home), &["init"]).code, 0);
    let plug = write_plugin(&e, "flaky", FLAKY_ARMS);
    ok(&e, &["plugin", "add", "flaky", "--", s(&plug)]);
    // 1. A crashing plugin leaves an `unknown` effect behind.
    let r = run_bin(
        &e,
        &[
            "--request-id",
            "rq-acq",
            "host",
            "acquire",
            "h2",
            "--plugin",
            "flaky",
        ],
    );
    assert_eq!(r.code, 1, "{}", r.raw);

    // 2. An unresolved human_needed event and a run in `unknown` status.
    ok(&e, &["ws", "init", "doc-ws"]);
    ok(&e, &["unit", "add", "--ws", "doc-ws", "u1", "Work"]);
    ok(
        &e,
        &[
            "log",
            "add",
            "--ws",
            "doc-ws",
            "--kind",
            "human_needed",
            "--body",
            "approve deploy",
        ],
    );
    let run = ok(&e, &["run", "reserve", "--ws", "doc-ws", "--unit", "u1"]);
    let rid = str_of(&run.data()["run"]["id"]);
    ok(&e, &["run", "settle", &rid, "--status", "unknown"]);

    let r = run_bin_in(&e, Some(&home), &["doctor"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["healthy"], false, "{}", r.raw);
    let codes: Vec<&str> = r.data()["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"EFFECTS_UNRESOLVED"), "{}", r.raw);
    assert!(codes.contains(&"RUNS_UNRESOLVED"), "{}", r.raw);
    assert_eq!(r.data()["checks"][4]["detail"]["unknown"], 1);
    assert_eq!(r.data()["checks"][5]["detail"]["unknown"], 1);
    assert_eq!(r.data()["checks"][6]["detail"]["unresolved"], 1);
    let argv = r.json["next"][0]["argv"].as_array().unwrap();
    assert_eq!(
        &argv[..3],
        &[
            serde_json::json!("mu3"),
            serde_json::json!("plugin"),
            serde_json::json!("reconcile")
        ]
    );
}

#[test]
fn doctor_warns_non_destructively_on_mu_hooks_and_ignores_muzzle() {
    let e = env();
    let home = home_with(&e, &[".claude", ".pi/agent"]);
    assert_eq!(run_bin_in(&e, Some(&home), &["init"]).code, 0);

    // Sibling mu-crew packages (muzzle, museum, murmur, mule) must NOT trigger a warning.
    let claude_path = home.join(".claude/settings.json");
    let pi_path = home.join(".pi/agent/settings.json");
    let safe_claude = r#"{"hooks":{"PreToolUse":[{"command":"muzzle hook"}]}}"#;
    let safe_pi = r#"{"packages":["npm:@mu-crew/museum","npm:@mu-crew/muzzle","npm:@mu-crew/murmur","npm:@mu-crew/mule"]}"#;
    fs::write(&claude_path, safe_claude).unwrap();
    fs::write(&pi_path, safe_pi).unwrap();
    let r = run_bin_in(&e, Some(&home), &["doctor"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["healthy"], true, "{}", r.raw);
    assert_eq!(
        r.data()["warnings"].as_array().unwrap().len(),
        0,
        "{}",
        r.raw
    );

    // Terminal `mu` Stop hook + Pi `@mu-crew/mu` produce a non-destructive warning (still healthy).
    let mu_claude = r#"{"hooks":{"Stop":[{"command":"mu hook stop"}]}}"#;
    let mu_pi = r#"{"packages":["npm:@mu-crew/mu","npm:@mu-crew/museum"]}"#;
    fs::write(&claude_path, mu_claude).unwrap();
    fs::write(&pi_path, mu_pi).unwrap();
    let r = run_bin_in(&e, Some(&home), &["doctor"]);
    assert_eq!(r.code, 0, "{}", r.raw);
    assert_eq!(r.data()["healthy"], true, "{}", r.raw);
    let warns = r.data()["warnings"].as_array().unwrap();
    assert_eq!(warns.len(), 1, "{}", r.raw);
    assert_eq!(warns[0]["code"], "MU_HOOKS_OR_EXTENSION_DETECTED");
    assert_eq!(warns[0]["details"]["detected"].as_array().unwrap().len(), 2);
    // Verify non-destructive: files untouched.
    assert_eq!(fs::read_to_string(&claude_path).unwrap(), mu_claude);
    assert_eq!(fs::read_to_string(&pi_path).unwrap(), mu_pi);
}

#[test]
fn workspace_lifecycle_seam_enforcement_and_host_drain_guard() {
    let e = env();
    let repo = init_repo(&e);
    let base_sha = git(&repo, &["rev-parse", "HEAD"]);
    ok(&e, &["ws", "init", "rw", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "rw", "t1", "Remote task"]);

    // Plugin without `workspace` seam is rejected before spawning.
    let host_only = e.root.join("host-only.sh");
    fs::write(
        &host_only,
        r#"#!/bin/sh
read -r line
id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocol":1,"name":"ho","version":"0.1","seams":{"host":{"harnesses":["*"],"idempotent_effects":true}}}}\n' "$id"
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&host_only, fs::Permissions::from_mode(0o700)).unwrap();
    }
    ok(&e, &["plugin", "add", "ho", "--", s(&host_only)]);
    refused(
        &e,
        &[
            "workspace",
            "prepare",
            "--ws",
            "rw",
            "--plugin",
            "ho",
            "--repo",
            "git@example:repo.git",
            "--base-sha",
            &base_sha,
        ],
        2,
        "SEAM_NOT_DECLARED",
    );

    // Full remote workspace prepare -> status -> draining host refusal -> remove.
    let plug = write_plugin(&e, "good", GOOD_ARMS);
    ok(&e, &["plugin", "add", "good", "--", s(&plug)]);
    ok(&e, &["host", "acquire", "h1", "--plugin", "good"]);
    let ws = ok(
        &e,
        &[
            "workspace",
            "prepare",
            "--ws",
            "rw",
            "--plugin",
            "good",
            "--host",
            "h1",
            "--repo",
            "git@example:repo.git",
            "--base-sha",
            &base_sha,
        ],
    );
    let wid = str_of(&ws.data()["workspace"]["id"]);
    assert_eq!(ws.data()["workspace"]["state"], "active");

    let st = ok(&e, &["workspace", "status", &wid]);
    assert_eq!(
        st.data()["observed"]["head_sha"],
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(st.data()["observed"]["dirty"], false);

    // Draining a host refuses new runs.
    ok(&e, &["host", "drain", "h1"]);
    refused(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "rw",
            "--unit",
            "t1",
            "--host",
            "h1",
            "--workspace-id",
            &wid,
        ],
        2,
        "HOST_NOT_READY",
    );

    let rm = ok(&e, &["workspace", "remove", &wid]);
    assert_eq!(rm.data()["workspace"]["state"], "removed");
}

#[test]
fn ws_init_refuses_shallow_repo_and_doctor_checks_repos() {
    let e = env();
    let origin = e.root.join("origin");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-b", "main"]);
    fs::write(origin.join("a.txt"), "1\n").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "c1"]);
    fs::write(origin.join("b.txt"), "2\n").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "c2"]);

    let shallow = e.root.join("shallow");
    let url = format!("file://{}", origin.display());
    git(
        &e.root,
        &["clone", "--depth", "1", &url, shallow.to_str().unwrap()],
    );

    // ws init fails early with SHALLOW_REPO instead of waiting for land check.
    refused(
        &e,
        &["ws", "init", "sh-ws", "--repo", s(&shallow)],
        2,
        "SHALLOW_REPO",
    );

    // After unshallowing, ws init succeeds and doctor reports repos ok.
    git(&shallow, &["fetch", "--unshallow"]);
    ok(&e, &["ws", "init", "sh-ws", "--repo", s(&shallow)]);
    ok(&e, &["ws", "init", "shared", "--repo", s(&shallow)]);
    let home = home_with(&e, &[]);
    assert_eq!(run_bin_in(&e, Some(&home), &["init"]).code, 0);
    let (doc, calls) = count_git_calls(&e, Some(&home), &["doctor"]);
    assert_eq!(doc.code, 0, "{}", doc.raw);
    assert_eq!(doc.data()["healthy"], true, "{}", doc.raw);
    assert_eq!(doc.data()["checks"][2]["name"], "repos");
    assert_eq!(
        doc.data()["checks"][2]["detail"],
        serde_json::json!({
            "checked": 2, "complete": 2, "issues": 0
        })
    );
    assert!(
        calls <= 5,
        "doctor spawned {calls} Git processes for one shared repo"
    );
}

fn settled_work(e: &Env, repo: &Path, ws: &str, unit: &str) -> (String, String) {
    let wt = add_worktree(e, repo, unit, unit);
    ok(e, &["unit", "add", "--ws", ws, unit, unit]);
    let r = ok(e, &["run", "reserve", "--ws", ws, "--unit", unit]);
    let run = str_of(&r.data()["run"]["id"]);
    ok(e, &["run", "bind", &run, "--worktree", s(&wt)]);
    let head = commit_file(&wt, &format!("{unit}.txt"), unit);
    ok(e, &["run", "settle", &run, "--status", "done"]);
    (run, head)
}

#[test]
fn land_check_close_refuses_a_target_that_moves_after_the_first_proof() {
    let e = env();
    let repo = init_repo(&e);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    ok(&e, &["ws", "init", "race", "--repo", s(&repo)]);
    let (_, head) = settled_work(&e, &repo, "race", "work");
    git(&repo, &["merge", "--ff-only", &head]);

    let (r, _) = run_with_git_wrapper(
        &e,
        None,
        r#"
git_cmd=$MU3_TEST_REAL_GIT
"$git_cmd" "$@" || exit $?
while [ "$#" -gt 0 ]; do
    case "$1" in
        -C) repo=$2; shift ;;
        merge-base)
            if [ "$2" = "--is-ancestor" ]; then
                "$git_cmd" -C "$repo" update-ref refs/heads/main "$3^"
            fi
            break ;;
    esac
    shift
done
"#,
        &[
            "land", "check", "--ws", "race", "work", "--record", "--close",
        ],
    );
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), base);
    assert_eq!(r.err_code(), "CLOSE_GUARD", "{}", r.raw);
    assert_eq!(r.violation_codes(), ["LANDING_NOT_SOLID"]);
    let after = ok(&e, &["land", "check", "--ws", "race", "work"]);
    assert!(after.data()["last_recorded"].is_null(), "{}", after.raw);
}

#[test]
fn ws_close_batches_direct_merges_and_checks_every_other_landing() {
    let e = env();
    let repo = init_repo(&e);
    let ws = "batch";
    ok(&e, &["ws", "init", ws, "--repo", s(&repo)]);

    const DIRECT: usize = 12;
    for i in 0..DIRECT {
        let unit = format!("direct-{i}");
        let (_, head) = settled_work(&e, &repo, ws, &unit);
        git(&repo, &["merge", "--no-ff", "-m", &unit, &head]);
        ok(&e, &["unit", "state", "--ws", ws, &unit, "done"]);
    }
    let (direct, direct_calls) = count_git_calls(&e, None, &["ws", "close", ws, "--dry-run"]);
    assert_eq!(direct.data()["would_pass"], true, "{}", direct.raw);

    let base = git(&repo, &["rev-parse", "HEAD"]);
    let (_, source) = settled_work(&e, &repo, ws, "squashed");
    git(&repo, &["merge", "--squash", &source]);
    git(&repo, &["commit", "-m", "Squash"]);
    let landed = git(&repo, &["rev-parse", "HEAD"]);
    let recorded = ok(
        &e,
        &[
            "land",
            "record",
            "--ws",
            ws,
            "squashed",
            "--landed-base-sha",
            &base,
            "--landed-sha",
            &landed,
        ],
    );
    assert_eq!(recorded.data()["landing"]["rung"], "attested");
    ok(&e, &["unit", "state", "--ws", ws, "squashed", "done"]);

    let (run, source) = settled_work(&e, &repo, ws, "unlanded");
    ok(
        &e,
        &[
            "unit",
            "state",
            "--ws",
            ws,
            "unlanded",
            "done",
            "--force",
            "--reason",
            "Exercise Close Guard",
        ],
    );
    let check_refusal = || {
        for args in [
            vec!["ws", "close", ws, "--dry-run"],
            vec!["ws", "close", ws],
        ] {
            let error = refused(&e, &args, 2, "CLOSE_GUARD");
            assert_eq!(
                error.json["error"]["details"]["violations"],
                serde_json::json!([{
                    "code": "LANDING_NOT_SOLID",
                    "message": format!("live landing check for unit 'unlanded' run {run} is not solid (landed|attested)"),
                    "details": { "unit": "unlanded", "run": run, "head_sha": source },
                }]),
            );
        }
    };
    check_refusal();

    // Simulate a cleanly observed commit whose object was removed from the local store.
    git(&repo, &["worktree", "remove", s(&e.root.join("unlanded"))]);
    git(&repo, &["branch", "-D", "unlanded"]);
    git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&repo, &["gc", "--prune=now"]);
    let missing = ok(&e, &["land", "check", "--ws", ws, "unlanded"]);
    assert_eq!(
        missing.data()["remote_uncollected"],
        true,
        "{}",
        missing.raw
    );
    check_refusal();

    ok(
        &e,
        &[
            "unit", "state", "--ws", ws, "unlanded", "rejected", "--reason", "Fixture",
        ],
    );
    git(&repo, &["update-ref", "refs/heads/main", &base, &landed]);
    let diverged = refused(&e, &["ws", "close", ws, "--dry-run"], 2, "CLOSE_GUARD");
    assert_eq!(diverged.violation_codes(), ["LANDING_NOT_SOLID"]);
    assert_eq!(
        diverged.json["error"]["details"]["violations"][0]["details"]["unit"],
        "squashed"
    );
    git(&repo, &["update-ref", "refs/heads/main", &landed, &base]);

    fs::rename(repo.join(".git"), repo.join(".git-saved")).unwrap();
    let non_git = refused(&e, &["ws", "close", ws, "--dry-run"], 2, "CLOSE_GUARD");
    let violations = non_git.json["error"]["details"]["violations"]
        .as_array()
        .unwrap();
    assert_eq!(violations.len(), DIRECT + 1);
    assert!(
        violations.iter().all(|v| {
            v["code"] == "LANDING_CHECK_FAILED" && v["details"]["error_code"] == "GIT_ERROR"
        }),
        "{}",
        non_git.raw
    );
    fs::rename(repo.join(".git-saved"), repo.join(".git")).unwrap();

    fs::write(repo.join("untracked.txt"), "dirty checkout").unwrap();
    let closed = ok(&e, &["ws", "close", ws]);
    assert_eq!(closed.data()["closed"], true, "{}", closed.raw);
    assert_eq!(closed.data()["violations"], serde_json::json!([]));
    assert!(
        direct_calls <= DIRECT + 8,
        "ws close spawned {direct_calls} Git processes for {DIRECT} direct merges"
    );
}

#[test]
fn dogfood_workflow_wt_inherit_reobserve_review_hints_land_one_shot_stats_and_status() {
    let e = env();
    let repo = e.root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("f.txt"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);

    ok(&e, &["ws", "init", "df", "--repo", s(&repo)]);
    ok(
        &e,
        &[
            "unit", "add", "--ws", "df", "goal", "Ship", "--kind", "goal",
        ],
    );
    // Inline --before and --after edges in one command each.
    let u1 = ok(
        &e,
        &[
            "unit", "add", "--ws", "df", "u1", "First", "--before", "goal",
        ],
    );
    assert_eq!(u1.data()["edges"].as_array().unwrap().len(), 1);
    let u2 = ok(
        &e,
        &[
            "unit", "add", "--ws", "df", "u2", "Second", "--after", "u1", "--before", "goal",
        ],
    );
    assert_eq!(u2.data()["edges"].as_array().unwrap().len(), 2);

    // Managed worktree add.
    let wt1 = ok(&e, &["wt", "add", "--ws", "df", "u1"]);
    let wt1_path = PathBuf::from(str_of(&wt1.data()["worktree_path"]));
    assert!(wt1_path.is_dir());

    // Reserve + bind without --worktree auto-inherits the managed worktree.
    let r1 = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "df",
            "--unit",
            "u1",
            "--provider",
            "anthropic",
            "--model",
            "claude-opus-5",
        ],
    );
    let r1_id = str_of(&r1.data()["run"]["id"]);
    let b1 = ok(&e, &["run", "bind", &r1_id, "--external-run-id", "ext-1"]);
    assert_eq!(b1.data()["worktree_inherited"], true, "{}", b1.raw);
    assert_eq!(
        b1.data()["run"]["worktree_path"],
        wt1.data()["worktree_path"]
    );
    let orig_base = str_of(&b1.data()["run"]["base_sha"]);

    // Commit in worktree and settle.
    fs::write(wt1_path.join("f.txt"), "v1\n").unwrap();
    git(&wt1_path, &["add", "."]);
    git(&wt1_path, &["commit", "-m", "u1 v1"]);
    let s1 = ok(&e, &["run", "settle", &r1_id, "--status", "done"]);
    let head_v1 = str_of(&s1.data()["run"]["head_sha"]);

    // Review fails -> context-aware next hints include follow-up work run AND finding.
    let rev1 = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "df",
            "--unit",
            "u1",
            "--kind",
            "review",
            "--subject-sha",
            &head_v1,
            "--provider",
            "openai",
            "--model",
            "gpt-6.2-sol",
        ],
    );
    let rev1_id = str_of(&rev1.data()["run"]["id"]);
    let rev1_s = ok(
        &e,
        &[
            "run",
            "settle",
            &rev1_id,
            "--status",
            "done",
            "--verdict",
            "fail",
            "--summary",
            "tiny nit",
        ],
    );
    let hints: Vec<Vec<String>> = rev1_s.json["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            h["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_string())
                .collect()
        })
        .collect();
    assert!(
        hints.iter().any(|a| a.contains(&"reserve".to_string())),
        "expected follow-up work run hint: {hints:?}"
    );
    assert!(
        hints.iter().any(|a| a.contains(&"finding".to_string())),
        "expected finding hint: {hints:?}"
    );

    // Orchestrator applies a small fix directly in the worktree and calls `run reobserve`.
    fs::write(wt1_path.join("f.txt"), "v2\n").unwrap();
    git(&wt1_path, &["add", "."]);
    git(&wt1_path, &["commit", "-m", "u1 small fix"]);
    let reobs = ok(&e, &["run", "reobserve", &r1_id]);
    assert_eq!(reobs.data()["changed"], true, "{}", reobs.raw);
    assert_eq!(reobs.data()["previous_head_sha"], head_v1);
    assert_eq!(reobs.data()["run"]["base_sha"], orig_base);
    let head_v2 = str_of(&reobs.data()["run"]["head_sha"]);
    assert_ne!(head_v1, head_v2);

    // Follow-up review passes on head_v2.
    let rev2 = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "df",
            "--unit",
            "u1",
            "--kind",
            "review",
            "--subject-sha",
            &head_v2,
            "--provider",
            "openai",
            "--model",
            "gpt-6.2-sol",
        ],
    );
    let rev2_id = str_of(&rev2.data()["run"]["id"]);
    ok(
        &e,
        &[
            "run",
            "settle",
            &rev2_id,
            "--status",
            "done",
            "--verdict",
            "pass",
        ],
    );

    // wt rm refuses while unlanded; land check --record --close refuses before merge.
    refused(
        &e,
        &["wt", "rm", "--ws", "df", "u1"],
        2,
        "WORKTREE_UNLANDED",
    );
    refused(
        &e,
        &["land", "check", "--ws", "df", "u1", "--record", "--close"],
        2,
        "NOT_LANDED",
    );

    // Fast-forward merge onto main, then one-shot `land check --record --close`.
    git(&repo, &["merge", "--ff-only", &head_v2]);
    let before = ok(&e, &["land", "check", "--ws", "df", "u1"]);
    let (lc, calls) = count_git_calls(
        &e,
        None,
        &["land", "check", "--ws", "df", "u1", "--record", "--close"],
    );
    assert_eq!(lc.code, 0, "{}", lc.raw);
    assert_eq!(lc.data()["check"], before.data()["check"]);
    assert_eq!(lc.data()["landing"], lc.data()["last_recorded"]);
    assert_eq!(lc.data()["solid"], true, "{}", lc.raw);
    assert_eq!(lc.data()["closed"], true, "{}", lc.raw);
    assert_eq!(lc.data()["unit_state"], "done", "{}", lc.raw);
    assert!(
        calls <= 8,
        "land check --record --close spawned {calls} Git processes"
    );

    // wt prune --dry-run reports u1 removable, then wt prune removes it.
    let pd = ok(&e, &["wt", "prune", "--ws", "df", "--dry-run"]);
    assert_eq!(pd.data()["removed"].as_array().unwrap().len(), 1);
    assert!(wt1_path.is_dir());
    let pr = ok(&e, &["wt", "prune", "--ws", "df"]);
    assert_eq!(pr.data()["removed"].as_array().unwrap().len(), 1);
    assert!(!wt1_path.exists());

    // ws stats reports review rounds, first-pass rate (0.0 since round 1 failed), models, landings.
    let st = ok(&e, &["ws", "stats", "df"]);
    assert_eq!(st.data()["reviews"]["total"], 2, "{}", st.raw);
    assert_eq!(st.data()["reviews"]["pass"], 1);
    assert_eq!(st.data()["reviews"]["fail"], 1);
    assert_eq!(st.data()["reviews"]["first_pass_units"], 0);
    assert_eq!(st.data()["landings"]["solid_units"], 1);
    assert!(!st.data()["models"].as_array().unwrap().is_empty());

    // Progressive-disclosure `mu3 status`: default is compact with counts, units, sections, and drilldown hints.
    let ov = ok(&e, &["status", "--ws", "df"]);
    assert!(ov.data()["counts"].is_object(), "{}", ov.raw);
    assert!(ov.data()["units"].is_array(), "{}", ov.raw);
    assert!(ov.data()["sections"].is_object(), "{}", ov.raw);
    assert!(
        ov.data()["runs"].is_null(),
        "default status must not dump full runs"
    );
    let ov_hints: Vec<Vec<String>> = ov.json["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            h["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_string())
                .collect()
        })
        .collect();
    assert!(
        ov_hints
            .iter()
            .any(|a| a == &["mu3", "status", "--ws", "df", "--section", "runs"]),
        "expected drilldown hint for runs: {ov_hints:?}"
    );

    // Targeted `--section dag` and `--section runs` return only requested chunks.
    let dag = ok(&e, &["status", "--ws", "df", "--section", "dag"]);
    assert_eq!(dag.data()["edges"].as_array().unwrap().len(), 3);
    assert!(dag.data()["runs"].is_null());
    let runs_sec = ok(&e, &["status", "--ws", "df", "--section", "runs"]);
    assert_eq!(runs_sec.data()["runs"].as_array().unwrap().len(), 3);
    assert!(runs_sec.data()["edges"].is_null());
}

#[test]
fn audit_regressions_wt_reobserve_land_stats_and_doctor() {
    let e = env();
    let repo = e.root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("f.txt"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);

    ok(&e, &["ws", "init", "ar", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "ar", "u1", "Code unit"]);
    ok(&e, &["unit", "add", "--ws", "ar", "u2", "Open blocker"]);
    ok(
        &e,
        &["unit", "add", "--ws", "ar", "../../../esc", "Escaped id"],
    );

    // f7: path traversal refused in wt add.
    refused(
        &e,
        &["wt", "add", "--ws", "ar", "../../../esc"],
        2,
        "UNSAFE_WORKTREE_PATH",
    );

    // f13: option injection via --from=--no-checkout refused.
    refused(
        &e,
        &["wt", "add", "--ws", "ar", "u1", "--from=--no-checkout"],
        1,
        "INVALID_INPUT",
    );

    // f1 + f5: wt add --dir with custom path doesn't promise auto-pickup.
    let custom_dir = e.root.join("custom-wt");
    let cwt = ok(
        &e,
        &["wt", "add", "--ws", "ar", "u2", "--dir", s(&custom_dir)],
    );
    assert!(custom_dir.is_dir());
    let why = cwt.json["next"][0]["why"].as_str().unwrap();
    assert!(
        why.contains("--worktree"),
        "expected explicit --worktree hint for --dir: {why}"
    );

    // Create managed worktree for u1.
    let wt1 = ok(&e, &["wt", "add", "--ws", "ar", "u1"]);
    let wt1_path = PathBuf::from(str_of(&wt1.data()["worktree_path"]));

    // Reserve + bind u1, commit v1, settle.
    let r1 = ok(&e, &["run", "reserve", "--ws", "ar", "--unit", "u1"]);
    let r1_id = str_of(&r1.data()["run"]["id"]);
    ok(&e, &["run", "bind", &r1_id, "--external-run-id", "e1"]);
    // f4: reobserve on running (non-done) work run refuses with RUN_NOT_DONE before observing.
    refused(&e, &["run", "reobserve", &r1_id], 2, "RUN_NOT_DONE");

    fs::write(wt1_path.join("f.txt"), "v1\n").unwrap();
    git(&wt1_path, &["add", "."]);
    git(&wt1_path, &["commit", "-m", "v1"]);
    let s1 = ok(&e, &["run", "settle", &r1_id, "--status", "done"]);
    let head_v1 = str_of(&s1.data()["run"]["head_sha"]);

    // f4: reobserve with mismatched --worktree refuses WORKTREE_MISMATCH.
    refused(
        &e,
        &["run", "reobserve", &r1_id, "--worktree", s(&custom_dir)],
        2,
        "WORKTREE_MISMATCH",
    );

    // f4: reobserve on a review run refuses REOBSERVE_NOT_WORK (not NO_WORKTREE).
    let rev = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "ar",
            "--unit",
            "u1",
            "--kind",
            "review",
            "--subject-sha",
            &head_v1,
        ],
    );
    let rev_id = str_of(&rev.data()["run"]["id"]);
    refused(&e, &["run", "reobserve", &rev_id], 2, "REOBSERVE_NOT_WORK");
    ok(
        &e,
        &[
            "run",
            "settle",
            &rev_id,
            "--status",
            "done",
            "--verdict",
            "pass",
        ],
    );

    // f14: standalone (unit-less) review does not inflate avg_rounds_per_unit.
    let srev = ok(&e, &["run", "reserve", "--ws", "ar", "--kind", "review"]);
    let srev_id = str_of(&srev.data()["run"]["id"]);
    ok(
        &e,
        &[
            "run",
            "settle",
            &srev_id,
            "--status",
            "done",
            "--verdict",
            "pass",
        ],
    );
    let st = ok(&e, &["ws", "stats", "ar"]);
    assert_eq!(st.data()["reviews"]["total"], 2, "{}", st.raw);
    assert_eq!(
        st.data()["reviews"]["avg_rounds_per_unit"],
        1.0,
        "{}",
        st.raw
    );

    // f5: remote_loop run must not inherit a local worktree path.
    let rr = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "ar",
            "--unit",
            "u1",
            "--placement",
            "remote_loop",
        ],
    );
    let rr_id = str_of(&rr.data()["run"]["id"]);
    let rrb = ok(&e, &["run", "bind", &rr_id, "--external-run-id", "er1"]);
    assert_eq!(rrb.data()["worktree_inherited"], false, "{}", rrb.raw);
    assert!(rrb.data()["run"]["worktree_path"].is_null());
    ok(&e, &["run", "settle", &rr_id, "--status", "cancelled"]);

    // f9: land check --record --close refused by Close Guard (open blocker u2) leaves 0 landings.
    ok(&e, &["unit", "edge", "--ws", "ar", "u2", "u1"]);
    git(&repo, &["merge", "--ff-only", &head_v1]);
    refused(
        &e,
        &["land", "check", "--ws", "ar", "u1", "--record", "--close"],
        2,
        "CLOSE_GUARD",
    );
    let chk_after = ok(&e, &["land", "check", "--ws", "ar", "u1"]);
    assert!(
        chk_after.data()["last_recorded"].is_null(),
        "refused --close must not leave a recorded landing: {}",
        chk_after.raw
    );

    // Record landing for v1, then add a new unlanded commit v2 in wt1:
    // f2: wt rm and wt prune MUST refuse to delete wt1 because v2 is not landed!
    ok(&e, &["land", "check", "--ws", "ar", "u1", "--record"]);
    fs::write(wt1_path.join("f.txt"), "v2-unlanded\n").unwrap();
    git(&wt1_path, &["add", "."]);
    git(&wt1_path, &["commit", "-m", "v2 unlanded"]);
    refused(
        &e,
        &["wt", "rm", "--ws", "ar", "u1"],
        2,
        "WORKTREE_UNLANDED",
    );

    // f3 + f8: wt prune skips unmanaged custom_dir and main repo, and never aborts mid-loop.
    let r_main = ok(&e, &["run", "reserve", "--ws", "ar", "--unit", "u2"]);
    let r_main_id = str_of(&r_main.data()["run"]["id"]);
    ok(
        &e,
        &[
            "run",
            "bind",
            &r_main_id,
            "--external-run-id",
            "em1",
            "--worktree",
            s(&repo),
        ],
    );
    ok(&e, &["run", "settle", &r_main_id, "--status", "cancelled"]);
    ok(
        &e,
        &[
            "unit", "state", "--ws", "ar", "u2", "rejected", "--reason", "drop",
        ],
    );
    let pr = ok(&e, &["wt", "prune", "--ws", "ar"]);
    assert_eq!(
        pr.data()["removed"].as_array().unwrap().len(),
        0,
        "{}",
        pr.raw
    );
    let reasons: Vec<&str> = pr.data()["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["reason"].as_str().unwrap())
        .collect();
    assert!(reasons.contains(&"main_worktree"), "{reasons:?}");
    assert!(reasons.contains(&"unlanded"), "{reasons:?}");

    // f12: wt rm --force --reason records forced + reason in event meta.
    ok(
        &e,
        &[
            "wt",
            "rm",
            "--ws",
            "ar",
            "u1",
            "--force",
            "--reason",
            "discard v2",
        ],
    );
    let evs = ok(&e, &["log", "list", "--ws", "ar", "--unit", "u1"]);
    let rm_ev = evs.data()["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ev| ev["meta"]["op"] == "wt_rm")
        .expect("wt_rm audit event");
    assert_eq!(rm_ev["meta"]["forced"], true);
    assert_eq!(rm_ev["meta"]["reason"], "discard v2");

    // f11: doctor repos check stays ok:true on non-git repo warning.
    let nongit = e.root.join("plain-dir");
    fs::create_dir_all(&nongit).unwrap();
    ok(&e, &["ws", "init", "ng", "--repo", s(&nongit)]);
    let home = home_with(&e, &[]);
    assert_eq!(run_bin_in(&e, Some(&home), &["init"]).code, 0);
    let doc = run_bin_in(&e, Some(&home), &["doctor"]);
    assert_eq!(doc.data()["healthy"], true, "{}", doc.raw);
    let repos_chk = doc.data()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "repos")
        .unwrap();
    assert_eq!(repos_chk["ok"], true, "{}", doc.raw);
}

fn add_test_host(e: &Env, name: &str) {
    ok(
        e,
        &[
            "host",
            "add",
            name,
            "--plugin",
            "fake",
            "--host-ref",
            "profile",
        ],
    );
}

fn prepare_test_workspace(e: &Env, base: &str, host: Option<&str>) -> String {
    let mut args = vec![
        "workspace",
        "prepare",
        "--ws",
        "w",
        "--base-sha",
        base,
        "--plugin",
        "fake",
        "--repo",
        "remote/repo",
    ];
    if let Some(host) = host {
        args.extend(["--host", host]);
    }
    str_of(&ok(e, &args).data()["workspace"]["id"])
}

#[test]
fn release_does_not_repair_reacquired_host_with_same_ref() {
    let e = env();
    let plug = write_plugin(&e, "fake", GOOD_ARMS);
    ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    add_test_host(&e, "h");
    let effect = str_of(&ok(&e, &["host", "release", "h"]).data()["effect_id"]);
    add_test_host(&e, "h");

    let r = ok(&e, &["plugin", "reconcile", &effect]);
    assert!(r.data()["repaired"].is_null(), "{}", r.raw);
    assert_eq!(
        ok(&e, &["host", "list"]).data()["hosts"][0]["state"],
        "ready"
    );
}

#[test]
fn manual_applied_acquire_can_supply_actual_host_ref() {
    let e = env();
    let arms = FLAKY_ARMS.replace(r#""host_ref":"h-reconciled","#, "");
    let plug = write_plugin(&e, "fake", &arms);
    ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    let r = refused(
        &e,
        &["host", "acquire", "h", "--plugin", "fake"],
        1,
        "EFFECT_OUTCOME_UNKNOWN",
    );
    let effect = str_of(&r.json["error"]["details"]["effect_id"]);

    let failed = refused(
        &e,
        &["plugin", "reconcile", &effect],
        1,
        "PLUGIN_BAD_RESPONSE",
    );
    assert_eq!(
        failed.json["next"][0]["argv"],
        serde_json::json!([
            "mu3",
            "effect",
            "resolve",
            effect,
            "--applied",
            "--host-ref",
            "<ref>",
            "--reason",
            "<why>"
        ])
    );
    refused(
        &e,
        &[
            "effect",
            "resolve",
            &effect,
            "--applied",
            "--reason",
            "verified",
        ],
        2,
        "HOST_REF_REQUIRED",
    );
    let r = ok(
        &e,
        &[
            "effect",
            "resolve",
            &effect,
            "--applied",
            "--host-ref",
            "real-profile",
            "--reason",
            "verified",
        ],
    );
    assert_eq!(r.data()["repaired"], "host 'h' -> ready");
    let hosts = ok(&e, &["host", "list"]);
    assert_eq!(hosts.data()["hosts"][0]["state"], "ready");
    assert_eq!(hosts.data()["hosts"][0]["host_ref"], "real-profile");
}

#[test]
fn host_add_recovers_legacy_applied_acquires_without_a_reference() {
    for (state, result) in [
        (
            "unknown",
            serde_json::json!({"manual": true, "reason": "legacy confirmation"}),
        ),
        ("unknown", serde_json::json!({"meta": {"region": "x"}})),
        ("pending", serde_json::json!({})),
        ("ready", serde_json::json!({"host_ref": ""})),
    ] {
        let e = env();
        let plug = write_plugin(&e, "fake", FLAKY_ARMS);
        ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
        let r = refused(
            &e,
            &["host", "acquire", "h", "--plugin", "fake"],
            1,
            "EFFECT_OUTCOME_UNKNOWN",
        );
        let effect = str_of(&r.json["error"]["details"]["effect_id"]);
        let db = rusqlite::Connection::open(&e.db).unwrap();
        db.execute(
            "UPDATE effects SET status = 'applied', result_json = ?2 WHERE effect_id = ?1",
            [&effect, &result.to_string()],
        )
        .unwrap();
        db.execute("UPDATE hosts SET state = ?1 WHERE name = 'h'", [state])
            .unwrap();

        add_test_host(&e, "h");
        let hosts = ok(&e, &["host", "list"]);
        assert_eq!(hosts.data()["hosts"][0]["state"], "ready");
        assert_eq!(hosts.data()["hosts"][0]["host_ref"], "profile");
        let reconciled = ok(&e, &["plugin", "reconcile", &effect]);
        assert_eq!(reconciled.data()["effect"]["result"], result);
    }
}

#[test]
fn status_rpc_cannot_overwrite_drain() {
    let e = env();
    let arms = GOOD_ARMS.replace(
        r#"host.status"'*)"#,
        r#"host.status"'*)
    "$1" --db "$2" host drain h >/dev/null || exit 3"#,
    );
    let plug = write_plugin(&e, "fake", &arms);
    ok(
        &e,
        &[
            "plugin",
            "add",
            "fake",
            "--",
            s(&plug),
            env!("CARGO_BIN_EXE_mu3"),
            s(&e.db),
        ],
    );
    add_test_host(&e, "h");
    let db = rusqlite::Connection::open(&e.db).unwrap();
    db.execute("UPDATE hosts SET state = 'degraded' WHERE name = 'h'", [])
        .unwrap();

    let r = ok(&e, &["host", "check", "h"]);
    assert_eq!(r.data()["status"]["state"], "ready");
    assert_eq!(r.data()["host"]["state"], "draining");
    assert_eq!(
        ok(&e, &["host", "list"]).data()["hosts"][0]["state"],
        "draining"
    );
}

#[test]
fn release_blocks_new_reservation_during_rpc() {
    let e = env();
    let arms = GOOD_ARMS.replace(
        r#"host.release"'*)"#,
        r#"host.release"'*)
    "$1" --db "$2" run reserve --ws w --host h > "$3""#,
    );
    let plug = write_plugin(&e, "fake", &arms);
    let reply = e.root.join("reserve-result");
    ok(
        &e,
        &[
            "plugin",
            "add",
            "fake",
            "--",
            s(&plug),
            env!("CARGO_BIN_EXE_mu3"),
            s(&e.db),
            s(&reply),
        ],
    );
    ok(&e, &["ws", "init", "w"]);
    add_test_host(&e, "h");
    let r = ok(&e, &["host", "release", "h"]);
    assert_eq!(r.data()["host"]["state"], "released");
    let reserve: Value = serde_json::from_slice(&fs::read(reply).unwrap()).unwrap();
    assert_eq!(reserve["error"]["code"], "HOST_NOT_READY", "{reserve}");
    assert_eq!(ok(&e, &["run", "list", "--ws", "w"]).data()["count"], 0);
}

#[test]
fn unknown_host_release_refusals_point_to_reconciliation() {
    let e = env();
    let arms = r#"  *'"method":"host.release"'*) exit 3 ;;"#;
    let plug = write_plugin(&e, "fake", &format!("{arms}\n{GOOD_ARMS}"));
    ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    ok(&e, &["ws", "init", "w"]);
    add_test_host(&e, "h");

    let failed = refused(&e, &["host", "release", "h"], 1, "EFFECT_OUTCOME_UNKNOWN");
    let effect = str_of(&failed.json["error"]["details"]["effect_id"]);
    let base = "a".repeat(40);
    for args in [
        &["run", "reserve", "--ws", "w", "--host", "h"][..],
        &[
            "workspace",
            "prepare",
            "--ws",
            "w",
            "--base-sha",
            &base,
            "--plugin",
            "fake",
            "--repo",
            "remote/repo",
            "--host",
            "h",
        ][..],
    ] {
        let failed = refused(&e, args, 2, "HOST_NOT_READY");
        assert_eq!(failed.json["error"]["details"]["effect_id"], effect);
        assert_eq!(
            failed.json["next"][0]["argv"],
            serde_json::json!(["mu3", "plugin", "reconcile", effect])
        );
    }
}

#[test]
fn workspace_prepare_never_applies_effect_with_empty_path() {
    let e = env();
    let plug = write_plugin(
        &e,
        "fake",
        r#"  *'"method":"workspace.prepare"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"path":""}}\n' "$id" ;;"#,
    );
    ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    ok(&e, &["ws", "init", "w"]);
    let db = rusqlite::Connection::open(&e.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_empty_prepare BEFORE UPDATE OF status ON effects
         WHEN NEW.method = 'workspace.prepare' AND NEW.status = 'applied'
              AND json_extract(NEW.result_json, '$.path') = ''
         BEGIN SELECT RAISE(ABORT, 'empty path effect marked applied'); END;",
    )
    .unwrap();

    let result = refused(
        &e,
        &[
            "workspace",
            "prepare",
            "--ws",
            "w",
            "--base-sha",
            &"a".repeat(40),
            "--plugin",
            "fake",
            "--repo",
            "remote/repo",
        ],
        1,
        "PLUGIN_BAD_RESPONSE",
    );
    let effect = str_of(&result.json["error"]["details"]["effect_id"]);
    let sql = format!("SELECT status FROM effects WHERE effect_id = '{effect}'");
    assert_eq!(
        ok(&e, &["sql", &sql]).data()["rows"][0]["status"],
        "unknown"
    );
    assert_eq!(
        ok(&e, &["workspace", "list", "--ws", "w"]).data()["workspaces"][0]["state"],
        "pending"
    );
}

#[test]
fn false_removal_replies_do_not_mark_subjects_removed() {
    let e = env();
    let arms = GOOD_ARMS
        .replace(r#""released":true"#, r#""released":false"#)
        .replace(r#""removed":true"#, r#""removed":false"#);
    let plug = write_plugin(&e, "fake", &arms);
    ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    ok(&e, &["ws", "init", "w"]);
    add_test_host(&e, "h");
    let workspace = prepare_test_workspace(&e, &"a".repeat(40), None);
    let results = [
        run_bin(&e, &["host", "release", "h"]),
        run_bin(&e, &["workspace", "remove", &workspace]),
    ];
    for result in &results {
        assert_eq!(result.err_code(), "PLUGIN_BAD_RESPONSE", "{}", result.raw);
        let effect = str_of(&result.json["error"]["details"]["effect_id"]);
        let sql = format!("SELECT status FROM effects WHERE effect_id = '{effect}'");
        assert_eq!(
            ok(&e, &["sql", &sql]).data()["rows"][0]["status"],
            "unknown"
        );
    }
    assert_ne!(
        ok(&e, &["host", "list"]).data()["hosts"][0]["state"],
        "released"
    );
    assert_eq!(
        ok(&e, &["workspace", "list", "--ws", "w"]).data()["workspaces"][0]["state"],
        "active"
    );
}

#[test]
fn run_reserve_checks_host_from_workspace() {
    let e = env();
    let plug = write_plugin(&e, "fake", GOOD_ARMS);
    ok(&e, &["plugin", "add", "fake", "--", s(&plug)]);
    ok(&e, &["ws", "init", "w"]);
    add_test_host(&e, "h");
    let workspace = prepare_test_workspace(&e, &"a".repeat(40), Some("h"));
    let args = ["run", "reserve", "--ws", "w", "--workspace-id", &workspace];
    ok(&e, &args);
    ok(&e, &["host", "drain", "h"]);
    refused(&e, &args, 2, "HOST_NOT_READY");
}

#[test]
fn run_reobserve_uses_local_repo_for_plugin_workspace() {
    let e = env();
    let repo = init_repo(&e);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let first = commit_file(&repo, "first", "first");
    let head = commit_file(&repo, "second", "second");
    let remote = e.root.join("remote-repo");
    git(&e.root, &["clone", s(&repo), s(&remote)]);
    let remote_head = commit_file(&remote, "remote", "remote");
    let observed = e.root.join("observed-head");
    fs::write(&observed, &first).unwrap();
    let arms = GOOD_ARMS
        .replace(
            r#""head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa""#,
            r#""head_sha":"%s""#,
        )
        .replace(
            r#""untracked_count":0}}\n' "$id" ;;"#,
            r#""untracked_count":0}}\n' "$id" "$(cat "$1")" ;;"#,
        );
    let arms = format!(
        r#"{arms}
  *'"method":"link.fetch"'*)
    rev=$(printf '%s' "$line" | sed -n 's/.*"rev":"\([^"]*\)".*/\1/p')
    target=$(printf '%s' "$line" | sed -n 's/.*"target_ref":"\([^"]*\)".*/\1/p')
    git -C "$2" fetch "$3" "$rev:$target" >&2 || exit 3
    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"fetched_sha":"%s"}}}}\n' "$id" "$rev" ;;"#
    );
    let plug = write_plugin(&e, "fake", &arms);
    ok(
        &e,
        &[
            "plugin",
            "add",
            "fake",
            "--",
            s(&plug),
            s(&observed),
            s(&repo),
            s(&remote),
        ],
    );
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    add_test_host(&e, "h");
    let workspace = prepare_test_workspace(&e, &base, Some("h"));
    let r = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "w",
            "--placement",
            "remote-workspace",
            "--workspace-id",
            &workspace,
        ],
    );
    let run = str_of(&r.data()["run"]["id"]);
    ok(&e, &["run", "settle", &run, "--status", "done"]);
    fs::write(&observed, &head).unwrap();

    let r = ok(&e, &["run", "reobserve", &run]);
    assert_eq!(r.data()["previous_head_sha"], first);
    assert_eq!(r.data()["run"]["head_sha"], head);
    assert_eq!(r.data()["changed"], true);

    assert!(!mu3::git::commit_exists(&repo, &remote_head).unwrap());
    fs::write(observed, &remote_head).unwrap();
    let r = ok(&e, &["run", "reobserve", &run]);
    assert_eq!(r.data()["previous_head_sha"], head);
    assert_eq!(r.data()["run"]["head_sha"], remote_head);
    assert_eq!(
        git(&repo, &["rev-parse", &format!("refs/mu3/{run}")]),
        remote_head
    );
}

#[test]
fn run_reobserve_records_plugin_head_without_local_diff() {
    for with_repo in [false, true] {
        let e = env();
        let observed = e.root.join("observed-head");
        let first = "a".repeat(40);
        let second = "b".repeat(40);
        fs::write(&observed, &first).unwrap();
        let status = r#"  *'"method":"workspace.status"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"head_sha":"%s","dirty":false,"untracked_count":0}}\n' "$id" "$(cat "$1")" ;;"#;
        let plug = write_plugin(&e, "fake", &format!("{status}\n{GOOD_ARMS}"));
        ok(&e, &["plugin", "add", "fake", "--", s(&plug), s(&observed)]);
        if with_repo {
            let repo = init_repo(&e);
            ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
        } else {
            ok(&e, &["ws", "init", "w"]);
        }
        let workspace = prepare_test_workspace(&e, &"c".repeat(40), None);
        let reserved = ok(
            &e,
            &["run", "reserve", "--ws", "w", "--workspace-id", &workspace],
        );
        let run = str_of(&reserved.data()["run"]["id"]);
        let settled = ok(&e, &["run", "settle", &run, "--status", "done"]);
        assert!(settled.data()["has_non_empty_diff"].is_null());
        fs::write(&observed, &second).unwrap();

        let reobserved = ok(&e, &["run", "reobserve", &run]);
        assert_eq!(reobserved.data()["previous_head_sha"], first);
        assert_eq!(reobserved.data()["run"]["head_sha"], second);
        assert_eq!(reobserved.data()["changed"], true);
        assert_eq!(
            reobserved.data().get("has_non_empty_diff"),
            Some(&Value::Null)
        );
        let cause = if with_repo {
            "has no host"
        } else {
            "has no --repo"
        };
        assert!(str_of(&reobserved.data()["diff_error"]).contains(cause));
    }
}

#[test]
fn guide_renders_effect_resolve_as_required_choice() {
    let e = env();
    let r = ok(&e, &["guide"]);
    let usage = r.data()["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["command"] == "effect resolve")
        .unwrap()["usage"]
        .as_str()
        .unwrap();
    assert!(usage.contains("<--applied|--not-applied>"), "{usage}");
}

#[test]
fn late_workspace_prepare_reply_preserves_reconciled_workspace() {
    let e = env();
    let entered = e.root.join("entered");
    let resume = e.root.join("resume");
    let arms = r#"  *'"method":"workspace.prepare"'*)
    printf '%s' "$eid" > "$1.tmp"
    mv "$1.tmp" "$1"
    i=0
    while [ ! -f "$2" ] && [ "$i" -lt 500 ]; do
      sleep 0.02
      i=$((i + 1))
    done
    [ -f "$2" ] || exit 3
    printf '{"jsonrpc":"2.0","id":%s,"result":{"path":"/remote/late"}}\n' "$id" ;;
  *'"method":"effect.reconcile"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"state":"applied","result":{"path":"/remote/reconciled"}}}\n' "$id" ;;"#;
    let plug = write_plugin(&e, "fake", arms);
    ok(
        &e,
        &[
            "plugin",
            "add",
            "fake",
            "--",
            s(&plug),
            s(&entered),
            s(&resume),
        ],
    );
    ok(&e, &["ws", "init", "w"]);

    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            refused(
                &e,
                &[
                    "workspace",
                    "prepare",
                    "--ws",
                    "w",
                    "--base-sha",
                    &"a".repeat(40),
                    "--plugin",
                    "fake",
                    "--repo",
                    "remote/repo",
                ],
                2,
                "EFFECT_ALREADY_RESOLVED",
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let effect = loop {
            if let Ok(id) = fs::read_to_string(&entered) {
                break id;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "plugin never entered prepare"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        // Simulate the deadline expiring while the original plugin can still reply.
        let db = rusqlite::Connection::open(&e.db).unwrap();
        db.execute(
            "UPDATE effects SET deadline_at = '2020-01-01T00:00:00.000Z' WHERE effect_id = ?1",
            [&effect],
        )
        .unwrap();
        let reconciled = run_bin(&e, &["plugin", "reconcile", &effect]);
        fs::write(&resume, []).unwrap();
        assert_eq!(reconciled.code, 0, "{}", reconciled.raw);
        worker.join().unwrap()
    });

    let listed = ok(&e, &["workspace", "list", "--ws", "w"]);
    let workspace = &listed.data()["workspaces"][0];
    assert_eq!(workspace["state"], "active");
    assert_eq!(workspace["path"], "/remote/reconciled");
    assert_eq!(
        result.json["error"]["details"]["result"]["path"],
        "/remote/late"
    );
}

#[test]
fn concurrent_workspace_prepare_claims_request_id_once() {
    let e = env();
    let arms = GOOD_ARMS.replace(
        r#"workspace.prepare"'*)"#,
        r#"workspace.prepare"'*)
    "$1" --db "$2" --request-id shared workspace prepare --ws w --base-sha "$3" --plugin fake --repo remote/repo > "$4""#,
    );
    let plug = write_plugin(&e, "fake", &arms);
    let reply = e.root.join("duplicate-result");
    let base = "a".repeat(40);
    ok(
        &e,
        &[
            "plugin",
            "add",
            "fake",
            "--",
            s(&plug),
            env!("CARGO_BIN_EXE_mu3"),
            s(&e.db),
            &base,
            s(&reply),
        ],
    );
    ok(&e, &["ws", "init", "w"]);
    let args = [
        "--request-id",
        "shared",
        "workspace",
        "prepare",
        "--ws",
        "w",
        "--base-sha",
        &base,
        "--plugin",
        "fake",
        "--repo",
        "remote/repo",
    ];
    // Hold the request before even creating its receipt, then try it through the CLI.
    let conn = mu3::db::open_db(&e.db).unwrap();
    let claim = mu3::ops::receipt_claim(&conn, "shared", "workspace prepare", "unused")
        .unwrap()
        .unwrap();
    refused(&e, &args, 2, "REQUEST_ID_IN_PROGRESS");
    assert_eq!(
        ok(&e, &["workspace", "list", "--ws", "w"]).data()["count"],
        0
    );
    drop(claim);

    let first = ok(&e, &args);
    let duplicate: Value = serde_json::from_slice(&fs::read(reply).unwrap()).unwrap();
    assert_eq!(
        duplicate["error"]["code"], "REQUEST_ID_IN_PROGRESS",
        "{duplicate}"
    );
    assert_eq!(ok(&e, &args).json, first.json);
    assert_eq!(
        ok(&e, &["workspace", "list", "--ws", "w"]).data()["count"],
        1
    );
    let r = ok(
        &e,
        &[
            "sql",
            "SELECT COUNT(*) AS n FROM effects WHERE method = 'workspace.prepare'",
        ],
    );
    assert_eq!(r.data()["rows"][0]["n"], 1);
}

// ---------------------------------------------------------------------------
// Audit regressions
// ---------------------------------------------------------------------------

/// Runs `args` while something else happens in the middle: the first git call whose arguments
/// contain `after` is followed by the shell snippet `then`, where `$MU3` is `mu3 --db <db>`.
fn run_with_race(e: &Env, after: &str, then: &str, args: &[&str]) -> Res {
    let fired = e.root.join("fired");
    let body = format!(
        r#"
"$MU3_TEST_REAL_GIT" "$@"; code=$?
case "$*" in *"{after}"*)
    if mkdir "{fired}" 2>/dev/null; then
        PATH="$(dirname "$MU3_TEST_REAL_GIT"):$PATH"
        MU3="{mu3} --db {db}"
        ({then}) >"{fired}/log" 2>&1 || exit 99
    fi ;;
esac
exit $code"#,
        fired = fired.display(),
        mu3 = env!("CARGO_BIN_EXE_mu3"),
        db = e.db.display(),
    );
    let (r, _) = run_with_git_wrapper(e, None, &body, args);
    let log = fs::read_to_string(fired.join("log")).expect("the race never fired");
    assert!(!log.contains(r#""ok":false"#), "the race failed: {log}");
    r
}

fn landing_count(e: &Env) -> i64 {
    let r = ok(e, &["sql", "SELECT COUNT(*) AS n FROM landings"]);
    r.data()["rows"][0]["n"].as_i64().unwrap()
}

#[test]
fn refused_close_rolls_back_its_landing() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    let (_, head) = settled_work(&e, &repo, "w", "work");
    ok(&e, &["unit", "add", "--ws", "w", "late", "Late blocker"]);
    git(&repo, &["merge", "--ff-only", &head]);

    // The blocker appears during the last ref lookup of the dry run, after its database checks.
    let args = ["land", "check", "--ws", "w", "work", "--close"];
    let r = run_with_race(
        &e,
        "rev-parse --verify --quiet refs/heads/main",
        "$MU3 unit edge --ws w late work",
        &args,
    );
    assert_eq!(r.err_code(), "CLOSE_GUARD", "{}", r.raw);
    assert_eq!(r.violation_codes(), ["BLOCKERS_UNSATISFIED"]);
    assert_eq!(landing_count(&e), 0);

    ok(
        &e,
        &[
            "unit", "unedge", "--ws", "w", "late", "work", "--reason", "r",
        ],
    );
    let r = ok(&e, &args);
    assert_eq!(r.data()["closed"], true);
    assert_eq!(r.data()["landing"]["source_sha"], head.as_str());
    // Closing again re-checks and keeps the same row.
    let again = ok(&e, &args);
    assert_eq!(again.data()["landing"], r.data()["landing"]);
    assert_eq!(landing_count(&e), 1);
}

#[test]
fn failed_landing_insert_rolls_back_the_close() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    let (_, head) = settled_work(&e, &repo, "w", "work");
    git(&repo, &["merge", "--ff-only", &head]);

    // Fires only when the landing is inserted after the unit was updated, on the same connection
    // or after that update was committed.
    let db = rusqlite::Connection::open(&e.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER no_landing BEFORE INSERT ON landings
         WHEN (SELECT status FROM units WHERE id = NEW.unit_id) = 'done'
         BEGIN SELECT RAISE(ABORT, 'landing refused by trigger'); END;",
    )
    .unwrap();
    let args = ["land", "check", "--ws", "w", "work", "--close"];
    let r = refused(&e, &args, 1, "DB_ERROR");
    assert!(r.raw.contains("landing refused by trigger"), "{}", r.raw);
    let unit = ok(&e, &["unit", "get", "--ws", "w", "work"]);
    assert_eq!(unit.data()["unit"]["status"], "open", "{}", unit.raw);
    assert_eq!(landing_count(&e), 0);

    db.execute_batch("DROP TRIGGER no_landing").unwrap();
    assert_eq!(ok(&e, &args).data()["closed"], true);
    assert_eq!(landing_count(&e), 1);
}

#[test]
fn land_check_close_refuses_a_landing_of_another_run() {
    // The unit moves to a second run, which landed as well, while the first one is verified.
    for already_done in [false, true] {
        let e = env();
        let repo = init_repo(&e);
        ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
        let (first, head) = settled_work(&e, &repo, "w", "work");
        let wt = add_worktree(&e, &repo, "second", "second");
        let r = ok(&e, &["run", "reserve", "--ws", "w", "--unit", "work"]);
        let second = str_of(&r.data()["run"]["id"]);
        ok(&e, &["run", "bind", &second, "--worktree", s(&wt)]);
        let other = commit_file(&wt, "second.txt", "second");
        git(&repo, &["merge", "--ff-only", &head]);
        git(&repo, &["merge", "--no-ff", "-m", "both", &other]);

        let settle = format!("$MU3 run settle {second} --status done");
        let race = if already_done {
            ok(
                &e,
                &[
                    "unit", "state", "--ws", "w", "work", "done", "--force", "--reason", "r",
                ],
            );
            format!(
                "$MU3 unit state --ws w work active && {settle} && $MU3 unit state --ws w work done"
            )
        } else {
            settle
        };
        let args = ["land", "check", "--ws", "w", "work", "--close"];
        let r = run_with_race(&e, "rev-parse --revs-only", &race, &args);
        assert_eq!(r.err_code(), "CURRENT_RUN_CHANGED", "{}", r.raw);
        let details = &r.json["error"]["details"];
        assert_eq!(details["verified_run"], first.as_str());
        assert_eq!(details["current_run"], second.as_str());
        assert_eq!(landing_count(&e), 0);
        let unit = ok(&e, &["unit", "get", "--ws", "w", "work"]);
        let expected = if already_done { "done" } else { "open" };
        assert_eq!(unit.data()["unit"]["status"], expected);

        let r = ok(&e, &args);
        assert_eq!(r.data()["landing"]["run_id"], second.as_str());
    }
}

#[test]
fn land_record_refuses_a_head_that_moved_while_it_verified() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    let (run, landed) = settled_work(&e, &repo, "w", "work");
    git(&repo, &["merge", "--ff-only", &landed]);
    let unlanded = commit_file(&e.root.join("work"), "more.txt", "more");

    let r = run_with_race(
        &e,
        "merge-base --is-ancestor",
        &format!("$MU3 run reobserve {run}"),
        &["land", "record", "--ws", "w", "work"],
    );
    assert_eq!(r.err_code(), "HEAD_MISMATCH", "{}", r.raw);
    let details = &r.json["error"]["details"];
    assert_eq!(details["verified_source_sha"], landed.as_str());
    assert_eq!(details["current_head_sha"], unlanded.as_str());
    assert_eq!(landing_count(&e), 0);
}

#[test]
fn run_dispose_refuses_a_head_that_moved_while_it_checked() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    let (run, _) = settled_work(&e, &repo, "w", "work");
    let wt = e.root.join("work");
    let args = ["run", "dispose", &run, "kept", "--reason", "good"];
    let r = run_with_race(
        &e,
        "status --porcelain",
        &format!(
            "cd '{}' && git -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false \
             commit -q --allow-empty -m unchecked && touch dirt && $MU3 run reobserve {run}",
            wt.display()
        ),
        &args,
    );
    assert_eq!(r.err_code(), "HEAD_MISMATCH", "{}", r.raw);
    let runs = ok(&e, &["run", "list", "--ws", "w"]);
    assert!(runs.data()["runs"][0]["disposition"].is_null());

    refused(&e, &args, 2, "WORKTREE_DIRTY");
    fs::remove_file(wt.join("dirt")).unwrap();
    let kept = ok(&e, &args);
    assert_eq!(kept.data()["run"]["disposition"], "kept");
}

#[test]
fn wt_rm_only_trusts_a_verified_landing() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    let rm = ["wt", "rm", "--ws", "w", "work"];

    let (_, landed) = settled_work(&e, &repo, "w", "work");
    git(&repo, &["merge", "--ff-only", &landed]);
    let wt = e.root.join("work");
    let unlanded = commit_file(&wt, "more.txt", "more");
    refused(&e, &rm, 2, "WORKTREE_UNLANDED");

    // The rung is `landed` on its own merits, so the attestation was never looked at.
    let r = ok(
        &e,
        &[
            "land",
            "record",
            "--ws",
            "w",
            "work",
            "--landed-sha",
            &unlanded,
            "--landed-base-sha",
            &landed,
        ],
    );
    assert_eq!(r.data()["landing"]["rung"], "landed");
    assert!(r.data()["landing"]["landed_sha"].is_null(), "{}", r.raw);
    refused(&e, &rm, 2, "WORKTREE_UNLANDED");

    // Rows written by older versions do carry the unverified SHA.
    let db = rusqlite::Connection::open(&e.db).unwrap();
    db.execute("UPDATE landings SET landed_sha = ?1", [&unlanded])
        .unwrap();
    refused(&e, &rm, 2, "WORKTREE_UNLANDED");
    assert!(wt.is_dir());

    // A verified squash landing still allows removal, though the commit itself is not on main.
    let (_, squashed) = settled_work(&e, &repo, "w", "squashed");
    git(&repo, &["merge", "--squash", &squashed]);
    git(&repo, &["commit", "-m", "squash"]);
    let on_main = git(&repo, &["rev-parse", "HEAD"]);
    ok(
        &e,
        &[
            "land",
            "record",
            "--ws",
            "w",
            "squashed",
            "--landed-sha",
            &on_main,
            "--landed-base-sha",
            &landed,
        ],
    );
    ok(&e, &["wt", "rm", "--ws", "w", "squashed"]);
    assert!(!e.root.join("squashed").exists());
}

/// `wt add` + a settled run with one commit, in the managed directory of a new unit.
fn settled_managed_work(e: &Env, ws: &str, unit: &str) -> (PathBuf, String, String) {
    ok(e, &["unit", "add", "--ws", ws, unit, unit]);
    let r = ok(e, &["wt", "add", "--ws", ws, unit]);
    let wt = PathBuf::from(str_of(&r.data()["worktree_path"]));
    let r = ok(e, &["run", "reserve", "--ws", ws, "--unit", unit]);
    let run = str_of(&r.data()["run"]["id"]);
    ok(e, &["run", "bind", &run]);
    let head = commit_file(&wt, &format!("{unit}.txt"), unit);
    ok(e, &["run", "settle", &run, "--status", "done"]);
    (wt, run, head)
}

#[test]
fn wt_removal_verifies_attested_rows_again() {
    let e = env();
    let repo = init_repo(&e);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    let (wt, run, head) = settled_managed_work(&e, "w", "work");
    let unrelated = commit_file(&repo, "unrelated.txt", "unrelated");
    let rm = ["wt", "rm", "--ws", "w", "work"];
    let prune = ["wt", "prune", "--ws", "w"];
    let assert_kept = |why: &str| {
        refused(&e, &rm, 2, "WORKTREE_UNLANDED");
        let r = ok(&e, &prune);
        assert_eq!(r.data()["skipped"][0]["reason"], "unlanded", "{why}");
        assert!(wt.is_dir(), "{why}");
    };

    // Rows as an older version may have left them: for this very head, but proving nothing.
    let db = rusqlite::Connection::open(&e.db).unwrap();
    let attest = |landed: Option<(&str, &str)>| {
        db.execute(
            "INSERT INTO landings (workstream_id, unit_id, run_id, target_ref, base_sha, source_sha,
                                   landed_base_sha, landed_sha, rung, verified_at)
             SELECT workstream_id, unit_id, id, 'refs/heads/main', base_sha, head_sha, ?2, ?3,
                    'attested', '2026-01-01T00:00:00.000Z' FROM runs WHERE id = ?1",
            rusqlite::params![run, landed.map(|l| l.0), landed.map(|l| l.1)],
        )
        .unwrap();
    };
    attest(None);
    assert_kept("no attestation");
    attest(Some((&base, &unrelated)));
    assert_kept("a different patch");
    attest(Some((&base, &head)));
    assert_kept("not on the target");

    // A real attestation stops counting when the target is rewound.
    git(&repo, &["cherry-pick", &head]);
    let landed = git(&repo, &["rev-parse", "HEAD"]);
    ok(
        &e,
        &[
            "land",
            "record",
            "--ws",
            "w",
            "work",
            "--landed-sha",
            &landed,
            "--landed-base-sha",
            &unrelated,
        ],
    );
    git(&repo, &["reset", "-q", "--hard", &unrelated]);
    assert_kept("rewound target");
    git(&repo, &["reset", "-q", "--hard", &landed]);
    let r = ok(&e, &prune);
    assert_eq!(r.data()["removed"].as_array().unwrap().len(), 1);
    assert!(!wt.exists());
}

#[test]
fn wt_prune_sees_changes_made_while_it_runs() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    let mut paths = vec![];
    for unit in ["a", "bound", "reopened"] {
        ok(&e, &["unit", "add", "--ws", "w", unit, unit]);
        let r = ok(&e, &["wt", "add", "--ws", "w", unit]);
        paths.push(PathBuf::from(str_of(&r.data()["worktree_path"])));
    }
    commit_file(&paths[2], "work.txt", "work");
    ok(
        &e,
        &[
            "unit", "state", "--ws", "w", "reopened", "rejected", "--reason", "r",
        ],
    );
    let r = ok(&e, &["run", "reserve", "--ws", "w", "--unit", "bound"]);
    let run = str_of(&r.data()["run"]["id"]);

    // While `a` is checked, the second checkout is bound and the third one is wanted again.
    let r = run_with_race(
        &e,
        "status --porcelain",
        &format!("$MU3 run bind {run} && $MU3 unit state --ws w reopened active"),
        &["wt", "prune", "--ws", "w"],
    );
    assert_eq!(r.code, 0, "{}", r.raw);
    let skipped: Vec<(&str, &str)> = r.data()["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["unit"].as_str().unwrap(), s["reason"].as_str().unwrap()))
        .collect();
    assert_eq!(
        skipped,
        [("bound", "in_flight_run"), ("reopened", "unlanded")]
    );
    assert!(!paths[0].exists());
    assert!(paths[1].is_dir() && paths[2].is_dir());
}

#[test]
fn wt_removal_and_run_bind_exclude_each_other() {
    let prune = &["wt", "prune", "--ws", "w"][..];
    let rm = &["wt", "rm", "--ws", "w", "u"][..];
    // Binding a subdirectory takes the lock of the whole checkout.
    for (verb, bound_dir) in [(prune, "."), (rm, "."), (prune, "sub"), (rm, "sub")] {
        let e = env();
        let repo = init_repo(&e);
        ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
        ok(&e, &["unit", "add", "--ws", "w", "u", "u"]);
        let r = ok(&e, &["wt", "add", "--ws", "w", "u"]);
        let wt = PathBuf::from(str_of(&r.data()["worktree_path"]));
        fs::create_dir_all(wt.join(bound_dir)).unwrap();
        let r = ok(&e, &["run", "reserve", "--ws", "w", "--unit", "u"]);
        let run = str_of(&r.data()["run"]["id"]);

        // The bind starts after the checkout was found unused. The pause lets it finish, unless it
        // has to wait for the removal.
        let bound = e.root.join("bound.json");
        let r = run_with_race(
            &e,
            "status --porcelain",
            &format!(
                "($MU3 run bind {run} --worktree '{}' >'{out}.tmp' 2>&1; mv '{out}.tmp' '{out}') & sleep 1",
                wt.join(bound_dir).display(),
                out = bound.display()
            ),
            verb,
        );
        assert_eq!(r.code, 0, "{}", r.raw);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !bound.exists() {
            assert!(std::time::Instant::now() < deadline, "the bind never ended");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let bound = fs::read_to_string(&bound).unwrap();
        assert!(
            bound.contains("WORKTREE_GONE"),
            "{verb:?} {bound_dir}: {bound}"
        );
        assert!(!wt.exists());
        let runs = ok(&e, &["run", "list", "--ws", "w"]);
        assert_eq!(runs.data()["runs"][0]["status"], "reserved");
    }
}

#[test]
fn a_run_in_a_subdirectory_uses_the_whole_checkout() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "w", "u", "u"]);
    let r = ok(&e, &["wt", "add", "--ws", "w", "u"]);
    let wt = PathBuf::from(str_of(&r.data()["worktree_path"]));
    let sub = wt.join("sub");
    fs::create_dir(&sub).unwrap();
    let r = ok(&e, &["run", "reserve", "--ws", "w", "--unit", "u"]);
    let run = str_of(&r.data()["run"]["id"]);
    let r = ok(&e, &["run", "bind", &run, "--worktree", s(&sub)]);
    assert_eq!(r.data()["run"]["worktree_path"], s(&wt));

    let rm = ["wt", "rm", "--ws", "w", "u"];
    let assert_in_use = |why: &str| {
        let r = refused(&e, &rm, 2, "RUNS_IN_FLIGHT");
        assert_eq!(
            r.json["error"]["details"]["runs"],
            serde_json::json!([run]),
            "{why}"
        );
        let r = ok(&e, &["wt", "prune", "--ws", "w"]);
        let skipped = &r.data()["skipped"][0];
        assert_eq!(skipped["reason"], "in_flight_run", "{why}: {}", r.raw);
        assert_eq!(skipped["path"], s(&wt), "{why}");
        assert!(wt.is_dir(), "{why}");
    };
    assert_in_use("bound");

    // Older versions recorded the subdirectory, and a parent directory may have moved since.
    let db = rusqlite::Connection::open(&e.db).unwrap();
    let record = |path: &Path| {
        db.execute("UPDATE runs SET worktree_path = ?1", [s(path)])
            .unwrap();
    };
    record(&sub);
    assert_in_use("recorded subdirectory");
    let link = e.root.join("old-state");
    std::os::unix::fs::symlink(wt.parent().unwrap(), &link).unwrap();
    record(&link.join("u/sub"));
    assert_in_use("moved");

    // Any directory of the checkout names it, and unlanded work there still counts.
    commit_file(&sub, "work.txt", "work");
    let other = e.root.join("elsewhere");
    git(&repo, &["worktree", "add", "--detach", s(&other)]);
    let settle = ["run", "settle", &run, "--status", "done", "--worktree"];
    let with = |dir| [&settle[..], &[dir]].concat();
    refused(&e, &with(s(&other)), 2, "WORKTREE_MISMATCH");
    ok(&e, &with(s(&sub)));
    refused(&e, &rm, 2, "WORKTREE_UNLANDED");
    let r = ok(&e, &["wt", "prune", "--ws", "w"]);
    assert_eq!(r.data()["skipped"][0]["reason"], "unlanded", "{}", r.raw);

    ok(&e, &["run", "reobserve", &run, "--worktree", s(&wt)]);
    let r = ok(&e, &[&rm[..], &["--force", "--reason", "r"]].concat());
    assert_eq!(r.data()["worktree_path"], s(&wt));
    assert!(!wt.exists());
}

#[test]
fn forced_wt_rm_removes_a_worktree_in_use() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "w", "u", "u"]);
    let r = ok(&e, &["wt", "add", "--ws", "w", "u"]);
    let wt = PathBuf::from(str_of(&r.data()["worktree_path"]));
    let r = ok(&e, &["run", "reserve", "--ws", "w", "--unit", "u"]);
    ok(&e, &["run", "bind", &str_of(&r.data()["run"]["id"])]);

    refused(&e, &["wt", "rm", "--ws", "w", "u"], 2, "RUNS_IN_FLIGHT");
    let force = ["--force", "--reason", "r"];
    ok(&e, &[&["wt", "rm", "--ws", "w", "u"][..], &force].concat());
    assert!(!wt.exists());
}

#[test]
fn filters_never_run_on_git_without_config_env() {
    // Git before 2.31 ignores GIT_CONFIG_COUNT.
    let old_git = r#"
case "$*" in *--version*) echo "git version 2.30.9"; exit 0 ;; esac
unset GIT_CONFIG_COUNT
exec "$MU3_TEST_REAL_GIT" "$@""#;
    for (name, supported) in [("plain", true), ("a=b", false)] {
        let e = env();
        let repo = init_repo(&e);
        let marker = e.root.join("MARKER");
        fs::write(
            repo.join(".gitattributes"),
            format!("*.txt filter={name}\n"),
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "attributes"]);
        let mut config = fs::OpenOptions::new()
            .append(true)
            .open(repo.join(".git/config"))
            .unwrap();
        writeln!(
            config,
            "[filter \"{name}\"]\nsmudge = \"touch {}; cat\"\nrequired = true",
            marker.display()
        )
        .unwrap();
        ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
        ok(&e, &["unit", "add", "--ws", "w", "u", "u"]);

        let add = ["wt", "add", "--ws", "w", "u"];
        let (r, _) = run_with_git_wrapper(&e, None, old_git, &add);
        assert_eq!(r.code == 0, supported, "{name}: {}", r.raw);
        if !supported {
            assert_eq!(r.err_code(), "GIT_TOO_OLD", "{}", r.raw);
        }
        assert!(!marker.exists(), "{name}: the smudge filter was executed");
    }
}

#[test]
fn wt_verbs_leave_git_alone_on_an_archived_workstream() {
    let e = env();
    let repo = init_repo(&e);
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    for unit in ["kept", "new"] {
        ok(&e, &["unit", "add", "--ws", "w", unit, unit]);
    }
    let kept = ok(&e, &["wt", "add", "--ws", "w", "kept"]);
    let kept = PathBuf::from(str_of(&kept.data()["worktree_path"]));
    for unit in ["kept", "new"] {
        ok(
            &e,
            &[
                "unit", "state", "--ws", "w", unit, "rejected", "--reason", "r",
            ],
        );
    }
    ok(&e, &["ws", "close", "w"]);
    ok(&e, &["ws", "archive", "w"]);

    let new = e.root.join("new");
    for args in [
        vec!["wt", "add", "--ws", "w", "new", "--dir", s(&new)],
        vec!["wt", "rm", "--ws", "w", "kept"],
        vec!["wt", "prune", "--ws", "w"],
    ] {
        refused(&e, &args, 2, "WORKSTREAM_ARCHIVED");
    }
    assert!(!new.exists());
    assert!(kept.is_dir());

    // Closed is fine: that is when worktrees are cleaned up.
    ok(&e, &["ws", "reopen", "w", "--reason", "r"]);
    ok(&e, &["ws", "close", "w"]);
    ok(&e, &["wt", "prune", "--ws", "w"]);
    assert!(!kept.exists());
}

#[test]
fn wt_prune_keeps_a_worktree_used_by_another_workstream() {
    let e = env();
    let repo = init_repo(&e);
    for ws in ["one", "two"] {
        ok(&e, &["ws", "init", ws, "--repo", s(&repo)]);
        ok(&e, &["unit", "add", "--ws", ws, "u", "u"]);
    }
    let wt = ok(&e, &["wt", "add", "--ws", "one", "u"]);
    let wt = PathBuf::from(str_of(&wt.data()["worktree_path"]));
    let r = ok(&e, &["run", "reserve", "--ws", "two", "--unit", "u"]);
    let run = str_of(&r.data()["run"]["id"]);
    ok(&e, &["run", "bind", &run, "--worktree", s(&wt)]);

    let prune = ["wt", "prune", "--ws", "one"];
    let r = ok(&e, &prune);
    assert_eq!(r.data()["removed"], serde_json::json!([]), "{}", r.raw);
    assert_eq!(r.data()["skipped"][0]["reason"], "in_flight_run");
    assert!(wt.is_dir());

    ok(&e, &["run", "settle", &run, "--status", "cancelled"]);
    let r = ok(&e, &prune);
    assert_eq!(r.data()["removed"].as_array().unwrap().len(), 1);
    assert!(!wt.exists());
}

/// A reserved run in a plugin-backed workspace, whose head only `link.fetch` can collect.
struct RemoteRun {
    e: Env,
    repo: PathBuf,
    /// Where `refs/heads/main` of `repo` starts out.
    base: String,
    head: String,
    run: String,
    /// File that decides which refs `link.fetch` moves.
    mode: PathBuf,
}

fn remote_run() -> RemoteRun {
    let e = env();
    let repo = init_repo(&e);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let remote = e.root.join("remote");
    git(&e.root, &["clone", "-q", s(&repo), s(&remote)]);
    let head = commit_file(&remote, "remote.txt", "remote");

    // `mode` decides which ref the plugin leaves behind; it always claims success.
    let mode = e.root.join("mode");
    let arms = format!(
        r#"  *'"method":"workspace.prepare"'*)
    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"path":"{remote}","branch":"main"}}}}\n' "$id" ;;
  *'"method":"workspace.status"'*)
    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"head_sha":"{head}","branch":"main","detached":false,"dirty":false,"untracked_count":0}}}}\n' "$id" ;;
  *'"method":"link.fetch"'*)
    git -C "{repo}" fetch -q "{remote}" main 2>/dev/null
    ref=$(printf '%s' "$line" | sed -n 's/.*"target_ref":"\([^"]*\)".*/\1/p')
    case "$(cat "{mode}")" in
      none) ;;
      target) git -C "{repo}" update-ref refs/heads/main {head} ;;
      crash) git -C "{repo}" update-ref refs/heads/main {head}; exit 1 ;;
      both) git -C "{repo}" update-ref refs/heads/main {head}; git -C "{repo}" update-ref "$ref" {head} ;;
      good) git -C "{repo}" update-ref "$ref" {head} ;;
      slow) git -C "{repo}" update-ref refs/heads/main {head}; git -C "{repo}" update-ref "$ref" {head}
        touch "{mode}.moved"; sleep 2 ;;
    esac
    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"fetched_sha":"{head}"}}}}\n' "$id" ;;"#,
        remote = remote.display(),
        repo = repo.display(),
        mode = mode.display(),
    );
    let plug = write_plugin(&e, "remote-plugin", &arms);
    ok(&e, &["plugin", "add", "p", "--", s(&plug)]);
    ok(
        &e,
        &["host", "add", "h", "--plugin", "p", "--host-ref", "ref"],
    );
    ok(&e, &["ws", "init", "w", "--repo", s(&repo)]);
    ok(&e, &["unit", "add", "--ws", "w", "u", "u"]);
    let prepared = ok(
        &e,
        &[
            "workspace",
            "prepare",
            "--ws",
            "w",
            "--plugin",
            "p",
            "--host",
            "h",
            "--repo",
            "r",
            "--base-sha",
            &base,
        ],
    );
    let workspace = str_of(&prepared.data()["workspace"]["id"]);
    let r = ok(
        &e,
        &[
            "run",
            "reserve",
            "--ws",
            "w",
            "--unit",
            "u",
            "--placement",
            "remote_workspace",
            "--workspace-id",
            &workspace,
        ],
    );
    let run = str_of(&r.data()["run"]["id"]);
    RemoteRun {
        e,
        repo,
        base,
        head,
        run,
        mode,
    }
}

#[test]
fn run_settle_refuses_a_rejected_link_fetch() {
    let RemoteRun {
        e,
        repo,
        base,
        head,
        run,
        mode,
    } = remote_run();
    let settle = ["run", "settle", &run, "--status", "done"];

    // The second attempt finds the commit the first one left behind, and must refuse as well.
    fs::write(&mode, "none").unwrap();
    refused(&e, &settle, 2, "FETCH_VERIFY_FAILED");
    git(&repo, &["cat-file", "-e", &head]);
    refused(&e, &settle, 2, "FETCH_VERIFY_FAILED");

    // While main is still where a rejected fetch put it, no retry may settle: the head only looks
    // landed. A well-behaved fetch, or a head at refs/mu3/<run_id>, does not change that.
    for bad in ["target", "crash", "both"] {
        fs::write(&mode, bad).unwrap();
        refused(&e, &settle, 2, "TARGET_REF_MOVED");
        assert_eq!(git(&repo, &["rev-parse", "main"]), head);
        for retry in [bad, "good"] {
            fs::write(&mode, retry).unwrap();
            let r = refused(&e, &settle, 2, "TARGET_REF_MOVED");
            assert_eq!(r.json["error"]["details"]["before"], base.as_str());
            refused(&e, &["run", "fetch", &run], 2, "RUN_SHAS_MISSING");
        }
        git(&repo, &["update-ref", "refs/heads/main", &base]);
    }
    git(&repo, &["update-ref", "-d", &format!("refs/mu3/{run}")]);
    let runs = ok(&e, &["run", "list", "--ws", "w"]);
    assert_eq!(runs.data()["runs"][0]["status"], "reserved");

    fs::write(&mode, "good").unwrap();
    let r = ok(&e, &settle);
    assert_eq!(r.data()["run"]["head_sha"], head.as_str());
    let collected = format!("refs/mu3/{run}");
    assert_eq!(git(&repo, &["rev-parse", &collected]), head);

    // The old rejection does not taint the real merge.
    git(&repo, &["update-ref", "refs/heads/main", &head]);
    ok(&e, &["run", "fetch", &run]);
    ok(&e, &["land", "check", "--ws", "w", "u", "--close"]);
}

#[test]
fn run_settle_waits_for_a_fetch_of_the_same_run() {
    let r = remote_run();
    ok(&r.e, &["run", "bind", &r.run]);
    fs::write(&r.mode, "slow").unwrap();
    let moved = r.mode.with_extension("moved");
    std::thread::scope(|scope| {
        let fetch = scope.spawn(|| run_bin(&r.e, &["run", "fetch", &r.run]));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !moved.exists() {
            assert!(std::time::Instant::now() < deadline, "no fetch started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // The head is at refs/mu3/<run_id> now, but the fetch that put it there gets rejected.
        let settle = ["run", "settle", &r.run, "--status", "done"];
        refused(&r.e, &settle, 2, "TARGET_REF_MOVED");
        assert_eq!(fetch.join().unwrap().err_code(), "TARGET_REF_MOVED");
    });
    let runs = ok(&r.e, &["run", "list", "--ws", "w"]);
    assert_eq!(runs.data()["runs"][0]["status"], "running");
}

#[test]
fn run_reobserve_refuses_a_rejected_link_fetch() {
    let r = remote_run();
    let collected = format!("refs/mu3/{}", r.run);
    let reobserve = ["run", "reobserve", &r.run];
    fs::write(&r.mode, "good").unwrap();
    ok(&r.e, &["run", "settle", &r.run, "--status", "done"]);

    git(&r.repo, &["update-ref", "-d", &collected]);
    fs::write(&r.mode, "none").unwrap();
    refused(&r.e, &reobserve, 2, "FETCH_VERIFY_FAILED");
    fs::write(&r.mode, "both").unwrap();
    refused(&r.e, &reobserve, 2, "TARGET_REF_MOVED");
    git(&r.repo, &["update-ref", "refs/heads/main", &r.base]);
    fs::write(&r.mode, "good").unwrap();
    ok(&r.e, &reobserve);

    // It also waits for a concurrent fetch, whose head is not verified yet.
    git(&r.repo, &["update-ref", "-d", &collected]);
    fs::write(&r.mode, "slow").unwrap();
    let moved = r.mode.with_extension("moved");
    std::thread::scope(|scope| {
        let fetch = scope.spawn(|| run_bin(&r.e, &["run", "fetch", &r.run]));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !moved.exists() {
            assert!(std::time::Instant::now() < deadline, "no fetch started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        refused(&r.e, &reobserve, 2, "TARGET_REF_MOVED");
        assert_eq!(fetch.join().unwrap().err_code(), "TARGET_REF_MOVED");
    });
}

#[test]
fn unusual_database_paths_never_select_another_database() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let e = env();
    let home = e.root.join("home");
    let fallback = home.join(".local/state/mu3/mu3.db");
    let ws_init = |db: &OsStr, state: &OsStr| {
        Command::new(env!("CARGO_BIN_EXE_mu3"))
            .current_dir(&e.root)
            .env("HOME", &home)
            .env("MU3_DB", db)
            .env("XDG_STATE_HOME", state)
            .args(["ws", "init", "w"])
            .output()
            .unwrap()
    };
    let empty = OsStr::new("");

    // Non-UTF-8 paths are used as given. Some filesystems cannot store them, which is an error.
    let mut raw = e.root.clone().into_os_string();
    raw.push(OsStr::from_bytes(b"/caf\xe9"));
    let in_state = Path::new(&raw).join("mu3/mu3.db");
    for (db, state, expected) in [(&*raw, empty, Path::new(&raw)), (empty, &*raw, &in_state)] {
        let out = ws_init(db, state);
        assert_eq!(out.status.success(), expected.is_file(), "{out:?}");
        assert!(!fallback.exists());
        let _ = fs::remove_file(expected);
    }

    // Empty means unset.
    let out = ws_init(empty, empty);
    assert!(out.status.success(), "{out:?}");
    assert!(fallback.is_file());
    assert!(!e.root.join("mu3").exists(), "relative state directory");
}

#[test]
fn request_id_tells_non_utf8_parameters_apart() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let e = env();
    ok(&e, &["ws", "init", "w"]);
    let reserve = ["run", "reserve", "--ws", "w", "--placement", "remote_loop"];
    let run = str_of(&ok(&e, &reserve).data()["run"]["id"]);
    let bind = |worktree: &[u8]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mu3"));
        cmd.args(["run", "bind", &run, "--request-id", "r1", "--worktree"])
            .arg(OsStr::from_bytes(worktree));
        run_command(cmd, &e, &[])
    };
    let first = bind(b"/remote/\xfe");
    assert_eq!(first.code, 0, "{}", first.raw);
    assert_eq!(bind(b"/remote/\xfe").json, first.json, "replayed");
    for other in [&b"/remote/\xff"[..], br"/remote/\xFE"] {
        assert_eq!(bind(other).err_code(), "REQUEST_ID_PARAMS_MISMATCH");
    }
}

#[test]
fn an_undelivered_envelope_is_a_failure() {
    let e = env();
    // Returns the exit code and the envelope on stderr.
    let run = |stdout: std::process::Stdio, args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_mu3"))
            .arg("--db")
            .arg(&e.db)
            .args(args)
            .stdout(stdout)
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(v["error"]["code"], "OUTPUT_FAILED", "{v}");
        let command = v["error"]["details"]["command_exit_code"].clone();
        (out.status.code().unwrap(), command)
    };
    let closed_pipe = || {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        std::process::Stdio::from(writer)
    };
    let read_only = || std::process::Stdio::from(fs::File::open("/dev/null").unwrap());

    assert_eq!(run(closed_pipe(), &["guide"]), (1, 0.into()));
    assert_eq!(run(read_only(), &["guide"]), (1, 0.into()));
    // The mutation is committed all the same, which `command_exit_code` tells the caller.
    assert_eq!(run(closed_pipe(), &["ws", "init", "w"]), (1, 0.into()));
    ok(&e, &["ws", "show", "w"]);
    // A command that failed keeps its own exit code.
    assert_eq!(run(closed_pipe(), &["ws", "init", "w"]), (2, 2.into()));
}
