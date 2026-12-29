//! Control-plane JSON-RPC requests and responses.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::capability::LaneAccount;
use crate::events::{LaneResumeReason, NoticeKind};
use crate::rpc::RpcError;
use crate::rpc_common::ERR_INVALID_PARAMS;
use crate::types::LaneState;

/// Maximum permitted `grace_ms` for `stop` RPC requests (1 hour).
pub const MAX_STOP_GRACE_MS: u64 = 3_600_000;

const fn default_lane_account() -> LaneAccount {
    LaneAccount::Primary
}

fn default_route() -> String {
    "default".to_owned()
}

const fn default_resume_reason() -> LaneResumeReason {
    LaneResumeReason::Manual
}

/// Canonical selector identifying a lane by attempt UUID or `(repo, issue)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneSelector {
    AttemptId(String),
    RepoIssue { repo: String, issue: u64 },
}

impl LaneSelector {
    /// Splits this selector into wire `(attempt_id, repo, issue)` fields.
    pub fn into_wire_parts(self) -> (Option<String>, Option<String>, Option<u64>) {
        match self {
            Self::AttemptId(id) => (Some(id), None, None),
            Self::RepoIssue { repo, issue } => (None, Some(repo), Some(issue)),
        }
    }
}

/// Validates and resolves mutually exclusive `attempt_id` vs `(repo, issue)` wire selector fields.
pub fn resolve_lane_selector(
    attempt_id: Option<String>,
    repo: Option<String>,
    issue: Option<u64>,
) -> Result<LaneSelector, RpcError> {
    if attempt_id.is_some() && (repo.is_some() || issue.is_some()) {
        return Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "provide either `attempt_id` or (`repo`, `issue`), not both",
        ));
    }
    if let Some(id) = attempt_id {
        if id.trim().is_empty() {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                "attempt_id must not be empty",
            ));
        }
        return Ok(LaneSelector::AttemptId(id));
    }
    match (repo, issue) {
        (Some(repo), Some(issue)) if issue > 0 => Ok(LaneSelector::RepoIssue { repo, issue }),
        _ => Err(RpcError::new(
            ERR_INVALID_PARAMS,
            "provide `attempt_id` or (`repo`, positive `issue`)",
        )),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRepoParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_yaml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoScopeParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileParams {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ReconcileAction {
    WakeConflict {
        pr_number: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        issue: Option<u64>,
        conflicting_files: Vec<String>,
    },
    WakeCheckFailed {
        pr_number: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        issue: Option<u64>,
        failed_checks: Vec<String>,
    },
    WakeReviewChangesRequested {
        pr_number: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        issue: Option<u64>,
    },
    InspectStalledLane {
        attempt_id: String,
        issue: u64,
        state: LaneState,
    },
    VerifyMergedPr {
        pr_number: u64,
        attempt_id: String,
        issue: u64,
    },
    ReviewNotice {
        notice_id: String,
        kind: NoticeKind,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileActionEntry {
    #[serde(flatten)]
    pub action: ReconcileAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guide: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileResult {
    pub repo: String,
    pub actions: Vec<ReconcileActionEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SidecarHealthState {
    Reachable,
    Missing,
    Unreachable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarProbe {
    pub name: String,
    pub socket_path: PathBuf,
    #[serde(flatten)]
    pub state: SidecarHealthState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyParams {
    pub repo: String,
    pub kind: NoticeKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsSubscribeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Fixed window after the first delivery, including a replay batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_window_ms: Option<u64>,
    /// Idle deadline until the first matching event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait_secs: Option<u64>,
}

impl EventsSubscribeParams {
    pub const BATCH_MS: std::ops::RangeInclusive<u64> = 0..=30_000;
    pub const WAIT_SECS: std::ops::RangeInclusive<u64> = 1..=3_600;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchParams {
    pub repo: String,
    pub issues: Vec<u64>,
    #[serde(default = "default_lane_account")]
    pub account: LaneAccount,
    #[serde(default = "default_route")]
    pub route: String,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchEntry {
    pub issue: u64,
    pub attempt_id: Uuid,
    pub attempt_num: u32,
    pub account: LaneAccount,
    pub route: String,
    pub state: String,
    pub workspace_path: PathBuf,
    pub pid: Option<u32>,
    pub port_base: Option<u16>,
    pub capability_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchBatchResult {
    pub repo: String,
    pub dry_run: bool,
    pub launched: Vec<LaunchEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchQueueParams {
    pub repo: String,
    pub issue: u64,
    pub blocker: u64,
    pub reviewed_running: BTreeSet<u64>,
    pub reviewed_open_prs: BTreeSet<u64>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchQueueResult {
    pub queued: bool,
    pub replaced: bool,
    pub dry_run: bool,
    pub issue: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchQueueCancelParams {
    pub repo: String,
    pub issue: u64,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchQueueCancelResult {
    pub cancelled: bool,
    pub dry_run: bool,
    pub issue: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParkArmedParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub pr_number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default = "default_resume_reason")]
    pub reason: LaneResumeReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
    /// Single-line context for the resumed lane's prompt, at most 512 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireStopAction {
    Term,
    Kill,
    TermThenKill,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StopParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<WireStopAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grace_ms: Option<u64>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyParams {
    pub repo: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resume_note_is_optional_on_the_wire() {
        for note in [None, Some("cut the query count")] {
            let mut request = json!({ "attempt_id": "a1" });
            if let Some(note) = note {
                request["resume_note"] = json!(note);
            }
            let params: ResumeParams = serde_json::from_value(request).unwrap();
            assert_eq!(params.resume_note.as_deref(), note);
            assert_eq!(
                json!(params).get("resume_note"),
                note.map(|n| json!(n)).as_ref()
            );
        }
    }
}
