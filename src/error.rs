use serde_json::{json, Value};
use thiserror::Error;

use crate::envelope::NextHint;

#[derive(Debug, Error)]
pub enum Mu3Error {
    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    InvalidInput(String),

    #[error("{message}")]
    Usage { message: String },

    #[error("{message}")]
    GuardRefused {
        code: &'static str,
        message: String,
        details: Value,
        next: Vec<NextHint>,
    },

    #[error("{message}")]
    HumanNeeded {
        code: &'static str,
        message: String,
        details: Value,
        next: Vec<NextHint>,
    },

    #[error("effect outcome unknown for {effect_id}: {message}")]
    EffectOutcomeUnknown {
        effect_id: String,
        plugin: String,
        method: String,
        message: String,
    },

    #[error("plugin error ({code}): {message}")]
    Plugin {
        code: &'static str,
        message: String,
        details: Value,
        next: Vec<NextHint>,
    },

    #[error(
        "could not write the result to stdout ({source}); the command had already finished with \
         exit code {exit_code}, so check the state before retrying"
    )]
    OutputFailed {
        /// What the command would have exited with. `0` means its changes were committed.
        exit_code: i32,
        source: std::io::Error,
    },

    #[error("git error: {0}")]
    Git(String),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl Mu3Error {
    pub fn exit_code(&self) -> i32 {
        match self {
            Mu3Error::GuardRefused { .. } => 2,
            Mu3Error::HumanNeeded { .. } => 3,
            Mu3Error::Usage { .. } => 5,
            _ => 1,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Mu3Error::NotFound(_) => "NOT_FOUND",
            Mu3Error::InvalidInput(_) => "INVALID_INPUT",
            Mu3Error::Usage { .. } => "CLI_USAGE",
            Mu3Error::GuardRefused { code, .. } => code,
            Mu3Error::HumanNeeded { code, .. } => code,
            Mu3Error::EffectOutcomeUnknown { .. } => "EFFECT_OUTCOME_UNKNOWN",
            Mu3Error::Plugin { code, .. } => code,
            Mu3Error::OutputFailed { .. } => "OUTPUT_FAILED",
            Mu3Error::Git(_) => "GIT_ERROR",
            Mu3Error::Db(_) => "DB_ERROR",
            Mu3Error::Io(_) => "IO_ERROR",
            Mu3Error::Json(_) => "JSON_ERROR",
        }
    }

    pub fn details(&self) -> Value {
        match self {
            Mu3Error::GuardRefused { details, .. }
            | Mu3Error::HumanNeeded { details, .. }
            | Mu3Error::Plugin { details, .. } => details.clone(),
            Mu3Error::EffectOutcomeUnknown {
                effect_id,
                plugin,
                method,
                ..
            } => json!({
                "effect_id": effect_id,
                "plugin": plugin,
                "method": method,
            }),
            Mu3Error::OutputFailed { exit_code, .. } => json!({ "command_exit_code": exit_code }),
            _ => Value::Null,
        }
    }

    pub fn next_hints(&self) -> Vec<NextHint> {
        match self {
            Mu3Error::GuardRefused { next, .. }
            | Mu3Error::HumanNeeded { next, .. }
            | Mu3Error::Plugin { next, .. } => next.clone(),
            Mu3Error::EffectOutcomeUnknown { effect_id, .. } => vec![NextHint::new(
                vec!["mu3", "plugin", "reconcile", effect_id.as_str()],
                "Ask the plugin to settle the unknown effect before retrying",
            )],
            _ => vec![],
        }
    }
}

pub type Result<T> = std::result::Result<T, Mu3Error>;
