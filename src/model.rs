use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

macro_rules! string_enum {
    ($name:ident { $($variant:ident => $str:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant,)+
        }

        impl $name {
            pub fn as_str(&self) -> &'static str {
                match self {
                    $($name::$variant => $str,)+
                }
            }

            pub fn parse(s: &str) -> Option<Self> {
                match s {
                    $($str => Some($name::$variant),)+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

string_enum!(WorkstreamStatus {
    Open => "open",
    Closed => "closed",
    Archived => "archived",
});

string_enum!(UnitKind {
    Goal => "goal",
    Work => "work",
    Finding => "finding",
    Merge => "merge",
});

string_enum!(Deliverable {
    Code => "code",
    None => "none",
});

impl UnitKind {
    pub fn default_deliverable(&self) -> Deliverable {
        match self {
            UnitKind::Work | UnitKind::Merge => Deliverable::Code,
            UnitKind::Goal | UnitKind::Finding => Deliverable::None,
        }
    }
}

string_enum!(UnitStatus {
    Open => "open",
    Active => "active",
    Parked => "parked",
    Done => "done",
    Rejected => "rejected",
    Wontfix => "wontfix",
});

impl UnitStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            UnitStatus::Done | UnitStatus::Rejected | UnitStatus::Wontfix
        )
    }
}

string_enum!(RunKind {
    Work => "work",
    Review => "review",
    Refute => "refute",
    Explore => "explore",
});

string_enum!(Placement {
    Local => "local",
    RemoteWorkspace => "remote_workspace",
    RemoteLoop => "remote_loop",
});

string_enum!(Harness {
    Pi => "pi",
    Claude => "claude",
    Codex => "codex",
    Muse => "muse",
    Grok => "grok",
});

string_enum!(RunStatus {
    Reserved => "reserved",
    Running => "running",
    Done => "done",
    Failed => "failed",
    Cancelled => "cancelled",
    Unknown => "unknown",
});

impl RunStatus {
    pub fn is_blocking(&self) -> bool {
        matches!(
            self,
            RunStatus::Reserved | RunStatus::Running | RunStatus::Unknown
        )
    }
}

string_enum!(Verdict {
    Pass => "pass",
    Fail => "fail",
    Confirmed => "confirmed",
    Refuted => "refuted",
    Unverified => "unverified",
});

string_enum!(Disposition {
    Kept => "kept",
    Dropped => "dropped",
    Deferred => "deferred",
});

string_enum!(LandingRung {
    Landed => "landed",
    Attested => "attested",
    Patch => "patch",
    Unverified => "unverified",
});

impl LandingRung {
    pub fn is_solid(&self) -> bool {
        matches!(self, LandingRung::Landed | LandingRung::Attested)
    }
}

string_enum!(EventKind {
    Brief => "brief",
    Note => "note",
    HumanNeeded => "human_needed",
    HumanResolved => "human_resolved",
    Mutation => "mutation",
    Log => "log",
});

string_enum!(HostState {
    Pending => "pending",
    Ready => "ready",
    Draining => "draining",
    Released => "released",
    Degraded => "degraded",
    Unknown => "unknown",
});

string_enum!(WorkspaceState {
    Pending => "pending",
    Active => "active",
    Removed => "removed",
});

string_enum!(EffectStatus {
    Pending => "pending",
    Applied => "applied",
    NotApplied => "not_applied",
    Unknown => "unknown",
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workstream {
    pub id: i64,
    pub name: String,
    pub repo: Option<String>,
    pub base_ref: String,
    pub target_ref: String,
    pub stop_rule: Option<String>,
    pub status: WorkstreamStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Unit {
    pub id: i64,
    pub workstream_id: i64,
    pub local_id: String,
    pub title: String,
    pub kind: UnitKind,
    pub deliverable: Deliverable,
    pub status: UnitStatus,
    pub current_run_id: Option<String>,
    pub target_placement: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceRecord {
    pub id: String,
    pub workstream_id: i64,
    pub host_id: Option<i64>,
    pub plugin_name: Option<String>,
    pub path: String,
    pub branch: Option<String>,
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
    pub state: WorkspaceState,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub workstream_id: i64,
    pub unit_id: Option<i64>,
    pub wave: Option<String>,
    pub workspace_id: Option<String>,
    pub kind: RunKind,
    pub placement: Placement,
    pub harness: Harness,
    pub host_id: Option<i64>,
    pub env_id: Option<String>,
    pub external_run_id: Option<String>,
    pub external_thread_id: Option<String>,
    pub session_ref: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub subject_sha: Option<String>,
    pub status: RunStatus,
    pub verdict: Option<Verdict>,
    pub disposition: Option<Disposition>,
    pub disposition_reason: Option<String>,
    pub evidence: Option<String>,
    pub summary: Option<String>,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
    pub settle_seq: Option<i64>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Landing {
    pub id: i64,
    pub workstream_id: i64,
    pub unit_id: i64,
    pub run_id: String,
    pub target_ref: String,
    pub base_sha: Option<String>,
    pub source_sha: Option<String>,
    pub landed_base_sha: Option<String>,
    pub landed_sha: Option<String>,
    pub rung: LandingRung,
    pub verified_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: i64,
    pub workstream_id: i64,
    pub unit_id: Option<i64>,
    pub run_id: Option<String>,
    pub ref_seq: Option<i64>,
    pub kind: EventKind,
    pub actor: String,
    pub body: String,
    pub meta: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRecord {
    pub name: String,
    pub argv: Vec<String>,
    pub resolved_path: String,
    pub digest_sha256: String,
    pub protocol_version: i64,
    pub seams: Value,
    pub registered_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRecord {
    pub id: i64,
    pub name: String,
    pub plugin_name: String,
    pub host_ref: String,
    pub repo: Option<String>,
    pub state: HostState,
    pub meta: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectRecord {
    pub effect_id: String,
    pub workstream_id: Option<i64>,
    pub plugin_name: String,
    pub method: String,
    pub subject_kind: Option<String>,
    pub subject_id: Option<String>,
    pub params: Value,
    pub params_hash: String,
    pub status: EffectStatus,
    pub result: Value,
    pub deadline_at: String,
    pub created_at: String,
    pub updated_at: String,
}

pub fn now_utc() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let out = hasher.finalize();
    let mut s = String::with_capacity(out.len() * 2);
    for b in out {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}
