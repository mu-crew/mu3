use std::cell::RefCell;

use mu3::db::open_db;
use mu3::error::{Mu3Error, Result};
use mu3::model::*;
use mu3::ops::*;
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn db() -> (TempDir, Connection) {
    let dir = tempdir().unwrap();
    let conn = open_db(&dir.path().join("mu3.db")).unwrap();
    (dir, conn)
}

fn setup() -> (TempDir, Connection) {
    let (d, c) = db();
    ws_init(&c, "w", Some("/repo"), "main", "refs/heads/main", None).unwrap();
    (d, c)
}

fn solid(_: &Unit, _: &Run) -> Result<bool> {
    Ok(true)
}

fn not_solid(_: &Unit, _: &Run) -> Result<bool> {
    Ok(false)
}

fn add(c: &Connection, id: &str, kind: UnitKind) -> Unit {
    unit_add(c, "w", id, &format!("title {id}"), kind, None, None).unwrap()
}

fn state(c: &Connection, id: &str, s: UnitStatus) -> Result<UnitStateOutcome> {
    unit_state(c, "w", id, s, StateOpts::default(), solid)
}

fn state_reason(c: &Connection, id: &str, s: UnitStatus, reason: &str) -> Result<UnitStateOutcome> {
    unit_state(
        c,
        "w",
        id,
        s,
        StateOpts {
            reason: Some(reason),
            ..Default::default()
        },
        solid,
    )
}

fn reserve(c: &Connection, unit: Option<&str>, kind: RunKind, wave: Option<&str>) -> Run {
    let mut a = RunReserve::new("w", kind);
    a.unit_local_id = unit;
    a.wave = wave;
    run_reserve(c, &a).unwrap()
}

fn settle_done_work(c: &Connection, id: &str, head: &str) -> Run {
    run_bind(
        c,
        id,
        &RunBind {
            base_sha: Some("base0"),
            head_sha: Some(head),
            ..Default::default()
        },
    )
    .unwrap();
    run_settle(
        c,
        id,
        &RunSettle {
            head_sha: Some(head),
            has_non_empty_diff: Some(true),
            ..RunSettle::new(RunStatus::Done)
        },
    )
    .unwrap()
}

/// A review/refute run on `unit` with a verdict on `subject_sha`.
fn verdict_run(
    c: &Connection,
    unit: &str,
    kind: RunKind,
    subject_sha: Option<&str>,
    verdict: Verdict,
) -> Run {
    let mut a = RunReserve::new("w", kind);
    a.unit_local_id = Some(unit);
    a.subject_sha = subject_sha;
    let r = run_reserve(c, &a).unwrap();
    run_settle(
        c,
        &r.id,
        &RunSettle {
            verdict: Some(verdict),
            ..RunSettle::new(RunStatus::Done)
        },
    )
    .unwrap()
}

/// Work unit with a settled, non-wave `done` work run (so `current_run_id` is set).
fn code_unit_ready(c: &Connection, id: &str, head: &str) -> Run {
    add(c, id, UnitKind::Work);
    let r = reserve(c, Some(id), RunKind::Work, None);
    settle_done_work(c, &r.id, head)
}

fn refused<T: std::fmt::Debug>(r: Result<T>, code: &str) -> Mu3Error {
    let e = r.expect_err(&format!("expected refusal {code}"));
    assert_eq!(e.code(), code, "unexpected error: {e:?}");
    assert_eq!(e.exit_code(), 2, "refusal {code} must be exit 2");
    e
}

fn violation_codes(e: &Mu3Error) -> Vec<String> {
    e.details()["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["code"].as_str().unwrap().to_string())
        .collect()
}

fn guard_codes<T: std::fmt::Debug>(r: Result<T>) -> Vec<String> {
    let e = r.expect_err("expected Close Guard refusal");
    assert_eq!(e.code(), "CLOSE_GUARD", "{e:?}");
    assert_eq!(e.exit_code(), 2);
    violation_codes(&e)
}

fn mutation_events(c: &Connection) -> Vec<Event> {
    event_list(
        c,
        "w",
        &EventFilter {
            kind: Some(EventKind::Mutation),
            ..Default::default()
        },
    )
    .unwrap()
}

fn status_of(c: &Connection, id: &str) -> UnitStatus {
    unit_get(c, "w", id).unwrap().status
}

// ---------------------------------------------------------------------------
// Workstreams
// ---------------------------------------------------------------------------

#[test]
fn ws_init_get_list_archive() {
    let (_d, c) = db();
    let a = ws_init(
        &c,
        "a",
        None,
        "main",
        "refs/heads/main",
        Some("until green"),
    )
    .unwrap();
    assert_eq!(a.status, WorkstreamStatus::Open);
    assert_eq!(a.stop_rule.as_deref(), Some("until green"));
    ws_init(&c, "b", None, "main", "refs/remotes/origin/main", None).unwrap();
    refused(
        ws_init(&c, "a", None, "main", "refs/heads/main", None),
        "WORKSTREAM_EXISTS",
    );
    assert!(matches!(
        ws_init(&c, "bad", None, "main", "refs/mu3/x", None),
        Err(Mu3Error::InvalidInput(_))
    ));
    assert!(matches!(ws_get(&c, "nope"), Err(Mu3Error::NotFound(_))));
    assert_eq!(ws_list(&c, false).unwrap().len(), 2);

    // Only a closed workstream can be archived.
    refused(ws_archive(&c, "b"), "WORKSTREAM_NOT_CLOSED");
    ws_close(&c, "b", GuardOpts::default(), solid).unwrap();
    let arch = ws_archive(&c, "b").unwrap();
    assert_eq!(arch.status, WorkstreamStatus::Archived);
    let names: Vec<_> = ws_list(&c, false)
        .unwrap()
        .into_iter()
        .map(|w| w.name)
        .collect();
    assert_eq!(names, vec!["a"]);
    assert_eq!(ws_list(&c, true).unwrap().len(), 2);
    refused(ws_archive(&c, "b"), "WORKSTREAM_ARCHIVED");
    // archived workstreams refuse mutations
    refused(
        unit_add(&c, "b", "u", "t", UnitKind::Work, None, None),
        "WORKSTREAM_ARCHIVED",
    );
}

// ---------------------------------------------------------------------------
// Units & DAG
// ---------------------------------------------------------------------------

#[test]
fn unit_add_defaults_and_duplicates() {
    let (_d, c) = setup();
    assert_eq!(add(&c, "g", UnitKind::Goal).deliverable, Deliverable::None);
    assert_eq!(
        add(&c, "f", UnitKind::Finding).deliverable,
        Deliverable::None
    );
    assert_eq!(add(&c, "w1", UnitKind::Work).deliverable, Deliverable::Code);
    assert_eq!(add(&c, "m", UnitKind::Merge).deliverable, Deliverable::Code);
    let custom = unit_add(
        &c,
        "w",
        "w2",
        "t",
        UnitKind::Work,
        Some(Deliverable::None),
        Some("remote_loop"),
    )
    .unwrap();
    assert_eq!(custom.deliverable, Deliverable::None);
    assert_eq!(custom.target_placement.as_deref(), Some("remote_loop"));
    refused(
        unit_add(&c, "w", "g", "t", UnitKind::Goal, None, None),
        "UNIT_EXISTS",
    );
    assert!(matches!(
        unit_add(&c, "w", "x", "t", UnitKind::Goal, None, Some("mars")),
        Err(Mu3Error::InvalidInput(_))
    ));
    assert_eq!(unit_list(&c, "w", None).unwrap().len(), 5);
    assert_eq!(unit_list(&c, "w", Some(UnitStatus::Done)).unwrap().len(), 0);
    assert!(matches!(
        unit_get(&c, "w", "zzz"),
        Err(Mu3Error::NotFound(_))
    ));
}

#[test]
fn dag_cycle_detection_a_b_c_a() {
    let (_d, c) = setup();
    for id in ["A", "B", "C"] {
        add(&c, id, UnitKind::Work);
    }
    assert!(unit_edge(&c, "w", "A", "B", false).unwrap().created);
    assert!(unit_edge(&c, "w", "B", "C", false).unwrap().created);
    // A -> B -> C -> A would close a cycle.
    refused(unit_edge(&c, "w", "C", "A", false), "EDGE_CYCLE");
    // Self loop.
    refused(unit_edge(&c, "w", "A", "A", false), "EDGE_SELF_LOOP");
    // Two-cycle.
    refused(unit_edge(&c, "w", "B", "A", false), "EDGE_CYCLE");
    // Duplicate edge is an idempotent no-op.
    assert!(!unit_edge(&c, "w", "A", "B", false).unwrap().created);
    // Non-cyclic transitive shortcut is fine.
    assert!(unit_edge(&c, "w", "A", "C", false).unwrap().created);
    assert_eq!(edge_list(&c, "w").unwrap().len(), 3);
    // The rejected edge left no trace.
    assert!(!edge_list(&c, "w").unwrap().contains(&EdgeView {
        blocker: "C".into(),
        blocked: "A".into()
    }));
}

#[test]
fn edges_cannot_cross_workstreams() {
    let (_d, c) = setup();
    ws_init(&c, "other", None, "main", "refs/heads/main", None).unwrap();
    add(&c, "A", UnitKind::Work);
    unit_add(&c, "other", "B", "t", UnitKind::Work, None, None).unwrap();
    // 'B' is not a unit of workstream 'w'.
    assert!(matches!(
        unit_edge(&c, "w", "A", "B", false),
        Err(Mu3Error::NotFound(_))
    ));
}

#[test]
fn unedge_requires_reason_logs_mutation_and_refuses_done() {
    let (_d, c) = setup();
    add(&c, "A", UnitKind::Work);
    add(&c, "B", UnitKind::Work);
    unit_edge(&c, "w", "A", "B", false).unwrap();
    refused(unit_unedge(&c, "w", "A", "B", "   "), "REASON_REQUIRED");
    assert_eq!(edge_list(&c, "w").unwrap().len(), 1);
    unit_unedge(&c, "w", "A", "B", "deferred to next quarter").unwrap();
    assert!(edge_list(&c, "w").unwrap().is_empty());
    let m = mutation_events(&c);
    assert_eq!(m.len(), 1);
    assert!(m[0].body.contains("deferred to next quarter"));
    assert_eq!(m[0].meta["op"], "unedge");
    // Missing edge.
    assert!(matches!(
        unit_unedge(&c, "w", "A", "B", "again"),
        Err(Mu3Error::NotFound(_))
    ));

    // Refused on a done blocked unit.
    add(&c, "G", UnitKind::Goal);
    add(&c, "X", UnitKind::Finding);
    unit_edge(&c, "w", "X", "G", false).unwrap();
    state_reason(&c, "X", UnitStatus::Wontfix, "n/a").unwrap();
    state(&c, "G", UnitStatus::Done).unwrap();
    refused(unit_unedge(&c, "w", "X", "G", "cheating"), "UNIT_DONE");
}

#[test]
fn adding_blocker_to_done_unit_refused_unless_reopen() {
    let (_d, c) = setup();
    add(&c, "G", UnitKind::Goal);
    add(&c, "F", UnitKind::Finding);
    state(&c, "G", UnitStatus::Done).unwrap();
    refused(unit_edge(&c, "w", "F", "G", false), "UNIT_DONE");
    assert!(edge_list(&c, "w").unwrap().is_empty());
    assert_eq!(status_of(&c, "G"), UnitStatus::Done);

    let out = unit_edge(&c, "w", "F", "G", true).unwrap();
    assert!(out.created && out.reopened);
    assert_eq!(status_of(&c, "G"), UnitStatus::Open);
    assert!(mutation_events(&c)
        .iter()
        .any(|e| e.meta["op"] == "edge_reopen"));
    // And the goal can no longer close until F is triaged.
    assert!(
        guard_codes(state(&c, "G", UnitStatus::Done)).contains(&"BLOCKERS_UNSATISFIED".to_string())
    );
}

#[test]
fn reopen_with_edge_refused_when_blocked_has_done_dependents() {
    let (_d, c) = setup();
    for id in ["top", "mid", "new"] {
        add(&c, id, UnitKind::Goal);
    }
    unit_edge(&c, "w", "mid", "top", false).unwrap();
    state(&c, "mid", UnitStatus::Done).unwrap();
    state(&c, "top", UnitStatus::Done).unwrap();
    // Reopening `mid` (to give it a blocker) would invalidate done `top`.
    let e = refused(unit_edge(&c, "w", "new", "mid", true), "DEPENDENT_DONE");
    assert_eq!(e.details()["done_dependents"], json!(["top"]));
    assert_eq!(status_of(&c, "mid"), UnitStatus::Done);
}

#[test]
fn reopening_blocker_of_done_unit_is_refused_until_dependents_reopen() {
    let (_d, c) = setup();
    add(&c, "G", UnitKind::Goal);
    add(&c, "F", UnitKind::Finding);
    unit_edge(&c, "w", "F", "G", false).unwrap();
    state_reason(&c, "F", UnitStatus::Rejected, "false positive").unwrap();
    state(&c, "G", UnitStatus::Done).unwrap();

    for target in [UnitStatus::Open, UnitStatus::Active, UnitStatus::Parked] {
        let e = refused(state(&c, "F", target), "DEPENDENT_DONE");
        assert_eq!(e.details()["done_dependents"], json!(["G"]));
    }
    assert_eq!(status_of(&c, "F"), UnitStatus::Rejected);
    // Terminal -> terminal stays satisfied, so it is allowed.
    state_reason(&c, "F", UnitStatus::Wontfix, "still not relevant").unwrap();

    // Reopen the dependent first, then the blocker can be reopened.
    state(&c, "G", UnitStatus::Open).unwrap();
    state(&c, "F", UnitStatus::Open).unwrap();
    assert_eq!(status_of(&c, "F"), UnitStatus::Open);
}

#[test]
fn set_deliverable_logs_mutation_and_refused_on_done() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    let u = unit_set_deliverable(&c, "w", "g", Deliverable::Code, Some("needs a patch")).unwrap();
    assert_eq!(u.deliverable, Deliverable::Code);
    let m = mutation_events(&c);
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].meta["op"], "set_deliverable");
    // No-op change logs nothing more.
    unit_set_deliverable(&c, "w", "g", Deliverable::Code, None).unwrap();
    assert_eq!(mutation_events(&c).len(), 1);

    add(&c, "g2", UnitKind::Goal);
    state(&c, "g2", UnitStatus::Done).unwrap();
    refused(
        unit_set_deliverable(&c, "w", "g2", Deliverable::Code, None),
        "UNIT_DONE",
    );
}

// ---------------------------------------------------------------------------
// Finding triage
// ---------------------------------------------------------------------------

#[test]
fn rejected_wontfix_require_reason_and_satisfy_goal_parked_still_blocks() {
    let (_d, c) = setup();
    add(&c, "G", UnitKind::Goal);
    for f in ["f1", "f2", "f3"] {
        add(&c, f, UnitKind::Finding);
        unit_edge(&c, "w", f, "G", false).unwrap();
    }
    refused(state(&c, "f1", UnitStatus::Rejected), "REASON_REQUIRED");
    refused(
        state_reason(&c, "f1", UnitStatus::Wontfix, "  "),
        "REASON_REQUIRED",
    );
    assert_eq!(status_of(&c, "f1"), UnitStatus::Open);

    state_reason(&c, "f1", UnitStatus::Rejected, "false positive").unwrap();
    state_reason(&c, "f2", UnitStatus::Wontfix, "accepted risk").unwrap();
    let m = mutation_events(&c);
    assert_eq!(m.len(), 2);
    assert!(m[0].body.contains("false positive"));
    assert!(m[1].body.contains("accepted risk"));

    // f3 still open: blocks.
    let codes = guard_codes(state(&c, "G", UnitStatus::Done));
    assert_eq!(codes, vec!["BLOCKERS_UNSATISFIED"]);
    // parked still blocks.
    state(&c, "f3", UnitStatus::Parked).unwrap();
    let e = state(&c, "G", UnitStatus::Done).unwrap_err();
    assert_eq!(violation_codes(&e), vec!["BLOCKERS_UNSATISFIED"]);
    assert_eq!(
        e.details()["violations"][0]["details"]["blockers"][0]["status"],
        "parked"
    );

    // Defer = unedge with reason.
    unit_unedge(&c, "w", "f3", "G", "defer f3 to follow-up").unwrap();
    let out = state(&c, "G", UnitStatus::Done).unwrap();
    assert!(out.changed && out.unit.status == UnitStatus::Done);
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

#[test]
fn run_reserve_bind_lifecycle_and_refusals() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let r = reserve(&c, Some("u"), RunKind::Work, None);
    assert_eq!(r.status, RunStatus::Reserved);
    assert_eq!(r.id.len(), 36, "run id is a UUID");
    assert!(r.settle_seq.is_none());

    let bound = run_bind(
        &c,
        &r.id,
        &RunBind {
            external_run_id: Some("ext-1"),
            external_thread_id: Some("thr-1"),
            session_ref: Some("t3:thr-1"),
            workspace_id: None,
            worktree_path: Some("/wt/1"),
            branch: Some("mu3/1"),
            base_sha: Some("aaa"),
            head_sha: Some("bbb"),
            harness: Some(Harness::Claude),
            provider: Some("claudeAgent"),
            model: Some("claude-sonnet-5-5"),
        },
    )
    .unwrap();
    assert_eq!(bound.harness, Harness::Claude);
    assert_eq!(bound.provider.as_deref(), Some("claudeAgent"));
    assert_eq!(bound.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(bound.status, RunStatus::Running);
    assert_eq!(bound.external_run_id.as_deref(), Some("ext-1"));
    assert_eq!(bound.external_thread_id.as_deref(), Some("thr-1"));
    assert_eq!(bound.session_ref.as_deref(), Some("t3:thr-1"));
    assert_eq!(bound.worktree_path.as_deref(), Some("/wt/1"));
    assert_eq!(bound.branch.as_deref(), Some("mu3/1"));
    assert_eq!(bound.base_sha.as_deref(), Some("aaa"));
    assert_eq!(bound.head_sha.as_deref(), Some("bbb"));
    // Re-bind keeps unspecified fields.
    let again = run_bind(
        &c,
        &r.id,
        &RunBind {
            head_sha: Some("ccc"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(again.head_sha.as_deref(), Some("ccc"));
    assert_eq!(again.worktree_path.as_deref(), Some("/wt/1"));

    assert_eq!(run_get(&c, &r.id).unwrap().id, r.id);
    assert!(matches!(run_get(&c, "nope"), Err(Mu3Error::NotFound(_))));
    // Unknown unit.
    let mut a = RunReserve::new("w", RunKind::Work);
    a.unit_local_id = Some("ghost");
    assert!(matches!(run_reserve(&c, &a), Err(Mu3Error::NotFound(_))));
}

#[test]
fn run_reserve_settle_bind_refused_on_done_unit_and_closed_workstream() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    let in_flight = reserve(&c, Some("g"), RunKind::Explore, None);
    // Finish the explore run & drop it so the goal can close.
    run_settle(&c, &in_flight.id, &RunSettle::new(RunStatus::Cancelled)).unwrap();
    state(&c, "g", UnitStatus::Done).unwrap();

    let mut a = RunReserve::new("w", RunKind::Explore);
    a.unit_local_id = Some("g");
    refused(run_reserve(&c, &a), "UNIT_DONE");

    // A run created before the unit closed (force path) cannot be settled/bound/disposed.
    add(&c, "h", UnitKind::Goal);
    let r = reserve(&c, Some("h"), RunKind::Explore, None);
    unit_state(
        &c,
        "w",
        "h",
        UnitStatus::Done,
        StateOpts {
            force: true,
            reason: Some("test"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    refused(
        run_settle(&c, &r.id, &RunSettle::new(RunStatus::Done)),
        "UNIT_DONE",
    );
    refused(run_bind(&c, &r.id, &RunBind::default()), "UNIT_DONE");
    refused(
        run_dispose(&c, &r.id, Disposition::Dropped, "x", false, None),
        "UNIT_DONE",
    );

    // Closed workstream.
    add(&c, "k", UnitKind::Goal);
    let rk = reserve(&c, Some("k"), RunKind::Explore, None);
    state(&c, "k", UnitStatus::Rejected).unwrap_err(); // needs reason
    state_reason(&c, "k", UnitStatus::Wontfix, "n/a").unwrap();
    // close ws with force (explore run in flight)
    ws_close(
        &c,
        "w",
        GuardOpts {
            force: true,
            reason: Some("test"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    refused(run_reserve(&c, &a), "WORKSTREAM_CLOSED");
    refused(
        run_settle(&c, &rk.id, &RunSettle::new(RunStatus::Done)),
        "WORKSTREAM_CLOSED",
    );
    refused(
        run_bind(&c, &rk.id, &RunBind::default()),
        "WORKSTREAM_CLOSED",
    );
    refused(
        run_dispose(&c, &rk.id, Disposition::Dropped, "x", false, None),
        "WORKSTREAM_CLOSED",
    );
    refused(
        unit_add(&c, "w", "late", "t", UnitKind::Work, None, None),
        "WORKSTREAM_CLOSED",
    );
    refused(unit_edge(&c, "w", "g", "h", false), "WORKSTREAM_CLOSED");
    refused(unit_unedge(&c, "w", "g", "h", "r"), "WORKSTREAM_CLOSED");
    refused(state(&c, "k", UnitStatus::Open), "WORKSTREAM_CLOSED");
    refused(
        unit_set_deliverable(&c, "w", "k", Deliverable::Code, None),
        "WORKSTREAM_CLOSED",
    );
    // Reopen restores mutability.
    refused(ws_reopen(&c, "w", ""), "REASON_REQUIRED");
    ws_reopen(&c, "w", "more work").unwrap();
    refused(ws_reopen(&c, "w", "again"), "WORKSTREAM_NOT_CLOSED");
    state(&c, "k", UnitStatus::Open).unwrap();
}

#[test]
fn run_settle_validates_verdict_against_kind_and_status() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Goal);
    let w = reserve(&c, Some("u"), RunKind::Explore, None);
    refused(
        run_settle(
            &c,
            &w.id,
            &RunSettle {
                verdict: Some(Verdict::Pass),
                ..RunSettle::new(RunStatus::Done)
            },
        ),
        "VERDICT_KIND_MISMATCH",
    );
    let rv = reserve(&c, Some("u"), RunKind::Review, None);
    for bad in [Verdict::Confirmed, Verdict::Refuted, Verdict::Unverified] {
        refused(
            run_settle(
                &c,
                &rv.id,
                &RunSettle {
                    verdict: Some(bad),
                    ..RunSettle::new(RunStatus::Done)
                },
            ),
            "VERDICT_KIND_MISMATCH",
        );
    }
    refused(
        run_settle(
            &c,
            &rv.id,
            &RunSettle {
                verdict: Some(Verdict::Pass),
                ..RunSettle::new(RunStatus::Failed)
            },
        ),
        "VERDICT_REQUIRES_DONE",
    );
    let ok = run_settle(
        &c,
        &rv.id,
        &RunSettle {
            verdict: Some(Verdict::Pass),
            evidence: Some("ran cargo test: 12 passed"),
            summary: Some("lgtm"),
            ..RunSettle::new(RunStatus::Done)
        },
    )
    .unwrap();
    assert_eq!(ok.verdict, Some(Verdict::Pass));
    assert_eq!(ok.evidence.as_deref(), Some("ran cargo test: 12 passed"));
    assert!(ok.finished_at.is_some());
    // Terminal runs are immutable.
    refused(
        run_settle(&c, &rv.id, &RunSettle::new(RunStatus::Cancelled)),
        "RUN_ALREADY_SETTLED",
    );
    // refute verdicts.
    let rf = reserve(&c, Some("u"), RunKind::Refute, None);
    refused(
        run_settle(
            &c,
            &rf.id,
            &RunSettle {
                verdict: Some(Verdict::Pass),
                ..RunSettle::new(RunStatus::Done)
            },
        ),
        "VERDICT_KIND_MISMATCH",
    );
    run_settle(
        &c,
        &rf.id,
        &RunSettle {
            verdict: Some(Verdict::Unverified),
            ..RunSettle::new(RunStatus::Done)
        },
    )
    .unwrap();
    // Only terminal statuses (or unknown) can be settled to.
    let r = reserve(&c, Some("u"), RunKind::Explore, None);
    assert!(matches!(
        run_settle(&c, &r.id, &RunSettle::new(RunStatus::Running)),
        Err(Mu3Error::InvalidInput(_))
    ));
}

#[test]
fn run_settle_done_code_work_requires_non_empty_diff_and_sets_current_run() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let r = reserve(&c, Some("u"), RunKind::Work, None);
    refused(
        run_settle(&c, &r.id, &RunSettle::new(RunStatus::Done)),
        "DIFF_UNVERIFIED",
    );
    refused(
        run_settle(
            &c,
            &r.id,
            &RunSettle {
                has_non_empty_diff: Some(false),
                ..RunSettle::new(RunStatus::Done)
            },
        ),
        "EMPTY_DIFF",
    );
    assert_eq!(unit_get(&c, "w", "u").unwrap().current_run_id, None);
    // failed/cancelled never need a diff and never become current.
    let f = reserve(&c, Some("u"), RunKind::Work, None);
    run_settle(&c, &f.id, &RunSettle::new(RunStatus::Failed)).unwrap();
    assert_eq!(unit_get(&c, "w", "u").unwrap().current_run_id, None);

    let done = settle_done_work(&c, &r.id, "h1");
    assert_eq!(done.status, RunStatus::Done);
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(r.id.as_str())
    );

    // Waved arms never auto-promote.
    add(&c, "t", UnitKind::Work);
    let arm = reserve(&c, Some("t"), RunKind::Work, Some("tourney"));
    settle_done_work(&c, &arm.id, "h2");
    assert_eq!(unit_get(&c, "w", "t").unwrap().current_run_id, None);

    // Non-code unit work runs and standalone runs are not diff-checked.
    add(&c, "n", UnitKind::Goal);
    let nr = reserve(&c, Some("n"), RunKind::Work, None);
    run_settle(&c, &nr.id, &RunSettle::new(RunStatus::Done)).unwrap();
    let sr = reserve(&c, None, RunKind::Work, None);
    run_settle(&c, &sr.id, &RunSettle::new(RunStatus::Done)).unwrap();
}

#[test]
fn settle_seq_is_monotonic_and_backed_by_audit_events() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Goal);
    let mut seqs = Vec::new();
    for _ in 0..3 {
        let r = reserve(&c, Some("u"), RunKind::Review, None);
        let s = run_settle(
            &c,
            &r.id,
            &RunSettle {
                verdict: Some(Verdict::Pass),
                ..RunSettle::new(RunStatus::Done)
            },
        )
        .unwrap();
        seqs.push(s.settle_seq.unwrap());
        let ev = event_list(
            &c,
            "w",
            &EventFilter {
                run_id: Some(&r.id),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ev
            .iter()
            .any(|e| e.seq == s.settle_seq.unwrap() && e.kind == EventKind::Log));
    }
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
}

#[test]
fn run_list_filters() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Goal);
    add(&c, "v", UnitKind::Goal);
    reserve(&c, Some("u"), RunKind::Explore, Some("w1"));
    reserve(&c, Some("u"), RunKind::Review, None);
    reserve(&c, Some("v"), RunKind::Explore, Some("w1"));
    reserve(&c, None, RunKind::Explore, None);
    let all = |f: RunFilter<'_>| run_list(&c, "w", &f).unwrap().len();
    assert_eq!(all(RunFilter::default()), 4);
    assert_eq!(
        all(RunFilter {
            unit_local_id: Some("u"),
            ..Default::default()
        }),
        2
    );
    assert_eq!(
        all(RunFilter {
            wave: Some("w1"),
            ..Default::default()
        }),
        2
    );
    assert_eq!(
        all(RunFilter {
            kind: Some(RunKind::Review),
            ..Default::default()
        }),
        1
    );
    assert_eq!(
        all(RunFilter {
            status: Some(RunStatus::Done),
            ..Default::default()
        }),
        0
    );
}

// ---------------------------------------------------------------------------
// Waves, tournaments, dispose
// ---------------------------------------------------------------------------

#[test]
fn dispose_status_rules_reason_redispose_and_kinds() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let running = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    run_bind(&c, &running.id, &RunBind::default()).unwrap();
    for d in [
        Disposition::Kept,
        Disposition::Dropped,
        Disposition::Deferred,
    ] {
        refused(
            run_dispose(&c, &running.id, d, "why", false, None),
            "DISPOSITION_STATUS",
        );
    }
    let reserved = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    refused(
        run_dispose(&c, &reserved.id, Disposition::Dropped, "why", false, None),
        "DISPOSITION_STATUS",
    );

    // failed/cancelled: dropped|deferred ok, kept refused.
    let failed = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    run_settle(&c, &failed.id, &RunSettle::new(RunStatus::Failed)).unwrap();
    refused(
        run_dispose(&c, &failed.id, Disposition::Kept, "why", false, None),
        "DISPOSITION_STATUS",
    );
    let d = run_dispose(&c, &failed.id, Disposition::Dropped, "crashed", false, None).unwrap();
    assert_eq!(d.disposition, Some(Disposition::Dropped));
    assert_eq!(d.disposition_reason.as_deref(), Some("crashed"));
    let cancelled = reserve(&c, Some("u"), RunKind::Explore, Some("t"));
    run_settle(&c, &cancelled.id, &RunSettle::new(RunStatus::Cancelled)).unwrap();
    run_dispose(
        &c,
        &cancelled.id,
        Disposition::Deferred,
        "later",
        false,
        None,
    )
    .unwrap();

    // reason required
    let done = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    settle_done_work(&c, &done.id, "h1");
    refused(
        run_dispose(&c, &done.id, Disposition::Kept, "  ", false, Some("h1")),
        "REASON_REQUIRED",
    );
    run_dispose(
        &c,
        &done.id,
        Disposition::Kept,
        "best arm",
        false,
        Some("h1"),
    )
    .unwrap();

    // ALREADY_DISPOSED without --redispose (even to the same value).
    let e = refused(
        run_dispose(
            &c,
            &done.id,
            Disposition::Dropped,
            "changed mind",
            false,
            None,
        ),
        "ALREADY_DISPOSED",
    );
    assert_eq!(e.details()["disposition"], "kept");
    refused(
        run_dispose(&c, &done.id, Disposition::Kept, "again", false, Some("h1")),
        "ALREADY_DISPOSED",
    );
    assert_eq!(
        run_get(&c, &done.id).unwrap().disposition,
        Some(Disposition::Kept)
    );
    let re = run_dispose(
        &c,
        &done.id,
        Disposition::Deferred,
        "changed mind",
        true,
        Some("h1"),
    )
    .unwrap();
    assert_eq!(re.disposition, Some(Disposition::Deferred));
    assert_eq!(re.disposition_reason.as_deref(), Some("changed mind"));

    // review/refute runs take no disposition.
    let rv = verdict_run(&c, "u", RunKind::Review, Some("h1"), Verdict::Pass);
    refused(
        run_dispose(&c, &rv.id, Disposition::Kept, "x", false, None),
        "DISPOSITION_NOT_APPLICABLE",
    );

    // Every disposition is audited.
    let m = mutation_events(&c);
    assert!(m.iter().filter(|e| e.meta["op"] == "run_dispose").count() >= 4);
    assert!(m.iter().any(|e| e.body.contains("changed mind")));
}

#[test]
fn tournament_single_winner_and_atomic_current_run() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let a = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    let b = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    settle_done_work(&c, &a.id, "ha");
    settle_done_work(&c, &b.id, "hb");
    assert_eq!(unit_get(&c, "w", "u").unwrap().current_run_id, None);

    run_dispose(&c, &a.id, Disposition::Kept, "winner", false, Some("ha")).unwrap();
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(a.id.as_str())
    );

    // Second kept arm is refused and does not touch current_run_id.
    let e = refused(
        run_dispose(&c, &b.id, Disposition::Kept, "also good", false, Some("hb")),
        "WINNER_EXISTS",
    );
    assert_eq!(e.details()["winner"], a.id);
    assert_eq!(run_get(&c, &b.id).unwrap().disposition, None);
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(a.id.as_str())
    );

    // Moving the winner to dropped clears current_run_id atomically...
    run_dispose(&c, &a.id, Disposition::Dropped, "regressed", true, None).unwrap();
    assert_eq!(unit_get(&c, "w", "u").unwrap().current_run_id, None);
    // ...which lets the other arm be kept and become current.
    run_dispose(
        &c,
        &b.id,
        Disposition::Kept,
        "new winner",
        false,
        Some("hb"),
    )
    .unwrap();
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(b.id.as_str())
    );
    // Deferring the current run also clears it.
    run_dispose(
        &c,
        &b.id,
        Disposition::Deferred,
        "park it",
        true,
        Some("hb"),
    )
    .unwrap();
    assert_eq!(unit_get(&c, "w", "u").unwrap().current_run_id, None);
    // Re-keeping the old arm after being dropped works too.
    run_dispose(&c, &a.id, Disposition::Kept, "back again", true, Some("ha")).unwrap();
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(a.id.as_str())
    );
}

#[test]
fn losing_arm_fail_review_does_not_block_closing_the_winner() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let a = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    let b = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    settle_done_work(&c, &a.id, "sha-a");
    settle_done_work(&c, &b.id, "sha-b");
    // Judges: arm A passes, arm B fails.
    verdict_run(&c, "u", RunKind::Review, Some("sha-a"), Verdict::Pass);
    verdict_run(&c, "u", RunKind::Review, Some("sha-b"), Verdict::Fail);
    verdict_run(&c, "u", RunKind::Refute, Some("sha-b"), Verdict::Refuted);
    run_dispose(&c, &a.id, Disposition::Kept, "winner", false, Some("sha-a")).unwrap();
    run_dispose(
        &c,
        &b.id,
        Disposition::Dropped,
        "judge failed it",
        false,
        None,
    )
    .unwrap();

    let out = state(&c, "u", UnitStatus::Done).unwrap();
    assert!(
        out.changed,
        "loser's fail/refuted verdicts must not block the winner"
    );
}

#[test]
fn fail_verdict_on_current_head_blocks_until_later_pass_supersedes() {
    let (_d, c) = setup();
    let r = code_unit_ready(&c, "u", "head1");
    let fail = verdict_run(&c, "u", RunKind::Review, Some("head1"), Verdict::Fail);
    assert!(fail.settle_seq.is_some());
    let codes = guard_codes(state(&c, "u", UnitStatus::Done));
    assert_eq!(codes, vec!["UNSUPERSEDED_FAIL_VERDICT"]);

    // A fail on a different sha is out of scope.
    verdict_run(&c, "u", RunKind::Review, Some("other"), Verdict::Fail);
    // A *later* pass on the same subject supersedes.
    verdict_run(&c, "u", RunKind::Review, Some("head1"), Verdict::Pass);
    // But the refuter's `refuted` still counts until superseded by a later pass/confirmed.
    verdict_run(&c, "u", RunKind::Refute, Some("head1"), Verdict::Refuted);
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["UNSUPERSEDED_FAIL_VERDICT"]
    );
    verdict_run(&c, "u", RunKind::Refute, Some("head1"), Verdict::Confirmed);
    assert!(state(&c, "u", UnitStatus::Done).unwrap().changed);
    let _ = r;
}

#[test]
fn earlier_pass_does_not_supersede_later_fail() {
    let (_d, c) = setup();
    code_unit_ready(&c, "u", "h");
    verdict_run(&c, "u", RunKind::Review, Some("h"), Verdict::Pass);
    verdict_run(&c, "u", RunKind::Review, Some("h"), Verdict::Fail);
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["UNSUPERSEDED_FAIL_VERDICT"]
    );
}

#[test]
fn none_deliverable_units_scope_verdicts_to_null_subject_sha() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    // A fail with a concrete subject_sha (a losing arm's judge) is out of scope.
    verdict_run(&c, "g", RunKind::Review, Some("arm-sha"), Verdict::Fail);
    // A fail with NULL subject_sha is in scope.
    verdict_run(&c, "g", RunKind::Review, None, Verdict::Fail);
    assert_eq!(
        guard_codes(state(&c, "g", UnitStatus::Done)),
        vec!["UNSUPERSEDED_FAIL_VERDICT"]
    );
    verdict_run(&c, "g", RunKind::Review, None, Verdict::Pass);
    assert!(state(&c, "g", UnitStatus::Done).unwrap().changed);
}

// ---------------------------------------------------------------------------
// Close Guard: the six conditions, dry-run, force
// ---------------------------------------------------------------------------

#[test]
fn guard_1_every_direct_blocker_must_be_terminal() {
    let (_d, c) = setup();
    add(&c, "G", UnitKind::Goal);
    for (id, st) in [
        ("a", None),
        ("b", Some(UnitStatus::Active)),
        ("p", Some(UnitStatus::Parked)),
    ] {
        add(&c, id, UnitKind::Finding);
        unit_edge(&c, "w", id, "G", false).unwrap();
        if let Some(st) = st {
            state(&c, id, st).unwrap();
        }
    }
    let e = state(&c, "G", UnitStatus::Done).unwrap_err();
    assert_eq!(violation_codes(&e), vec!["BLOCKERS_UNSATISFIED"]);
    assert_eq!(
        e.details()["violations"][0]["details"]["blockers"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    state_reason(&c, "a", UnitStatus::Rejected, "r").unwrap();
    state(&c, "b", UnitStatus::Done).unwrap();
    assert_eq!(
        guard_codes(state(&c, "G", UnitStatus::Done)),
        vec!["BLOCKERS_UNSATISFIED"]
    );
    state_reason(&c, "p", UnitStatus::Wontfix, "r").unwrap();
    assert!(state(&c, "G", UnitStatus::Done).unwrap().changed);
}

#[test]
fn guard_2_in_flight_runs_block() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    let r = reserve(&c, Some("g"), RunKind::Review, None);
    assert_eq!(
        guard_codes(state(&c, "g", UnitStatus::Done)),
        vec!["RUNS_IN_FLIGHT"]
    );
    run_bind(&c, &r.id, &RunBind::default()).unwrap();
    assert_eq!(
        guard_codes(state(&c, "g", UnitStatus::Done)),
        vec!["RUNS_IN_FLIGHT"]
    );
    run_settle(&c, &r.id, &RunSettle::new(RunStatus::Unknown)).unwrap();
    assert_eq!(
        guard_codes(state(&c, "g", UnitStatus::Done)),
        vec!["RUNS_IN_FLIGHT"]
    );
    run_settle(&c, &r.id, &RunSettle::new(RunStatus::Cancelled)).unwrap();
    assert!(state(&c, "g", UnitStatus::Done).unwrap().changed);
}

#[test]
fn guard_3_undisposed_explore_and_waved_work_arms_block() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    let ex = reserve(&c, Some("g"), RunKind::Explore, None);
    run_settle(&c, &ex.id, &RunSettle::new(RunStatus::Done)).unwrap();
    assert_eq!(
        guard_codes(state(&c, "g", UnitStatus::Done)),
        vec!["UNDISPOSED_ARMS"]
    );
    run_dispose(&c, &ex.id, Disposition::Dropped, "not useful", false, None).unwrap();
    assert!(state(&c, "g", UnitStatus::Done).unwrap().changed);

    // Waved work arm (code unit): needs disposition even when not the winner.
    add(&c, "u", UnitKind::Work);
    let win = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    let lose = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    settle_done_work(&c, &win.id, "h1");
    settle_done_work(&c, &lose.id, "h2");
    run_dispose(&c, &win.id, Disposition::Kept, "w", false, Some("h1")).unwrap();
    let e = state(&c, "u", UnitStatus::Done).unwrap_err();
    assert_eq!(violation_codes(&e), vec!["UNDISPOSED_ARMS"]);
    assert_eq!(
        e.details()["violations"][0]["details"]["runs"][0]["run"],
        lose.id
    );
    run_dispose(&c, &lose.id, Disposition::Dropped, "lost", false, None).unwrap();
    assert!(state(&c, "u", UnitStatus::Done).unwrap().changed);

    // Non-waved done work runs and failed explore runs do not need a disposition.
    add(&c, "g2", UnitKind::Goal);
    let nw = reserve(&c, Some("g2"), RunKind::Work, None);
    run_settle(&c, &nw.id, &RunSettle::new(RunStatus::Done)).unwrap();
    let fe = reserve(&c, Some("g2"), RunKind::Explore, None);
    run_settle(&c, &fe.id, &RunSettle::new(RunStatus::Failed)).unwrap();
    assert!(state(&c, "g2", UnitStatus::Done).unwrap().changed);
}

#[test]
fn guard_4_code_unit_needs_valid_current_run() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    // No current run.
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["NO_VALID_CURRENT_RUN"]
    );
    // A failed run never becomes current.
    let f = reserve(&c, Some("u"), RunKind::Work, None);
    run_settle(&c, &f.id, &RunSettle::new(RunStatus::Failed)).unwrap();
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["NO_VALID_CURRENT_RUN"]
    );
    // Good run.
    let r = reserve(&c, Some("u"), RunKind::Work, None);
    settle_done_work(&c, &r.id, "h");
    // Even a stale/forged pointer is revalidated: point current_run_id at a review run.
    let rv = verdict_run(&c, "u", RunKind::Review, Some("h"), Verdict::Pass);
    c.execute(
        "UPDATE units SET current_run_id = ?1 WHERE local_id = 'u'",
        [&rv.id],
    )
    .unwrap();
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["NO_VALID_CURRENT_RUN"]
    );
    // Pointer at a run of a different unit.
    add(&c, "other", UnitKind::Work);
    let o = reserve(&c, Some("other"), RunKind::Work, None);
    settle_done_work(&c, &o.id, "ho");
    c.execute(
        "UPDATE units SET current_run_id = ?1 WHERE local_id = 'u'",
        [&o.id],
    )
    .unwrap();
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["NO_VALID_CURRENT_RUN"]
    );
    // Dropped/deferred current run (forged directly in SQL, bypassing dispose's auto-clear).
    c.execute(
        "UPDATE units SET current_run_id = ?1 WHERE local_id = 'u'",
        [&r.id],
    )
    .unwrap();
    c.execute(
        "UPDATE runs SET disposition = 'deferred', disposition_reason = 'x' WHERE id = ?1",
        [&r.id],
    )
    .unwrap();
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["NO_VALID_CURRENT_RUN"]
    );
    c.execute(
        "UPDATE runs SET disposition = NULL, disposition_reason = NULL WHERE id = ?1",
        [&r.id],
    )
    .unwrap();
    assert!(state(&c, "u", UnitStatus::Done).unwrap().changed);
}

#[test]
fn guard_6_landing_must_be_solid_for_code_units_and_goal_blockers() {
    let (_d, c) = setup();
    let run = code_unit_ready(&c, "u", "head-u");
    let mut seen = Vec::new();
    let e = unit_state(
        &c,
        "w",
        "u",
        UnitStatus::Done,
        StateOpts::default(),
        |u: &Unit, r: &Run| {
            seen.push((u.local_id.clone(), r.id.clone(), r.head_sha.clone()));
            Ok(false)
        },
    )
    .unwrap_err();
    assert_eq!(violation_codes(&e), vec!["LANDING_NOT_SOLID"]);
    assert_eq!(
        seen,
        vec![("u".to_string(), run.id.clone(), Some("head-u".to_string()))]
    );
    assert_eq!(status_of(&c, "u"), UnitStatus::Open);

    // A failing git check is a (bypassable) violation, not a crash.
    let e = unit_state(
        &c,
        "w",
        "u",
        UnitStatus::Done,
        StateOpts::default(),
        |_: &Unit, _: &Run| Err(Mu3Error::Git("shallow".into())),
    )
    .unwrap_err();
    assert_eq!(violation_codes(&e), vec!["LANDING_CHECK_FAILED"]);

    // Solid -> closes.
    state(&c, "u", UnitStatus::Done).unwrap();

    // Goal: every done code blocker is re-checked live.
    add(&c, "G", UnitKind::Goal);
    code_unit_ready(&c, "v", "head-v");
    state(&c, "v", UnitStatus::Done).unwrap();
    unit_edge(&c, "w", "u", "G", false).unwrap();
    unit_edge(&c, "w", "v", "G", false).unwrap();
    let mut checked = Vec::new();
    let e = unit_state(
        &c,
        "w",
        "G",
        UnitStatus::Done,
        StateOpts::default(),
        |u: &Unit, _: &Run| {
            checked.push(u.local_id.clone());
            Ok(u.local_id != "v")
        },
    )
    .unwrap_err();
    assert_eq!(violation_codes(&e), vec!["LANDING_NOT_SOLID"]);
    assert_eq!(e.details()["violations"][0]["details"]["unit"], "v");
    assert_eq!(checked, vec!["u", "v"]);
    assert!(state(&c, "G", UnitStatus::Done).unwrap().changed);

    // The goal itself (deliverable none) is never landing-checked; a rejected code blocker is skipped.
    add(&c, "G2", UnitKind::Goal);
    add(&c, "dead", UnitKind::Work);
    unit_edge(&c, "w", "dead", "G2", false).unwrap();
    state_reason(&c, "dead", UnitStatus::Wontfix, "obsolete").unwrap();
    let out = unit_state(
        &c,
        "w",
        "G2",
        UnitStatus::Done,
        StateOpts::default(),
        not_solid,
    )
    .unwrap();
    assert!(out.changed);
}

#[test]
fn close_guard_reports_all_violations_at_once() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    add(&c, "blk", UnitKind::Work);
    unit_edge(&c, "w", "blk", "u", false).unwrap();
    let ex = reserve(&c, Some("u"), RunKind::Explore, None);
    run_settle(&c, &ex.id, &RunSettle::new(RunStatus::Done)).unwrap();
    reserve(&c, Some("u"), RunKind::Review, None);
    let codes = guard_codes(state(&c, "u", UnitStatus::Done));
    assert_eq!(
        codes,
        vec![
            "BLOCKERS_UNSATISFIED",
            "RUNS_IN_FLIGHT",
            "UNDISPOSED_ARMS",
            "NO_VALID_CURRENT_RUN"
        ]
    );
}

#[test]
fn dry_run_reports_without_mutating() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    add(&c, "f", UnitKind::Finding);
    unit_edge(&c, "w", "f", "g", false).unwrap();
    let before = unit_get(&c, "w", "g").unwrap();
    let out = unit_state(
        &c,
        "w",
        "g",
        UnitStatus::Done,
        StateOpts {
            dry_run: true,
            ..Default::default()
        },
        solid,
    )
    .unwrap();
    assert!(out.dry_run && !out.changed && !out.would_pass);
    assert_eq!(out.violations.len(), 1);
    assert_eq!(out.unit.status, UnitStatus::Open);
    assert_eq!(
        unit_get(&c, "w", "g").unwrap().updated_at,
        before.updated_at
    );
    assert!(mutation_events(&c).is_empty());

    state_reason(&c, "f", UnitStatus::Wontfix, "x").unwrap();
    let out = unit_state(
        &c,
        "w",
        "g",
        UnitStatus::Done,
        StateOpts {
            dry_run: true,
            ..Default::default()
        },
        solid,
    )
    .unwrap();
    assert!(out.would_pass && !out.changed);
    assert_eq!(
        status_of(&c, "g"),
        UnitStatus::Open,
        "dry run must not close"
    );

    // dry-run of rejected still validates the reason requirement.
    refused(
        unit_state(
            &c,
            "w",
            "g",
            UnitStatus::Rejected,
            StateOpts {
                dry_run: true,
                ..Default::default()
            },
            solid,
        ),
        "REASON_REQUIRED",
    );
    assert_eq!(status_of(&c, "g"), UnitStatus::Open);
}

#[test]
fn force_with_reason_bypasses_guard_and_logs_mutation() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    add(&c, "f", UnitKind::Finding);
    unit_edge(&c, "w", "f", "g", false).unwrap();
    refused(
        unit_state(
            &c,
            "w",
            "g",
            UnitStatus::Done,
            StateOpts {
                force: true,
                ..Default::default()
            },
            solid,
        ),
        "REASON_REQUIRED",
    );
    refused(
        unit_state(
            &c,
            "w",
            "g",
            UnitStatus::Done,
            StateOpts {
                force: true,
                reason: Some(" "),
                dry_run: false,
            },
            solid,
        ),
        "REASON_REQUIRED",
    );
    assert_eq!(status_of(&c, "g"), UnitStatus::Open);
    let out = unit_state(
        &c,
        "w",
        "g",
        UnitStatus::Done,
        StateOpts {
            force: true,
            reason: Some("shipping hotfix"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    assert!(out.changed && out.forced);
    assert_eq!(out.violations[0].code, "BLOCKERS_UNSATISFIED");
    assert_eq!(status_of(&c, "g"), UnitStatus::Done);
    let m = mutation_events(&c);
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].meta["op"], "unit_done_force");
    assert_eq!(m[0].meta["reason"], "shipping hotfix");
    assert!(m[0].body.contains("shipping hotfix"));

    // Force with nothing to bypass is not logged as a bypass.
    add(&c, "clean", UnitKind::Goal);
    let out = unit_state(
        &c,
        "w",
        "clean",
        UnitStatus::Done,
        StateOpts {
            force: true,
            reason: Some("belt and braces"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    assert!(!out.forced);
    assert_eq!(mutation_events(&c).len(), 1);

    // Force also bypasses a landing failure.
    code_unit_ready(&c, "u", "h");
    let out = unit_state(
        &c,
        "w",
        "u",
        UnitStatus::Done,
        StateOpts {
            force: true,
            reason: Some("offline"),
            dry_run: false,
        },
        not_solid,
    )
    .unwrap();
    assert!(out.forced);
    assert_eq!(out.violations[0].code, "LANDING_NOT_SOLID");
}

#[test]
fn done_is_idempotent_and_reopen_is_audited() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    state(&c, "g", UnitStatus::Done).unwrap();
    let again = state(&c, "g", UnitStatus::Done).unwrap();
    assert!(!again.changed);
    state_reason(&c, "g", UnitStatus::Open, "found more work").unwrap();
    assert_eq!(status_of(&c, "g"), UnitStatus::Open);
    let m = mutation_events(&c);
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].meta["op"], "unit_state");
    assert_eq!(m[0].meta["from"], "done");
}

// ---------------------------------------------------------------------------
// ws close guard
// ---------------------------------------------------------------------------

#[test]
fn ws_close_refuses_non_terminal_units_incl_open_and_parked() {
    let (_d, c) = setup();
    add(&c, "a", UnitKind::Goal);
    add(&c, "b", UnitKind::Goal);
    state(&c, "b", UnitStatus::Parked).unwrap();
    let e = ws_close(&c, "w", GuardOpts::default(), solid).unwrap_err();
    assert_eq!(e.code(), "CLOSE_GUARD");
    assert_eq!(e.exit_code(), 2);
    assert_eq!(violation_codes(&e), vec!["UNITS_NOT_TERMINAL"]);
    assert_eq!(
        e.details()["violations"][0]["details"]["units"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(ws_get(&c, "w").unwrap().status, WorkstreamStatus::Open);
    state(&c, "a", UnitStatus::Done).unwrap();
    state_reason(&c, "b", UnitStatus::Wontfix, "n/a").unwrap();
    let out = ws_close(&c, "w", GuardOpts::default(), solid).unwrap();
    assert!(out.closed && !out.forced);
    assert_eq!(out.workstream.status, WorkstreamStatus::Closed);
    refused(
        ws_close(&c, "w", GuardOpts::default(), solid),
        "WORKSTREAM_CLOSED",
    );
}

#[test]
fn ws_close_standalone_runs_are_checked_but_do_not_block_when_resolved() {
    let (_d, c) = setup();
    add(&c, "g", UnitKind::Goal);
    state(&c, "g", UnitStatus::Done).unwrap();
    // Standalone (unit_id NULL) runs: a review run that is done never blocks.
    let rev = reserve(&c, None, RunKind::Review, None);
    run_settle(
        &c,
        &rev.id,
        &RunSettle {
            verdict: Some(Verdict::Fail),
            ..RunSettle::new(RunStatus::Done)
        },
    )
    .unwrap();
    // A failed standalone work run needs no disposition.
    let failed = reserve(&c, None, RunKind::Work, Some("x"));
    run_settle(&c, &failed.id, &RunSettle::new(RunStatus::Failed)).unwrap();
    // Standalone non-waved done work run needs no disposition either.
    let plain = reserve(&c, None, RunKind::Work, None);
    run_settle(&c, &plain.id, &RunSettle::new(RunStatus::Done)).unwrap();
    assert!(
        ws_close(
            &c,
            "w",
            GuardOpts {
                dry_run: true,
                ..Default::default()
            },
            solid
        )
        .unwrap()
        .would_pass
    );

    // In-flight standalone run blocks.
    let fl = reserve(&c, None, RunKind::Explore, None);
    let e = ws_close(&c, "w", GuardOpts::default(), solid).unwrap_err();
    assert_eq!(violation_codes(&e), vec!["STANDALONE_RUNS_IN_FLIGHT"]);
    run_bind(&c, &fl.id, &RunBind::default()).unwrap();
    assert_eq!(
        violation_codes(&ws_close(&c, "w", GuardOpts::default(), solid).unwrap_err()),
        vec!["STANDALONE_RUNS_IN_FLIGHT"]
    );
    run_settle(&c, &fl.id, &RunSettle::new(RunStatus::Unknown)).unwrap();
    assert_eq!(
        violation_codes(&ws_close(&c, "w", GuardOpts::default(), solid).unwrap_err()),
        vec!["STANDALONE_RUNS_IN_FLIGHT"]
    );
    run_settle(&c, &fl.id, &RunSettle::new(RunStatus::Done)).unwrap();

    // Now it is a done explore run with no disposition.
    let e = ws_close(&c, "w", GuardOpts::default(), solid).unwrap_err();
    assert_eq!(violation_codes(&e), vec!["UNDISPOSED_ARMS"]);
    run_dispose(
        &c,
        &fl.id,
        Disposition::Dropped,
        "nothing useful",
        false,
        None,
    )
    .unwrap();

    // A done standalone waved work arm also blocks.
    let arm = reserve(&c, None, RunKind::Work, Some("tourney"));
    run_settle(&c, &arm.id, &RunSettle::new(RunStatus::Done)).unwrap();
    assert_eq!(
        violation_codes(&ws_close(&c, "w", GuardOpts::default(), solid).unwrap_err()),
        vec!["UNDISPOSED_ARMS"]
    );
    run_dispose(&c, &arm.id, Disposition::Deferred, "later", false, None).unwrap();

    let out = ws_close(&c, "w", GuardOpts::default(), solid).unwrap();
    assert!(out.closed);
}

#[test]
fn ws_close_rechecks_landing_of_every_done_code_unit() {
    let (_d, c) = setup();
    code_unit_ready(&c, "u1", "h1");
    code_unit_ready(&c, "u2", "h2");
    state(&c, "u1", UnitStatus::Done).unwrap();
    state(&c, "u2", UnitStatus::Done).unwrap();
    let mut checked = Vec::new();
    let e = ws_close(&c, "w", GuardOpts::default(), |u: &Unit, _: &Run| {
        checked.push(u.local_id.clone());
        Ok(u.local_id == "u1")
    })
    .unwrap_err();
    assert_eq!(violation_codes(&e), vec!["LANDING_NOT_SOLID"]);
    assert_eq!(checked, vec!["u1", "u2"]);
    // Dry-run reports, does not close.
    let dry = ws_close(
        &c,
        "w",
        GuardOpts {
            dry_run: true,
            ..Default::default()
        },
        not_solid,
    )
    .unwrap();
    assert!(dry.dry_run && !dry.closed && !dry.would_pass);
    assert_eq!(dry.violations.len(), 2);
    assert_eq!(ws_get(&c, "w").unwrap().status, WorkstreamStatus::Open);
    assert!(mutation_events(&c).is_empty());
    assert!(
        ws_close(&c, "w", GuardOpts::default(), solid)
            .unwrap()
            .closed
    );
}

#[test]
fn ws_close_force_requires_reason_and_logs_mutation() {
    let (_d, c) = setup();
    add(&c, "open-unit", UnitKind::Work);
    reserve(&c, None, RunKind::Explore, None);
    refused(
        ws_close(
            &c,
            "w",
            GuardOpts {
                force: true,
                ..Default::default()
            },
            solid,
        ),
        "REASON_REQUIRED",
    );
    refused(
        ws_close(
            &c,
            "w",
            GuardOpts {
                force: true,
                reason: Some(""),
                dry_run: false,
            },
            solid,
        ),
        "REASON_REQUIRED",
    );
    assert_eq!(ws_get(&c, "w").unwrap().status, WorkstreamStatus::Open);
    let out = ws_close(
        &c,
        "w",
        GuardOpts {
            force: true,
            reason: Some("abandoning experiment"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    assert!(out.closed && out.forced);
    let codes: Vec<_> = out.violations.iter().map(|v| v.code).collect();
    assert_eq!(
        codes,
        vec!["UNITS_NOT_TERMINAL", "STANDALONE_RUNS_IN_FLIGHT"]
    );
    let m = mutation_events(&c);
    let forced = m
        .iter()
        .find(|e| e.meta["op"] == "ws_close_force")
        .expect("force logged");
    assert_eq!(forced.meta["reason"], "abandoning experiment");
    // History is retained on closed workstreams (no deletes); archive hides it.
    assert_eq!(unit_list(&c, "w", None).unwrap().len(), 1);
    ws_archive(&c, "w").unwrap();
    assert!(ws_list(&c, false).unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Landings
// ---------------------------------------------------------------------------

#[test]
fn landing_record_and_latest() {
    let (_d, c) = setup();
    let run = code_unit_ready(&c, "u", "head");
    let unit = unit_get(&c, "w", "u").unwrap();
    assert!(landing_latest(&c, unit.id, None).unwrap().is_none());
    let l1 = landing_record(
        &c,
        &LandingInput {
            run_id: &run.id,
            rung: LandingRung::Unverified,
            base_sha: None,
            source_sha: None,
            landed_base_sha: None,
            landed_sha: None,
        },
    )
    .unwrap();
    assert_eq!(l1.target_ref, "refs/heads/main");
    assert_eq!(l1.base_sha.as_deref(), Some("base0"));
    assert_eq!(l1.source_sha.as_deref(), Some("head"));
    let l2 = landing_record(
        &c,
        &LandingInput {
            run_id: &run.id,
            rung: LandingRung::Attested,
            base_sha: None,
            source_sha: None,
            landed_base_sha: Some("lb"),
            landed_sha: Some("ls"),
        },
    )
    .unwrap();
    assert!(l2.id > l1.id);
    let latest = landing_latest(&c, unit.id, None).unwrap().unwrap();
    assert_eq!(latest.id, l2.id);
    assert!(latest.rung.is_solid());
    assert_eq!(latest.landed_sha.as_deref(), Some("ls"));
    assert_eq!(
        landing_latest(&c, unit.id, Some("other-run"))
            .unwrap()
            .map(|l| l.id),
        None
    );
    // Runs without a unit cannot carry landings.
    let sr = reserve(&c, None, RunKind::Work, None);
    refused(
        landing_record(
            &c,
            &LandingInput {
                run_id: &sr.id,
                rung: LandingRung::Patch,
                base_sha: None,
                source_sha: None,
                landed_base_sha: None,
                landed_sha: None,
            },
        ),
        "RUN_NOT_ON_UNIT",
    );
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[test]
fn human_needed_resolved_single_resolution_invariant() {
    let (_d, c) = setup();
    ws_init(&c, "other", None, "main", "refs/heads/main", None).unwrap();
    add(&c, "u", UnitKind::Work);
    let mut hn = NewEvent::new(EventKind::HumanNeeded, "need hardware key tap");
    hn.unit_local_id = Some("u");
    let need = event_add(&c, "w", &hn).unwrap();
    let note = event_add(&c, "w", &NewEvent::new(EventKind::Note, "fyi")).unwrap();

    // human_resolved requires ref_seq.
    refused(
        event_add(&c, "w", &NewEvent::new(EventKind::HumanResolved, "ok")),
        "HUMAN_RESOLVED_BAD_REF",
    );
    // ref_seq must point to a human_needed event.
    let mut bad = NewEvent::new(EventKind::HumanResolved, "ok");
    bad.ref_seq = Some(note.seq);
    refused(event_add(&c, "w", &bad), "HUMAN_RESOLVED_BAD_REF");
    // ... in the same workstream.
    let mut cross = NewEvent::new(EventKind::HumanResolved, "ok");
    cross.ref_seq = Some(need.seq);
    refused(event_add(&c, "other", &cross), "CROSS_WORKSTREAM");
    // ... that exists.
    let mut ghost = NewEvent::new(EventKind::HumanResolved, "ok");
    ghost.ref_seq = Some(99_999);
    assert!(matches!(
        event_add(&c, "w", &ghost),
        Err(Mu3Error::NotFound(_))
    ));

    let mut ok = NewEvent::new(EventKind::HumanResolved, "tapped");
    ok.ref_seq = Some(need.seq);
    ok.actor = "human";
    let res = event_add(&c, "w", &ok).unwrap();
    assert_eq!(res.ref_seq, Some(need.seq));
    assert_eq!(res.actor, "human");
    // Second resolution of the same event is refused (single-resolution invariant).
    let e = refused(event_add(&c, "w", &ok), "ALREADY_RESOLVED");
    assert_eq!(e.details()["ref_seq"], need.seq);
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind='human_resolved'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);

    // The partial unique index is the backstop even if the pre-check were bypassed.
    let raw = c.execute(
        "INSERT INTO events(workstream_id, ref_seq, kind, actor, body, created_at)
         VALUES (1, ?1, 'human_resolved', 'x', 'dup', 't')",
        [need.seq],
    );
    assert!(raw.is_err());

    // mutation events are reserved.
    assert!(matches!(
        event_add(&c, "w", &NewEvent::new(EventKind::Mutation, "forged")),
        Err(Mu3Error::InvalidInput(_))
    ));
    assert!(matches!(
        event_add(&c, "w", &NewEvent::new(EventKind::Note, "  ")),
        Err(Mu3Error::InvalidInput(_))
    ));
    // Notes are allowed on closed workstreams.
    ws_close(
        &c,
        "w",
        GuardOpts {
            force: true,
            reason: Some("t"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    event_add(&c, "w", &NewEvent::new(EventKind::Note, "post-mortem")).unwrap();
}

#[test]
fn event_list_filters_and_ordering() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let r = reserve(&c, Some("u"), RunKind::Explore, None);
    for i in 0..5 {
        let mut e = NewEvent::new(EventKind::Note, "n");
        e.meta = json!({ "i": i });
        if i % 2 == 0 {
            e.unit_local_id = Some("u");
        }
        event_add(&c, "w", &e).unwrap();
    }
    let mut b = NewEvent::new(EventKind::Brief, "brief for run");
    b.run_id = Some(&r.id);
    event_add(&c, "w", &b).unwrap();

    let all = event_list(&c, "w", &EventFilter::default()).unwrap();
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
    let notes = event_list(
        &c,
        "w",
        &EventFilter {
            kind: Some(EventKind::Note),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(notes.len(), 5);
    let unit_notes = event_list(
        &c,
        "w",
        &EventFilter {
            unit_local_id: Some("u"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(unit_notes.len(), 3);
    let last2 = event_list(
        &c,
        "w",
        &EventFilter {
            limit: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(last2.len(), 2);
    assert_eq!(last2[1].seq, all.last().unwrap().seq);
    let since = event_list(
        &c,
        "w",
        &EventFilter {
            since_seq: Some(notes[2].seq),
            kind: Some(EventKind::Note),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(since.len(), 2);
    let by_run = event_list(
        &c,
        "w",
        &EventFilter {
            run_id: Some(&r.id),
            kind: Some(EventKind::Brief),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_run.len(), 1);
    assert_eq!(notes[0].meta["i"], 0);
}

// ---------------------------------------------------------------------------
// next / status
// ---------------------------------------------------------------------------

#[test]
fn next_queue_priority_ordering() {
    let (_d, c) = setup();

    // (5) ready open unit
    add(&c, "ready", UnitKind::Work);
    // blocked unit is not ready
    add(&c, "blocked", UnitKind::Work);
    unit_edge(&c, "w", "ready", "blocked", false).unwrap();
    // (4) unit ready to close
    code_unit_ready(&c, "closable", "hc");
    // (3) unknown + stuck reserved
    let unk = reserve(&c, None, RunKind::Explore, None);
    run_settle(&c, &unk.id, &RunSettle::new(RunStatus::Unknown)).unwrap();
    let stuck = reserve(&c, None, RunKind::Explore, None);
    c.execute(
        "UPDATE runs SET created_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
        [&stuck.id],
    )
    .unwrap();
    let _fresh = reserve(&c, None, RunKind::Explore, None); // fresh reserved: not stuck
                                                            // (2) undisposed arm
    add(&c, "tour", UnitKind::Work);
    let arm = reserve(&c, Some("tour"), RunKind::Work, Some("t"));
    settle_done_work(&c, &arm.id, "ha");
    // (1) human needed (created last: must still sort first)
    let need = event_add(
        &c,
        "w",
        &NewEvent::new(EventKind::HumanNeeded, "approve deploy"),
    )
    .unwrap();
    let resolved_need = event_add(
        &c,
        "w",
        &NewEvent::new(EventKind::HumanNeeded, "old question"),
    )
    .unwrap();
    let mut res = NewEvent::new(EventKind::HumanResolved, "done");
    res.ref_seq = Some(resolved_need.seq);
    event_add(&c, "w", &res).unwrap();

    let q = next_queue(&c, Some("w")).unwrap();
    let prios: Vec<u8> = q.iter().map(|i| i.priority).collect();
    assert!(prios.windows(2).all(|p| p[0] <= p[1]), "{prios:?}");
    let cats: Vec<&str> = q.iter().map(|i| i.category).collect();
    assert_eq!(
        cats,
        vec![
            "human_needed",
            "undisposed_arm",
            "stuck_reserved_run", // oldest created_at first
            "unknown_run",
            "needs_landing",
            "ready_unit",
        ],
        "{cats:?}"
    );
    assert_eq!(q[0].event_seq, Some(need.seq));
    assert_eq!(q[1].run_id.as_deref(), Some(arm.id.as_str()));
    assert_eq!(q[2].run_id.as_deref(), Some(stuck.id.as_str()));
    assert_eq!(q[3].run_id.as_deref(), Some(unk.id.as_str()));
    assert_eq!(q[4].unit.as_deref(), Some("closable"));
    let ready: Vec<_> = q
        .iter()
        .filter(|i| i.category == "ready_unit")
        .filter_map(|i| i.unit.clone())
        .collect();
    assert_eq!(ready, vec!["ready"]);
    assert!(q
        .iter()
        .all(|i| !i.hint.argv.is_empty() && i.hint.argv[0] == "mu3"));

    // Resolving the human_needed drops it from the queue; global queue includes the workstream.
    let mut res2 = NewEvent::new(EventKind::HumanResolved, "approved");
    res2.ref_seq = Some(need.seq);
    event_add(&c, "w", &res2).unwrap();
    let q2 = next_queue(&c, None).unwrap();
    assert_eq!(q2.len(), q.len() - 1);
    assert_eq!(q2[0].category, "undisposed_arm");

    // Closed workstreams drop out of the global queue.
    ws_close(
        &c,
        "w",
        GuardOpts {
            force: true,
            reason: Some("t"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    assert!(next_queue(&c, None).unwrap().is_empty());
    assert!(matches!(
        next_queue(&c, Some("ghost")),
        Err(Mu3Error::NotFound(_))
    ));
}

#[test]
fn next_queue_reports_ws_ready_to_close_and_spans_workstreams() {
    let (_d, c) = setup();
    ws_init(&c, "w2", None, "main", "refs/heads/main", None).unwrap();
    add(&c, "g", UnitKind::Goal);
    state(&c, "g", UnitStatus::Done).unwrap();
    unit_add(&c, "w2", "x", "t", UnitKind::Work, None, None).unwrap();
    let q = next_queue(&c, None).unwrap();
    let got: Vec<(String, &str)> = q
        .iter()
        .map(|i| (i.workstream.clone(), i.category))
        .collect();
    assert_eq!(
        got,
        vec![
            ("w".to_string(), "ws_ready_to_close"),
            ("w2".to_string(), "ready_unit")
        ]
    );
}

#[test]
fn status_snapshot_is_complete() {
    let (_d, c) = setup();
    add(&c, "G", UnitKind::Goal);
    let run = code_unit_ready(&c, "impl", "hh");
    unit_edge(&c, "w", "impl", "G", false).unwrap();
    landing_record(
        &c,
        &LandingInput {
            run_id: &run.id,
            rung: LandingRung::Landed,
            base_sha: None,
            source_sha: None,
            landed_base_sha: None,
            landed_sha: Some("hh"),
        },
    )
    .unwrap();
    // open wave: one running, one done-undisposed, one fully disposed wave (excluded)
    add(&c, "tour", UnitKind::Work);
    let a = reserve(&c, Some("tour"), RunKind::Work, Some("open-wave"));
    let b = reserve(&c, Some("tour"), RunKind::Work, Some("open-wave"));
    settle_done_work(&c, &a.id, "wa");
    run_bind(&c, &b.id, &RunBind::default()).unwrap();
    let d = reserve(&c, Some("tour"), RunKind::Explore, Some("closed-wave"));
    run_settle(&c, &d.id, &RunSettle::new(RunStatus::Done)).unwrap();
    run_dispose(&c, &d.id, Disposition::Dropped, "meh", false, None).unwrap();
    event_add(
        &c,
        "w",
        &NewEvent::new(EventKind::HumanNeeded, "pick a color"),
    )
    .unwrap();

    let s = status_snapshot(&c, "w").unwrap();
    assert_eq!(s["workstream"]["name"], "w");
    assert_eq!(s["workstream"]["target_ref"], "refs/heads/main");
    let units = s["units"].as_array().unwrap();
    assert_eq!(units.len(), 3);
    let g = units.iter().find(|u| u["local_id"] == "G").unwrap();
    assert_eq!(g["blockers"], json!(["impl"]));
    assert_eq!(g["kind"], "goal");
    let imp = units.iter().find(|u| u["local_id"] == "impl").unwrap();
    assert_eq!(imp["latest_landing"]["rung"], "landed");
    assert_eq!(imp["current_run_id"], run.id);
    assert_eq!(g["latest_landing"], Value::Null);
    assert_eq!(s["edges"], json!([{ "blocker": "impl", "blocked": "G" }]));
    assert_eq!(s["runs"].as_array().unwrap().len(), 4);
    assert_eq!(s["latest_landings"].as_array().unwrap().len(), 1);
    assert_eq!(s["human_needed"].as_array().unwrap().len(), 1);
    let waves = s["open_waves"].as_array().unwrap();
    assert_eq!(waves.len(), 1, "{waves:?}");
    assert_eq!(waves[0]["wave"], "open-wave");
    assert_eq!(waves[0]["unit"], "tour");
    assert_eq!(waves[0]["pending"], 2);
    assert_eq!(waves[0]["arms"].as_array().unwrap().len(), 2);
    assert!(matches!(
        status_snapshot(&c, "ghost"),
        Err(Mu3Error::NotFound(_))
    ));
}

// ---------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------

fn insert_plugin(c: &Connection, name: &str) {
    c.execute(
        "INSERT INTO plugins(name, argv_json, resolved_path, digest_sha256, protocol_version, seams_json, registered_at)
         VALUES (?1, '[]', '/bin/true', 'd', 1, '{}', 't')",
        [name],
    )
    .unwrap();
}

fn insert_effect(c: &Connection, id: &str, status: &str, created_at: &str) {
    c.execute(
        "INSERT INTO effects(effect_id, plugin_name, method, params_json, params_hash, status, result_json, deadline_at, created_at, updated_at)
         VALUES (?1, 'p', 'host.acquire', '{}', 'h', ?2, '{}', '9999-01-01T00:00:00.000Z', ?3, ?3)",
        rusqlite::params![id, status, created_at],
    )
    .unwrap();
}

#[test]
fn receipts_new_replay_and_params_mismatch() {
    let (_d, c) = db();
    let h1 = receipt_params_hash(&json!({ "a": 1, "b": 2 }));
    let h1b = receipt_params_hash(&json!({ "b": 2, "a": 1 }));
    assert_eq!(h1, h1b, "hash is key-order independent");
    let h2 = receipt_params_hash(&json!({ "a": 1, "b": 3 }));
    assert_ne!(h1, h2);

    assert_eq!(
        receipt_begin(&c, "req-1", "unit add", &h1).unwrap(),
        ReceiptBegin::New
    );
    receipt_finish(
        &c,
        "req-1",
        0,
        &json!({ "v": 1, "ok": true, "data": { "x": 1 }, "next": [] }),
    )
    .unwrap();
    match receipt_begin(&c, "req-1", "unit add", &h1).unwrap() {
        ReceiptBegin::Replay {
            exit_code,
            response_json,
        } => {
            assert_eq!(exit_code, 0);
            assert_eq!(response_json["data"]["x"], 1);
        }
        other => panic!("expected Replay, got {other:?}"),
    }
    // Different params or verb under the same request id.
    assert_eq!(
        receipt_begin(&c, "req-1", "unit add", &h2).unwrap(),
        ReceiptBegin::ParamsMismatch
    );
    assert_eq!(
        receipt_begin(&c, "req-1", "unit edge", &h1).unwrap(),
        ReceiptBegin::ParamsMismatch
    );
    // Refusals are replayed with their exit code too.
    assert_eq!(
        receipt_begin(&c, "req-2", "ws close", &h1).unwrap(),
        ReceiptBegin::New
    );
    receipt_finish(&c, "req-2", 2, &json!({ "ok": false })).unwrap();
    assert_eq!(
        receipt_begin(&c, "req-2", "ws close", &h1).unwrap(),
        ReceiptBegin::Replay {
            exit_code: 2,
            response_json: json!({ "ok": false })
        }
    );
    assert!(matches!(
        receipt_finish(&c, "ghost", 0, &json!({})),
        Err(Mu3Error::NotFound(_))
    ));
    assert!(matches!(
        receipt_attach_effect(&c, "ghost", "e"),
        Err(Mu3Error::NotFound(_))
    ));
    assert!(matches!(
        receipt_begin(&c, " ", "v", "h"),
        Err(Mu3Error::InvalidInput(_))
    ));
}

#[test]
fn receipts_pending_unknown_when_effect_may_have_applied() {
    let (_d, c) = db();
    insert_plugin(&c, "p");
    // Crash before any effect existed: safe to retry.
    assert_eq!(
        receipt_begin(&c, "r0", "host acquire", "h").unwrap(),
        ReceiptBegin::New
    );
    assert_eq!(
        receipt_begin(&c, "r0", "host acquire", "h").unwrap(),
        ReceiptBegin::New
    );

    // Effect attached and still pending/unknown/applied-but-unfinished: must reconcile.
    for (i, status) in ["pending", "unknown", "applied"].into_iter().enumerate() {
        let rid = format!("r-{status}");
        let eid = format!("e-{i}");
        assert_eq!(
            receipt_begin(&c, &rid, "host acquire", "h").unwrap(),
            ReceiptBegin::New
        );
        insert_effect(&c, &eid, status, "2020-01-01T00:00:00.000Z");
        receipt_attach_effect(&c, &rid, &eid).unwrap();
        assert_eq!(
            receipt_begin(&c, &rid, "host acquire", "h").unwrap(),
            ReceiptBegin::PendingUnknown {
                effect_id: eid.clone()
            },
            "status={status}"
        );
        // Params mismatch still wins over pending.
        assert_eq!(
            receipt_begin(&c, &rid, "host acquire", "zzz").unwrap(),
            ReceiptBegin::ParamsMismatch
        );
    }

    // Effect known to be not_applied: retry is safe and the stale effect link is cleared.
    assert_eq!(
        receipt_begin(&c, "r-na", "host acquire", "h").unwrap(),
        ReceiptBegin::New
    );
    insert_effect(&c, "e-na", "not_applied", "2020-01-01T00:00:00.000Z");
    receipt_attach_effect(&c, "r-na", "e-na").unwrap();
    assert_eq!(
        receipt_begin(&c, "r-na", "host acquire", "h").unwrap(),
        ReceiptBegin::New
    );
    let eff: Option<String> = c
        .query_row(
            "SELECT effect_id FROM request_receipts WHERE request_id='r-na'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(eff, None);

    // An unrelated pending/unknown effect created by *another* request after this receipt
    // began is never guessed to be this request's orphan: the effect id is attached before
    // the plugin is spawned, so an unattached receipt provably had no plugin effect.
    assert_eq!(
        receipt_begin(&c, "r-orphan", "host acquire", "h").unwrap(),
        ReceiptBegin::New
    );
    insert_effect(&c, "e-other-request", "unknown", "9999-01-01T00:00:00.000Z");
    assert_eq!(
        receipt_begin(&c, "r-orphan", "host acquire", "h").unwrap(),
        ReceiptBegin::New
    );

    // Once finished, the receipt replays regardless of effects.
    receipt_finish(
        &c,
        "r-orphan",
        1,
        &json!({ "ok": false, "error": { "code": "EFFECT_OUTCOME_UNKNOWN" } }),
    )
    .unwrap();
    assert!(matches!(
        receipt_begin(&c, "r-orphan", "host acquire", "h").unwrap(),
        ReceiptBegin::Replay { exit_code: 1, .. }
    ));
}

// ---------------------------------------------------------------------------
// Hosts & workspaces
// ---------------------------------------------------------------------------

#[test]
fn host_crud_lifecycle() {
    let (_d, c) = db();
    insert_plugin(&c, "p");
    assert!(host_list(&c).unwrap().is_empty());
    let h = in_transaction(&c, |tx| {
        host_upsert_pending_in(tx, "box", "p", None, Some("/srv/repo"), &json!({ "k": 1 }))
    })
    .unwrap();
    assert_eq!(h.state, HostState::Pending);
    assert_eq!(h.host_ref, "");
    assert_eq!(h.meta["k"], 1);
    // a pending host (acquire in flight / crashed) is NOT recyclable
    refused(
        in_transaction(&c, |tx| {
            host_upsert_pending_in(tx, "box", "p", Some("ref-0"), None, &json!({}))
        }),
        "HOST_EXISTS",
    );
    host_update(&c, "box", None, None, |_| Ok(Some(HostState::Unknown))).unwrap();
    refused(
        in_transaction(&c, |tx| {
            host_upsert_pending_in(tx, "box", "p", None, None, &json!({}))
        }),
        "HOST_EXISTS",
    );

    let ready = host_update(
        &c,
        "box",
        Some("ref-1"),
        Some(&json!({ "arch": "x86" })),
        |_| Ok(Some(HostState::Ready)),
    )
    .unwrap();
    assert_eq!(ready.state, HostState::Ready);
    assert_eq!(ready.host_ref, "ref-1");
    assert_eq!(ready.meta["arch"], "x86");
    // live hosts are not clobbered
    refused(
        in_transaction(&c, |tx| {
            host_upsert_pending_in(tx, "box", "p", None, None, &json!({}))
        }),
        "HOST_EXISTS",
    );
    // partial updates keep fields
    let drained = host_update(&c, "box", None, None, |_| Ok(Some(HostState::Draining))).unwrap();
    assert_eq!(drained.host_ref, "ref-1");
    assert_eq!(drained.meta["arch"], "x86");
    host_update(&c, "box", None, None, |_| Ok(Some(HostState::Released))).unwrap();
    // released can be re-acquired
    let re = in_transaction(&c, |tx| {
        host_upsert_pending_in(tx, "box", "p", None, None, &json!({}))
    })
    .unwrap();
    assert_eq!(re.id, h.id);
    assert_eq!(re.state, HostState::Pending);
    assert_eq!(host_list(&c).unwrap().len(), 1);
    assert_eq!(host_get(&c, "box").unwrap().id, h.id);
    assert!(matches!(host_get(&c, "ghost"), Err(Mu3Error::NotFound(_))));
    assert!(matches!(
        host_update(&c, "ghost", None, None, |_| Ok(Some(HostState::Ready))),
        Err(Mu3Error::NotFound(_))
    ));
    // unknown plugin violates the FK
    assert!(in_transaction(&c, |tx| host_upsert_pending_in(
        tx,
        "bad",
        "nope",
        None,
        None,
        &json!({})
    ))
    .is_err());
}

fn in_transaction<T>(
    conn: &rusqlite::Connection,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> mu3::error::Result<T>,
) -> mu3::error::Result<T> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let result = f(&tx)?;
    tx.commit()?;
    Ok(result)
}

#[test]
fn workspace_crud_lifecycle() {
    let (_d, c) = setup();
    insert_plugin(&c, "p");
    let host = host_register(&c, "box", "p", "r", None).unwrap();
    let w = in_transaction(&c, |tx| {
        workspace_upsert_pending(
            tx,
            "w",
            &WorkspaceInput {
                id: Some("eff-1"),
                host_id: Some(host.id),
                plugin_name: Some("p"),
                path: "/pending/path",
                branch: Some("mu3/x"),
                base_sha: Some("b0"),
            },
        )
    })
    .unwrap();
    assert_eq!(w.id, "eff-1");
    assert_eq!(w.state, WorkspaceState::Pending);
    // pending upsert is idempotent
    in_transaction(&c, |tx| {
        workspace_upsert_pending(
            tx,
            "w",
            &WorkspaceInput {
                id: Some("eff-1"),
                path: "/p2",
                ..Default::default()
            },
        )
    })
    .unwrap();
    let active = workspace_mark_state(
        &c,
        "eff-1",
        WorkspaceState::Active,
        &WorkspaceUpdate {
            path: Some("/real/path"),
            head_sha: Some("h1"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(active.state, WorkspaceState::Active);
    assert_eq!(active.path, "/real/path");
    assert_eq!(active.head_sha.as_deref(), Some("h1"));
    // non-pending ids cannot be re-reserved
    refused(
        in_transaction(&c, |tx| {
            workspace_upsert_pending(
                tx,
                "w",
                &WorkspaceInput {
                    id: Some("eff-1"),
                    path: "/x",
                    ..Default::default()
                },
            )
        }),
        "WORKSPACE_EXISTS",
    );
    // minted ids
    let minted = in_transaction(&c, |tx| {
        workspace_upsert_pending(
            tx,
            "w",
            &WorkspaceInput {
                path: "/m",
                ..Default::default()
            },
        )
    })
    .unwrap();
    assert_eq!(minted.id.len(), 36);
    assert_eq!(workspace_list(&c, Some("w")).unwrap().len(), 2);
    assert_eq!(workspace_list(&c, None).unwrap().len(), 2);

    // A run can reference an active workspace of its own workstream (composite FK ok).
    let mut a = RunReserve::new("w", RunKind::Explore);
    a.workspace_id = Some("eff-1");
    a.host_id = Some(host.id);
    a.placement = Placement::RemoteWorkspace;
    a.harness = Harness::Claude;
    let r = run_reserve(&c, &a).unwrap();
    assert_eq!(r.workspace_id.as_deref(), Some("eff-1"));
    assert_eq!(r.placement, Placement::RemoteWorkspace);
    assert_eq!(r.harness, Harness::Claude);
    ws_init(&c, "w2", None, "main", "refs/heads/main", None).unwrap();
    a.ws_name = "w2";
    refused(run_reserve(&c, &a), "CROSS_WORKSTREAM");
    a.ws_name = "w";
    a.workspace_id = Some(&minted.id);
    refused(run_reserve(&c, &a), "WORKSPACE_NOT_ACTIVE");

    workspace_mark_state(
        &c,
        "eff-1",
        WorkspaceState::Removed,
        &WorkspaceUpdate::default(),
    )
    .unwrap();
    assert_eq!(
        workspace_get(&c, "eff-1").unwrap().state,
        WorkspaceState::Removed
    );
    assert_eq!(workspace_get(&c, "eff-1").unwrap().path, "/real/path");
    assert!(matches!(
        workspace_get(&c, "ghost"),
        Err(Mu3Error::NotFound(_))
    ));

    // A removed workspace takes no new runs, and the earlier run keeps its reference.
    a.workspace_id = Some("eff-1");
    refused(run_reserve(&c, &a), "WORKSPACE_NOT_ACTIVE");
    assert_eq!(
        run_get(&c, &r.id).unwrap().workspace_id.as_deref(),
        Some("eff-1")
    );
    // closed workstreams refuse new pending workspaces
    ws_close(
        &c,
        "w",
        GuardOpts {
            force: true,
            reason: Some("t"),
            dry_run: false,
        },
        solid,
    )
    .unwrap();
    refused(
        in_transaction(&c, |tx| {
            workspace_upsert_pending(
                tx,
                "w",
                &WorkspaceInput {
                    path: "/z",
                    ..Default::default()
                },
            )
        }),
        "WORKSTREAM_CLOSED",
    );
}

// ---------------------------------------------------------------------------
// Review-fix regressions (t5)
// ---------------------------------------------------------------------------

#[test]
fn done_to_rejected_or_wontfix_is_blocked_by_done_dependents() {
    let (_d, c) = setup();
    add(&c, "F", UnitKind::Finding);
    add(&c, "G", UnitKind::Goal);
    unit_edge(&c, "w", "F", "G", false).unwrap();
    state(&c, "F", UnitStatus::Done).unwrap();
    state(&c, "G", UnitStatus::Done).unwrap();

    // done -> rejected/wontfix would let G keep standing on a blocker that skipped the guard.
    let e = refused(
        state_reason(&c, "F", UnitStatus::Rejected, "nope"),
        "DEPENDENT_DONE",
    );
    assert_eq!(e.details()["done_dependents"], json!(["G"]));
    refused(
        state_reason(&c, "F", UnitStatus::Wontfix, "nope"),
        "DEPENDENT_DONE",
    );
    assert_eq!(unit_get(&c, "w", "F").unwrap().status, UnitStatus::Done);

    // Reopening the dependent first unblocks it.
    state(&c, "G", UnitStatus::Open).unwrap();
    state_reason(&c, "F", UnitStatus::Rejected, "changed mind").unwrap();
}

#[test]
fn ws_close_blocks_on_in_flight_runs_attached_to_terminal_units() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    reserve(&c, Some("u"), RunKind::Work, None);
    // The unit is rejected while its run is still reserved: UNITS_NOT_TERMINAL is satisfied,
    // but the in-flight run must still block close.
    state_reason(&c, "u", UnitStatus::Rejected, "abandon").unwrap();
    let e = ws_close(&c, "w", GuardOpts::default(), solid).unwrap_err();
    assert_eq!(violation_codes(&e), vec!["RUNS_IN_FLIGHT"]);
}

#[test]
fn ws_archive_requires_closed_and_reopen_accepts_archived() {
    let (_d, c) = setup();
    refused(ws_archive(&c, "w"), "WORKSTREAM_NOT_CLOSED");
    ws_close(&c, "w", GuardOpts::default(), solid).unwrap();
    ws_archive(&c, "w").unwrap();
    refused(ws_archive(&c, "w"), "WORKSTREAM_ARCHIVED");
    let ws = ws_reopen(&c, "w", "needs more work").unwrap();
    assert_eq!(ws.status, WorkstreamStatus::Open);
    refused(ws_reopen(&c, "w", "again"), "WORKSTREAM_NOT_CLOSED");
}

#[test]
fn host_upsert_refuses_unresolved_effect_for_host() {
    let (_d, c) = db();
    insert_plugin(&c, "p");
    for (i, status) in ["pending", "unknown"].into_iter().enumerate() {
        let name = format!("h{i}");
        c.execute(
            "INSERT INTO effects(effect_id, plugin_name, method, subject_kind, subject_id, params_json, params_hash, status, result_json, deadline_at, created_at, updated_at)
             VALUES (?1, 'p', 'host.acquire', 'host', ?2, '{}', 'h', ?3, '{}', '9999-01-01T00:00:00.000Z', 't', 't')",
            rusqlite::params![format!("e{i}"), name, status],
        )
        .unwrap();
        // Even with no host row at all (or a released one), an unresolved effect blocks reuse.
        refused(
            in_transaction(&c, |tx| {
                host_upsert_pending_in(tx, &name, "p", None, None, &json!({}))
            }),
            "HOST_EFFECT_UNRESOLVED",
        );
    }
    // A released host with no unresolved effects is recyclable.
    in_transaction(&c, |tx| {
        host_upsert_pending_in(tx, "free", "p", None, None, &json!({}))
    })
    .unwrap();
    host_update(&c, "free", None, None, |_| Ok(Some(HostState::Released))).unwrap();
    in_transaction(&c, |tx| {
        host_upsert_pending_in(tx, "free", "p", None, None, &json!({}))
    })
    .unwrap();
}

#[test]
fn null_subject_verdicts_count_against_code_unit_current_run() {
    let (_d, c) = setup();
    code_unit_ready(&c, "u", "head1");
    // A review that never recorded a subject must not silently escape the Close Guard.
    verdict_run(&c, "u", RunKind::Review, None, Verdict::Fail);
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["UNSUPERSEDED_FAIL_VERDICT"]
    );
    // A later pass pinned to the current head supersedes it.
    verdict_run(&c, "u", RunKind::Review, Some("head1"), Verdict::Pass);
    assert!(state(&c, "u", UnitStatus::Done).unwrap().changed);
}

#[test]
fn null_subject_pass_does_not_supersede_pinned_fail() {
    let (_d, c) = setup();
    code_unit_ready(&c, "u", "head1");
    verdict_run(&c, "u", RunKind::Review, Some("head1"), Verdict::Fail);
    verdict_run(&c, "u", RunKind::Review, None, Verdict::Pass);
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["UNSUPERSEDED_FAIL_VERDICT"]
    );
}

#[test]
fn verdicts_only_supersede_within_their_own_kind() {
    let (_d, c) = setup();
    code_unit_ready(&c, "u", "h");
    // review fail is not cleared by a refute confirmed ...
    verdict_run(&c, "u", RunKind::Review, Some("h"), Verdict::Fail);
    verdict_run(&c, "u", RunKind::Refute, Some("h"), Verdict::Confirmed);
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["UNSUPERSEDED_FAIL_VERDICT"]
    );
    verdict_run(&c, "u", RunKind::Review, Some("h"), Verdict::Pass);
    assert!(state(&c, "u", UnitStatus::Done).unwrap().changed);
    state(&c, "u", UnitStatus::Open).unwrap();

    // ... and a refute refuted is not cleared by a review pass.
    verdict_run(&c, "u", RunKind::Refute, Some("h"), Verdict::Refuted);
    verdict_run(&c, "u", RunKind::Review, Some("h"), Verdict::Pass);
    assert_eq!(
        guard_codes(state(&c, "u", UnitStatus::Done)),
        vec!["UNSUPERSEDED_FAIL_VERDICT"]
    );
    verdict_run(&c, "u", RunKind::Refute, Some("h"), Verdict::Confirmed);
    assert!(state(&c, "u", UnitStatus::Done).unwrap().changed);
}

#[test]
fn non_wave_work_settle_refused_while_another_arm_is_kept() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let arm = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    settle_done_work(&c, &arm.id, "sha-arm");
    run_dispose(
        &c,
        &arm.id,
        Disposition::Kept,
        "winner",
        false,
        Some("sha-arm"),
    )
    .unwrap();
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(arm.id.as_str())
    );

    let plain = reserve(&c, Some("u"), RunKind::Work, None);
    run_bind(
        &c,
        &plain.id,
        &RunBind {
            base_sha: Some("b"),
            head_sha: Some("h2"),
            ..Default::default()
        },
    )
    .unwrap();
    let e = refused(
        run_settle(
            &c,
            &plain.id,
            &RunSettle {
                has_non_empty_diff: Some(true),
                head_sha: Some("h2"),
                ..RunSettle::new(RunStatus::Done)
            },
        ),
        "WINNER_EXISTS",
    );
    assert_eq!(e.details()["winner"], json!(arm.id));
    // current_run_id was not displaced.
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(arm.id.as_str())
    );
    // Dropping the winner first makes it possible again.
    run_dispose(&c, &arm.id, Disposition::Dropped, "replace", true, None).unwrap();
    run_settle(
        &c,
        &plain.id,
        &RunSettle {
            has_non_empty_diff: Some(true),
            head_sha: Some("h2"),
            ..RunSettle::new(RunStatus::Done)
        },
    )
    .unwrap();
    assert_eq!(
        unit_get(&c, "w", "u").unwrap().current_run_id.as_deref(),
        Some(plain.id.as_str())
    );
}

#[test]
fn run_bind_and_settle_carry_workspace_and_session_without_raw_sql() {
    let (_d, c) = setup();
    insert_plugin(&c, "p");
    let wsp = in_transaction(&c, |tx| {
        workspace_upsert_pending(
            tx,
            "w",
            &WorkspaceInput {
                id: None,
                host_id: None,
                plugin_name: Some("p"),
                path: "",
                branch: None,
                base_sha: Some("b"),
            },
        )
    })
    .unwrap();
    workspace_mark_state(
        &c,
        &wsp.id,
        WorkspaceState::Active,
        &WorkspaceUpdate::default(),
    )
    .unwrap();
    add(&c, "u", UnitKind::Finding);
    let mut a = RunReserve::new("w", RunKind::Explore);
    a.unit_local_id = Some("u");
    a.base_sha = Some("reserve-base");
    let r = run_reserve(&c, &a).unwrap();
    assert_eq!(r.base_sha.as_deref(), Some("reserve-base"));

    let bound = run_bind(
        &c,
        &r.id,
        &RunBind {
            workspace_id: Some(&wsp.id),
            // A late bind must never replace the base captured at reserve time.
            base_sha: Some("late-head"),
            head_sha: Some("late-head"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(bound.workspace_id.as_deref(), Some(wsp.id.as_str()));
    assert_eq!(bound.base_sha.as_deref(), Some("reserve-base"));
    assert_eq!(bound.head_sha.as_deref(), Some("late-head"));
    // The workspace attaches once. A bind that observed its SHAs anywhere else is refused, so the
    // run never ends up with one workspace's id and another checkout's head.
    for workspace_id in [Some("other"), None] {
        let elsewhere = RunBind {
            workspace_id,
            worktree_path: Some("/elsewhere"),
            head_sha: Some("other-head"),
            ..Default::default()
        };
        refused(run_bind(&c, &r.id, &elsewhere), "RUN_WORKSPACE_CONFLICT");
    }
    let rebound = run_bind(&c, &r.id, &RunBind::default()).unwrap();
    assert_eq!(rebound.workspace_id.as_deref(), Some(wsp.id.as_str()));
    assert_eq!(rebound.head_sha.as_deref(), Some("late-head"));
    assert_eq!(rebound.worktree_path, None);

    let settled = run_settle(
        &c,
        &r.id,
        &RunSettle {
            session_ref: Some("t3:thread-9"),
            ..RunSettle::new(RunStatus::Done)
        },
    )
    .unwrap();
    assert_eq!(settled.session_ref.as_deref(), Some("t3:thread-9"));
}

#[test]
fn dry_run_on_already_done_unit_still_evaluates_close_guard() {
    let (_d, c) = setup();
    code_unit_ready(&c, "u", "h");
    state(&c, "u", UnitStatus::Done).unwrap();
    let dry = StateOpts {
        dry_run: true,
        ..Default::default()
    };
    let ok = unit_state(&c, "w", "u", UnitStatus::Done, dry, solid).unwrap();
    assert!(ok.dry_run && !ok.changed && ok.would_pass, "{ok:?}");
    // Landing no longer solid: the dry run must say so instead of unconditionally passing.
    let bad = unit_state(&c, "w", "u", UnitStatus::Done, dry, not_solid).unwrap();
    assert!(!bad.would_pass, "{bad:?}");
    assert_eq!(
        bad.violations.iter().map(|v| v.code).collect::<Vec<_>>(),
        vec!["LANDING_NOT_SOLID"]
    );
    // A real (non-dry) no-op on a done unit is still a plain no-op.
    let noop = unit_state(
        &c,
        "w",
        "u",
        UnitStatus::Done,
        StateOpts::default(),
        not_solid,
    )
    .unwrap();
    assert!(!noop.changed && noop.would_pass);
}

#[test]
fn stale_guard_detects_concurrent_mutation_during_landing_check() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("mu3.db");
    let c1 = mu3::db::open_db(&db_path).unwrap();
    let c2 = mu3::db::open_db(&db_path).unwrap();
    ws_init(&c1, "w", None, "main", "refs/heads/main", None).unwrap();
    code_unit_ready(&c1, "u", "h1");

    // While c1 is inside the landing callback (outside its transaction), c2 settles a newer
    // work run on `u` so `current_run_id` changes; c1's commit transaction must reject with STALE_GUARD.
    let err = unit_state(
        &c1,
        "w",
        "u",
        UnitStatus::Done,
        StateOpts::default(),
        |w, u| {
            let mut r2 = RunReserve::new("w", RunKind::Work);
            r2.unit_local_id = Some("u");
            r2.base_sha = Some("0000000000000000000000000000000000000000");
            let r2 = run_reserve(&c2, &r2).unwrap();
            let mut s2 = RunSettle::new(RunStatus::Done);
            s2.head_sha = Some("2222222222222222222222222222222222222222");
            s2.has_non_empty_diff = Some(true);
            run_settle(&c2, &r2.id, &s2).unwrap();
            solid(w, u)
        },
    )
    .unwrap_err();
    assert_eq!(err.code(), "STALE_GUARD", "{err}");
    assert_eq!(unit_get(&c1, "w", "u").unwrap().status, UnitStatus::Open);
}

/// The per-fail correlated search `unit_db_checks` used before it computed the latest pass once.
const REFERENCE_UNSUPERSEDED: &str = "
    SELECT f.id FROM runs f
    WHERE f.unit_id = ?1 AND (f.subject_sha IS ?2 OR f.subject_sha IS NULL)
      AND ((f.kind = 'review' AND f.verdict = 'fail') OR (f.kind = 'refute' AND f.verdict = 'refuted'))
      AND NOT EXISTS (
        SELECT 1 FROM runs p WHERE p.unit_id = f.unit_id
          AND (p.subject_sha IS ?2 OR (p.subject_sha IS NULL AND f.subject_sha IS NULL))
          AND ((f.kind = 'review' AND p.kind = 'review' AND p.verdict = 'pass')
            OR (f.kind = 'refute' AND p.kind = 'refute' AND p.verdict = 'confirmed'))
          AND p.settle_seq > f.settle_seq)
    ORDER BY f.settle_seq, f.id";

#[test]
fn verdict_supersession_matches_the_pairwise_reference() {
    let (_d, c) = setup();
    code_unit_ready(&c, "code", "head");
    add(&c, "goal", UnitKind::Goal); // deliverable 'none': only unpinned verdicts are in scope
    add(&c, "noise", UnitKind::Work);
    let units = [("code", Some("head")), ("goal", None)]
        .map(|(id, scope)| (id, unit_get(&c, "w", id).unwrap().id, scope));
    let noise = unit_get(&c, "w", "noise").unwrap().id;

    // Every verdict a history can hold: kind x outcome x pinned / unpinned / other subject.
    let mut alphabet = Vec::new();
    for (kind, verdict) in [
        ("review", "pass"),
        ("review", "fail"),
        ("refute", "confirmed"),
        ("refute", "refuted"),
        ("refute", "unverified"),
    ] {
        for subject in [Some("head"), None, Some("other")] {
            alphabet.push((kind, verdict, subject));
        }
    }
    let n = alphabet.len();

    let insert = |unit: i64, i: usize, choice: usize, seq: Option<i64>| {
        let (kind, verdict, subject) = alphabet[choice];
        c.prepare_cached(
            "INSERT INTO runs (id, workstream_id, unit_id, kind, status, verdict, subject_sha,
                               settle_seq, created_at)
             VALUES (?1, 1, ?2, ?3, 'done', ?4, ?5, ?6, 't')",
        )
        .unwrap()
        .execute(rusqlite::params![
            format!("v{unit}-{i:02}"),
            unit,
            kind,
            verdict,
            subject,
            seq
        ])
        .unwrap();
    };
    // How many histories left some fail standing / cleared every fail they had.
    let (mut standing, mut cleared) = (0, 0);
    let mut check = |history: &[(usize, Option<i64>)]| {
        let tx = c.unchecked_transaction().unwrap();
        // Later passes on another unit must never count.
        for choice in 0..n {
            insert(noise, choice, choice, Some(1_000));
        }
        for (local_id, unit, scope) in units {
            for (i, (choice, seq)) in history.iter().enumerate() {
                insert(unit, i, *choice, *seq);
            }
            let expected: Vec<String> = c
                .prepare_cached(REFERENCE_UNSUPERSEDED)
                .unwrap()
                .query_map(rusqlite::params![unit, scope], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let opts = StateOpts {
                dry_run: true,
                ..Default::default()
            };
            let out = unit_state(&c, "w", local_id, UnitStatus::Done, opts, solid).unwrap();
            let actual: Vec<String> = out
                .violations
                .iter()
                .filter(|v| v.code == "UNSUPERSEDED_FAIL_VERDICT")
                .flat_map(|v| v.details["runs"].as_array().unwrap())
                .map(|r| r["run"].as_str().unwrap().to_string())
                .collect();
            let shown: Vec<_> = history.iter().map(|(c, s)| (alphabet[*c], s)).collect();
            assert_eq!(actual, expected, "{local_id}: {shown:?}");
            let has_fail = shown.iter().any(|((_, v, s), _)| {
                ["fail", "refuted"].contains(v) && (*s == scope || s.is_none())
            });
            standing += usize::from(!expected.is_empty());
            cleared += usize::from(has_fail && expected.is_empty());
        }
        tx.rollback().unwrap();
    };

    // Every ordered history of up to three verdicts.
    check(&[]);
    for a in 0..n {
        check(&[(a, Some(1))]);
        for b in 0..n {
            check(&[(a, Some(1)), (b, Some(2))]);
            for d in 0..n {
                check(&[(a, Some(1)), (b, Some(2)), (d, Some(3))]);
            }
        }
    }
    // Longer interleaved histories, with settle order unrelated to insertion order, ties, and
    // verdicts that never got a `settle_seq` (fixed-seed LCG, so failures reproduce).
    let mut state = 0x5eed_u64;
    let mut rand = |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % bound
    };
    for _ in 0..1_000 {
        let history: Vec<_> = (0..4 + rand(12))
            .map(|_| (rand(n), Some(rand(12) as i64).filter(|s| *s > 0)))
            .collect();
        check(&history);
    }
    assert!(standing > 1_000 && cleared > 100, "{standing} / {cleared}");
}

// ---------------------------------------------------------------------------
// Audit regressions
// ---------------------------------------------------------------------------

#[test]
fn keeping_a_code_run_requires_a_check_of_its_current_head() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let arm = reserve(&c, Some("u"), RunKind::Work, Some("t"));
    settle_done_work(&c, &arm.id, "checked");
    // The head moves after the caller checked the checkout.
    run_reobserve(&c, &arm.id, "moved", None, Some(true)).unwrap();

    for verified in [Some("checked"), None] {
        for d in [Disposition::Kept, Disposition::Deferred] {
            let e = refused(
                run_dispose(&c, &arm.id, d, "why", false, verified),
                "HEAD_MISMATCH",
            );
            assert_eq!(e.details()["run_head"], "moved");
        }
    }
    assert_eq!(run_get(&c, &arm.id).unwrap().disposition, None);
    assert_eq!(unit_get(&c, "w", "u").unwrap().current_run_id, None);

    run_dispose(&c, &arm.id, Disposition::Kept, "why", false, Some("moved")).unwrap();
}

/// The `next` categories that mention `unit`.
fn next_categories(c: &Connection, unit: &str) -> Vec<&'static str> {
    next_queue(c, Some("w"))
        .unwrap()
        .iter()
        .filter(|i| i.unit.as_deref() == Some(unit))
        .map(|i| i.category)
        .collect()
}

#[test]
fn next_ignores_a_landing_of_an_earlier_head() {
    let (_d, c) = setup();
    let run = code_unit_ready(&c, "u", "h1");
    let landed = LandingInput {
        run_id: &run.id,
        rung: LandingRung::Landed,
        base_sha: None,
        source_sha: Some("h1"),
        landed_base_sha: None,
        landed_sha: None,
    };
    landing_record(&c, &landed).unwrap();
    assert_eq!(next_categories(&c, "u"), ["ready_to_close"]);

    run_reobserve(&c, &run.id, "h2", None, Some(true)).unwrap();
    assert_eq!(next_categories(&c, "u"), ["needs_landing"]);
}

#[test]
fn next_does_not_restart_a_unit_whose_run_is_unknown() {
    let (_d, c) = setup();
    add(&c, "u", UnitKind::Work);
    let run = reserve(&c, Some("u"), RunKind::Work, None);
    run_settle(&c, &run.id, &RunSettle::new(RunStatus::Unknown)).unwrap();
    assert_eq!(next_categories(&c, "u"), ["unknown_run"]);

    run_settle(&c, &run.id, &RunSettle::new(RunStatus::Cancelled)).unwrap();
    assert_eq!(next_categories(&c, "u"), ["ready_unit"]);
}

thread_local! {
    /// Another connection, and what it runs just before the traced one takes the write lock.
    static RIVAL: RefCell<Option<(Connection, &'static str)>> = const { RefCell::new(None) };
}

/// Runs `f` while a rival writer executes `sql` between its first read and its transaction.
fn with_rival<T>(
    d: &TempDir,
    c: &mut Connection,
    sql: &'static str,
    f: impl Fn(&Connection) -> T,
) -> T {
    let rival = open_db(&d.path().join("mu3.db")).unwrap();
    RIVAL.set(Some((rival, sql)));
    c.trace(Some(|traced| {
        if traced.starts_with("BEGIN") {
            if let Some((rival, sql)) = RIVAL.take() {
                rival.execute_batch(sql).unwrap();
            }
        }
    }));
    let out = f(c);
    c.trace(None);
    assert!(RIVAL.take().is_none(), "the rival writer never ran");
    out
}

#[test]
fn unit_state_reports_the_status_it_actually_replaced() {
    let (d, mut c) = setup();
    add(&c, "u", UnitKind::Work);
    let out = with_rival(&d, &mut c, "UPDATE units SET status = 'active'", |c| {
        state(c, "u", UnitStatus::Parked).unwrap()
    });
    assert_eq!((out.from, out.changed), (UnitStatus::Active, true));

    // The rival already made the same change.
    let out = with_rival(&d, &mut c, "UPDATE units SET status = 'open'", |c| {
        state(c, "u", UnitStatus::Open).unwrap()
    });
    assert_eq!((out.from, out.changed), (UnitStatus::Open, false));
}
