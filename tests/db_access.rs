//! How `mu3` touches SQLite: index use, additive index creation, lock-free reads, and
//! `status --section` projections that must match the full snapshot.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;

use mu3::db::{open_db, SCHEMA_VERSION};
use mu3::model::*;
use mu3::ops::*;
use rusqlite::{Connection, ErrorCode};
use serde_json::{json, Map, Value};
use tempfile::{tempdir, TempDir};

const INDEXES: [&str; 7] = [
    "idx_edges_blocked_blocker",
    "idx_effects_pending_exp",
    "idx_events_ws_human_needed",
    "idx_runs_unit_lookup",
    "idx_runs_worktree",
    "idx_runs_ws_in_flight",
    "idx_runs_ws_undisposed",
];

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn temp_db() -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mu3.db");
    (dir, path)
}

/// The mu3-created lookup indexes present in the database, sorted by name.
fn lookup_indexes(c: &Connection) -> Vec<String> {
    let mut stmt = c
        .prepare("SELECT name FROM sqlite_master WHERE type = 'index' ORDER BY name")
        .unwrap();
    let names = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    names
        .map(|n| n.unwrap())
        .filter(|n| INDEXES.contains(&n.as_str()))
        .collect()
}

fn user_version(c: &Connection) -> i32 {
    c.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

/// Changes whenever another connection commits a write.
fn data_version(c: &Connection) -> i64 {
    c.query_row("PRAGMA data_version", [], |r| r.get(0))
        .unwrap()
}

/// A database as an older `mu3` left it: current `user_version`, none of the lookup indexes.
fn legacy_db(path: &Path) -> Connection {
    drop(open_db(path).unwrap());
    let c = Connection::open(path).unwrap();
    for name in INDEXES {
        c.execute_batch(&format!("DROP INDEX {name}")).unwrap();
    }
    assert!(lookup_indexes(&c).is_empty());
    assert_eq!(user_version(&c), SCHEMA_VERSION);
    c
}

fn reserve(c: &Connection, unit: Option<&str>, kind: RunKind, wave: Option<&str>) -> Run {
    let mut a = RunReserve::new("w", kind);
    a.unit_local_id = unit;
    a.wave = wave;
    run_reserve(c, &a).unwrap()
}

fn settle_work(c: &Connection, id: &str, head: &str) {
    let settle = RunSettle {
        head_sha: Some(head),
        has_non_empty_diff: Some(true),
        summary: Some("a long summary"),
        evidence: Some("a long evidence"),
        ..RunSettle::new(RunStatus::Done)
    };
    run_settle(c, id, &settle).unwrap();
}

fn review(c: &Connection, unit: &str, subject: &str, verdict: Verdict) {
    let mut a = RunReserve::new("w", RunKind::Review);
    a.unit_local_id = Some(unit);
    a.subject_sha = Some(subject);
    let id = run_reserve(c, &a).unwrap().id;
    let settle = RunSettle {
        verdict: Some(verdict),
        ..RunSettle::new(RunStatus::Done)
    };
    run_settle(c, &id, &settle).unwrap();
}

/// One workstream touching every `status` section: a DAG with a goal, settled / in-flight runs,
/// reviews, a landing, open and closed waves (on a unit and standalone), and human events.
fn populate(c: &Connection) {
    ws_init(c, "w", Some("/repo"), "main", "refs/heads/main", None).unwrap();
    let unit = |id: &str, kind| {
        unit_add(c, "w", id, &format!("title {id}"), kind, None, None).unwrap();
    };
    for id in ["landed", "failing", "waved", "blocked"] {
        unit(id, UnitKind::Work);
    }
    unit("finding", UnitKind::Finding);
    unit("goal", UnitKind::Goal);
    for (blocker, blocked) in [
        ("landed", "goal"),
        ("failing", "goal"),
        ("failing", "blocked"),
        ("waved", "blocked"),
    ] {
        unit_edge(c, "w", blocker, blocked, false).unwrap();
    }

    let r = reserve(c, Some("landed"), RunKind::Work, None);
    settle_work(c, &r.id, "h1");
    review(c, "landed", "h1", Verdict::Fail);
    review(c, "landed", "h1", Verdict::Pass);
    let landing = LandingInput {
        run_id: &r.id,
        rung: LandingRung::Landed,
        base_sha: None,
        source_sha: None,
        landed_base_sha: None,
        landed_sha: Some("l1"),
    };
    landing_record(c, &landing).unwrap();
    let done = unit_state(
        c,
        "w",
        "landed",
        UnitStatus::Done,
        StateOpts::default(),
        |_, _| Ok(true),
    )
    .unwrap();
    assert!(done.changed);

    let r = reserve(c, Some("failing"), RunKind::Work, None);
    settle_work(c, &r.id, "h2");
    review(c, "failing", "h2", Verdict::Fail);

    // An undisposed wave with one arm in flight, a fully disposed wave, and a standalone wave.
    let arm = reserve(c, Some("waved"), RunKind::Work, Some("open"));
    settle_work(c, &arm.id, "h3");
    reserve(c, Some("waved"), RunKind::Work, Some("open"));
    let arm = reserve(c, Some("finding"), RunKind::Explore, Some("closed"));
    run_settle(c, &arm.id, &RunSettle::new(RunStatus::Done)).unwrap();
    run_dispose(c, &arm.id, Disposition::Dropped, "not needed", false, None).unwrap();
    reserve(c, None, RunKind::Explore, Some("open"));

    for (body, resolved) in [("answered", true), ("pending", false)] {
        c.execute(
            "INSERT INTO events (workstream_id, kind, body, created_at)
             VALUES (1, 'human_needed', ?1, '2026-01-01T00:00:00.000Z')",
            [body],
        )
        .unwrap();
        if resolved {
            c.execute(
                "INSERT INTO events (workstream_id, kind, body, ref_seq, created_at)
                 VALUES (1, 'human_resolved', 'yes', ?1, '2026-01-01T00:00:01.000Z')",
                [c.last_insert_rowid()],
            )
            .unwrap();
        }
    }
}

/// Runs the `mu3` binary and returns its envelope, requiring success.
fn mu3(db: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_mu3"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "mu3 {args:?}: {raw}");
    serde_json::from_str(&raw).unwrap()
}

// ---------------------------------------------------------------------------
// Query plans
// ---------------------------------------------------------------------------

thread_local! {
    static TRACED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Every statement `f` executes, paired with its `EXPLAIN QUERY PLAN` lines.
fn plans(c: &mut Connection, f: impl FnOnce(&Connection)) -> Vec<(String, Vec<String>)> {
    TRACED.take();
    c.trace(Some(|sql| {
        TRACED.with_borrow_mut(|t| t.push(sql.to_string()));
    }));
    f(c);
    c.trace(None);
    let mut traced = TRACED.take();
    traced.sort();
    traced.dedup();
    traced
        .into_iter()
        .map(|sql| {
            let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let lines = stmt.query_map([], |r| r.get(3)).unwrap();
            let lines = lines.map(|l| l.unwrap()).collect();
            (sql, lines)
        })
        .collect()
}

#[test]
fn hot_queries_use_lookup_indexes_and_never_scan_a_table() {
    let (_dir, path) = temp_db();
    let mut c = open_db(&path).unwrap();
    populate(&c);
    let plans = plans(&mut c, |c| {
        assert!(!next_queue(c, Some("w")).unwrap().is_empty());
        status_header(c, "w", 0).unwrap();
        status_units(c, "w").unwrap();
        status_snapshot(c, "w").unwrap();
        mu3::plugin::sweep_stale_effects(c).unwrap();
        in_flight_runs_within(c, "/wt").unwrap();
        units_within(c, 1, "/wt").unwrap();
    });
    for (sql, plan) in &plans {
        for line in plan {
            // Neither of these reads a table: `EXISTS` probes and walks over a subquery's result.
            let scan = line.starts_with("SCAN ")
                && line != "SCAN CONSTANT ROW"
                && !line.starts_with("SCAN (");
            assert!(!scan, "full scan `{line}` in:\n{sql}");
        }
    }
    for index in INDEXES {
        assert!(
            plans
                .iter()
                .any(|(_, p)| p.iter().any(|l| l.contains(index))),
            "{index} is unused by: {plans:#?}"
        );
    }
}

/// SQLite only picks a partial index when the query repeats its terms, and breaks cost ties by
/// index order, which differs between a fresh and an upgraded database.
#[test]
fn attention_queries_use_the_sparse_partial_indexes() {
    let (_dir, fresh) = temp_db();
    populate(&open_db(&fresh).unwrap());
    let (_dir2, legacy) = temp_db();
    populate(&legacy_db(&legacy));
    let upgrading = open_db(&legacy).unwrap();

    let open = |p| open_db(p).unwrap();
    for (label, mut c) in [
        ("fresh", open(&fresh)),
        ("upgrading", upgrading),
        ("upgraded", open(&legacy)),
    ] {
        let plans = plans(&mut c, |c| {
            next_queue(c, Some("w")).unwrap();
            status_header(c, "w", 0).unwrap();
            status_human_needed(c, "w").unwrap();
        });
        // (predicate, partial index, statements by workstream that have it)
        for (predicate, index, expected) in [
            ("kind = 'human_needed'", "idx_events_ws_human_needed", 3),
            (
                "status IN ('reserved','running','unknown')",
                "idx_runs_ws_in_flight",
                4,
            ),
            (
                "disposition IS NULL AND (kind = 'explore' OR (kind = 'work' AND wave IS NOT NULL))",
                "idx_runs_ws_undisposed",
                2,
            ),
        ] {
            let mut found = 0;
            for (sql, plan) in &plans {
                let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                // The guard's standalone arms (`unit_id IS NULL`) and the per-unit checks are already
                // narrow lookups by unit.
                if sql.contains("workstream_id = ")
                    && !sql.contains("unit_id IS NULL")
                    && !sql.contains("FROM units")
                    && sql.replace("r.", "").contains(predicate)
                {
                    found += 1;
                    assert!(
                        plan.iter().any(|l| l.contains(index)),
                        "{label}: {index} unused by {sql}: {plan:#?}"
                    );
                }
            }
            assert_eq!(found, expected, "{label}: {index}: {plans:#?}");
        }
    }
}

#[test]
fn worktree_lookups_match_whole_directories_through_their_index() {
    let (_dir, fresh) = temp_db();
    populate(&open_db(&fresh).unwrap());
    let (_dir2, legacy) = temp_db();
    populate(&legacy_db(&legacy));
    for path in [fresh, legacy] {
        let mut c = open_db(&path).unwrap();
        let ws = ws_get(&c, "w").unwrap().id;
        let unit = unit_add(&c, "w", "shared", "Shared", UnitKind::Work, None, None).unwrap();
        c.execute("UPDATE runs SET worktree_path = NULL", [])
            .unwrap();
        let mut runs = vec![];
        for dir in ["/wt/a", "/wt/a/sub", "/wt/a-b", "/wt/a0", "/wt", "/wt/A"] {
            let mut r = RunReserve::new("w", RunKind::Review);
            r.unit_local_id = Some(&unit.local_id);
            let id = run_reserve(&c, &r).unwrap().id;
            c.execute(
                "UPDATE runs SET worktree_path = ?1 WHERE id = ?2",
                [dir, &id],
            )
            .unwrap();
            runs.push(id);
        }
        let mut found = in_flight_runs_within(&c, "/wt/a").unwrap();
        found.sort();
        let mut expected = runs[..2].to_vec();
        expected.sort();
        assert_eq!(found, expected);
        let ids = |ws, path| -> Vec<i64> {
            let units = units_within(&c, ws, path).unwrap();
            units.iter().map(|u| u.id).collect()
        };
        assert_eq!(ids(ws, "/wt/a"), [unit.id]);
        assert!(ids(ws, "/wt/b").is_empty());
        assert!(ids(ws + 1, "/wt/a").is_empty(), "another workstream");

        let plans = plans(&mut c, |c| {
            in_flight_runs_within(c, "/wt/a").unwrap();
            units_within(c, ws, "/wt/a").unwrap();
        });
        assert_eq!(plans.len(), 2);
        for (sql, plan) in &plans {
            let used = plan.iter().any(|l| l.contains("idx_runs_worktree"));
            assert!(used, "{sql}: {plan:#?}");
        }
    }
}

#[test]
fn stats_and_worktree_projections_match_the_full_runs() {
    let (_dir, path) = temp_db();
    let mut c = open_db(&path).unwrap();
    populate(&c);
    c.execute_batch(
        "UPDATE runs SET worktree_path = '/wt/' || unit_id WHERE kind = 'work';
         UPDATE runs SET provider = 'p', model = 'm' WHERE kind = 'review';",
    )
    .unwrap();
    let runs = run_list(&c, "w", &RunFilter::default()).unwrap();

    let ws = ws_get(&c, "w").unwrap();
    let key = |unit, status, path: &str| (unit, status, path.to_string());
    let projected: Vec<_> = run_worktrees(&c, ws.id)
        .unwrap()
        .iter()
        .map(|r| key(r.unit_id, r.status, &r.worktree_path))
        .collect();
    let full: Vec<_> = runs
        .iter()
        .filter_map(|r| Some(key(r.unit_id, r.status, r.worktree_path.as_deref()?)))
        .collect();
    assert!(!full.is_empty());
    assert_eq!(projected, full);

    let reads = plans(&mut c, |c| {
        let stats = ws_stats(c, "w").unwrap();
        assert_eq!(stats["runs"]["total"], runs.len());
        assert_eq!(
            stats["landings"],
            json!({ "code_units": 4, "solid_units": 1 })
        );
        assert_eq!(
            stats["reviews"]["rounds_by_unit"],
            json!({ "landed": 2, "failing": 1 })
        );
        assert_eq!(stats["models"][1]["by_kind"], json!({ "review": 3 }));
        run_worktrees(c, ws.id).unwrap();
    });
    for (sql, _) in &reads {
        let wide = sql.contains("evidence") || sql.contains("summary");
        assert!(!wide, "loads wide run columns: {sql}");
    }

    // A landing of an older head is not solid for the current run.
    c.execute_batch("UPDATE runs SET head_sha = 'moved' WHERE head_sha = 'h1'")
        .unwrap();
    assert_eq!(ws_stats(&c, "w").unwrap()["landings"]["solid_units"], 0);
}

// ---------------------------------------------------------------------------
// Additive index creation
// ---------------------------------------------------------------------------

#[test]
fn fresh_database_gets_lookup_indexes() {
    let (_dir, path) = temp_db();
    let c = open_db(&path).unwrap();
    assert_eq!(lookup_indexes(&c), INDEXES);
    assert_eq!(user_version(&c), SCHEMA_VERSION);
}

#[test]
fn legacy_database_gains_indexes_once_without_a_version_bump() {
    let (_dir, path) = temp_db();
    let observer = legacy_db(&path);

    let before = data_version(&observer);
    drop(open_db(&path).unwrap());
    assert_eq!(lookup_indexes(&observer), INDEXES);
    assert_eq!(user_version(&observer), SCHEMA_VERSION);
    let upgraded = data_version(&observer);
    assert_ne!(upgraded, before, "the upgrade itself is a write");

    // With the indexes in place, neither an open nor a read command writes anything.
    drop(open_db(&path).unwrap());
    mu3(&path, &["ws", "list"]);
    assert_eq!(data_version(&observer), upgraded);
}

#[test]
fn partially_indexed_database_gets_only_the_missing_index() {
    let (_dir, path) = temp_db();
    let c = open_db(&path).unwrap();
    c.execute_batch("DROP INDEX idx_edges_blocked_blocker")
        .unwrap();
    assert_eq!(lookup_indexes(&open_db(&path).unwrap()), INDEXES);
}

#[test]
fn legacy_database_still_opens_behind_a_writer_and_upgrades_later() {
    let (_dir, path) = temp_db();
    let writer = legacy_db(&path);
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    mu3(&path, &["ws", "list"]);
    let c = open_db(&path).unwrap();
    assert!(lookup_indexes(&c).is_empty());
    let timeout: i64 = c
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(timeout, 5000, "normal busy timeout must be restored");
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(lookup_indexes(&open_db(&path).unwrap()), INDEXES);
}

#[test]
fn legacy_database_still_opens_when_full_and_upgrades_later() {
    // `max_page_count` is not stored in the file, but shared-cache connections share it, so it
    // also limits the connection `open_db` makes.
    let path = Path::new("file:mu3_full?mode=memory&cache=shared");
    // An in-memory database lives only as long as some connection to it.
    let _keep_alive = Connection::open(path).unwrap();
    let c = legacy_db(path);
    ws_init(&c, "w", None, "main", "refs/heads/main", None).unwrap();
    // Drop the pages freed with the indexes, then forbid growth.
    c.execute_batch("VACUUM").unwrap();
    let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
    let limit = |n: i64| {
        c.query_row(&format!("PRAGMA max_page_count = {n}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(limit(pages), pages);
    let err = c
        .execute_batch("CREATE INDEX probe ON runs(unit_id)")
        .unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DiskFull));

    let full = open_db(path).unwrap();
    assert!(lookup_indexes(&full).is_empty());
    assert!(full.is_autocommit(), "no transaction may be left open");
    assert_eq!(ws_get(&full, "w").unwrap().name, "w");
    drop(full);

    limit(pages + 100);
    assert_eq!(lookup_indexes(&open_db(path).unwrap()), INDEXES);
}

// ---------------------------------------------------------------------------
// Reads never wait for a writer
// ---------------------------------------------------------------------------

#[test]
fn read_commands_succeed_while_another_connection_holds_the_write_lock() {
    let (_dir, path) = temp_db();
    let writer = open_db(&path).unwrap();
    populate(&writer);
    // A pending effect that is not due yet must not trigger the sweep's write either.
    writer
        .execute_batch(
            "INSERT INTO plugins VALUES ('p', '[]', '/p', 'd', 1, '[]', '2026-01-01T00:00:00.000Z');
             INSERT INTO effects (effect_id, plugin_name, method, params_hash, deadline_at,
                                  created_at, updated_at)
             VALUES ('e', 'p', 'm', 'h', '9999-01-01T00:00:00.000Z', 'x', 'x');
             BEGIN IMMEDIATE;",
        )
        .unwrap();
    for args in [
        &["ws", "list"][..],
        &["ws", "stats", "w"],
        &["next"],
        &["status", "--ws", "w"],
        &["status", "--ws", "w", "--section", "all"],
        &["sql", "SELECT 1"],
    ] {
        mu3(&path, args);
    }
    writer.execute_batch("ROLLBACK").unwrap();

    // The sweep still happens once the deadline passes.
    writer
        .execute(
            "UPDATE effects SET deadline_at = '2020-01-01T00:00:00.000Z'",
            [],
        )
        .unwrap();
    mu3(&path, &["ws", "list"]);
    let status: String = writer
        .query_row("SELECT status FROM effects", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "unknown");
}

// ---------------------------------------------------------------------------
// `status --section` projections
// ---------------------------------------------------------------------------

/// `src` restricted to `keys`.
fn pick(src: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .map(|k| (k.to_string(), src[*k].clone()))
        .collect()
}

#[test]
fn status_overview_is_the_default_status_output() {
    let (_dir, path) = temp_db();
    let c = open_db(&path).unwrap();
    populate(&c);
    let next_items = next_queue(&c, Some("w")).unwrap().len();
    let (overview, counts) = status_overview(&c, "w", next_items).unwrap();
    assert_eq!(overview, mu3(&path, &["status", "--ws", "w"])["data"]);
    assert_eq!(counts, overview["counts"]);
}

#[test]
fn status_counts_agree_with_the_default_units() {
    let (_dir, path) = temp_db();
    populate(&open_db(&path).unwrap());
    let status = &mu3(&path, &["status", "--ws", "w"])["data"];
    let units = status["units"].as_array().unwrap();
    let mut by_status = std::collections::BTreeMap::new();
    for u in units {
        *by_status.entry(u["status"].as_str().unwrap()).or_insert(0) += 1;
    }
    assert_eq!(status["counts"]["units_total"], units.len());
    assert_eq!(status["counts"]["units_by_status"], json!(by_status));
}

#[test]
fn status_snapshot_reads_runs_once_and_derives_open_waves() {
    let (_dir, path) = temp_db();
    let mut c = open_db(&path).unwrap();
    populate(&c);
    let queried = status_open_waves(&c, "w").unwrap();
    let plans = plans(&mut c, |c| {
        let snap = status_snapshot(c, "w").unwrap();
        assert_eq!(snap["open_waves"], json!(queried));
    });
    let run_reads = plans.iter().filter(|(sql, _)| sql.contains("FROM runs"));
    assert_eq!(run_reads.count(), 1, "{plans:#?}");
}

#[test]
fn status_sections_match_slices_of_the_full_snapshot() {
    let (_dir, path) = temp_db();
    populate(&open_db(&path).unwrap());
    let status = |args: &[&str]| {
        let argv = [&["status", "--ws", "w"], args].concat();
        mu3(&path, &argv)["data"].clone()
    };
    let all = status(&["--section", "all"]);
    let default = status(&[]);

    // The fixture exercises every section.
    for key in ["edges", "runs", "open_waves", "human_needed", "next_items"] {
        assert!(!all[key].as_array().unwrap().is_empty(), "{key}: {all}");
    }

    // Counts agree with the full data.
    let len = |k: &str| all[k].as_array().unwrap().len();
    let in_flight = all["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "reserved")
        .count();
    let counts = json!({
        "units_total": len("units"),
        "units_by_status": { "open": 5, "done": 1 },
        "edges": len("edges"),
        "runs_total": len("runs"),
        "runs_in_flight": in_flight,
        "open_waves": len("open_waves"),
        "human_needed": len("human_needed"),
        "next_items": len("next_items"),
    });
    assert_eq!(all["counts"], counts);

    // Compact units are derivable from the snapshot's full units, runs and landings.
    let latest = |unit_id: &Value, kind: &str, keys: &[&str]| {
        let runs = all["runs"].as_array().unwrap();
        let run = runs
            .iter()
            .rfind(|r| r["unit_id"] == *unit_id && r["kind"] == kind);
        run.map_or(Value::Null, |r| Value::Object(pick(r, keys)))
    };
    let units: Vec<Value> = all["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| {
            let mut m = pick(
                u,
                &["local_id", "title", "kind", "deliverable", "status", "blockers"],
            );
            let work = ["id", "status", "head_sha", "worktree_path"];
            let review = ["id", "status", "verdict", "subject_sha"];
            m.insert("latest_work".into(), latest(&u["id"], "work", &work));
            m.insert("latest_review".into(), latest(&u["id"], "review", &review));
            let landing = &u["latest_landing"];
            m.insert(
                "latest_landing".into(),
                if landing.is_null() {
                    Value::Null
                } else {
                    json!({ "rung": landing["rung"], "solid": true, "source_sha": landing["source_sha"] })
                },
            );
            Value::Object(m)
        })
        .collect();
    assert_eq!(default["units"], json!(units));
    assert_eq!(default["counts"], counts);

    // Each section, alone and combined, is exactly a slice of the above.
    let sections: [(&str, &[&str]); 7] = [
        ("summary", &["sections"]),
        ("units", &["units"]),
        ("dag", &["units", "edges"]),
        ("runs", &["runs"]),
        ("waves", &["open_waves"]),
        ("human", &["human_needed"]),
        ("next", &["next_items"]),
    ];
    let expect = |requested: &[&str]| {
        let mut m = pick(&default, &["workstream", "counts"]);
        m.insert("requested_sections".into(), json!(requested));
        for (name, keys) in sections {
            if requested.contains(&name) {
                for key in keys {
                    let src = if matches!(*key, "sections" | "units") {
                        &default
                    } else {
                        &all
                    };
                    m.insert(key.to_string(), src[*key].clone());
                }
            }
        }
        Value::Object(m)
    };
    for (name, _) in sections {
        assert_eq!(status(&["--section", name]), expect(&[name]), "{name}");
    }
    let combined = ["dag", "human", "summary"];
    let args = combined.map(|s| ["--section", s]).concat();
    assert_eq!(status(&args), expect(&combined));
}
