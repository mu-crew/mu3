//! Clean-Slate Plugin Protocol v1 runner (SPEC §5).
//!
//! JSON-RPC 2.0 over NDJSON stdio, one-shot child process per call.
//!
//! Safety properties implemented here:
//! * plugin executables are canonicalized, owner/root-only, not group/world-writable,
//!   and sit below directories that are not group/world-writable (unless sticky);
//! * the SHA-256 digest is pinned at registration and re-checked before *every* spawn —
//!   a changed binary is never executed (`PLUGIN_DIGEST_CHANGED`);
//! * the child environment is scrubbed to an allowlist;
//! * request ≤ 1 MB, response line ≤ 4 MB, stderr drained (64 KB cap) concurrently;
//! * the child runs in its own process group which is `SIGKILL`ed on timeout;
//! * mutating methods are write-ahead logged in `effects` before the child is spawned.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::{Mu3Error, Result};
use crate::model::{now_utc, sha256_hex, EffectRecord, EffectStatus, HostState, PluginRecord};

pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_STDERR_BYTES: usize = 64 * 1024;
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const LONG_TIMEOUT_SECS: u64 = 300;
/// Extra time added to `deadline_at` on top of the call timeout.
pub const EFFECT_DEADLINE_GRACE_SECS: u64 = 30;

/// Environment variables inherited by plugin children.
pub const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "SSH_AUTH_SOCK",
];

/// Methods that mutate remote state and therefore go through the write-ahead `effects` log.
pub const MUTATING_METHODS: &[&str] = &[
    "host.acquire",
    "host.release",
    "workspace.prepare",
    "workspace.remove",
];

/// How long a plugin may linger after it has written its response line.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for the stderr drainer after the child is gone.
const STDERR_JOIN_GRACE: Duration = Duration::from_millis(500);

/// Default per-call timeout for a method.
pub fn default_timeout_secs(method: &str) -> u64 {
    match method {
        "host.acquire" | "workspace.prepare" | "link.fetch" => LONG_TIMEOUT_SECS,
        _ => DEFAULT_TIMEOUT_SECS,
    }
}

// ---------------------------------------------------------------------------
// Executable verification
// ---------------------------------------------------------------------------

fn unsafe_plugin(path: &Path, reason: impl Into<String>) -> Mu3Error {
    let reason = reason.into();
    Mu3Error::GuardRefused {
        code: "PLUGIN_UNSAFE",
        message: format!("plugin executable {} refused: {reason}", path.display()),
        details: json!({ "path": path.display().to_string(), "reason": reason }),
        next: vec![],
    }
}

/// True when `canonical` is strictly inside `/nix/store/<entry>...`.
fn is_nix_store_entry(canonical: &Path) -> bool {
    let mut comps = canonical.components();
    matches!(
        (comps.next(), comps.next(), comps.next(), comps.next()),
        (
            Some(std::path::Component::RootDir),
            Some(std::path::Component::Normal(a)),
            Some(std::path::Component::Normal(b)),
            Some(std::path::Component::Normal(_)),
        ) if a == "nix" && b == "store"
    )
}

/// True when `canonical` is `/nix` itself.
fn is_nix_root(canonical: &Path) -> bool {
    let mut comps = canonical.components();
    matches!(
        (comps.next(), comps.next(), comps.next()),
        (
            Some(std::path::Component::RootDir),
            Some(std::path::Component::Normal(a)),
            None,
        ) if a == "nix"
    )
}

/// True when `canonical` is `/nix/store` itself.
fn is_nix_store_root(canonical: &Path) -> bool {
    let mut comps = canonical.components();
    matches!(
        (comps.next(), comps.next(), comps.next(), comps.next()),
        (
            Some(std::path::Component::RootDir),
            Some(std::path::Component::Normal(a)),
            Some(std::path::Component::Normal(b)),
            None,
        ) if a == "nix" && b == "store"
    )
}

/// Check ownership and permission bits for the plugin binary itself.
fn check_file_policy(canonical: &Path, uid: u32, mode: u32, euid: u32) -> Result<()> {
    if mode & 0o111 == 0 {
        return Err(unsafe_plugin(canonical, "not executable"));
    }
    if mode & 0o022 != 0 {
        return Err(unsafe_plugin(
            canonical,
            format!("group/world-writable (mode {:o})", mode & 0o7777),
        ));
    }
    if uid != euid && uid != 0 {
        // Multi-user / single-user Nix stores may own immutable store entries
        // under a dedicated store/build UID; allow them only when strictly
        // read-only (no write bits for owner, group, or world).
        if !(is_nix_store_entry(canonical) && mode & 0o222 == 0) {
            return Err(unsafe_plugin(
                canonical,
                format!("owned by uid {uid} (expected {euid} or root)"),
            ));
        }
    }
    Ok(())
}

/// Check ownership and permission bits for one ancestor directory of the plugin.
fn check_ancestor_policy(
    canonical: &Path,
    dir: &Path,
    uid: u32,
    mode: u32,
    euid: u32,
) -> Result<()> {
    let sticky = mode & 0o1000 != 0;
    if mode & 0o022 != 0 && !sticky {
        return Err(unsafe_plugin(
            canonical,
            format!(
                "ancestor directory {} is group/world-writable (mode {:o})",
                dir.display(),
                mode & 0o7777
            ),
        ));
    }
    if uid != euid && uid != 0 {
        let nix_ok = is_nix_store_entry(canonical)
            && ((is_nix_store_entry(dir) && mode & 0o222 == 0)
                || (is_nix_store_root(dir) && (mode & 0o002 == 0 || sticky))
                || (is_nix_root(dir) && mode & 0o022 == 0));
        if !nix_ok {
            return Err(unsafe_plugin(
                canonical,
                format!(
                    "ancestor directory {} is owned by uid {uid} (expected {euid} or root)",
                    dir.display(),
                ),
            ));
        }
    }
    Ok(())
}

/// Canonicalize `path`, enforce ownership / permission policy on the file and all of its
/// ancestor directories, and return `(canonical_path, sha256_hex)` of the file contents.
pub fn verify_plugin_executable(path: &Path) -> Result<(PathBuf, String)> {
    let canonical = fs::canonicalize(path).map_err(|e| {
        Mu3Error::InvalidInput(format!(
            "cannot resolve plugin path {}: {e}",
            path.display()
        ))
    })?;
    let meta = fs::metadata(&canonical)?;
    if !meta.is_file() {
        return Err(unsafe_plugin(&canonical, "not a regular file"));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    check_file_policy(&canonical, meta.uid(), meta.permissions().mode(), euid)?;

    // Walk every ancestor directory up to and including `/`.
    let mut cur = canonical.parent();
    while let Some(dir) = cur {
        let dmeta = fs::metadata(dir)?;
        check_ancestor_policy(
            &canonical,
            dir,
            dmeta.uid(),
            dmeta.permissions().mode(),
            euid,
        )?;
        cur = dir.parent();
    }

    let bytes = fs::read(&canonical)?;
    Ok((canonical, sha256_hex(&bytes)))
}

// ---------------------------------------------------------------------------
// Low-level one-shot RPC
// ---------------------------------------------------------------------------

/// A plugin that passed verification and is ready to be spawned.
#[derive(Debug, Clone)]
struct Prepared {
    name: String,
    path: PathBuf,
    args: Vec<String>,
}

/// Why a single RPC attempt did not produce a result.
#[derive(Debug)]
enum RpcFailure {
    /// The child was never started (or the request was refused before sending): nothing
    /// could have been applied.
    NotStarted(Mu3Error),
    /// The plugin answered with a JSON-RPC error object.
    Rpc {
        code: i64,
        message: String,
        data: Value,
    },
    /// Timeout, crash, oversize output, or malformed response — the outcome is unknown.
    Transport {
        kind: &'static str,
        message: String,
        stderr: String,
    },
}

impl RpcFailure {
    fn into_error(self, plugin: &str, method: &str) -> Mu3Error {
        match self {
            RpcFailure::NotStarted(e) => e,
            RpcFailure::Rpc {
                code,
                message,
                data,
            } => {
                let details = json!({
                    "plugin": plugin,
                    "method": method,
                    "rpc_code": code,
                    "data": data,
                });
                match code {
                    -32001 => Mu3Error::GuardRefused {
                        code: "WORKTREE_GONE",
                        message,
                        details,
                        next: vec![],
                    },
                    -32002 => Mu3Error::HumanNeeded {
                        code: "HUMAN_NEEDED",
                        message,
                        details,
                        next: vec![],
                    },
                    -32003 => Mu3Error::NotFound(message),
                    -32004 => Mu3Error::Plugin {
                        code: "HOST_UNREACHABLE",
                        message,
                        details,
                        next: vec![],
                    },
                    _ => Mu3Error::Plugin {
                        code: "PLUGIN_RPC_ERROR",
                        message,
                        details,
                        next: vec![],
                    },
                }
            }
            RpcFailure::Transport {
                kind,
                message,
                stderr,
            } => Mu3Error::Plugin {
                code: kind,
                message,
                details: json!({ "plugin": plugin, "method": method, "stderr": stderr }),
                next: vec![],
            },
        }
    }
}

enum StdoutOutcome {
    Line(Vec<u8>),
    TooLarge,
    Eof,
    Err(io::Error),
}

fn kill_group(pid: i32) {
    // SAFETY: killpg with a valid pgid and signal is memory-safe; ESRCH is ignored.
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
}

fn wait_with_grace(child: &mut Child, grace: Duration) -> Option<ExitStatus> {
    let end = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= end {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn spawn_child(cmd: &mut Command) -> io::Result<Child> {
    // Freshly written scripts can transiently fail with ETXTBSY if another thread still holds
    // the write fd across a fork; retry briefly.
    let mut attempts = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && attempts < 20 => {
                attempts += 1;
                thread::sleep(Duration::from_millis(25));
            }
            other => return other,
        }
    }
}

fn tail_lossy(buf: &[u8], max: usize) -> String {
    let start = buf.len().saturating_sub(max);
    String::from_utf8_lossy(&buf[start..]).into_owned()
}

/// Spawn the plugin, send one request line, read one response line.
fn spawn_call(
    prep: &Prepared,
    method: &str,
    params: &Value,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    const REQ_ID: i64 = 1;
    let request = json!({ "jsonrpc": "2.0", "id": REQ_ID, "method": method, "params": params });
    let mut line =
        serde_json::to_vec(&request).map_err(|e| RpcFailure::NotStarted(Mu3Error::Json(e)))?;
    if line.len() > MAX_REQUEST_BYTES {
        return Err(RpcFailure::NotStarted(Mu3Error::InvalidInput(format!(
            "plugin request for {method} is {} bytes (max {MAX_REQUEST_BYTES})",
            line.len()
        ))));
    }
    line.push(b'\n');

    let mut cmd = Command::new(&prep.path);
    cmd.args(&prep.args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group (setpgid(0, 0) in the child before exec) so a timeout can
        // SIGKILL the whole tree.
        .process_group(0);
    for key in ENV_ALLOWLIST {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }

    let mut child = spawn_child(&mut cmd).map_err(|e| {
        RpcFailure::NotStarted(Mu3Error::Plugin {
            code: "PLUGIN_SPAWN_FAILED",
            message: format!("failed to spawn plugin {}: {e}", prep.name),
            details: json!({ "plugin": prep.name, "path": prep.path.display().to_string() }),
            next: vec![],
        })
    })?;
    let pid = child.id() as i32;

    // stdin: write the request on a helper thread so a non-reading child cannot wedge us.
    if let Some(mut stdin) = child.stdin.take() {
        thread::spawn(move || {
            let _ = stdin.write_all(&line);
            let _ = stdin.flush();
            // dropping closes stdin
        });
    }

    // stdout: read exactly one line, capped.
    let (tx, rx) = mpsc::channel::<StdoutOutcome>();
    if let Some(stdout) = child.stdout.take() {
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout).take(MAX_RESPONSE_BYTES as u64 + 1);
            let mut buf = Vec::new();
            let out = match reader.read_until(b'\n', &mut buf) {
                Ok(0) => StdoutOutcome::Eof,
                Ok(_) => {
                    if buf.last() == Some(&b'\n') {
                        buf.pop();
                        if buf.last() == Some(&b'\r') {
                            buf.pop();
                        }
                    }
                    if buf.len() > MAX_RESPONSE_BYTES {
                        StdoutOutcome::TooLarge
                    } else {
                        StdoutOutcome::Line(buf)
                    }
                }
                Err(e) => StdoutOutcome::Err(e),
            };
            let _ = tx.send(out);
        });
    }

    // stderr: drain everything, keep only the first 64 KB.
    let stderr_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let stderr_done = Arc::new(AtomicBool::new(false));
    if let Some(mut stderr) = child.stderr.take() {
        let buf = Arc::clone(&stderr_buf);
        let done = Arc::clone(&stderr_done);
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut b = buf.lock().unwrap();
                        let room = MAX_STDERR_BYTES.saturating_sub(b.len());
                        b.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            done.store(true, Ordering::SeqCst);
        });
    } else {
        stderr_done.store(true, Ordering::SeqCst);
    }

    let collect_stderr = || -> String {
        let end = Instant::now() + STDERR_JOIN_GRACE;
        while !stderr_done.load(Ordering::SeqCst) && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        let b = stderr_buf.lock().unwrap();
        tail_lossy(&b, 2048)
    };

    let outcome = rx.recv_timeout(timeout);

    // Reap the child; kill its whole process group if it is still alive after the grace period
    // (or immediately on timeout).
    let timed_out = matches!(outcome, Err(mpsc::RecvTimeoutError::Timeout));
    let status = if timed_out {
        kill_group(pid);
        let _ = child.kill();
        child.wait().ok()
    } else {
        match wait_with_grace(&mut child, EXIT_GRACE) {
            Some(s) => Some(s),
            None => {
                kill_group(pid);
                let _ = child.kill();
                child.wait().ok()
            }
        }
    };

    let transport = |kind: &'static str, message: String| RpcFailure::Transport {
        kind,
        message,
        stderr: collect_stderr(),
    };
    let status_desc = status
        .map(|s| s.to_string())
        .unwrap_or_else(|| "unknown status".into());

    let raw = match outcome {
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(transport(
                "PLUGIN_TIMEOUT",
                format!(
                    "plugin {} timed out after {}s calling {method}",
                    prep.name,
                    timeout.as_secs()
                ),
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) | Ok(StdoutOutcome::Eof) => {
            return Err(transport(
                "PLUGIN_CRASHED",
                format!(
                    "plugin {} exited ({status_desc}) without a response to {method}",
                    prep.name
                ),
            ))
        }
        Ok(StdoutOutcome::Err(e)) => {
            return Err(transport(
                "PLUGIN_BAD_RESPONSE",
                format!("failed reading plugin {} stdout: {e}", prep.name),
            ))
        }
        Ok(StdoutOutcome::TooLarge) => {
            return Err(transport(
                "PLUGIN_BAD_RESPONSE",
                format!(
                    "plugin {} response exceeded {MAX_RESPONSE_BYTES} bytes",
                    prep.name
                ),
            ))
        }
        Ok(StdoutOutcome::Line(l)) => l,
    };

    let parsed: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => {
            return Err(transport(
                "PLUGIN_BAD_RESPONSE",
                format!("plugin {} returned invalid JSON: {e}", prep.name),
            ))
        }
    };
    let Some(obj) = parsed.as_object() else {
        return Err(transport(
            "PLUGIN_BAD_RESPONSE",
            format!("plugin {} response is not a JSON object", prep.name),
        ));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || obj.get("id").and_then(Value::as_i64) != Some(REQ_ID)
    {
        return Err(transport(
            "PLUGIN_BAD_RESPONSE",
            format!(
                "plugin {} response is not JSON-RPC 2.0 with id {REQ_ID}",
                prep.name
            ),
        ));
    }
    if let Some(err) = obj.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("plugin error")
            .to_string();
        let data = err.get("data").cloned().unwrap_or(Value::Null);
        return Err(RpcFailure::Rpc {
            code,
            message,
            data,
        });
    }
    match obj.get("result") {
        Some(r) => Ok(r.clone()),
        None => Err(transport(
            "PLUGIN_BAD_RESPONSE",
            format!("plugin {} response has neither result nor error", prep.name),
        )),
    }
}

// ---------------------------------------------------------------------------
// Registry access
// ---------------------------------------------------------------------------

fn map_plugin_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(PluginRecord, String)> {
    let argv_json: String = row.get(1)?;
    let seams_json: String = row.get(5)?;
    let argv: Vec<String> = serde_json::from_str(&argv_json).unwrap_or_default();
    let seams: Value = serde_json::from_str(&seams_json).unwrap_or(Value::Null);
    Ok((
        PluginRecord {
            name: row.get(0)?,
            argv,
            resolved_path: row.get(2)?,
            digest_sha256: row.get(3)?,
            protocol_version: row.get(4)?,
            seams,
            registered_at: row.get(6)?,
        },
        argv_json,
    ))
}

const PLUGIN_COLS: &str =
    "name, argv_json, resolved_path, digest_sha256, protocol_version, seams_json, registered_at";

/// Look up a registered plugin, returning `None` if absent.
pub fn find_plugin(conn: &Connection, name: &str) -> Result<Option<PluginRecord>> {
    let row = conn
        .query_row(
            &format!("SELECT {PLUGIN_COLS} FROM plugins WHERE name = ?1"),
            params![name],
            map_plugin_row,
        )
        .optional()?;
    Ok(row.map(|(p, _)| p))
}

/// Look up a registered plugin or fail with `NOT_FOUND`.
pub fn get_plugin(conn: &Connection, name: &str) -> Result<PluginRecord> {
    find_plugin(conn, name)?
        .ok_or_else(|| Mu3Error::NotFound(format!("plugin '{name}' is not registered")))
}

pub fn list_plugins(conn: &Connection) -> Result<Vec<PluginRecord>> {
    let mut stmt = conn.prepare(&format!("SELECT {PLUGIN_COLS} FROM plugins ORDER BY name"))?;
    let rows = stmt.query_map([], map_plugin_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?.0);
    }
    Ok(out)
}

fn digest_changed(rec: &PluginRecord, path: &Path, actual: &str) -> Mu3Error {
    let name = rec.name.as_str();
    Mu3Error::GuardRefused {
        code: "PLUGIN_DIGEST_CHANGED",
        message: format!(
            "plugin '{name}' executable {} changed since registration; refusing to run it",
            path.display()
        ),
        details: json!({
            "plugin": name,
            "path": path.display().to_string(),
            "expected_sha256": rec.digest_sha256,
            "actual_sha256": actual,
        }),
        next: vec![crate::envelope::NextHint::new(
            ["mu3", "plugin", "add", name, "--update", "--"]
                .into_iter()
                .chain(rec.argv.iter().map(String::as_str)),
            "Review the new binary, then re-register it explicitly with --update",
        )],
    }
}

/// Load the plugin, re-verify the executable and compare its digest to the pinned one.
fn prepare(conn: &Connection, name: &str) -> Result<(PluginRecord, Prepared)> {
    let rec = get_plugin(conn, name)?;
    let (canonical, digest) = verify_plugin_executable(Path::new(&rec.resolved_path))?;
    if digest != rec.digest_sha256 {
        return Err(digest_changed(&rec, &canonical, &digest));
    }
    let args = rec.argv.iter().skip(1).cloned().collect();
    let prep = Prepared {
        name: name.to_string(),
        path: canonical,
        args,
    };
    Ok((rec, prep))
}

fn secs(timeout_secs: Option<u64>, method: &str) -> Duration {
    Duration::from_secs(
        timeout_secs
            .unwrap_or_else(|| default_timeout_secs(method))
            .max(1),
    )
}

/// Verify that a registered plugin declared the seam required by `method`.
/// Core methods (`plugin.hello`, `effect.reconcile`) are always allowed.
fn check_declared_seam(rec: &PluginRecord, method: &str) -> Result<()> {
    let seam = match method.split_once('.').map(|(s, _)| s) {
        Some(s @ ("host" | "link" | "workspace")) => s,
        _ => return Ok(()),
    };
    let declared = rec
        .seams
        .get(seam)
        .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
    if !declared {
        return Err(Mu3Error::GuardRefused {
            code: "SEAM_NOT_DECLARED",
            message: format!(
                "plugin '{}' did not declare the '{seam}' seam required for '{method}'",
                rec.name
            ),
            details: json!({ "plugin": rec.name, "seam": seam, "method": method, "seams": rec.seams }),
            next: vec![],
        });
    }
    Ok(())
}

/// Digest-checked one-shot RPC against a registered plugin. Not write-ahead logged; use
/// [`call_mutating_rpc`] for mutating methods.
pub fn invoke_rpc(
    conn: &Connection,
    plugin_name: &str,
    method: &str,
    params: Value,
    timeout_secs: Option<u64>,
) -> Result<Value> {
    let (rec, prep) = prepare(conn, plugin_name)?;
    check_declared_seam(&rec, method)?;
    spawn_call(&prep, method, &params, secs(timeout_secs, method))
        .map_err(|f| f.into_error(plugin_name, method))
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

fn validate_plugin_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(Mu3Error::InvalidInput(format!(
            "invalid plugin name '{name}' (use [A-Za-z0-9._-], max 64 chars)"
        )))
    }
}

/// Register (or, with `update`, re-pin) a plugin. `argv[0]` must be an absolute executable path.
pub fn register_plugin(
    conn: &Connection,
    name: &str,
    argv: &[String],
    update: bool,
) -> Result<PluginRecord> {
    validate_plugin_name(name)?;
    let Some(exe) = argv.first() else {
        return Err(Mu3Error::InvalidInput(
            "plugin argv must start with an absolute executable path".into(),
        ));
    };
    if !Path::new(exe).is_absolute() {
        return Err(Mu3Error::InvalidInput(format!(
            "plugin executable must be an absolute path, got '{exe}'"
        )));
    }

    let (canonical, digest) = verify_plugin_executable(Path::new(exe))?;

    if let Some(existing) = find_plugin(conn, name)? {
        if !update {
            if existing.digest_sha256 != digest {
                return Err(digest_changed(&existing, &canonical, &digest));
            }
            return Err(Mu3Error::GuardRefused {
                code: "PLUGIN_EXISTS",
                message: format!("plugin '{name}' is already registered (use --update to re-pin)"),
                details: json!({ "plugin": name }),
                next: vec![],
            });
        }
    }

    let prep = Prepared {
        name: name.to_string(),
        path: canonical.clone(),
        args: argv.iter().skip(1).cloned().collect(),
    };
    let hello = spawn_call(
        &prep,
        "plugin.hello",
        &json!({}),
        secs(None, "plugin.hello"),
    )
    .map_err(|f| f.into_error(name, "plugin.hello"))?;

    let protocol = hello.get("protocol").and_then(Value::as_i64);
    if protocol != Some(1) {
        return Err(Mu3Error::Plugin {
            code: "PLUGIN_PROTOCOL_MISMATCH",
            message: format!("plugin '{name}' speaks protocol {protocol:?}, expected 1"),
            details: json!({ "plugin": name, "hello": hello }),
            next: vec![],
        });
    }
    let seams = match hello.get("seams") {
        Some(s) if s.is_object() => s.clone(),
        _ => {
            return Err(Mu3Error::Plugin {
                code: "PLUGIN_BAD_RESPONSE",
                message: format!("plugin '{name}' plugin.hello did not return a seams object"),
                details: json!({ "plugin": name, "hello": hello }),
                next: vec![],
            })
        }
    };

    let now = now_utc();
    let argv_json = serde_json::to_string(argv)?;
    let seams_json = serde_json::to_string(&seams)?;
    conn.execute(
        "INSERT INTO plugins (name, argv_json, resolved_path, digest_sha256, protocol_version, seams_json, registered_at)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)
         ON CONFLICT(name) DO UPDATE SET
           argv_json = excluded.argv_json,
           resolved_path = excluded.resolved_path,
           digest_sha256 = excluded.digest_sha256,
           protocol_version = excluded.protocol_version,
           seams_json = excluded.seams_json,
           registered_at = excluded.registered_at",
        params![
            name,
            argv_json,
            canonical.display().to_string(),
            digest,
            seams_json,
            now
        ],
    )?;
    get_plugin(conn, name)
}

/// Remove a plugin registration, refusing while anything live still depends on it.
pub fn remove_plugin(conn: &Connection, name: &str) -> Result<()> {
    get_plugin(conn, name)?;

    let count =
        |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, params![name], |r| r.get(0))?) };
    let hosts = count("SELECT COUNT(*) FROM hosts WHERE plugin_name = ?1 AND state <> 'released'")?;
    let workspaces = count(
        "SELECT COUNT(*) FROM workspaces WHERE plugin_name = ?1 AND state IN ('pending', 'active')",
    )?;
    let effects = count(
        "SELECT COUNT(*) FROM effects WHERE plugin_name = ?1 AND status IN ('pending', 'unknown')",
    )?;
    if hosts + workspaces + effects > 0 {
        return Err(Mu3Error::GuardRefused {
            code: "PLUGIN_IN_USE",
            message: format!(
                "plugin '{name}' still referenced by {hosts} non-released host(s), {workspaces} active workspace(s), {effects} pending/unknown effect(s)"
            ),
            details: json!({
                "plugin": name,
                "hosts": hosts,
                "workspaces": workspaces,
                "effects": effects,
            }),
            next: vec![],
        });
    }

    match conn.execute("DELETE FROM plugins WHERE name = ?1", params![name]) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(Mu3Error::GuardRefused {
                code: "PLUGIN_IN_USE",
                message: format!(
                    "plugin '{name}' is still referenced by historical rows (released hosts, removed workspaces, or settled effects)"
                ),
                details: json!({ "plugin": name }),
                next: vec![],
            })
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Effects (write-ahead log)
// ---------------------------------------------------------------------------

fn now_plus_secs(s: u64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(s as i64))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Startup sweep: any `pending` effect whose deadline has passed is now `unknown`.
///
/// Runs before every command, so it checks with a plain read first: an `UPDATE` takes the write
/// lock even when it matches no row, which would make read commands wait on (or fail behind) a
/// concurrent writer.
pub fn sweep_stale_effects(conn: &Connection) -> Result<usize> {
    let now = now_utc();
    let any_expired: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM effects WHERE status='pending' AND deadline_at < ?1)",
        params![now],
        |r| r.get(0),
    )?;
    if !any_expired {
        return Ok(0);
    }
    let n = conn.execute(
        "UPDATE effects SET status='unknown', updated_at=?1 WHERE status='pending' AND deadline_at < ?1",
        params![now],
    )?;
    Ok(n)
}

pub fn get_effect(conn: &Connection, effect_id: &str) -> Result<EffectRecord> {
    let row = conn
        .query_row(
            "SELECT effect_id, workstream_id, plugin_name, method, subject_kind, subject_id,
                    params_json, params_hash, status, result_json, deadline_at, created_at, updated_at
             FROM effects WHERE effect_id = ?1",
            params![effect_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                ))
            },
        )
        .optional()?;
    let Some((eid, ws, plugin, method, sk, si, pj, ph, st, rj, dl, ca, ua)) = row else {
        return Err(Mu3Error::NotFound(format!(
            "effect '{effect_id}' not found"
        )));
    };
    let status = EffectStatus::parse(&st)
        .ok_or_else(|| Mu3Error::InvalidInput(format!("effect {eid} has invalid status '{st}'")))?;
    Ok(EffectRecord {
        effect_id: eid,
        workstream_id: ws,
        plugin_name: plugin,
        method,
        subject_kind: sk,
        subject_id: si,
        params: serde_json::from_str(&pj)?,
        params_hash: ph,
        status,
        result: serde_json::from_str(&rj)?,
        deadline_at: dl,
        created_at: ca,
        updated_at: ua,
    })
}

fn set_effect_status(
    conn: &Connection,
    effect_id: &str,
    status: EffectStatus,
    result: &Value,
) -> Result<()> {
    conn.execute(
        "UPDATE effects SET status = ?2, result_json = ?3, updated_at = ?4 WHERE effect_id = ?1",
        params![
            effect_id,
            status.as_str(),
            serde_json::to_string(result)?,
            now_utc()
        ],
    )?;
    Ok(())
}

/// Run a mutating RPC with a write-ahead `effects` row.
///
/// Returns `(effect_id, result)`. Outcomes:
/// * plugin returns a result → effect `applied`;
/// * plugin returns a JSON-RPC error (or never started) → effect `not_applied`, mapped error;
/// * timeout / crash / oversized or invalid output → effect `unknown`,
///   [`Mu3Error::EffectOutcomeUnknown`].
///
/// Must be called outside any `BEGIN IMMEDIATE` transaction.
#[allow(clippy::too_many_arguments)]
pub fn call_mutating_rpc(
    conn: &Connection,
    plugin_name: &str,
    method: &str,
    workstream_id: Option<i64>,
    subject_kind: Option<&str>,
    subject_id: Option<&str>,
    params: Value,
    timeout_secs: Option<u64>,
) -> Result<(String, Value)> {
    call_mutating_rpc_with(
        conn,
        plugin_name,
        method,
        workstream_id,
        subject_kind,
        subject_id,
        params,
        timeout_secs,
        None,
    )
}

/// Callback receiving the freshly inserted `effect_id` before the plugin child is spawned.
pub type BeforeSpawn<'a> = &'a dyn Fn(&str) -> Result<()>;

/// Like [`call_mutating_rpc`], but invokes `before_spawn(effect_id)` right after the
/// write-ahead `effects` row is inserted and *before* the plugin child is spawned, so the
/// caller can durably link the effect (e.g. to an idempotency receipt). If the callback
/// fails the plugin is never spawned and the effect is recorded `not_applied`.
#[allow(clippy::too_many_arguments)]
pub fn call_mutating_rpc_with(
    conn: &Connection,
    plugin_name: &str,
    method: &str,
    workstream_id: Option<i64>,
    subject_kind: Option<&str>,
    subject_id: Option<&str>,
    params: Value,
    timeout_secs: Option<u64>,
    before_spawn: Option<BeforeSpawn<'_>>,
) -> Result<(String, Value)> {
    let pending = begin_mutating_rpc(
        conn,
        plugin_name,
        method,
        workstream_id,
        subject_kind,
        subject_id,
        params,
        timeout_secs,
    )?;
    if let Some(cb) = before_spawn {
        if let Err(e) = cb(pending.effect_id()) {
            set_effect_status(
                conn,
                pending.effect_id(),
                EffectStatus::NotApplied,
                &json!({ "error": e.code(), "message": e.to_string(), "stage": "before_spawn" }),
            )?;
            return Err(e);
        }
    }
    pending.run(conn)
}

/// A durable effect whose plugin has not been spawned yet. Callers may stage it inside the
/// transaction that checks and reserves its subject, then run it after committing.
pub struct PendingRpc {
    prep: Prepared,
    method: String,
    params: Value,
    effect_id: String,
    timeout: Duration,
}

#[allow(clippy::too_many_arguments)]
pub fn begin_mutating_rpc(
    conn: &Connection,
    plugin_name: &str,
    method: &str,
    workstream_id: Option<i64>,
    subject_kind: Option<&str>,
    subject_id: Option<&str>,
    params: Value,
    timeout_secs: Option<u64>,
) -> Result<PendingRpc> {
    if !MUTATING_METHODS.contains(&method) {
        return Err(Mu3Error::InvalidInput(format!(
            "'{method}' is not a mutating plugin method"
        )));
    }
    let mut params_obj: Map<String, Value> = match params {
        Value::Null => Map::new(),
        Value::Object(m) => m,
        _ => {
            return Err(Mu3Error::InvalidInput(
                "mutating plugin params must be a JSON object".into(),
            ))
        }
    };
    params_obj.remove("effect_id");

    // Digest/permission/seam check happens before anything is written or executed.
    let (rec, prep) = prepare(conn, plugin_name)?;
    check_declared_seam(&rec, method)?;

    let timeout = secs(timeout_secs, method);
    let effect_id = uuid::Uuid::new_v4().to_string();
    let params_hash = sha256_hex(&serde_json::to_vec(&Value::Object(params_obj.clone()))?);
    params_obj.insert("effect_id".into(), Value::String(effect_id.clone()));
    let params_value = Value::Object(params_obj);
    let now = now_utc();

    conn.execute(
        "INSERT INTO effects (effect_id, workstream_id, plugin_name, method, subject_kind, subject_id,
                              params_json, params_hash, status, result_json, deadline_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', '{}', ?9, ?10, ?10)",
        params![
            effect_id,
            workstream_id,
            plugin_name,
            method,
            subject_kind,
            subject_id,
            serde_json::to_string(&params_value)?,
            params_hash,
            now_plus_secs(timeout.as_secs() + EFFECT_DEADLINE_GRACE_SECS),
            now,
        ],
    )?;

    Ok(PendingRpc {
        prep,
        method: method.to_owned(),
        params: params_value,
        effect_id,
        timeout,
    })
}

impl PendingRpc {
    pub fn effect_id(&self) -> &str {
        &self.effect_id
    }

    pub fn run(self, conn: &Connection) -> Result<(String, Value)> {
        let Self {
            prep,
            method,
            params,
            effect_id,
            timeout,
        } = self;
        let effect = get_effect(conn, &effect_id)?;
        if effect.status != EffectStatus::Pending || effect.deadline_at < now_utc() {
            return Err(Mu3Error::EffectOutcomeUnknown {
                effect_id,
                plugin: prep.name,
                method,
                message: "effect is no longer pending within its spawn deadline".into(),
            });
        }
        let (status, result, error) = match spawn_call(&prep, &method, &params, timeout) {
            Ok(result) => {
                if let Some(requirement) = invalid_mutation_result(&method, &result) {
                    let err = Mu3Error::Plugin {
                        code: "PLUGIN_BAD_RESPONSE",
                        message: format!("{method} must return {requirement}"),
                        details: json!({ "plugin": prep.name, "result": result, "effect_id": effect_id }),
                        next: vec![crate::envelope::NextHint::new(
                            ["mu3", "plugin", "reconcile", &effect_id],
                            "Reconcile the effect",
                        )],
                    };
                    (EffectStatus::Unknown, result, Some(err))
                } else {
                    (EffectStatus::Applied, result, None)
                }
            }
            Err(RpcFailure::Transport {
                kind,
                message,
                stderr,
            }) => {
                let result = json!({ "failure": kind, "message": message, "stderr": stderr });
                let err = Mu3Error::EffectOutcomeUnknown {
                    effect_id: effect_id.clone(),
                    plugin: prep.name,
                    method,
                    message,
                };
                (EffectStatus::Unknown, result, Some(err))
            }
            Err(other) => {
                let err = other.into_error(&prep.name, &method);
                let result = json!({ "error": err.code(), "message": err.to_string() });
                (EffectStatus::NotApplied, result, Some(err))
            }
        };
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let effect = get_effect(&tx, &effect_id)?;
        if !matches!(effect.status, EffectStatus::Pending | EffectStatus::Unknown) {
            return Err(Mu3Error::GuardRefused {
                code: "EFFECT_ALREADY_RESOLVED",
                message: format!("effect '{effect_id}' was resolved while the plugin was running"),
                details: json!({ "effect_id": effect_id, "status": effect.status, "result": result }),
                next: vec![],
            });
        }
        settle_effect(&tx, &effect, status, &result)?;
        tx.commit()?;
        match error {
            Some(err) => Err(err),
            None => Ok((effect_id, result)),
        }
    }
}

fn acquire_ref(result: &Value) -> Option<&str> {
    result
        .get("host_ref")
        .and_then(Value::as_str)
        .filter(|r| !r.trim().is_empty())
}

fn mutation_ack(method: &str) -> Option<&'static str> {
    match method {
        "host.release" => Some("released"),
        "workspace.remove" => Some("removed"),
        _ => None,
    }
}

fn invalid_mutation_result(method: &str, result: &Value) -> Option<String> {
    if method == "host.acquire" && acquire_ref(result).is_none() {
        return Some("a non-empty host_ref".into());
    }
    if method == "workspace.prepare"
        && result
            .get("path")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Some("a non-empty path".into());
    }
    mutation_ack(method)
        .filter(|field| result.get(field) != Some(&Value::Bool(true)))
        .map(|field| format!("{field}: true"))
}

/// Recover an acquire settled by an older caller that had not yet updated the host.
pub fn repair_settled_acquire(conn: &Connection, effect: &EffectRecord) -> Result<Option<String>> {
    if effect.method != "host.acquire" {
        return Ok(None);
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let repaired = update_acquired_host(&tx, effect, effect.status, &effect.result)?;
    tx.commit()?;
    Ok(repaired)
}

fn update_acquired_host(
    tx: &Transaction<'_>,
    effect: &EffectRecord,
    status: EffectStatus,
    result: &Value,
) -> Result<Option<String>> {
    let Some(name) = effect.subject_id.as_deref() else {
        return Ok(None);
    };
    let (state, reason) = match status {
        EffectStatus::Applied if acquire_ref(result).is_some() => (HostState::Ready, ""),
        EffectStatus::NotApplied => (HostState::Released, " (acquire did not happen)"),
        EffectStatus::Unknown => (HostState::Unknown, ""),
        _ => return Ok(None),
    };
    let reference = acquire_ref(result).filter(|_| status == EffectStatus::Applied);
    let meta = result
        .get("meta")
        .filter(|_| reference.is_some())
        .map(serde_json::to_string)
        .transpose()?;
    let n = tx.execute(
        "UPDATE hosts SET state = ?3, host_ref = COALESCE(?4, host_ref),
                          meta_json = COALESCE(?5, meta_json), updated_at = ?6
         WHERE name = ?1 AND plugin_name = ?2 AND host_ref = ''
           AND state IN ('pending','unknown') AND state != ?3
           AND ?7 = (SELECT effect_id FROM effects WHERE subject_kind = 'host' AND subject_id = ?1
                     ORDER BY rowid DESC LIMIT 1)",
        params![
            name,
            effect.plugin_name,
            state.as_str(),
            reference,
            meta,
            now_utc(),
            effect.effect_id
        ],
    )?;
    Ok((n != 0).then(|| format!("host '{name}' -> {state}{reason}")))
}

/// Remove a pending workspace only when its prepare effect is known not to have applied.
pub fn repair_unapplied_workspace_prepare(
    conn: &Connection,
    effect_id: &str,
) -> Result<Option<String>> {
    let workspace_id: Option<String> = conn
        .query_row(
            "UPDATE workspaces SET state = 'removed', updated_at = ?2
             WHERE state = 'pending' AND id = (
                 SELECT subject_id FROM effects WHERE effect_id = ?1 AND method = 'workspace.prepare'
                 AND subject_kind = 'workspace' AND status = 'not_applied'
             ) RETURNING id",
            params![effect_id, now_utc()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(workspace_id.map(|id| format!("workspace '{id}' -> removed (prepare did not happen)")))
}

/// Settle an unresolved effect and update its host or failed workspace reservation atomically.
fn settle_effect(
    tx: &Transaction<'_>,
    effect: &EffectRecord,
    status: EffectStatus,
    result: &Value,
) -> Result<Option<String>> {
    let mut repaired = None;
    if effect.method == "host.acquire" && effect.subject_kind.as_deref() == Some("host") {
        repaired = update_acquired_host(tx, effect, status, result)?;
    }
    if status == EffectStatus::Applied
        && effect.method == "host.release"
        && effect.subject_kind.as_deref() == Some("host")
    {
        if let (Some(name), Some(host_ref)) = (
            effect.subject_id.as_deref(),
            effect.params.get("host_ref").and_then(Value::as_str),
        ) {
            let changed = tx.execute(
                "UPDATE hosts SET state = 'released', updated_at = ?4
                 WHERE name = ?1 AND plugin_name = ?2 AND host_ref = ?3 AND state != 'released'",
                params![name, effect.plugin_name, host_ref, now_utc()],
            )?;
            if changed != 0 {
                repaired = Some(format!("host '{name}' -> released"));
            }
        }
    }
    set_effect_status(tx, &effect.effect_id, status, result)?;
    if status == EffectStatus::NotApplied && effect.method == "workspace.prepare" {
        repaired = repair_unapplied_workspace_prepare(tx, &effect.effect_id)?;
    }
    Ok(repaired)
}

#[derive(Debug)]
pub struct EffectSettlement {
    pub effect: EffectRecord,
    pub repaired: Option<String>,
}

/// Ask the plugin what happened to an effect and record its answer.
pub fn reconcile_effect_with_repair(
    conn: &Connection,
    effect_id: &str,
) -> Result<EffectSettlement> {
    let effect = get_effect(conn, effect_id)?;
    if !matches!(effect.status, EffectStatus::Pending | EffectStatus::Unknown) {
        return Ok(EffectSettlement {
            effect,
            repaired: None,
        });
    }
    if effect.status == EffectStatus::Pending && effect.deadline_at >= now_utc() {
        return Err(Mu3Error::GuardRefused {
            code: "EFFECT_STILL_RUNNING",
            message: format!(
                "effect '{effect_id}' is still pending (deadline {}); wait until it finishes or expires before reconciling",
                effect.deadline_at
            ),
            details: json!({ "effect_id": effect_id, "deadline_at": effect.deadline_at }),
            next: vec![],
        });
    }
    let reply = invoke_rpc(
        conn,
        &effect.plugin_name,
        "effect.reconcile",
        json!({ "effect_id": effect_id }),
        None,
    );
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let effect = get_effect(&tx, effect_id)?;
    if !matches!(effect.status, EffectStatus::Pending | EffectStatus::Unknown) {
        tx.commit()?;
        return Ok(EffectSettlement {
            effect,
            repaired: None,
        });
    }
    let reply = reply?;
    let state = reply.get("state").and_then(Value::as_str).unwrap_or("");
    let status = match state {
        "applied" => EffectStatus::Applied,
        "not_applied" => EffectStatus::NotApplied,
        "unknown" => EffectStatus::Unknown,
        other => {
            return Err(Mu3Error::Plugin {
                code: "PLUGIN_BAD_RESPONSE",
                message: format!("effect.reconcile returned invalid state '{other}'"),
                details: json!({ "plugin": effect.plugin_name, "reply": reply }),
                next: vec![],
            })
        }
    };
    let result = match reply.get("result") {
        Some(r) => r.clone(),
        None if status == EffectStatus::Unknown => effect.result.clone(),
        None => json!({}),
    };
    if status == EffectStatus::Applied {
        let missing_host_ref = effect.method == "host.acquire" && acquire_ref(&result).is_none();
        // The result is optional in reconcile, but an explicit negative acknowledgement
        // contradicts an "applied" state.
        let invalid_ack = mutation_ack(&effect.method)
            .and_then(|field| result.get(field))
            .is_some_and(|ack| ack != &Value::Bool(true));
        if missing_host_ref || invalid_ack {
            return Err(Mu3Error::Plugin {
                code: "PLUGIN_BAD_RESPONSE",
                message: format!(
                    "effect.reconcile returned an invalid applied result for {}",
                    effect.method
                ),
                details: json!({ "effect_id": effect_id, "result": result }),
                next: if missing_host_ref {
                    vec![resolve_host_ref_hint(effect_id, "<why>")]
                } else {
                    vec![]
                },
            });
        }
    }
    let repaired = settle_effect(&tx, &effect, status, &result)?;
    let effect = get_effect(&tx, effect_id)?;
    tx.commit()?;
    Ok(EffectSettlement { effect, repaired })
}

fn resolve_host_ref_hint(effect_id: &str, reason: &str) -> crate::envelope::NextHint {
    crate::envelope::NextHint::new(
        [
            "mu3",
            "effect",
            "resolve",
            effect_id,
            "--applied",
            "--host-ref",
            "<ref>",
            "--reason",
            reason,
        ],
        "Record the actual host reference",
    )
}

/// Manual escape hatch for a permanently-unknown effect.
pub fn resolve_effect_manual_with_repair(
    conn: &Connection,
    effect_id: &str,
    applied: bool,
    reason: &str,
    host_ref: Option<&str>,
) -> Result<EffectSettlement> {
    if reason.trim().is_empty() {
        return Err(Mu3Error::InvalidInput(
            "effect resolve requires a non-empty --reason".into(),
        ));
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let effect = get_effect(&tx, effect_id)?;
    if effect.status != EffectStatus::Unknown {
        return Err(Mu3Error::GuardRefused {
            code: "EFFECT_NOT_UNKNOWN",
            message: format!(
                "effect {effect_id} is '{}'; only 'unknown' effects can be resolved manually",
                effect.status
            ),
            details: json!({ "effect_id": effect_id, "status": effect.status.as_str() }),
            next: vec![],
        });
    }
    let status = if applied {
        EffectStatus::Applied
    } else {
        EffectStatus::NotApplied
    };
    let mut result = json!({
        "manual": true,
        "reason": reason,
        "resolved_at": now_utc(),
        "previous": effect.result,
    });
    let applied_acquire = applied
        && effect.method == "host.acquire"
        && effect.subject_kind.as_deref() == Some("host");
    if host_ref.is_some() && !applied_acquire {
        return Err(Mu3Error::InvalidInput(
            "--host-ref applies only to an applied host.acquire effect".into(),
        ));
    }
    if applied_acquire {
        let reference = host_ref
            .or_else(|| acquire_ref(&effect.result))
            .filter(|r| !r.trim().is_empty())
            .ok_or_else(|| Mu3Error::GuardRefused {
                code: "HOST_REF_REQUIRED",
                message: "resolving an applied host.acquire requires its actual --host-ref".into(),
                details: json!({ "effect_id": effect_id }),
                next: vec![resolve_host_ref_hint(effect_id, reason)],
            })?;
        result["host_ref"] = json!(reference);
        if let Some(meta) = effect.result.get("meta") {
            result["meta"] = meta.clone();
        }
    }
    let repaired = settle_effect(&tx, &effect, status, &result)?;
    if let Some(ws) = effect.workstream_id {
        tx.execute(
            "INSERT INTO events (workstream_id, kind, actor, body, meta_json, created_at)
             VALUES (?1, 'mutation', 'agent', ?2, ?3, ?4)",
            params![
                ws,
                format!("effect {effect_id} manually resolved as {status}: {reason}"),
                serde_json::to_string(&json!({
                    "effect_id": effect_id,
                    "plugin": effect.plugin_name,
                    "method": effect.method,
                }))?,
                now_utc(),
            ],
        )?;
    }
    let effect = get_effect(&tx, effect_id)?;
    tx.commit()?;
    Ok(EffectSettlement { effect, repaired })
}

// ---------------------------------------------------------------------------
// Typed helpers for read-only methods
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStatusReport {
    pub state: String,
    #[serde(default)]
    pub age_ms: Option<i64>,
    #[serde(default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkCheckReport {
    pub ok: bool,
    #[serde(default)]
    pub latency_ms: Option<f64>,
    #[serde(default)]
    pub detail: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkFetchReport {
    pub fetched_sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatusReport {
    pub head_sha: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub detached: bool,
    /// Required: an omitted `dirty` must not silently read as "clean".
    pub dirty: bool,
    #[serde(default)]
    pub untracked_count: i64,
    #[serde(default)]
    pub observed_at: Option<String>,
}

fn typed<T: serde::de::DeserializeOwned>(plugin: &str, method: &str, v: Value) -> Result<T> {
    serde_json::from_value(v.clone()).map_err(|e| Mu3Error::Plugin {
        code: "PLUGIN_BAD_RESPONSE",
        message: format!("plugin '{plugin}' {method} returned an unexpected shape: {e}"),
        details: json!({ "plugin": plugin, "method": method, "result": v }),
        next: vec![],
    })
}

pub fn host_status(conn: &Connection, plugin: &str, host_ref: &str) -> Result<HostStatusReport> {
    let v = invoke_rpc(
        conn,
        plugin,
        "host.status",
        json!({ "host_ref": host_ref }),
        None,
    )?;
    typed(plugin, "host.status", v)
}

pub fn link_check(conn: &Connection, plugin: &str, host_ref: &str) -> Result<LinkCheckReport> {
    let v = invoke_rpc(
        conn,
        plugin,
        "link.check",
        json!({ "host_ref": host_ref }),
        None,
    )?;
    typed(plugin, "link.check", v)
}

#[allow(clippy::too_many_arguments)]
pub fn link_fetch(
    conn: &Connection,
    plugin: &str,
    host_ref: &str,
    remote_repo: &str,
    local_repo: &str,
    rev: &str,
    target_ref: &str,
    expected_sha: &str,
) -> Result<LinkFetchReport> {
    let v = invoke_rpc(
        conn,
        plugin,
        "link.fetch",
        json!({
            "host_ref": host_ref,
            "remote_repo": remote_repo,
            "local_repo": local_repo,
            "rev": rev,
            "target_ref": target_ref,
            "expected_sha": expected_sha,
        }),
        None,
    )?;
    typed(plugin, "link.fetch", v)
}

pub fn workspace_status(
    conn: &Connection,
    plugin: &str,
    host_ref: Option<&str>,
    path: &str,
) -> Result<WorkspaceStatusReport> {
    let mut p = json!({ "path": path });
    if let Some(h) = host_ref {
        p["host_ref"] = json!(h);
    }
    let v = invoke_rpc(conn, plugin, "workspace.status", p, None)?;
    typed(plugin, "workspace.status", v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_store_readonly_file_and_ancestors_allow_store_uid() {
        let bin = Path::new("/nix/store/abc123-mule-0.8.0/bin/mu3-plugin-mule");
        let euid = 1000;
        let nix_uid = 30001;

        // Read-only (0555) Nix store binary owned by a dedicated Nix UID is safe.
        assert!(check_file_policy(bin, nix_uid, 0o100555, euid).is_ok());

        // Writable (0755) Nix store binary owned by a non-root/non-euid is rejected.
        assert!(check_file_policy(bin, nix_uid, 0o100755, euid).is_err());

        // Non-Nix binary owned by a third-party UID is rejected even if read-only.
        let other = Path::new("/opt/other/mu3-plugin-mule");
        assert!(check_file_policy(other, nix_uid, 0o100555, euid).is_err());

        // Ancestors inside /nix/store/<drv>/... must be read-only when owned by nix_uid.
        assert!(check_ancestor_policy(
            bin,
            Path::new("/nix/store/abc123-mule-0.8.0/bin"),
            nix_uid,
            0o040555,
            euid
        )
        .is_ok());
        assert!(check_ancestor_policy(
            bin,
            Path::new("/nix/store/abc123-mule-0.8.0/bin"),
            nix_uid,
            0o040755,
            euid
        )
        .is_err());

        // /nix/store itself: 01775 sticky (root or nix_uid) is allowed; 0777 without sticky is rejected.
        assert!(check_ancestor_policy(bin, Path::new("/nix/store"), 0, 0o041775, euid).is_ok());
        assert!(
            check_ancestor_policy(bin, Path::new("/nix/store"), nix_uid, 0o041775, euid).is_ok()
        );
        assert!(
            check_ancestor_policy(bin, Path::new("/nix/store"), nix_uid, 0o040777, euid).is_err()
        );

        // /nix may be owned by root or a store/overflow uid (e.g. nobody 65534)
        // when not group/world-writable; group/world-writable /nix is still rejected.
        assert!(check_ancestor_policy(bin, Path::new("/nix"), 0, 0o040755, euid).is_ok());
        assert!(check_ancestor_policy(bin, Path::new("/nix"), 65534, 0o040755, euid).is_ok());
        assert!(check_ancestor_policy(bin, Path::new("/nix"), 65534, 0o040775, euid).is_err());

        // / still requires root or euid.
        assert!(check_ancestor_policy(bin, Path::new("/"), 0, 0o040755, euid).is_ok());
        assert!(check_ancestor_policy(bin, Path::new("/"), 65534, 0o040755, euid).is_err());
    }
}
