use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::*;

// ---------------------------------------------------------------------------
// Idempotency receipts (`request_receipts`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ReceiptBegin {
    /// First time this `request_id` is seen (or a prior attempt provably had no effect): proceed.
    New,
    /// The request already completed: return the stored response verbatim.
    Replay {
        exit_code: i32,
        response_json: Value,
    },
    /// Same `request_id` reused with a different verb or `params_hash` (exit 2).
    ParamsMismatch,
    /// A previous attempt crashed with a possibly-applied plugin effect: reconcile instead of retrying.
    PendingUnknown { effect_id: String },
}

/// Holds a request ID through its receipt lookup, mutation, and final write. The OS
/// drops the lock on process exit, so abandoned pending receipts can still be retried.
pub struct ReceiptClaim {
    path: PathBuf,
    _file: File,
}

impl Drop for ReceiptClaim {
    fn drop(&mut self) {
        // Unlink while still locked. An opener of the old inode must check its identity.
        let _ = fs::remove_file(&self.path);
    }
}

pub fn receipt_claim(
    conn: &Connection,
    request_id: &str,
    verb: &str,
    params_hash: &str,
) -> Result<Option<ReceiptClaim>> {
    if request_id.trim().is_empty() {
        return Err(Mu3Error::InvalidInput(
            "request id must not be empty".into(),
        ));
    }
    let Some(path) = conn.path().filter(|p| !p.is_empty()) else {
        // A private, in-memory database has no contenders.
        return Ok(None);
    };
    let mut dir = Path::new(path).canonicalize()?.into_os_string();
    dir.push(".request-locks");
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let path = Path::new(&dir).join(sha256_hex(request_id.as_bytes()));
    loop {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let mismatched: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM request_receipts
                     WHERE request_id = ?1 AND (verb != ?2 OR params_hash != ?3))",
                    params![request_id, verb, params_hash],
                    |r| r.get(0),
                )?;
                return Err(if mismatched {
                    refuse(
                        "REQUEST_ID_PARAMS_MISMATCH",
                        format!("request id '{request_id}' was already used with a different verb or parameters"),
                        json!({ "request_id": request_id, "verb": verb }),
                    )
                } else {
                    refuse(
                        "REQUEST_ID_IN_PROGRESS",
                        format!("request id '{request_id}' is already running"),
                        json!({ "request_id": request_id }),
                    )
                });
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let opened = file.metadata()?;
        match fs::metadata(&path) {
            Ok(named) if (opened.dev(), opened.ino()) == (named.dev(), named.ino()) => {
                return Ok(Some(ReceiptClaim { path, _file: file }));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Stable hash over a canonical (key-sorted) JSON rendering of `params`.
pub fn receipt_params_hash(params: &Value) -> String {
    sha256_hex(params.to_string().as_bytes())
}

/// Inspect or initialize a receipt while holding its claim.
pub fn receipt_begin(
    conn: &Connection,
    request_id: &str,
    verb: &str,
    params_hash: &str,
) -> Result<ReceiptBegin> {
    if request_id.trim().is_empty() {
        return Err(Mu3Error::InvalidInput(
            "request id must not be empty".into(),
        ));
    }
    let tx = begin(conn)?;
    type Row6 = (
        String,
        String,
        Option<String>,
        String,
        Option<i32>,
        Option<String>,
    );
    let row: Option<Row6> = tx
        .query_row(
            "SELECT verb, params_hash, effect_id, status, exit_code, response_json
             FROM request_receipts WHERE request_id = ?1",
            [request_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let now = now_utc();
    let outcome = match row {
        None => {
            tx.execute(
                "INSERT INTO request_receipts (request_id, verb, params_hash, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'pending', ?4, ?4)",
                params![request_id, verb, params_hash, now],
            )?;
            ReceiptBegin::New
        }
        Some((rverb, rhash, _, _, _, _)) if rverb != verb || rhash != params_hash => {
            ReceiptBegin::ParamsMismatch
        }
        Some((_, _, _, status, exit_code, response)) if status == "done" => ReceiptBegin::Replay {
            exit_code: exit_code.unwrap_or(1),
            response_json: response.map(|s| parse_json(&s)).unwrap_or(Value::Null),
        },
        Some((_, _, effect_id, _, _, _)) => {
            // The receipt claim rules out a live owner. An attached effect can be
            // reconciled. The plugin never starts before its effect is attached.
            let suspect: Option<String> = match effect_id {
                Some(eid) => {
                    let st: Option<String> = tx
                        .query_row(
                            "SELECT status FROM effects WHERE effect_id = ?1",
                            [&eid],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if st.as_deref() == Some("not_applied") {
                        None
                    } else {
                        Some(eid)
                    }
                }
                None => None,
            };
            match suspect {
                Some(effect_id) => ReceiptBegin::PendingUnknown { effect_id },
                None => {
                    tx.execute(
                        "UPDATE request_receipts SET effect_id = NULL, updated_at = ?2 WHERE request_id = ?1",
                        params![request_id, now],
                    )?;
                    ReceiptBegin::New
                }
            }
        }
    };
    tx.commit()?;
    Ok(outcome)
}

pub fn receipt_attach_effect(conn: &Connection, request_id: &str, effect_id: &str) -> Result<()> {
    let n = conn.execute(
        "UPDATE request_receipts SET effect_id = ?2, updated_at = ?3 WHERE request_id = ?1",
        params![request_id, effect_id, now_utc()],
    )?;
    if n == 0 {
        return Err(Mu3Error::NotFound(format!(
            "request receipt '{request_id}' not found"
        )));
    }
    Ok(())
}

pub fn receipt_finish(
    conn: &Connection,
    request_id: &str,
    exit_code: i32,
    response_json: &Value,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE request_receipts SET status = 'done', exit_code = ?2, response_json = ?3, updated_at = ?4
         WHERE request_id = ?1",
        params![request_id, exit_code, serde_json::to_string(response_json)?, now_utc()],
    )?;
    if n == 0 {
        return Err(Mu3Error::NotFound(format!(
            "request receipt '{request_id}' not found"
        )));
    }
    Ok(())
}
