use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use mu3::error::Mu3Error;
use mu3::git::{
    commit_exists, default_target_ref, ensure_complete_repo, evaluate_landing, git_version,
    has_non_empty_diff, is_ancestor, is_valid_sha, observe_worktree, patch_id_of_range,
    resolve_ref, validate_target_ref, worktree_add,
};
use mu3::model::LandingRung;
use tempfile::TempDir;

mod common {
    pub mod git;
}
use common::git::{git, git_command};

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn init_repo() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    (tmp, dir)
}

/// Write `file` with `content` (multi-line so context is stable) and commit; returns the sha.
fn commit_file(dir: &Path, file: &str, content: &str, msg: &str) -> String {
    fs::write(dir.join(file), content).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

fn lines(tag: &str) -> String {
    (1..=8).map(|i| format!("{tag} line {i}\n")).collect()
}

fn head(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"])
}

fn guard_code(err: Mu3Error) -> &'static str {
    match err {
        Mu3Error::GuardRefused { code, .. } => code,
        other => panic!("expected GuardRefused, got {other:?}"),
    }
}

const MAIN: &str = "refs/heads/main";

/// Re-run a fixture-building test as a git hook would, with `GIT_*` pointing at another repository.
#[test]
fn fixtures_never_touch_the_repo_named_by_inherited_git_variables() {
    let (_t, other) = init_repo();
    let c0 = commit_file(&other, "a.txt", &lines("a"), "c0");
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fast_forward_is_landed"])
        .env("GIT_DIR", other.join(".git"))
        .env("GIT_WORK_TREE", &other)
        .env("GIT_INDEX_FILE", other.join(".git/index"))
        .output()
        .unwrap();
    assert_eq!(head(&other), c0);
    assert_eq!(git(&other, &["status", "--porcelain"]), "");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("1 passed"), "{stdout}");
}

// ---------------------------------------------------------------------------
// rung: landed
// ---------------------------------------------------------------------------

#[test]
fn fast_forward_is_landed() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    let src = commit_file(&d, "f.txt", &lines("f"), "feat");
    git(&d, &["checkout", "-q", "main"]);
    git(&d, &["merge", "-q", "--ff-only", "feat"]);

    let r = evaluate_landing(&d, MAIN, &base, &src, None).unwrap();
    assert_eq!(r.rung, LandingRung::Landed, "{}", r.detail);
    assert!(!r.remote_uncollected);
    assert!(r.rung.is_solid());
}

#[test]
fn merge_commit_is_landed() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    let src = commit_file(&d, "f.txt", &lines("f"), "feat");
    git(&d, &["checkout", "-q", "main"]);
    commit_file(&d, "b.txt", &lines("b"), "main moves");
    git(&d, &["merge", "-q", "--no-ff", "-m", "merge feat", "feat"]);

    let r = evaluate_landing(&d, MAIN, &base, &src, None).unwrap();
    assert_eq!(r.rung, LandingRung::Landed, "{}", r.detail);
}

#[test]
fn no_op_commit_cannot_land() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    let src = head(&d);
    // empty commit is an ancestor of main, but the diff is empty → never `landed`.
    let r = evaluate_landing(&d, MAIN, &base, &src, None).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);
    assert!(!has_non_empty_diff(&d, &base, &src).unwrap());
}

// ---------------------------------------------------------------------------
// rung: attested
// ---------------------------------------------------------------------------

#[test]
fn squash_merge_is_attested() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    commit_file(&d, "f1.txt", &lines("f1"), "feat 1");
    let src = commit_file(&d, "f2.txt", &lines("f2"), "feat 2");
    git(&d, &["checkout", "-q", "main"]);
    let landed_base = commit_file(&d, "b.txt", &lines("b"), "main moves");
    git(&d, &["merge", "-q", "--squash", "feat"]);
    git(&d, &["commit", "-q", "-m", "squash feat"]);
    let landed = head(&d);

    // Without attestation nothing proves it (two commits squashed into one).
    let r = evaluate_landing(&d, MAIN, &base, &src, None).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);

    let r = evaluate_landing(&d, MAIN, &base, &src, Some((&landed_base, &landed))).unwrap();
    assert_eq!(r.rung, LandingRung::Attested, "{}", r.detail);
    assert!(r.rung.is_solid());
    assert!(!r.remote_uncollected);
}

#[test]
fn multi_commit_rebase_onto_moved_main_is_attested() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    commit_file(&d, "x.txt", &lines("x"), "feat 1");
    let src = commit_file(&d, "y.txt", &lines("y"), "feat 2");
    git(&d, &["checkout", "-q", "main"]);
    let landed_base = commit_file(&d, "z.txt", &lines("z"), "main moves");

    // Rebase a copy of feat onto the moved main, then fast-forward main to it.
    git(&d, &["checkout", "-q", "-b", "feat-rebased", "feat"]);
    git(&d, &["rebase", "-q", "main"]);
    let landed = head(&d);
    git(&d, &["checkout", "-q", "main"]);
    git(&d, &["merge", "-q", "--ff-only", "feat-rebased"]);

    assert_ne!(src, landed, "rebase must have rewritten the commits");
    let r = evaluate_landing(&d, MAIN, &base, &src, Some((&landed_base, &landed))).unwrap();
    assert_eq!(r.rung, LandingRung::Attested, "{}", r.detail);

    // Without attestation, `git cherry` still hints at the match (dashed rung).
    let r = evaluate_landing(&d, MAIN, &base, &src, None).unwrap();
    assert_eq!(r.rung, LandingRung::Patch, "{}", r.detail);
    assert!(!r.rung.is_solid());
}

#[test]
fn fake_attestation_with_old_main_commit_is_rejected() {
    let (_t, d) = init_repo();
    let c0 = commit_file(&d, "a.txt", &lines("a"), "c0");
    let c1 = commit_file(&d, "b.txt", &lines("b"), "c1 (old main)");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    let src = commit_file(&d, "f.txt", &lines("f"), "unmerged work");
    git(&d, &["checkout", "-q", "main"]);
    let c2 = commit_file(&d, "c.txt", &lines("c"), "unrelated main work");

    // Old main history, already contained in base: landed_sha is ancestor of base_sha.
    let r = evaluate_landing(&d, MAIN, &c1, &src, Some((&c0, &c1))).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);
    assert!(r.detail.contains("attestation rejected"), "{}", r.detail);

    // Genuinely new main commit, but unrelated content → patch-id mismatch.
    let r = evaluate_landing(&d, MAIN, &c1, &src, Some((&c1, &c2))).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);
    assert!(r.detail.contains("patch-id mismatch"), "{}", r.detail);

    // landed_sha == landed_base_sha (empty range).
    let r = evaluate_landing(&d, MAIN, &c1, &src, Some((&c2, &c2))).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);

    // Attested landed_sha that is not on target at all.
    let r = evaluate_landing(&d, MAIN, &c1, &src, Some((&c1, &src))).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);

    // Garbage SHAs in the attestation are rejected, not fatal.
    let bogus = "0123456789012345678901234567890123456789";
    let r = evaluate_landing(&d, MAIN, &c1, &src, Some((bogus, bogus))).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);
}

// ---------------------------------------------------------------------------
// rungs: patch / unverified / remote_uncollected
// ---------------------------------------------------------------------------

#[test]
fn cherry_pick_without_attestation_is_patch() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    let src = commit_file(&d, "f.txt", &lines("f"), "feat");
    git(&d, &["checkout", "-q", "main"]);
    commit_file(&d, "b.txt", &lines("b"), "main moves");
    git(&d, &["cherry-pick", &src]);

    let r = evaluate_landing(&d, MAIN, &base, &src, None).unwrap();
    assert_eq!(r.rung, LandingRung::Patch, "{}", r.detail);
    assert!(!r.rung.is_solid());
    assert!(!r.remote_uncollected);
}

#[test]
fn unmerged_commit_is_unverified() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    let src = commit_file(&d, "f.txt", &lines("f"), "feat");
    git(&d, &["checkout", "-q", "main"]);

    let r = evaluate_landing(&d, MAIN, &base, &src, None).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified, "{}", r.detail);
    assert!(!r.remote_uncollected);
}

#[test]
fn missing_source_commit_is_remote_uncollected() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    let missing = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    assert!(!commit_exists(&d, missing).unwrap());

    let r = evaluate_landing(&d, MAIN, &base, missing, None).unwrap();
    assert_eq!(r.rung, LandingRung::Unverified);
    assert!(r.remote_uncollected, "{}", r.detail);
}

#[test]
fn missing_target_ref_is_refused() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    let err = evaluate_landing(&d, "refs/heads/nope", &base, &base, None).unwrap_err();
    assert_eq!(guard_code(err), "TARGET_REF_MISSING");
}

// ---------------------------------------------------------------------------
// guards: shallow / partial
// ---------------------------------------------------------------------------

#[test]
fn shallow_clone_is_refused() {
    let (t, d) = init_repo();
    commit_file(&d, "a.txt", &lines("a"), "c0");
    let base = commit_file(&d, "a.txt", &lines("a2"), "c1");
    let src = commit_file(&d, "a.txt", &lines("a3"), "c2");

    let shallow = t.path().join("shallow");
    let url = format!("file://{}", d.display());
    git(
        t.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &url,
            shallow.to_str().unwrap(),
        ],
    );
    assert_eq!(
        guard_code(ensure_complete_repo(&shallow).unwrap_err()),
        "SHALLOW_REPO"
    );
    let err = evaluate_landing(&shallow, MAIN, &base, &src, None).unwrap_err();
    assert_eq!(guard_code(err), "SHALLOW_REPO");
    // The complete repo is fine.
    ensure_complete_repo(&d).unwrap();
}

#[test]
fn partial_clone_is_refused() {
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", &lines("a"), "base");
    git(&d, &["config", "remote.origin.url", "file:///nonexistent"]);
    git(&d, &["config", "remote.origin.promisor", "true"]);
    let err = evaluate_landing(&d, MAIN, &base, &base, None).unwrap_err();
    assert_eq!(guard_code(err), "PARTIAL_REPO");

    git(&d, &["config", "--unset", "remote.origin.promisor"]);
    git(&d, &["config", "extensions.partialclone", "origin"]);
    assert_eq!(
        guard_code(ensure_complete_repo(&d).unwrap_err()),
        "PARTIAL_REPO"
    );
}

// ---------------------------------------------------------------------------
// worktree observation
// ---------------------------------------------------------------------------

#[test]
fn observe_clean_dirty_untracked_and_detached() {
    let (_t, d) = init_repo();
    let c0 = commit_file(&d, "a.txt", &lines("a"), "c0");

    let o = observe_worktree(&d).unwrap();
    assert_eq!(o.head_sha, c0);
    assert_eq!(o.branch.as_deref(), Some("main"));
    assert!(!o.detached);
    assert!(!o.dirty);
    assert_eq!(o.untracked_count, 0);

    // untracked files (nested ones are listed individually with --untracked-files=all)
    fs::create_dir_all(d.join("sub")).unwrap();
    fs::write(d.join("sub/n1.txt"), "x").unwrap();
    fs::write(d.join("sub/n2.txt"), "x").unwrap();
    let o = observe_worktree(&d).unwrap();
    assert!(o.dirty);
    assert_eq!(o.untracked_count, 2);

    // tracked modification on top
    fs::write(d.join("a.txt"), "changed\n").unwrap();
    let o = observe_worktree(&d).unwrap();
    assert!(o.dirty);
    assert_eq!(o.untracked_count, 2);

    // detached HEAD
    git(&d, &["stash", "-q", "-u"]);
    git(&d, &["checkout", "-q", "--detach"]);
    let o = observe_worktree(&d).unwrap();
    assert!(o.detached);
    assert_eq!(o.branch, None);
    assert!(!o.dirty);
    assert_eq!(o.head_sha, c0);
}

#[test]
fn observe_linked_worktree_branch() {
    let (t, d) = init_repo();
    commit_file(&d, "a.txt", &lines("a"), "c0");
    let wt = t.path().join("wt");
    git(
        &d,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature/x",
            wt.to_str().unwrap(),
        ],
    );
    let o = observe_worktree(&wt).unwrap();
    assert_eq!(o.branch.as_deref(), Some("feature/x"));
    assert!(!o.dirty);
}

#[test]
fn observe_missing_path_is_worktree_gone() {
    let tmp = TempDir::new().unwrap();
    let err = observe_worktree(&tmp.path().join("gone")).unwrap_err();
    assert_eq!(guard_code(err), "WORKTREE_GONE");
}

// ---------------------------------------------------------------------------
// refs and helpers
// ---------------------------------------------------------------------------

#[test]
fn validate_target_ref_rules() {
    for ok in [
        "refs/heads/main",
        "refs/heads/feature/x",
        "refs/remotes/origin/main",
    ] {
        validate_target_ref(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    for bad in [
        "refs/mu3/x",
        "refs/mu3/0000",
        "refs/tags/v1",
        "main",
        "HEAD",
        "refs/heads/",
        "refs/heads/a..b",
        "refs/heads/a b",
        "refs/heads/a\tb",
        "refs/heads/a\nb",
        "refs/heads/a\u{7f}b",
        "refs/heads/a~1",
        "refs/heads/a^",
        "refs/heads/a:b",
        "refs/heads/main.lock",
        "refs/heads/-x/../y",
        "refs/heads//x",
        "",
    ] {
        match validate_target_ref(bad) {
            Err(Mu3Error::InvalidInput(_)) => {}
            other => panic!("{bad:?} should be rejected, got {other:?}"),
        }
    }
}

#[test]
fn default_target_ref_prefers_origin() {
    let (t, d) = init_repo();
    commit_file(&d, "a.txt", &lines("a"), "c0");
    assert_eq!(default_target_ref(&d, "main"), "refs/heads/main");

    let clone = t.path().join("clone");
    let url = format!("file://{}", d.display());
    git(t.path(), &["clone", "-q", &url, clone.to_str().unwrap()]);
    assert_eq!(
        default_target_ref(&clone, "main"),
        "refs/remotes/origin/main"
    );
    assert_eq!(default_target_ref(&clone, "nope"), "refs/heads/nope");
}

#[test]
fn resolve_ref_ancestor_and_patch_id() {
    let (_t, d) = init_repo();
    let c0 = commit_file(&d, "a.txt", &lines("a"), "c0");
    let c1 = commit_file(&d, "b.txt", &lines("b"), "c1");

    assert_eq!(
        resolve_ref(&d, "refs/heads/main").unwrap(),
        Some(c1.clone())
    );
    assert_eq!(resolve_ref(&d, "refs/heads/nope").unwrap(), None);
    assert!(matches!(
        resolve_ref(&d, "--help"),
        Err(Mu3Error::InvalidInput(_))
    ));

    assert!(commit_exists(&d, &c0).unwrap());
    assert!(is_ancestor(&d, &c0, &c1).unwrap());
    assert!(!is_ancestor(&d, &c1, &c0).unwrap());
    assert!(is_ancestor(&d, &c1, &c1).unwrap());

    assert!(has_non_empty_diff(&d, &c0, &c1).unwrap());
    assert!(!has_non_empty_diff(&d, &c1, &c1).unwrap());

    let p = patch_id_of_range(&d, &c0, &c1).unwrap().expect("patch id");
    assert_eq!(p.len(), 40);
    assert_eq!(patch_id_of_range(&d, &c0, &c1).unwrap(), Some(p));
    assert_eq!(patch_id_of_range(&d, &c1, &c1).unwrap(), None);
}

#[test]
fn hostile_repo_config_is_neutralised() {
    // textconv / external diff / replace refs must not influence verification.
    let (_t, d) = init_repo();
    let c0 = commit_file(&d, "a.txt", &lines("a"), "c0");
    fs::write(d.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
    git(&d, &["add", ".gitattributes"]);
    git(&d, &["commit", "-q", "-m", "attrs"]);
    let marker = d.join("PWNED");
    let script = format!("touch {}; cat", marker.display());
    git(&d, &["config", "diff.evil.textconv", &script]);
    git(
        &d,
        &[
            "config",
            "diff.external",
            &format!("touch {}; true", marker.display()),
        ],
    );
    let c2 = commit_file(&d, "a.txt", &lines("changed"), "edit");

    assert!(has_non_empty_diff(&d, &c0, &c2).unwrap());
    assert!(patch_id_of_range(&d, &c0, &c2).unwrap().is_some());
    observe_worktree(&d).unwrap();
    assert!(
        !marker.exists(),
        "textconv/external diff command was executed"
    );

    // A replace ref pointing c2 at c0 must be ignored.
    git(&d, &["replace", &c2, &c0]);
    assert!(has_non_empty_diff(&d, &c0, &c2).unwrap());
    assert!(!is_ancestor(&d, &c2, &c0).unwrap());
}

#[test]
fn graft_file_is_ignored() {
    // `.git/info/grafts` can rewrite parentage; it must be rejected like replace refs.
    let (_t, d) = init_repo();
    let c0 = commit_file(&d, "a.txt", &lines("a"), "c0");
    let c1 = commit_file(&d, "b.txt", &lines("b"), "c1");
    let c2 = commit_file(&d, "c.txt", &lines("c"), "c2");
    assert!(is_ancestor(&d, &c0, &c2).unwrap());
    // Graft c2 to be a root commit (no parents) in the real repo.
    fs::create_dir_all(d.join(".git/info")).unwrap();
    fs::write(d.join(".git/info/grafts"), format!("{c2}\n")).unwrap();
    // Sanity: plain git (honouring grafts, no hardening) sees the rewritten history.
    let out = git_command(&d)
        .args(["merge-base", "--is-ancestor", &c0, &c2])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "graft should be honoured by plain git"
    );
    // Hardened git ignores the graft.
    assert!(is_ancestor(&d, &c0, &c2).unwrap());
    assert!(is_ancestor(&d, &c1, &c2).unwrap());
}

#[test]
fn evil_clean_filter_never_runs_during_observe_worktree() {
    let (_t, d) = init_repo();
    commit_file(&d, "f.txt", &lines("f"), "c0");
    fs::write(d.join(".gitattributes"), "* filter=evil\n").unwrap();
    let marker = d.join("..").join("CLEAN_MARKER");
    let marker_p = d.join("..").join("PROCESS_MARKER");
    git(
        &d,
        &[
            "config",
            "filter.evil.clean",
            &format!("touch {}; cat", marker.display()),
        ],
    );
    git(
        &d,
        &[
            "config",
            "filter.evil.smudge",
            &format!("touch {}; cat", marker.display()),
        ],
    );
    git(
        &d,
        &[
            "config",
            "filter.evil.process",
            &format!("touch {}", marker_p.display()),
        ],
    );
    git(&d, &["config", "filter.evil.required", "true"]);
    // Make f.txt stat-dirty so a naive `git status` has to re-hash it through the clean filter.
    fs::File::options()
        .write(true)
        .open(d.join("f.txt"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
        .unwrap();

    let obs = observe_worktree(&d).expect("observe must not fail on required filters");
    assert!(obs.dirty, "untracked .gitattributes is still reported");
    assert!(!marker.exists(), "clean/smudge filter was executed");
    assert!(!marker_p.exists(), "process filter was executed");
}

#[test]
fn whitespace_only_diff_cannot_attest() {
    // `patch-id --verbatim`: an indentation-only rewrite must not look like the same patch.
    let (_t, d) = init_repo();
    let base = commit_file(&d, "a.txt", "fn x() {\n    one();\n    two();\n}\n", "base");
    git(&d, &["checkout", "-q", "-b", "feat"]);
    let src = commit_file(
        &d,
        "a.txt",
        "fn x() {\n    one();\n    two();\n    three();\n}\n",
        "feat",
    );
    git(&d, &["checkout", "-q", "main"]);
    let landed_base = commit_file(&d, "b.txt", &lines("b"), "main moves");
    // Same change, different whitespace (tabs instead of 4 spaces).
    let landed = commit_file(
        &d,
        "a.txt",
        "fn x() {\n    one();\n    two();\n\tthree();\n}\n",
        "landed ws",
    );
    let p_src = patch_id_of_range(&d, &base, &src).unwrap().unwrap();
    let p_land = patch_id_of_range(&d, &landed_base, &landed).unwrap();
    assert_ne!(Some(p_src), p_land);

    let r = evaluate_landing(&d, MAIN, &base, &src, Some((&landed_base, &landed))).unwrap();
    assert_ne!(r.rung, LandingRung::Attested, "{}", r.detail);
    assert!(r.detail.contains("patch-id mismatch"), "{}", r.detail);
}

#[test]
fn attestation_with_strict_ancestor_landed_base_is_rejected() {
    let (_t, d) = init_repo();
    let c0 = commit_file(&d, "a.txt", &lines("a"), "c0");
    // c1 is an empty commit so patch-ids over c0.. and c1.. are identical: only the
    // strict-ancestor rule can reject this attestation.
    git(&d, &["commit", "-q", "--allow-empty", "-m", "c1"]);
    let c1 = head(&d);
    git(&d, &["checkout", "-q", "-b", "feat"]);
    let src = commit_file(&d, "f.txt", &lines("f"), "feat");
    git(&d, &["checkout", "-q", "main"]);
    let landed = commit_file(&d, "f.txt", &lines("f"), "same content as feat");

    let r = evaluate_landing(&d, MAIN, &c1, &src, Some((&c0, &landed))).unwrap();
    assert_ne!(r.rung, LandingRung::Attested, "{}", r.detail);
    assert!(r.detail.contains("strict ancestor"), "{}", r.detail);
    // landed_base == base still attests when the patch-ids match.
    let r = evaluate_landing(&d, MAIN, &c1, &src, Some((&c1, &landed))).unwrap();
    assert_eq!(r.rung, LandingRung::Attested, "{}", r.detail);
}

#[test]
fn is_valid_sha_accepts_only_full_hex() {
    assert!(is_valid_sha(&"a".repeat(40)));
    assert!(is_valid_sha(&"0F".repeat(32)));
    assert!(!is_valid_sha(&"a".repeat(39)));
    assert!(!is_valid_sha(&"a".repeat(41)));
    assert!(!is_valid_sha("refs/heads/main"));
    assert!(!is_valid_sha(&"g".repeat(40)));
    assert!(!is_valid_sha(""));
}

/// Appends raw bytes: `git config` could not be passed a non-UTF-8 driver name portably.
fn append(path: &Path, parts: &[&[u8]]) {
    let mut f = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    f.write_all(&parts.concat()).unwrap();
}

/// Is the installed Git older than 2.31, which ignores `GIT_CONFIG_COUNT`?
fn git_lacks_config_env() -> bool {
    let version = git_version().unwrap();
    let mut parts = version
        .strip_prefix("git version ")
        .unwrap()
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap(), parts.next().unwrap()) < (2, 31)
}

#[test]
fn filters_with_awkward_names_never_run() {
    for name in [&b"a=b"[..], b"with.dot", b"caf\xe9"] {
        let (t, d) = init_repo();
        append(&d.join(".gitattributes"), &[b"*.txt filter=", name, b"\n"]);
        git(&d, &["add", "."]);
        commit_file(&d, "f.txt", &lines("f"), "c0");
        let marker = t.path().join("MARKER");
        let run = format!("touch {}; cat", marker.display());
        append(
            &d.join(".git/config"),
            &[
                b"[filter \"",
                name,
                b"\"]\n",
                format!("clean = \"{run}\"\nsmudge = \"{run}\"\nrequired = true\n").as_bytes(),
            ],
        );
        // An old mtime makes `git status` hash the file again, through the clean filter.
        fs::File::options()
            .write(true)
            .open(d.join("f.txt"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
            .unwrap();
        let shown = String::from_utf8_lossy(name);
        let wt = t.path().join("wt");
        if name.contains(&b'=') && git_lacks_config_env() {
            // Such a driver cannot be disabled there, so mu3 must refuse before running it.
            for r in [observe_worktree(&d), worktree_add(&d, &wt, "main")] {
                assert_eq!(r.unwrap_err().code(), "GIT_TOO_OLD", "{shown}");
            }
            assert!(!marker.exists(), "{shown}: a filter was executed");
            continue;
        }
        assert!(!observe_worktree(&d).unwrap().dirty, "{shown}");
        assert!(!marker.exists(), "{shown}: clean filter was executed");

        assert!(!worktree_add(&d, &wt, "main").unwrap().dirty, "{shown}");
        assert!(!marker.exists(), "{shown}: smudge filter was executed");
        assert_eq!(fs::read_to_string(wt.join("f.txt")).unwrap(), lines("f"));
    }
}

#[test]
fn worktree_add_checks_out_the_commit_it_reports() {
    let (t, d) = init_repo();
    let real = commit_file(&d, "f.txt", "real\n", "real");
    git(&d, &["checkout", "-q", "--orphan", "other"]);
    let fake = commit_file(&d, "f.txt", "fake\n", "fake");
    git(&d, &["replace", &real, &fake]);

    let wt = t.path().join("wt");
    let obs = worktree_add(&d, &wt, "main").unwrap();
    assert_eq!(obs.head_sha, real);
    assert!(!obs.dirty, "{:?}", obs.dirty_paths);
    assert_eq!(fs::read_to_string(wt.join("f.txt")).unwrap(), "real\n");
}

#[test]
fn worktree_add_validates_the_base_ref() {
    let (t, d) = init_repo();
    commit_file(&d, "f.txt", "x\n", "c0");
    let wt = t.path().join("nested").join("wt");
    for bad in ["", "-", "--no-checkout", "main ", "main\n"] {
        let r = worktree_add(&d, &wt, bad);
        assert!(
            matches!(&r, Err(Mu3Error::InvalidInput(m)) if m.starts_with("base_ref ")),
            "{bad:?}: {r:?}"
        );
    }
    assert!(!wt.parent().unwrap().exists(), "nothing was created");
}
