use mu3::db::{open_db, query_readonly_sql, SCHEMA_VERSION};
use mu3::error::Mu3Error;
use serde_json::json;
use tempfile::tempdir;

#[test]
fn schema_initializes_all_11_tables_and_enforces_composite_fks() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mu3.db");
    let conn = open_db(&db_path).unwrap();

    let ver: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA_VERSION);

    let tables: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(
        tables,
        vec![
            "edges",
            "effects",
            "events",
            "hosts",
            "landings",
            "plugins",
            "request_receipts",
            "runs",
            "units",
            "workspaces",
            "workstreams",
        ]
    );

    // Create two workstreams and units to verify composite FK rejects cross-workstream edges.
    let now = "2026-12-12T00:00:00.000Z";
    conn.execute(
        "INSERT INTO workstreams(name, base_ref, target_ref, status, created_at, updated_at) VALUES ('ws1','main','refs/heads/main','open',?1,?1)",
        [now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO workstreams(name, base_ref, target_ref, status, created_at, updated_at) VALUES ('ws2','main','refs/heads/main','open',?1,?1)",
        [now],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO units(workstream_id, local_id, title, kind, deliverable, status, created_at, updated_at) VALUES (1,'u1','unit 1','work','code','open',?1,?1)",
        [now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO units(workstream_id, local_id, title, kind, deliverable, status, created_at, updated_at) VALUES (2,'u2','unit 2','work','code','open',?1,?1)",
        [now],
    )
    .unwrap();

    // Cross-workstream edge MUST fail FK constraint!
    let cross_edge = conn.execute(
        "INSERT INTO edges(workstream_id, blocker_id, blocked_id) VALUES (1, 1, 2)",
        [],
    );
    assert!(
        cross_edge.is_err(),
        "cross-workstream edge should fail composite FK"
    );

    // Partial unique index prevents resolving the same human_needed event twice.
    conn.execute(
        "INSERT INTO events(workstream_id, unit_id, kind, actor, body, created_at) VALUES (1, 1, 'human_needed', 'agent', 'need approval', ?1)",
        [now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events(workstream_id, unit_id, ref_seq, kind, actor, body, created_at) VALUES (1, 1, 1, 'human_resolved', 'human', 'approved', ?1)",
        [now],
    )
    .unwrap();
    let dup_resolve = conn.execute(
        "INSERT INTO events(workstream_id, unit_id, ref_seq, kind, actor, body, created_at) VALUES (1, 1, 1, 'human_resolved', 'human', 'approved again', ?1)",
        [now],
    );
    assert!(
        dup_resolve.is_err(),
        "duplicate human_resolved for same ref_seq must fail"
    );

    // Verdict constrained by run kind.
    let bad_verdict = conn.execute(
        "INSERT INTO runs(id, workstream_id, unit_id, kind, placement, harness, status, verdict, created_at) VALUES ('r1', 1, 1, 'work', 'local', 'pi', 'done', 'pass', ?1)",
        [now],
    );
    assert!(
        bad_verdict.is_err(),
        "work run must not accept verdict='pass'"
    );

    // Disposition constrained by run kind and requires disposition_reason.
    let bad_disp_kind = conn.execute(
        "INSERT INTO runs(id, workstream_id, unit_id, kind, placement, harness, status, disposition, disposition_reason, created_at) VALUES ('r2', 1, 1, 'review', 'local', 'pi', 'done', 'kept', 'why', ?1)",
        [now],
    );
    assert!(
        bad_disp_kind.is_err(),
        "review run must not accept disposition"
    );

    let bad_disp_no_reason = conn.execute(
        "INSERT INTO runs(id, workstream_id, unit_id, kind, placement, harness, status, disposition, created_at) VALUES ('r3', 1, 1, 'explore', 'local', 'pi', 'done', 'kept', ?1)",
        [now],
    );
    assert!(
        bad_disp_no_reason.is_err(),
        "disposition without reason must fail CHECK"
    );
}

#[test]
fn readonly_sql_blocks_attach_pragma_and_writes() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mu3.db");
    let _conn = open_db(&db_path).unwrap();

    // SELECT works.
    let ok = query_readonly_sql(&db_path, "SELECT COUNT(*) AS n FROM workstreams", false).unwrap();
    assert_eq!(ok.rows.len(), 1);
    assert_eq!(ok.rows[0]["n"], 0);

    // ATTACH must be blocked by SQLite authorizer!
    let attach = query_readonly_sql(
        &db_path,
        &format!(
            "ATTACH DATABASE '{}' AS evil",
            dir.path().join("evil.db").display()
        ),
        false,
    );
    assert!(matches!(
        attach,
        Err(Mu3Error::GuardRefused {
            code: "READONLY_SQL",
            ..
        })
    ));

    // PRAGMA must be blocked.
    let pragma = query_readonly_sql(&db_path, "PRAGMA user_version = 99", false);
    assert!(matches!(
        pragma,
        Err(Mu3Error::GuardRefused {
            code: "READONLY_SQL",
            ..
        })
    ));

    // INSERT must be blocked.
    let insert = query_readonly_sql(
        &db_path,
        "INSERT INTO workstreams(name, base_ref, target_ref, status, created_at, updated_at) VALUES ('x','main','refs/heads/main','open','t','t')",
        false,
    );
    assert!(matches!(
        insert,
        Err(Mu3Error::GuardRefused {
            code: "READONLY_SQL",
            ..
        })
    ));
}

#[test]
fn readonly_sql_rejects_multiple_statements_and_allows_recursive_cte() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mu3.db");
    let _conn = open_db(&db_path).unwrap();

    for bad in [
        "SELECT 1; DELETE FROM workstreams",
        "SELECT 1; GARBAGE",
        "SELECT 1; SELECT 2",
        "  SELECT 1 ;  ; SELECT 2;",
        "SELECT 1; -- c\nSELECT 2",
    ] {
        let r = query_readonly_sql(&db_path, bad, false);
        assert!(matches!(r, Err(Mu3Error::InvalidInput(_))), "{bad}: {r:?}");
    }
    // A trailing semicolon / whitespace is fine.
    let ok = query_readonly_sql(&db_path, "SELECT 1 AS one ; \n ;  ", false).unwrap();
    assert_eq!(ok.rows[0]["one"], 1);

    // Read-only recursive CTEs (DAG walks) work.
    let rec = query_readonly_sql(
        &db_path,
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 5) SELECT SUM(x) AS s FROM n",
        false,
    )
    .unwrap();
    assert_eq!(rec.rows[0]["s"], 15);

    // Duplicate column names in joins are disambiguated rather than silently overwritten.
    let dup =
        query_readonly_sql(&db_path, "SELECT 1 AS kind, 2 AS kind, 3 AS kind", false).unwrap();
    assert_eq!(dup.rows[0]["kind"], 1);
    assert_eq!(dup.rows[0]["kind_2"], 2);
    assert_eq!(dup.rows[0]["kind_3"], 3);

    // A suffix never takes the real name of another column, whichever comes first.
    for (sql, expected) in [
        (
            "SELECT 1 AS kind, 2 AS kind, 3 AS kind_2",
            json!({ "kind": 1, "kind_3": 2, "kind_2": 3 }),
        ),
        (
            "SELECT 1 AS kind_2, 2 AS kind, 3 AS kind, 4 AS kind",
            json!({ "kind_2": 1, "kind": 2, "kind_3": 3, "kind_4": 4 }),
        ),
        (
            "SELECT 1 AS a, 2 AS a, 3 AS a_2, 4 AS a_2, 5 AS a_2_2",
            json!({ "a": 1, "a_3": 2, "a_2": 3, "a_2_3": 4, "a_2_2": 5 }),
        ),
    ] {
        let out = query_readonly_sql(&db_path, sql, false).unwrap();
        assert_eq!(out.rows, [expected], "{sql}");
    }
}
