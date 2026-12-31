//! Read-only, hardened git access and the 4-rung landing verifier (SPEC §4.2–§4.4).
//!
//! Every git invocation:
//! * scrubs all inherited `GIT_*` environment variables, then sets
//!   `GIT_OPTIONAL_LOCKS=0` and `GIT_NO_LAZY_FETCH=1`;
//! * sets `GIT_GRAFT_FILE=/dev/null`;
//! * passes `--no-replace-objects -c core.fsmonitor= -c core.hooksPath=/dev/null
//!   -c core.commitGraph=false`;
//! * for diffs additionally passes `--no-ext-diff --no-textconv --no-color`.
//!
//! Only read-only plumbing/porcelain is used, except by the `worktree_*` helpers behind `mu3 wt`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{Mu3Error, Result};
use crate::model::LandingRung;

/// Observed state of a worktree (local `git` view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeObservation {
    pub head_sha: String,
    /// Short branch name (`refs/heads/` stripped) or `None` when detached.
    pub branch: Option<String>,
    pub detached: bool,
    /// `true` when `git status --porcelain --untracked-files=all` reports anything
    /// at all (tracked modifications, staged changes, conflicts, or untracked files).
    pub dirty: bool,
    pub untracked_count: usize,
    /// Up to 10 dirty/untracked status lines from `git status --porcelain`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty_paths: Vec<String>,
}

/// Result of [`evaluate_landing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingCheck {
    pub rung: LandingRung,
    /// `true` when `source_sha` is not present locally (needs `link.fetch`).
    pub remote_uncollected: bool,
    pub detail: String,
}

// ---------------------------------------------------------------------------
// Low-level command plumbing
// ---------------------------------------------------------------------------

struct GitOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

impl GitOutput {
    fn success(&self) -> bool {
        self.code == Some(0)
    }

    fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }
}

/// The hardening shared by every `git` command, read-only or not, rooted at `repo`.
fn hardened_git(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        // Grafts (`.git/info/grafts`) rewrite history just like replace refs; ignore them.
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("LC_ALL", "C");
    cmd.arg("--no-replace-objects")
        .arg("-c")
        .arg("core.fsmonitor=")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        // The commit-graph can encode (stale or forged) parent data; always read real commits.
        .arg("-c")
        .arg("core.commitGraph=false")
        .arg("-C")
        .arg(repo);
    cmd
}

/// Build a hardened, read-only `git` command rooted at `repo`.
fn git_command(repo: &Path) -> Command {
    let mut cmd = hardened_git(repo);
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    cmd
}

/// `git --version` with every inherited `GIT_*` variable scrubbed (used by `mu3 doctor`).
pub fn git_version() -> Result<String> {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&key);
        }
    }
    let out = cmd
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Mu3Error::Git(format!("failed to spawn git --version: {e}")))?;
    if !out.status.success() {
        return Err(Mu3Error::Git(format!(
            "git --version failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Is `s` a full object id: exactly 40 (SHA-1) or 64 (SHA-256) hexadecimal characters?
pub fn is_valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Flags that make `git diff` output deterministic and free of external programs.
const DIFF_FLAGS: &[&str] = &[
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--no-renames",
    "--binary",
];

fn describe(args: &[&str]) -> String {
    args.join(" ")
}

fn run_git(repo: &Path, args: &[&str]) -> Result<GitOutput> {
    run_git_command(git_command(repo), args)
}

fn run_git_command(mut cmd: Command, args: &[&str]) -> Result<GitOutput> {
    let out = cmd
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Mu3Error::Git(format!("failed to spawn git {}: {e}", describe(args))))?;
    Ok(GitOutput {
        code: out.status.code(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

fn git_failure(args: &[&str], out: &GitOutput) -> Mu3Error {
    Mu3Error::Git(format!(
        "git {} failed (exit {}): {}",
        describe(args),
        out.code
            .map_or_else(|| "signal".to_string(), |c| c.to_string()),
        out.stderr
    ))
}

/// Run git and require exit 0.
fn run_git_ok(repo: &Path, args: &[&str]) -> Result<GitOutput> {
    let out = run_git(repo, args)?;
    if out.success() {
        Ok(out)
    } else {
        Err(git_failure(args, &out))
    }
}

/// Run git where exit 0 → `true`, exit 1 → `false`, anything else is an error.
fn run_git_bool(repo: &Path, args: &[&str]) -> Result<bool> {
    let out = run_git(repo, args)?;
    match out.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git_failure(args, &out)),
    }
}

fn validate_rev_arg(what: &str, rev: &str) -> Result<()> {
    if rev.is_empty() {
        return Err(Mu3Error::InvalidInput(format!("{what} must not be empty")));
    }
    if rev.starts_with('-') {
        return Err(Mu3Error::InvalidInput(format!(
            "{what} must not start with '-': {rev:?}"
        )));
    }
    if rev.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Mu3Error::InvalidInput(format!(
            "{what} contains whitespace or control characters: {rev:?}"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Repository guards (shallow / partial)
// ---------------------------------------------------------------------------

fn guard(code: &'static str, message: String, repo: &Path) -> Mu3Error {
    Mu3Error::GuardRefused {
        code,
        message,
        details: json!({ "repo": repo.display().to_string() }),
        next: vec![],
    }
}

/// Refuse shallow (`SHALLOW_REPO`) and partial (`PARTIAL_REPO`) clones: ancestry and
/// patch-id proofs are meaningless without complete history and objects.
pub fn ensure_complete_repo(repo: &Path) -> Result<()> {
    let shallow = run_git_ok(repo, &["rev-parse", "--is-shallow-repository"])?;
    if shallow.stdout_str() == "true" {
        return Err(guard(
            "SHALLOW_REPO",
            format!(
                "{} is a shallow clone; landing verification needs full history (run `git fetch --unshallow`)",
                repo.display()
            ),
            repo,
        ));
    }

    let mut partial = false;
    // `remote.<name>.promisor=true` for any remote.
    let promisor = run_git(repo, &["config", "--get-regexp", r"^remote\..*\.promisor$"])?;
    match promisor.code {
        Some(0) => {
            partial |= promisor.stdout_str().lines().any(|l| {
                l.split_whitespace().nth(1).is_some_and(|v| {
                    matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1")
                })
            });
        }
        Some(1) => {}
        _ => {
            return Err(git_failure(
                &["config", "--get-regexp", "remote.*.promisor"],
                &promisor,
            ))
        }
    }
    // `extensions.partialclone=<remote>`.
    let ext = run_git(repo, &["config", "--get", "extensions.partialclone"])?;
    match ext.code {
        Some(0) => partial |= !ext.stdout_str().is_empty(),
        Some(1) => {}
        _ => {
            return Err(git_failure(
                &["config", "--get", "extensions.partialclone"],
                &ext,
            ))
        }
    }
    if partial {
        return Err(guard(
            "PARTIAL_REPO",
            format!(
                "{} is a partial (promisor) clone; landing verification needs all objects locally",
                repo.display()
            ),
            repo,
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Ref helpers
// ---------------------------------------------------------------------------

/// Validate a workstream `target_ref`: only `refs/heads/*` or `refs/remotes/*`
/// (never `refs/mu3/*`), no `..`, no whitespace/control or git-special characters.
pub fn validate_target_ref(target_ref: &str) -> Result<()> {
    let bad = |why: &str| {
        Err(Mu3Error::InvalidInput(format!(
            "invalid target_ref {target_ref:?}: {why}"
        )))
    };
    if target_ref.starts_with("refs/mu3/") {
        return bad("refs/mu3/* is reserved for fetched run heads");
    }
    let rest = if let Some(r) = target_ref.strip_prefix("refs/heads/") {
        r
    } else if let Some(r) = target_ref.strip_prefix("refs/remotes/") {
        r
    } else {
        return bad("must start with refs/heads/ or refs/remotes/");
    };
    if rest.is_empty() {
        return bad("missing ref name");
    }
    if target_ref.contains("..") {
        return bad("must not contain '..'");
    }
    if target_ref.contains("//") || target_ref.ends_with('/') || target_ref.ends_with('.') {
        return bad("malformed path components");
    }
    if target_ref.contains("@{") || target_ref.ends_with(".lock") {
        return bad("reserved ref syntax");
    }
    if target_ref
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
    {
        return bad("contains whitespace, control or special characters");
    }
    if rest
        .split('/')
        .any(|c| c.starts_with('.') || c.ends_with(".lock"))
    {
        return bad("path components must not start with '.' or end with '.lock'");
    }
    Ok(())
}

/// `refs/remotes/origin/<base_ref>` when it resolves, else `refs/heads/<base_ref>`.
pub fn default_target_ref(repo: &Path, base_ref: &str) -> String {
    let remote = format!("refs/remotes/origin/{base_ref}");
    if matches!(resolve_ref(repo, &remote), Ok(Some(_))) {
        remote
    } else {
        format!("refs/heads/{base_ref}")
    }
}

/// Resolve `rev` to a full commit SHA. `Ok(None)` when it does not resolve to a
/// commit present locally.
pub fn resolve_ref(repo: &Path, rev: &str) -> Result<Option<String>> {
    validate_rev_arg("rev", rev)?;
    let spec = format!("{rev}^{{commit}}");
    let args = ["rev-parse", "--verify", "--quiet", spec.as_str()];
    let out = run_git(repo, &args)?;
    match out.code {
        Some(0) => {
            let sha = out.stdout_str();
            Ok(if sha.is_empty() { None } else { Some(sha) })
        }
        Some(1) => Ok(None),
        _ => Err(git_failure(&args, &out)),
    }
}

/// Does `sha` name a commit that exists in the local object store?
pub fn commit_exists(repo: &Path, sha: &str) -> Result<bool> {
    Ok(resolve_ref(repo, sha)?.is_some())
}

/// `git merge-base <a> <b>`: the best common ancestor commit, `Ok(None)` when there is none
/// (or either side does not resolve to a commit).
pub fn merge_base(repo: &Path, a: &str, b: &str) -> Result<Option<String>> {
    validate_rev_arg("a", a)?;
    validate_rev_arg("b", b)?;
    let (a, b) = (format!("{a}^{{commit}}"), format!("{b}^{{commit}}"));
    let args = ["merge-base", a.as_str(), b.as_str()];
    let out = run_git(repo, &args)?;
    match out.code {
        Some(0) => {
            let sha = out.stdout_str();
            Ok(if sha.is_empty() { None } else { Some(sha) })
        }
        Some(1) | Some(128) => Ok(None),
        _ => Err(git_failure(&args, &out)),
    }
}

/// `git merge-base --is-ancestor <ancestor> <descendant>` (a commit is its own ancestor).
pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    validate_rev_arg("ancestor", ancestor)?;
    validate_rev_arg("descendant", descendant)?;
    run_git_bool(repo, &["merge-base", "--is-ancestor", ancestor, descendant])
}

// ---------------------------------------------------------------------------
// Diffs and patch-ids
// ---------------------------------------------------------------------------

/// Is the tree diff `base_sha..head_sha` non-empty?
pub fn has_non_empty_diff(repo: &Path, base_sha: &str, head_sha: &str) -> Result<bool> {
    validate_rev_arg("base_sha", base_sha)?;
    validate_rev_arg("head_sha", head_sha)?;
    let range = format!("{base_sha}..{head_sha}");
    let mut args: Vec<&str> = vec!["diff"];
    args.extend_from_slice(DIFF_FLAGS);
    args.extend_from_slice(&["--quiet", range.as_str()]);
    run_git_bool_inverted(repo, &args)
}

/// `git diff --quiet`: exit 0 → no differences, exit 1 → differences.
fn run_git_bool_inverted(repo: &Path, args: &[&str]) -> Result<bool> {
    Ok(!run_git_bool(repo, args)?)
}

/// Verbatim (whitespace-sensitive) patch-id of the diff `from_sha..to_sha`; `None` if the diff is empty.
pub fn patch_id_of_range(repo: &Path, from_sha: &str, to_sha: &str) -> Result<Option<String>> {
    validate_rev_arg("from_sha", from_sha)?;
    validate_rev_arg("to_sha", to_sha)?;
    let range = format!("{from_sha}..{to_sha}");
    let mut args: Vec<&str> = vec!["diff"];
    args.extend_from_slice(DIFF_FLAGS);
    args.push(range.as_str());
    let diff = run_git_ok(repo, &args)?;
    if diff.stdout.is_empty() {
        return Ok(None);
    }

    let pid_args = ["patch-id", "--verbatim"];
    let mut child = git_command(repo)
        .args(pid_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Mu3Error::Git(format!("failed to spawn git patch-id: {e}")))?;
    {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Mu3Error::Git("git patch-id stdin unavailable".into()))?;
        // The (tiny) output is only produced after stdin closes, so write-then-wait is
        // deadlock-free. A broken pipe means patch-id exited early; its status tells why.
        if let Err(e) = stdin.write_all(&diff.stdout) {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(e.into());
            }
        }
    }
    let out = child.wait_with_output()?;
    let out = GitOutput {
        code: out.status.code(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    };
    if !out.success() {
        return Err(git_failure(&pid_args, &out));
    }
    Ok(out
        .stdout_str()
        .split_whitespace()
        .next()
        .map(str::to_string))
}

// ---------------------------------------------------------------------------
// Worktree observation
// ---------------------------------------------------------------------------

/// Disable every `filter.<name>.{clean,smudge,process}` driver configured at `path` for `cmd`,
/// which must not have a subcommand yet.
///
/// `-c` splits its argument at the first `=`, so it cannot address a driver named e.g. `a=b`. Those
/// go through `GIT_CONFIG_COUNT`, which takes keys and values separately. Git before 2.31 ignores
/// that variable, and would run the driver, so there it is an error.
fn neutralise_filters(cmd: &mut Command, path: &Path) -> Result<()> {
    let args = [
        "config",
        "-z",
        "--name-only",
        "--get-regexp",
        r"^filter\..*\.(clean|smudge|process|required)$",
    ];
    let out = run_git(path, &args)?;
    match out.code {
        Some(0) => {}
        Some(1) => return Ok(()),
        _ => return Err(git_failure(&args, &out)),
    }
    // Driver names are arbitrary bytes, so keep them raw instead of decoding lossily.
    let mut drivers: Vec<&[u8]> = Vec::new();
    for key in out.stdout.split(|b| *b == 0) {
        let Some(dot) = key.iter().rposition(|b| *b == b'.') else {
            continue;
        };
        let driver = &key[..dot];
        if !drivers.contains(&driver) {
            drivers.push(driver);
        }
    }
    let mut count = 0usize;
    for driver in drivers {
        // `required=true` with an empty driver would make git fail instead of passing through.
        for (var, value) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            let mut key = OsString::from_vec(driver.to_vec());
            key.push(".");
            key.push(var);
            if driver.contains(&b'=') {
                cmd.env(format!("GIT_CONFIG_KEY_{count}"), key)
                    .env(format!("GIT_CONFIG_VALUE_{count}"), value);
                count += 1;
            } else {
                key.push("=");
                key.push(value);
                cmd.arg("-c").arg(key);
            }
        }
    }
    if count > 0 {
        let version = git_version()?;
        if !supports_config_env(&version) {
            return Err(guard(
                "GIT_TOO_OLD",
                format!(
                    "{version} cannot disable a filter driver whose name contains '='; use Git 2.31 or newer"
                ),
                path,
            ));
        }
        cmd.env("GIT_CONFIG_COUNT", count.to_string());
    }
    Ok(())
}

/// Does the Git that printed `version` (`git version 2.39.5 (Apple Git-154)`) read
/// `GIT_CONFIG_COUNT`, i.e. is it 2.31 or newer? An unreadable version counts as too old.
fn supports_config_env(version: &str) -> bool {
    let number = version.strip_prefix("git version ").unwrap_or("");
    let mut parts = number.split('.').map_while(|p| p.parse::<u32>().ok());
    (parts.next(), parts.next()) >= (Some(2), Some(31))
}

/// Observe HEAD / branch / cleanliness of the worktree at `path`.
/// A missing path is `GuardRefused` with code `WORKTREE_GONE`.
pub fn observe_worktree(path: &Path) -> Result<WorktreeObservation> {
    if !path.is_dir() {
        return Err(Mu3Error::GuardRefused {
            code: "WORKTREE_GONE",
            message: format!("worktree path {} no longer exists", path.display()),
            details: json!({ "path": path.display().to_string() }),
            next: vec![],
        });
    }
    let head_sha = run_git_ok(path, &["rev-parse", "--verify", "HEAD"])?.stdout_str();

    let sym = run_git(path, &["symbolic-ref", "--quiet", "HEAD"])?;
    let (branch, detached) = match sym.code {
        Some(0) => {
            let full = sym.stdout_str();
            let short = full
                .strip_prefix("refs/heads/")
                .unwrap_or(&full)
                .to_string();
            (Some(short), false)
        }
        Some(1) => (None, true),
        _ => return Err(git_failure(&["symbolic-ref", "--quiet", "HEAD"], &sym)),
    };

    // `git status` may run repo-configured clean filters (`.gitattributes` `filter=<name>`
    // plus `filter.<name>.clean|process`), i.e. arbitrary commands. Discover every
    // configured filter driver (read-only, runs nothing) and blank it for this call.
    let mut status_cmd = git_command(path);
    neutralise_filters(&mut status_cmd, path)?;
    let status_args = [
        "status",
        "--porcelain",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
    ];
    let status = run_git_command(status_cmd, &status_args)?;
    if !status.success() {
        return Err(git_failure(&status_args, &status));
    }
    let text = String::from_utf8_lossy(&status.stdout);
    let mut dirty = false;
    let mut untracked_count = 0usize;
    let mut dirty_paths = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        dirty = true;
        if line.starts_with("?? ") {
            untracked_count += 1;
        }
        if dirty_paths.len() < 10 {
            dirty_paths.push(line.to_string());
        }
    }

    Ok(WorktreeObservation {
        head_sha,
        branch,
        detached,
        dirty,
        untracked_count,
        dirty_paths,
    })
}

// ---------------------------------------------------------------------------
// 4-rung landing ladder
// ---------------------------------------------------------------------------

/// Opportunistically prove direct landings against one target snapshot.
/// Callers must run the full landing evaluation for every range absent from the result.
pub fn directly_landed_ranges<'a>(
    repo: &Path,
    target_ref: &str,
    ranges: &[(&'a str, &'a str)],
) -> Option<HashSet<(&'a str, &'a str)>> {
    if ranges.len() < 2 {
        return None;
    }
    validate_target_ref(target_ref).ok()?;
    ensure_complete_repo(repo).ok()?;
    let target = resolve_ref(repo, target_ref).ok()??;
    if !is_valid_sha(&target) {
        return None;
    }
    // Only positive matches count. Bound the work on deep history, and let the
    // regular evaluator handle older commits and branches outside this walk.
    let out = run_git_ok(repo, &["rev-list", "--max-count=4096", &target, "--"]).ok()?;
    let reachable: HashSet<&str> = std::str::from_utf8(&out.stdout).ok()?.lines().collect();
    let mut direct = HashSet::new();
    for &(base, source) in ranges {
        // A match for both full object IDs establishes existence and ancestry.
        // Retain the exact diff check: reachability alone could prove a no-op.
        if reachable.contains(base)
            && reachable.contains(source)
            && !direct.contains(&(base, source))
            && matches!(has_non_empty_diff(repo, base, source), Ok(true))
        {
            direct.insert((base, source));
        }
    }
    // If the ref moved during the batch, let the regular evaluator read it again.
    if !direct.is_empty() && resolve_ref(repo, target_ref).ok()?.as_deref() != Some(&target) {
        return None;
    }
    Some(direct)
}

fn check(rung: LandingRung, remote_uncollected: bool, detail: impl Into<String>) -> LandingCheck {
    LandingCheck {
        rung,
        remote_uncollected,
        detail: detail.into(),
    }
}

/// Evaluate the landing rung for a run's `source_sha` (SPEC §4.4).
///
/// `attestation` is `(landed_base_sha, landed_sha)` as recorded by `land record`.
/// Errors: `SHALLOW_REPO` / `PARTIAL_REPO` (guard), `TARGET_REF_MISSING` when
/// `target_ref` does not resolve locally.
pub fn evaluate_landing(
    repo: &Path,
    target_ref: &str,
    base_sha: &str,
    source_sha: &str,
    attestation: Option<(&str, &str)>,
) -> Result<LandingCheck> {
    validate_target_ref(target_ref)?;
    ensure_complete_repo(repo)?;
    evaluate_landing_in_complete_repo(repo, target_ref, base_sha, source_sha, attestation)
}

fn evaluate_landing_in_complete_repo(
    repo: &Path,
    target_ref: &str,
    base_sha: &str,
    source_sha: &str,
    attestation: Option<(&str, &str)>,
) -> Result<LandingCheck> {
    if !commit_exists(repo, source_sha)? {
        return Ok(check(
            LandingRung::Unverified,
            true,
            format!("source commit {source_sha} is not present locally (REMOTE_UNCOLLECTED); fetch it first"),
        ));
    }
    if resolve_ref(repo, target_ref)?.is_none() {
        return Err(guard(
            "TARGET_REF_MISSING",
            format!(
                "target_ref {target_ref} does not resolve to a commit in {}",
                repo.display()
            ),
            repo,
        ));
    }
    if !commit_exists(repo, base_sha)? {
        return Ok(check(
            LandingRung::Unverified,
            false,
            format!("base commit {base_sha} is not present locally"),
        ));
    }

    evaluate_present_landing(
        repo,
        target_ref,
        target_ref,
        base_sha,
        source_sha,
        attestation,
    )
}

/// Evaluate against a target snapshot suitable for command-local reuse. If the
/// batched resolution is inconclusive, use the ordinary verifier for its exact
/// result and error precedence.
pub fn evaluate_landing_for_close(
    repo: &Path,
    target_ref: &str,
    base_sha: &str,
    source_sha: &str,
    attestation: Option<(&str, &str)>,
) -> Result<(LandingCheck, Option<String>)> {
    validate_target_ref(target_ref)?;
    ensure_complete_repo(repo)?;
    if let Some(target) = resolve_landing_commits(repo, target_ref, base_sha, source_sha) {
        if let Ok(check) =
            evaluate_present_landing(repo, target_ref, &target, base_sha, source_sha, attestation)
        {
            return Ok((check, Some(target)));
        }
    }
    Ok((
        evaluate_landing_in_complete_repo(repo, target_ref, base_sha, source_sha, attestation)?,
        None,
    ))
}

fn resolve_landing_commits(
    repo: &Path,
    target_ref: &str,
    base_sha: &str,
    source_sha: &str,
) -> Option<String> {
    if !is_valid_sha(base_sha) || !is_valid_sha(source_sha) {
        return None;
    }
    let args = [
        "rev-parse",
        "--revs-only",
        &format!("{source_sha}^{{commit}}"),
        &format!("{target_ref}^{{commit}}"),
        &format!("{base_sha}^{{commit}}"),
    ];
    let out = run_git_ok(repo, &args).ok()?;
    let output = out.stdout_str();
    let mut lines = output.lines();
    match (lines.next(), lines.next(), lines.next(), lines.next()) {
        (Some(source), Some(target), Some(base), None)
            if source == source_sha && base == base_sha && is_valid_sha(target) =>
        {
            Some(target.to_owned())
        }
        _ => None,
    }
}

fn evaluate_present_landing(
    repo: &Path,
    target_ref: &str,
    target_commit: &str,
    base_sha: &str,
    source_sha: &str,
    attestation: Option<(&str, &str)>,
) -> Result<LandingCheck> {
    if !has_non_empty_diff(repo, base_sha, source_sha)? {
        return Ok(check(
            LandingRung::Unverified,
            false,
            "diff base_sha..source_sha is empty (no-op work cannot land)",
        ));
    }

    // Rung 1: landed — source is reachable from the target.
    if is_ancestor(repo, source_sha, target_commit)? {
        return Ok(check(
            LandingRung::Landed,
            false,
            format!("source {source_sha} is an ancestor of {target_ref}"),
        ));
    }

    // Rung 2: attested — a recorded landed commit with an identical patch-id.
    let mut attest_note = String::new();
    if let Some((landed_base, landed)) = attestation {
        match verify_attestation(
            repo,
            target_ref,
            target_commit,
            base_sha,
            source_sha,
            landed_base,
            landed,
        )? {
            Ok(()) => {
                return Ok(check(
                    LandingRung::Attested,
                    false,
                    format!(
                        "landed_sha {landed} is on {target_ref} and its patch-id over {landed_base}..{landed} matches {base_sha}..{source_sha}"
                    ),
                ));
            }
            Err(why) => attest_note = format!("; attestation rejected: {why}"),
        }
    }

    // Rung 3: patch — `git cherry` equivalence (hint, not proof).
    let cherry_args = ["cherry", target_commit, source_sha, base_sha];
    let cherry = run_git_ok(repo, &cherry_args)?;
    let text = String::from_utf8_lossy(&cherry.stdout);
    let equivalent = text.lines().filter(|l| l.starts_with("- ")).count();
    let pending = text.lines().filter(|l| l.starts_with("+ ")).count();
    if equivalent > 0 {
        return Ok(check(
            LandingRung::Patch,
            false,
            format!(
                "git cherry: {equivalent} commit(s) have an equivalent patch on {target_ref}, {pending} do not (hint only){attest_note}"
            ),
        ));
    }

    Ok(check(
        LandingRung::Unverified,
        false,
        format!("no git proof that {source_sha} landed on {target_ref}{attest_note}"),
    ))
}

/// Inner `Err(String)` = attestation rejected (reason); outer `Err` = git failure.
fn verify_attestation(
    repo: &Path,
    target_ref: &str,
    target_commit: &str,
    base_sha: &str,
    source_sha: &str,
    landed_base: &str,
    landed: &str,
) -> Result<std::result::Result<(), String>> {
    if !is_valid_sha(landed) || !is_valid_sha(landed_base) {
        return Ok(Err("landed commits are not full object ids".into()));
    }
    if !commit_exists(repo, landed)? || !commit_exists(repo, landed_base)? {
        return Ok(Err("landed commits are not present locally".into()));
    }
    if !is_ancestor(repo, landed, target_commit)? {
        return Ok(Err(format!(
            "landed_sha is not an ancestor of {target_ref}"
        )));
    }
    if !is_ancestor(repo, landed_base, landed)? {
        return Ok(Err(
            "landed_base_sha is not an ancestor of landed_sha".into()
        ));
    }
    if landed_base != base_sha && is_ancestor(repo, landed_base, base_sha)? {
        return Ok(Err(
            "landed_base_sha is a strict ancestor of base_sha (pre-existing history cannot attest this work)".into(),
        ));
    }
    if is_ancestor(repo, landed, base_sha)? {
        return Ok(Err(
            "landed_sha is already an ancestor of base_sha (pre-existing history cannot attest this work)".into(),
        ));
    }
    let Some(landed_pid) = patch_id_of_range(repo, landed_base, landed)? else {
        return Ok(Err("landed range has an empty diff".into()));
    };
    let Some(source_pid) = patch_id_of_range(repo, base_sha, source_sha)? else {
        return Ok(Err("source range has an empty diff".into()));
    };
    if landed_pid != source_pid {
        return Ok(Err(
            "patch-id mismatch between source and landed ranges".into()
        ));
    }
    Ok(Ok(()))
}

// ---------------------------------------------------------------------------
// Repo detection & managed worktree helpers (`mu3 wt`)
// ---------------------------------------------------------------------------

/// `true` when `path` is inside a git repository (`git rev-parse --git-dir` succeeds).
pub fn is_git_repo(path: &Path) -> bool {
    run_git(path, &["rev-parse", "--git-dir"]).is_ok_and(|o| o.success())
}

/// The canonical root of the working tree that contains `path` (`--show-toplevel`).
pub fn worktree_root(path: &Path) -> Result<PathBuf> {
    let mut top = run_git_ok(path, &["rev-parse", "--show-toplevel"])?.stdout;
    // Paths are arbitrary bytes: strip only the newline that git appends.
    if top.last() == Some(&b'\n') {
        top.pop();
    }
    let p = PathBuf::from(OsString::from_vec(top));
    Ok(std::fs::canonicalize(&p).unwrap_or(p))
}

/// Hardened git command for `mu3 wt` operations (scrubbed `GIT_*`; replace refs, grafts, hooks,
/// fsmonitor & filter drivers disabled). Unlike [`git_command`] it may take locks and lazily
/// fetch objects, which a checkout in a partial clone needs.
fn git_wt_command(repo: &Path) -> Result<Command> {
    let mut cmd = hardened_git(repo);
    // Neutralize repo-configured filter.<name>.clean|process drivers so git's internal
    // cleanliness check during `worktree remove` cannot execute arbitrary commands.
    neutralise_filters(&mut cmd, repo)?;
    Ok(cmd)
}

/// Create a detached worktree at `path` checked out to `base_ref`, then observe it.
pub fn worktree_add(repo: &Path, path: &Path, base_ref: &str) -> Result<WorktreeObservation> {
    validate_rev_arg("base_ref", base_ref)?;
    if path.exists() {
        return Err(Mu3Error::GuardRefused {
            code: "WORKTREE_EXISTS",
            message: format!("worktree path {} already exists", path.display()),
            details: json!({ "path": path.display().to_string() }),
            next: vec![],
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let out = git_wt_command(repo)?
        .args(["worktree", "add", "--detach", "--"])
        .arg(path)
        .arg(base_ref)
        .output()
        .map_err(|e| Mu3Error::Git(format!("failed to execute git worktree add: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(Mu3Error::Git(format!(
            "git worktree add --detach -- {} {} failed: {stderr}",
            path.display(),
            base_ref
        )));
    }
    observe_worktree(path)
}

/// Remove a git worktree and prune stale admin metadata.
pub fn worktree_remove(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let mut cmd = git_wt_command(repo)?;
    cmd.args(["worktree", "remove"]);
    if force {
        cmd.arg("--force");
    }
    cmd.arg("--").arg(path);
    let out = cmd
        .output()
        .map_err(|e| Mu3Error::Git(format!("failed to execute git worktree remove: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(Mu3Error::Git(format!(
            "git worktree remove {} failed: {stderr}",
            path.display()
        )));
    }
    worktree_prune(repo)
}

/// Prune stale git worktree administrative entries.
pub fn worktree_prune(repo: &Path) -> Result<()> {
    let out = git_wt_command(repo)?
        .args(["worktree", "prune"])
        .output()
        .map_err(|e| Mu3Error::Git(format!("failed to execute git worktree prune: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(Mu3Error::Git(format!(
            "git worktree prune failed: {stderr}"
        )));
    }
    Ok(())
}
