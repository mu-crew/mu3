use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Mu3Error;

pub const ENVELOPE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NextHint {
    pub argv: Vec<String>,
    pub why: String,
}

impl NextHint {
    pub fn new<I, S>(argv: I, why: impl Into<String>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            why: why.into(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct OkEnvelope<T: Serialize> {
    pub v: u32,
    pub ok: bool,
    pub data: T,
    pub next: Vec<NextHint>,
}

#[derive(Debug, Serialize)]
pub struct ErrBody {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

#[derive(Debug, Serialize)]
pub struct ErrEnvelope {
    pub v: u32,
    pub ok: bool,
    pub error: ErrBody,
    pub next: Vec<NextHint>,
}

pub fn ok_json<T: Serialize>(data: T, next: Vec<NextHint>) -> Value {
    serde_json::to_value(OkEnvelope {
        v: ENVELOPE_VERSION,
        ok: true,
        data,
        next,
    })
    .expect("ok envelope serialization cannot fail")
}

pub fn err_json(err: &Mu3Error) -> Value {
    serde_json::to_value(ErrEnvelope {
        v: ENVELOPE_VERSION,
        ok: false,
        error: ErrBody {
            code: err.code(),
            message: err.to_string(),
            details: err.details(),
        },
        next: err.next_hints(),
    })
    .expect("error envelope serialization cannot fail")
}
