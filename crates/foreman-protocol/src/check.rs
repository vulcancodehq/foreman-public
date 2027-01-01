//! Scheduled observation check RPC contracts (`check.*`) shared by `foreman-cli` and `foremand`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::wire_enum;

wire_enum!(
    /// State of one check, folded from the records on the observations issue.
    "snake_case",
    pub enum CheckState {
        Scheduled,
        Cancelled,
        Completed,
    }
);

wire_enum!(
    /// Verdict of a `foreman-check-result:v1` record.
    "snake_case",
    pub enum CheckVerdict {
        Passed,
        Failed,
        Expired,
        Inconclusive,
    }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSummary {
    pub check_id: String,
    pub state: CheckState,
    pub not_before: String,
    pub deadline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<CheckVerdict>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckDetail {
    #[serde(flatten)]
    pub summary: CheckSummary,
    pub schedule_digest: String,
    pub schedule_comment_id: u64,
    /// The signed `foreman-check:v1` schedule.
    pub schedule: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_comment_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_comment_id: Option<u64>,
    /// The accepted `foreman-check-result:v1` record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// A check comment that folding ignored. `check_id` is absent when the record is not trusted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckAnomaly {
    pub comment_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckListParams {
    pub repo: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckListResult {
    pub repo: String,
    pub issue: u64,
    pub checks: Vec<CheckSummary>,
    pub anomalies: Vec<CheckAnomaly>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckShowParams {
    pub repo: String,
    pub check_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckShowResult {
    pub repo: String,
    pub issue: u64,
    pub check: CheckDetail,
    /// Anomalies of this check and those that name no trusted check.
    pub anomalies: Vec<CheckAnomaly>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckPublishParams {
    pub repo: String,
    pub signed_marker: String,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckPublishResult {
    pub repo: String,
    pub issue: u64,
    pub check_id: String,
    pub delivery: CheckDelivery,
    pub dry_run: bool,
}

/// Destinations that `check.record_outcome` writes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum CheckDeliveryTarget {
    #[default]
    Both,
    AnchorOnly,
    /// Posts only the summary of a result already accepted as `anchor_comment_id`.
    TargetOnly {
        anchor_comment_id: u64,
    },
    /// Files a Bug for a failed check, or links the issue that already reports the failure.
    FileFailure,
    /// Looks for the Bug of an earlier `FileFailure` whose end is unknown. Never writes.
    ReconcileFailure,
}

/// Terms of a filed Bug that its `target_issue` does not supply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckFilingOptions {
    /// Area without its label family, such as `app`.
    pub area: String,
    /// Priority without its label family, such as `p2`.
    pub priority: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone: Option<String>,
    /// An open Bug with this prefix and the signed `failure_key` as its title is linked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_title_prefix: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRecordOutcomeParams {
    pub repo: String,
    pub signed_schedule_marker: String,
    pub result: Value,
    #[serde(default)]
    pub delivery: CheckDeliveryTarget,
    /// Required for [`CheckDeliveryTarget::FileFailure`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filing: Option<CheckFilingOptions>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckRecordOutcomeResult {
    pub repo: String,
    pub issue: u64,
    pub check_id: String,
    pub anchor: CheckDelivery,
    pub target: CheckDelivery,
    #[serde(default)]
    pub filing: CheckIssueDelivery,
    pub dry_run: bool,
}

/// What is known about the issue of a failed check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckIssueDelivery {
    /// This check's own issue, filed now or earlier.
    Filed {
        issue: u64,
    },
    /// An open Bug that already reports the failure.
    Linked {
        issue: u64,
    },
    /// Nothing was written.
    Failed {
        reason: String,
    },
    /// GitHub may have created an issue that was not found.
    Uncertain {
        reason: String,
    },
    Skipped {
        reason: String,
    },
}

impl Default for CheckIssueDelivery {
    fn default() -> Self {
        Self::Skipped {
            reason: "not_requested".to_owned(),
        }
    }
}

/// What happened to one comment. After `Uncertain`, read the issue before writing again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckDelivery {
    Delivered {
        comment_id: u64,
    },
    /// Nothing was written.
    Failed {
        reason: String,
        #[serde(
            default,
            rename = "http_status",
            skip_serializing_if = "Option::is_none"
        )]
        status: Option<u16>,
    },
    /// GitHub may have written the comment.
    Uncertain {
        reason: String,
    },
    Skipped {
        reason: String,
    },
}
