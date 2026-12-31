use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mu3::db::open_db;
use mu3::error::Mu3Error;
use mu3::plugin::{
    call_mutating_rpc, find_plugin, invoke_rpc, link_check, reconcile_effect_with_repair,
    register_plugin, remove_plugin, resolve_effect_manual_with_repair, sweep_stale_effects,
    verify_plugin_executable, workspace_status,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

const TEMPLATE: &str = r#"#!/bin/sh
# @VERSION@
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

struct Env {
    _dir: TempDir,
    bin_dir: PathBuf,
    conn: Connection,
}

fn env() -> Env {
    let dir = tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let conn = open_db(&dir.path().join("mu3.db")).unwrap();
    Env {
        _dir: dir,
        bin_dir,
        conn,
    }
}

fn write_exe(path: &Path, content: &str, mode: u32) {
    let _ = fs::remove_file(path);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f.sync_all().unwrap();
    drop(f);
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn script(arms: &str, version: &str) -> String {
    TEMPLATE
        .replace("@ARMS@", arms)
        .replace("@VERSION@", version)
}

fn argv(p: &Path) -> Vec<String> {
    vec![p.display().to_string()]
}

const ACQUIRE_OK: &str = r#"  *'"method":"host.acquire"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"host_ref":"h-%s","meta":{"k":1}}}\n' "$id" "$eid" ;;"#;

fn effect_status(conn: &Connection, id: &str) -> (String, Value) {
    let (s, r): (String, String) = conn
        .query_row(
            "SELECT status, result_json FROM effects WHERE effect_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    (s, serde_json::from_str(&r).unwrap())
}

#[test]
fn rejects_group_writable_plugin_and_accepts_owner_only() {
    let e = env();
    let bad = e.bin_dir.join("bad");
    write_exe(&bad, &script("", "v1"), 0o775);
    let err = verify_plugin_executable(&bad).unwrap_err();
    assert!(
        matches!(
            err,
            Mu3Error::GuardRefused {
                code: "PLUGIN_UNSAFE",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), 2);
    let err = register_plugin(&e.conn, "bad", &argv(&bad), false).unwrap_err();
    assert_eq!(err.code(), "PLUGIN_UNSAFE");

    let good = e.bin_dir.join("good");
    write_exe(&good, &script("", "v1"), 0o700);
    let (canon, digest) = verify_plugin_executable(&good).unwrap();
    assert_eq!(canon, fs::canonicalize(&good).unwrap());
    assert_eq!(digest.len(), 64);
}

#[test]
fn rejects_non_executable_and_writable_ancestor() {
    let e = env();
    let noexec = e.bin_dir.join("noexec");
    write_exe(&noexec, &script("", "v1"), 0o600);
    assert_eq!(
        verify_plugin_executable(&noexec).unwrap_err().code(),
        "PLUGIN_UNSAFE"
    );

    let loose = e.bin_dir.join("loose");
    fs::create_dir(&loose).unwrap();
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o777)).unwrap();
    let p = loose.join("plug");
    write_exe(&p, &script("", "v1"), 0o700);
    let err = verify_plugin_executable(&p).unwrap_err();
    assert_eq!(err.code(), "PLUGIN_UNSAFE");
    assert!(err.to_string().contains("ancestor"), "{err}");

    // Sticky + world-writable ancestor is tolerated (like /tmp).
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o1777)).unwrap();
    verify_plugin_executable(&p).unwrap();
}

#[test]
fn hello_handshake_registers_plugin_and_digest_change_is_refused_until_update() {
    let e = env();
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script("", "v1"), 0o700);

    let mut registered = argv(&p.canonicalize().unwrap());
    registered.extend(["--profile".to_owned(), "two words".to_owned()]);
    let rec = register_plugin(&e.conn, "fake", &registered, false).unwrap();
    assert_eq!(rec.protocol_version, 1);
    assert!(rec.seams.get("host").is_some());
    assert_eq!(
        find_plugin(&e.conn, "fake").unwrap().unwrap().digest_sha256,
        rec.digest_sha256
    );

    // duplicate registration without --update refused
    assert_eq!(
        register_plugin(&e.conn, "fake", &argv(&p), false)
            .unwrap_err()
            .code(),
        "PLUGIN_EXISTS"
    );

    // Works while unchanged.
    invoke_rpc(&e.conn, "fake", "plugin.hello", json!({}), None).unwrap();

    // Tamper with the binary (still owner-only).
    write_exe(&p, &script("", "v2-tampered"), 0o700);
    let err = invoke_rpc(&e.conn, "fake", "plugin.hello", json!({}), None).unwrap_err();
    assert!(
        matches!(
            err,
            Mu3Error::GuardRefused {
                code: "PLUGIN_DIGEST_CHANGED",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), 2);
    let expected = ["mu3", "plugin", "add", "fake", "--update", "--"]
        .into_iter()
        .map(str::to_owned)
        .chain(registered.clone())
        .collect::<Vec<_>>();
    assert_eq!(err.next_hints()[0].argv, expected);
    // mutating calls refuse too and leave no effect row behind.
    let err = call_mutating_rpc(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        None,
        None,
        json!({}),
        Some(5),
    )
    .unwrap_err();
    assert_eq!(err.code(), "PLUGIN_DIGEST_CHANGED");
    let n: i64 = e
        .conn
        .query_row("SELECT COUNT(*) FROM effects", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    // Re-adding without --update is still refused and preserves the registered args.
    let err = register_plugin(&e.conn, "fake", &argv(&p), false).unwrap_err();
    assert_eq!(err.code(), "PLUGIN_DIGEST_CHANGED");
    assert_eq!(err.next_hints()[0].argv, expected);

    // Explicit update re-pins; calls work again.
    let updated = register_plugin(&e.conn, "fake", &registered, true).unwrap();
    assert_ne!(updated.digest_sha256, rec.digest_sha256);
    invoke_rpc(&e.conn, "fake", "plugin.hello", json!({}), None).unwrap();
}

#[test]
fn register_rejects_bad_hello_and_relative_path() {
    let e = env();
    let p = e.bin_dir.join("proto2");
    write_exe(
        &p,
        "#!/bin/sh\nread -r l\nprintf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocol\":2,\"seams\":{}}}\\n'\n",
        0o700,
    );
    assert_eq!(
        register_plugin(&e.conn, "p2", &argv(&p), false)
            .unwrap_err()
            .code(),
        "PLUGIN_PROTOCOL_MISMATCH"
    );
    let q = e.bin_dir.join("noseams");
    write_exe(
        &q,
        "#!/bin/sh\nread -r l\nprintf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocol\":1}}\\n'\n",
        0o700,
    );
    assert_eq!(
        register_plugin(&e.conn, "q", &argv(&q), false)
            .unwrap_err()
            .code(),
        "PLUGIN_BAD_RESPONSE"
    );
    assert!(matches!(
        register_plugin(&e.conn, "r", &["relative/plug".to_string()], false).unwrap_err(),
        Mu3Error::InvalidInput(_)
    ));
    assert!(find_plugin(&e.conn, "p2").unwrap().is_none());
}

#[test]
fn host_acquire_write_ahead_effect_becomes_applied() {
    let e = env();
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(ACQUIRE_OK, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();

    let (effect_id, result) = call_mutating_rpc(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        Some("host"),
        Some("h1"),
        json!({ "name": "box", "params": {} }),
        Some(10),
    )
    .unwrap();
    assert_eq!(result["host_ref"], json!(format!("h-{effect_id}")));

    let (status, res) = effect_status(&e.conn, &effect_id);
    assert_eq!(status, "applied");
    assert_eq!(res["meta"]["k"], 1);

    let (method, kind, subj, hash, pj, deadline, created): (String, String, String, String, String, String, String) = e
        .conn
        .query_row(
            "SELECT method, subject_kind, subject_id, params_hash, params_json, deadline_at, created_at FROM effects WHERE effect_id=?1",
            params![effect_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .unwrap();
    assert_eq!(method, "host.acquire");
    assert_eq!((kind.as_str(), subj.as_str()), ("host", "h1"));
    assert_eq!(hash.len(), 64);
    assert!(deadline > created);
    let pj: Value = serde_json::from_str(&pj).unwrap();
    assert_eq!(pj["effect_id"], json!(effect_id));
    assert_eq!(pj["name"], "box");

    // Non-mutating methods are refused by the write-ahead entry point.
    assert!(matches!(
        call_mutating_rpc(
            &e.conn,
            "fake",
            "link.check",
            None,
            None,
            None,
            json!({}),
            None
        )
        .unwrap_err(),
        Mu3Error::InvalidInput(_)
    ));
}

#[test]
fn crashing_plugin_yields_unknown_then_reconcile_applies() {
    let e = env();
    let arms = r#"  *'"method":"host.acquire"'*)
    echo "boom: lost the ssh session" >&2
    exit 7 ;;
  *'"method":"effect.reconcile"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"state":"applied","result":{"host_ref":"h-recovered"}}}\n' "$id" ;;"#;
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();

    let err = call_mutating_rpc(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        None,
        None,
        json!({ "name": "x" }),
        Some(10),
    )
    .unwrap_err();
    let Mu3Error::EffectOutcomeUnknown {
        effect_id,
        plugin,
        method,
        ..
    } = &err
    else {
        panic!("expected EffectOutcomeUnknown, got {err:?}");
    };
    assert_eq!((plugin.as_str(), method.as_str()), ("fake", "host.acquire"));
    assert_eq!(err.exit_code(), 1);
    assert_eq!(err.code(), "EFFECT_OUTCOME_UNKNOWN");
    let (status, res) = effect_status(&e.conn, effect_id);
    assert_eq!(status, "unknown");
    assert!(res["stderr"].as_str().unwrap().contains("boom"), "{res}");

    let rec = reconcile_effect_with_repair(&e.conn, effect_id)
        .unwrap()
        .effect;
    assert_eq!(rec.status.as_str(), "applied");
    assert_eq!(rec.result["host_ref"], "h-recovered");
    let (status, res) = effect_status(&e.conn, effect_id);
    assert_eq!(status, "applied");
    assert_eq!(res["host_ref"], "h-recovered");

    // Already-terminal effects are returned untouched.
    assert_eq!(
        reconcile_effect_with_repair(&e.conn, effect_id)
            .unwrap()
            .effect
            .status
            .as_str(),
        "applied"
    );
}

#[test]
fn timeout_kills_process_group_and_marks_unknown() {
    let e = env();
    let pidfile = e.bin_dir.join("child.pid");
    let arms = format!(
        r#"  *'"method":"host.acquire"'*)
    sleep 60 &
    echo $! > {}
    wait ;;"#,
        pidfile.display()
    );
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(&arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();

    let t0 = Instant::now();
    let err = call_mutating_rpc(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        None,
        None,
        json!({}),
        Some(1),
    )
    .unwrap_err();
    assert!(
        t0.elapsed() < Duration::from_secs(15),
        "took {:?}",
        t0.elapsed()
    );
    let Mu3Error::EffectOutcomeUnknown {
        effect_id, message, ..
    } = &err
    else {
        panic!("{err:?}")
    };
    assert!(message.contains("timed out"), "{message}");
    assert_eq!(effect_status(&e.conn, effect_id).0, "unknown");

    // The backgrounded grandchild must have been killed with the group.
    let pid: i32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut gone = false;
    for _ in 0..100 {
        // SAFETY: signal 0 only probes for existence.
        if unsafe { libc::kill(pid, 0) } != 0 {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gone, "grandchild {pid} survived process-group kill");
}

#[test]
fn invalid_json_response_is_unknown_effect() {
    let e = env();
    let arms = r#"  *'"method":"host.acquire"'*)
    echo 'this is not json' ;;"#;
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();
    let err = call_mutating_rpc(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        None,
        None,
        json!({}),
        Some(5),
    )
    .unwrap_err();
    let Mu3Error::EffectOutcomeUnknown { effect_id, .. } = &err else {
        panic!("{err:?}")
    };
    assert_eq!(effect_status(&e.conn, effect_id).0, "unknown");
}

#[test]
fn rpc_error_codes_map_to_typed_errors() {
    let e = env();
    let arms = r#"  *'"method":"host.acquire"'*)
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32002,"message":"tap your key","data":{"hint":"yubikey"}}}\n' "$id" ;;
  *'"method":"workspace.status"'*)
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32001,"message":"worktree gone"}}\n' "$id" ;;
  *'"method":"host.status"'*)
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32003,"message":"no such host"}}\n' "$id" ;;
  *'"method":"link.check"'*)
    printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32004,"message":"ssh refused"}}\n' "$id" ;;"#;
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();

    // -32002 on a mutating call -> HumanNeeded (exit 3), effect not_applied.
    let err = call_mutating_rpc(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        None,
        None,
        json!({}),
        Some(5),
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            Mu3Error::HumanNeeded {
                code: "HUMAN_NEEDED",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), 3);
    assert_eq!(err.details()["data"]["hint"], "yubikey");
    let (id, st): (String, String) = e
        .conn
        .query_row("SELECT effect_id, status FROM effects", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(st, "not_applied", "effect {id}");

    let err = workspace_status(&e.conn, "fake", None, "/nope").unwrap_err();
    assert!(
        matches!(
            err,
            Mu3Error::GuardRefused {
                code: "WORKTREE_GONE",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), 2);

    let err = mu3::plugin::host_status(&e.conn, "fake", "h").unwrap_err();
    assert!(matches!(err, Mu3Error::NotFound(_)), "{err:?}");

    let err = link_check(&e.conn, "fake", "h").unwrap_err();
    assert!(
        matches!(
            err,
            Mu3Error::Plugin {
                code: "HOST_UNREACHABLE",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), 1);

    // Unknown method -> generic plugin RPC error.
    let err = invoke_rpc(&e.conn, "fake", "bogus.method", json!({}), None).unwrap_err();
    assert_eq!(err.code(), "PLUGIN_RPC_ERROR");
}

#[test]
fn typed_helpers_parse_results() {
    let e = env();
    let arms = r#"  *'"method":"link.check"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"latency_ms":12,"detail":"fine"}}\n' "$id" ;;
  *'"method":"workspace.status"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"head_sha":"abc123","branch":"b","detached":false,"dirty":true,"untracked_count":2,"observed_at":"2026-01-01T00:00:00.000Z"}}\n' "$id" ;;"#;
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();
    let lc = link_check(&e.conn, "fake", "h").unwrap();
    assert!(lc.ok);
    assert_eq!(lc.latency_ms, Some(12.0));
    let ws = workspace_status(&e.conn, "fake", Some("h"), "/w").unwrap();
    assert_eq!(ws.head_sha, "abc123");
    assert!(ws.dirty && !ws.detached);
    assert_eq!(ws.untracked_count, 2);
}

#[test]
fn child_env_is_scrubbed_to_allowlist() {
    let e = env();
    let arms = r#"  *'"method":"link.check"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"detail":"path=%s secret=[%s]"}}\n' "$id" "${PATH:+set}" "${MU3_TEST_SECRET_XYZ:-}" ;;"#;
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();
    std::env::set_var("MU3_TEST_SECRET_XYZ", "leak");
    let lc = link_check(&e.conn, "fake", "h").unwrap();
    std::env::remove_var("MU3_TEST_SECRET_XYZ");
    assert_eq!(lc.detail, Some(json!("path=set secret=[]")));
}

fn insert_plugin_row(conn: &Connection, name: &str) {
    conn.execute(
        "INSERT INTO plugins (name, argv_json, resolved_path, digest_sha256, protocol_version, seams_json, registered_at)
         VALUES (?1, '[\"/x\"]', '/x', 'deadbeef', 1, '{}', '2026-01-01T00:00:00.000Z')",
        params![name],
    )
    .unwrap();
}

fn insert_effect(conn: &Connection, id: &str, plugin: &str, status: &str, deadline: &str) {
    conn.execute(
        "INSERT INTO effects (effect_id, plugin_name, method, params_hash, status, deadline_at, created_at, updated_at)
         VALUES (?1, ?2, 'host.acquire', 'h', ?3, ?4, '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
        params![id, plugin, status, deadline],
    )
    .unwrap();
}

#[test]
fn sweep_marks_only_expired_pending_effects_unknown() {
    let e = env();
    insert_plugin_row(&e.conn, "p");
    insert_effect(
        &e.conn,
        "expired",
        "p",
        "pending",
        "2020-01-01T00:00:00.000Z",
    );
    insert_effect(&e.conn, "fresh", "p", "pending", "2999-01-01T00:00:00.000Z");
    insert_effect(&e.conn, "done", "p", "applied", "2020-01-01T00:00:00.000Z");

    assert_eq!(sweep_stale_effects(&e.conn).unwrap(), 1);
    assert_eq!(effect_status(&e.conn, "expired").0, "unknown");
    assert_eq!(effect_status(&e.conn, "fresh").0, "pending");
    assert_eq!(effect_status(&e.conn, "done").0, "applied");
    // Idempotent.
    assert_eq!(sweep_stale_effects(&e.conn).unwrap(), 0);
}

#[test]
fn manual_resolution_only_for_unknown_effects() {
    let e = env();
    insert_plugin_row(&e.conn, "p");
    insert_effect(&e.conn, "u1", "p", "unknown", "2020-01-01T00:00:00.000Z");
    insert_effect(&e.conn, "a1", "p", "applied", "2020-01-01T00:00:00.000Z");

    assert!(matches!(
        resolve_effect_manual_with_repair(&e.conn, "u1", true, "  ", None).unwrap_err(),
        Mu3Error::InvalidInput(_)
    ));
    assert_eq!(
        resolve_effect_manual_with_repair(&e.conn, "a1", false, "why", None)
            .unwrap_err()
            .code(),
        "EFFECT_NOT_UNKNOWN"
    );
    assert!(matches!(
        resolve_effect_manual_with_repair(&e.conn, "nope", false, "why", None).unwrap_err(),
        Mu3Error::NotFound(_)
    ));
    let rec =
        resolve_effect_manual_with_repair(&e.conn, "u1", false, "host was never created", None)
            .unwrap()
            .effect;
    assert_eq!(rec.status.as_str(), "not_applied");
    assert_eq!(rec.result["reason"], "host was never created");
    assert_eq!(rec.result["manual"], true);
}

#[test]
fn remove_plugin_refuses_while_in_use() {
    let e = env();
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script("", "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();

    insert_effect(&e.conn, "e1", "fake", "unknown", "2020-01-01T00:00:00.000Z");
    let err = remove_plugin(&e.conn, "fake").unwrap_err();
    assert!(
        matches!(
            err,
            Mu3Error::GuardRefused {
                code: "PLUGIN_IN_USE",
                ..
            }
        ),
        "{err:?}"
    );
    e.conn
        .execute("UPDATE effects SET status='applied'", [])
        .unwrap();

    e.conn
        .execute(
            "INSERT INTO hosts (name, plugin_name, host_ref, state, created_at, updated_at)
             VALUES ('h', 'fake', 'r', 'ready', 'now', 'now')",
            [],
        )
        .unwrap();
    assert_eq!(
        remove_plugin(&e.conn, "fake").unwrap_err().code(),
        "PLUGIN_IN_USE"
    );
    e.conn
        .execute("UPDATE hosts SET state='released'", [])
        .unwrap();
    // Historical rows still hold an FK on the plugin: refused rather than crashing.
    assert_eq!(
        remove_plugin(&e.conn, "fake").unwrap_err().code(),
        "PLUGIN_IN_USE"
    );

    // A plugin with no references can be removed.
    let q = e.bin_dir.join("plug2");
    write_exe(&q, &script("", "v2"), 0o700);
    register_plugin(&e.conn, "clean", &argv(&q), false).unwrap();
    remove_plugin(&e.conn, "clean").unwrap();
    assert!(find_plugin(&e.conn, "clean").unwrap().is_none());
    assert!(matches!(
        remove_plugin(&e.conn, "clean").unwrap_err(),
        Mu3Error::NotFound(_)
    ));
}

#[test]
fn ancestor_directory_must_be_owned_by_owner_or_root() {
    use std::os::unix::fs::chown;
    let e = env();
    let sub = e.bin_dir.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    let p = sub.join("plug");
    write_exe(&p, &script("", "v1"), 0o700);
    // Owned by us: fine.
    verify_plugin_executable(&p).unwrap();
    // A foreign-owned (non-root, non-us) ancestor can only be fabricated as root.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        chown(&sub, Some(4242), None).unwrap();
        let err = verify_plugin_executable(&p).unwrap_err();
        assert_eq!(err.code(), "PLUGIN_UNSAFE");
        assert!(err.to_string().contains("owned by uid 4242"), "{err}");
    } else {
        eprintln!("skipping foreign-owner half: needs root to chown");
    }
}

#[test]
fn workspace_status_requires_explicit_dirty() {
    let e = env();
    let arms = r#"  *'"method":"workspace.status"'*)
    printf '{"jsonrpc":"2.0","id":%s,"result":{"head_sha":"abc123","branch":"b","detached":false,"untracked_count":0}}\n' "$id" ;;"#;
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();
    let err = workspace_status(&e.conn, "fake", Some("h"), "/w").unwrap_err();
    assert_eq!(err.code(), "PLUGIN_BAD_RESPONSE", "{err}");
}

#[test]
fn before_spawn_callback_runs_after_effect_insert_and_before_child_spawn() {
    let e = env();
    let marker = e._dir.path().join("spawned");
    let arms = format!(
        r#"  *'"method":"host.acquire"'*)
    touch {m}
    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"host_ref":"h-%s"}}}}\n' "$id" "$eid" ;;"#,
        m = marker.display()
    );
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script(&arms, "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();

    let seen = std::cell::RefCell::new(None::<String>);
    let cb = |eid: &str| -> mu3::error::Result<()> {
        assert!(
            !marker.exists(),
            "child must not be spawned before the callback"
        );
        let (status, _) = effect_status(&e.conn, eid);
        assert_eq!(status, "pending", "effect row must already exist");
        *seen.borrow_mut() = Some(eid.to_string());
        Ok(())
    };
    let (effect_id, _res) = mu3::plugin::call_mutating_rpc_with(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        Some("host"),
        Some("h1"),
        json!({}),
        Some(10),
        Some(&cb),
    )
    .unwrap();
    assert_eq!(seen.borrow().as_deref(), Some(effect_id.as_str()));
    assert!(marker.exists());

    // A failing callback means the plugin is never spawned and the effect is not_applied.
    fs::remove_file(&marker).unwrap();
    let failing =
        |_: &str| -> mu3::error::Result<()> { Err(Mu3Error::InvalidInput("nope".into())) };
    let err = mu3::plugin::call_mutating_rpc_with(
        &e.conn,
        "fake",
        "host.acquire",
        None,
        Some("host"),
        Some("h2"),
        json!({}),
        Some(10),
        Some(&failing),
    )
    .unwrap_err();
    assert!(matches!(err, Mu3Error::InvalidInput(_)));
    assert!(
        !marker.exists(),
        "child must not run when the callback fails"
    );
    let st: String = e
        .conn
        .query_row(
            "SELECT status FROM effects WHERE subject_id = 'h2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(st, "not_applied");
}

#[test]
fn reconcile_refuses_in_flight_pending_effect() {
    let e = env();
    let p = e.bin_dir.join("plug");
    write_exe(&p, &script("", "v1"), 0o700);
    register_plugin(&e.conn, "fake", &argv(&p), false).unwrap();
    e.conn
        .execute(
            "INSERT INTO effects (effect_id, workstream_id, plugin_name, method, subject_kind, subject_id,
                                  params_json, params_hash, status, result_json, deadline_at, created_at, updated_at)
             VALUES ('eff-live', NULL, 'fake', 'host.acquire', 'host', 'h1', '{}', 'abc',
                     'pending', '{}', '2999-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
    let err = reconcile_effect_with_repair(&e.conn, "eff-live").unwrap_err();
    assert_eq!(err.code(), "EFFECT_STILL_RUNNING", "{err}");
}

#[test]
fn manual_resolution_rolls_back_with_audit_insert() {
    let e = env();
    insert_plugin_row(&e.conn, "p");
    insert_effect(&e.conn, "audit", "p", "unknown", "2020-01-01T00:00:00.000Z");
    let ws = mu3::ops::ws_init(&e.conn, "audit", None, "main", "refs/heads/main", None).unwrap();
    e.conn
        .execute(
            "UPDATE effects SET workstream_id = ?1 WHERE effect_id = 'audit'",
            [ws.id],
        )
        .unwrap();
    e.conn
        .execute_batch(
            "CREATE TRIGGER fail_audit BEFORE INSERT ON events WHEN NEW.kind = 'mutation'
         BEGIN SELECT RAISE(ABORT, 'audit insert failed'); END;",
        )
        .unwrap();

    let err = resolve_effect_manual_with_repair(&e.conn, "audit", false, "checked manually", None)
        .unwrap_err();
    assert!(err.to_string().contains("audit insert failed"));
    assert_eq!(effect_status(&e.conn, "audit").0, "unknown");
    e.conn.execute_batch("DROP TRIGGER fail_audit").unwrap();
    resolve_effect_manual_with_repair(&e.conn, "audit", false, "checked manually", None).unwrap();
    let (count, body): (i64, String) = e
        .conn
        .query_row(
            "SELECT COUNT(*), body FROM events WHERE kind = 'mutation'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert!(body.contains("checked manually"));
}

#[test]
fn reconcile_preserves_manual_resolution_during_rpc() {
    let e = env();
    let p = e.bin_dir.join("plug");
    let entered = e._dir.path().join("entered");
    let resume = e._dir.path().join("resume");
    let arms = r#"  *'"method":"effect.reconcile"'*)
    touch "$1"
    while [ ! -f "$2" ]; do sleep 0.01; done
    printf '{"jsonrpc":"2.0","id":%s,"result":{"state":"applied","result":{"host_ref":"stale"}}}\n' "$id" ;;"#;
    write_exe(&p, &script(arms, "v1"), 0o700);
    register_plugin(
        &e.conn,
        "fake",
        &[
            argv(&p)[0].clone(),
            entered.display().to_string(),
            resume.display().to_string(),
        ],
        false,
    )
    .unwrap();
    insert_effect(
        &e.conn,
        "race",
        "fake",
        "unknown",
        "2020-01-01T00:00:00.000Z",
    );

    let db_path = e._dir.path().join("mu3.db");
    let worker = std::thread::spawn(move || {
        let conn = open_db(&db_path).unwrap();
        reconcile_effect_with_repair(&conn, "race").unwrap().effect
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(entered.exists());
    let manual =
        resolve_effect_manual_with_repair(&e.conn, "race", false, "provider confirmed", None)
            .unwrap()
            .effect;
    fs::write(resume, []).unwrap();
    let observed = worker.join().unwrap();
    assert_eq!(observed.status, manual.status);
    assert_eq!(observed.result, manual.result);
    assert_eq!(
        effect_status(&e.conn, "race").1["reason"],
        "provider confirmed"
    );
}
