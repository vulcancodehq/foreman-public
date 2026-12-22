use serde::{Deserialize, Serialize};

pub const MAX_REPLAY_STEPS: usize = 128;
pub const MAX_REPLAY_TIMEOUT_SECS: u64 = 1800;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VisualState {
    pub scenario: String,
    pub id: String,
}

impl VisualState {
    pub fn is_valid(&self) -> bool {
        [&self.scenario, &self.id].into_iter().all(|value| {
            !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrCheckConclusion {
    Success,
    Failure,
    TimedOut,
}

impl PrCheckConclusion {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::TimedOut => "timed_out",
        }
    }

    pub const fn for_validation(exit_code: i32, timed_out: bool, clean_after: bool) -> Self {
        if timed_out {
            Self::TimedOut
        } else if exit_code == 0 && clean_after {
            Self::Success
        } else {
            Self::Failure
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PrCheckVerification {
    pub verified: bool,
    pub conclusion: Option<PrCheckConclusion>,
    pub clean_before: Option<bool>,
    pub clean_after: Option<bool>,
    pub cleanup_ok: bool,
    pub finished_at: Option<String>,
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SyncMirrorParams {
    pub repo: String,
    pub commit_sha: String,
    pub source_mirror_root: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SyncMirrorResponse {
    pub synced: bool,
    pub already_present: bool,
}
