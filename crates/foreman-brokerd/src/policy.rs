//! Frozen caller-authorization matrix and fixed GitHub App permission sets for `foreman-brokerd`.

use std::collections::BTreeMap;

use foreman_protocol::{PeerRole, RepoSlug};
use serde::{Deserialize, Serialize};

/// GitHub App installation permission access level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum PermissionLevel {
    Read,
    Write,
}

impl PermissionLevel {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Complete set of RPC operations served by `foreman-brokerd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::IntoStaticStr, strum::VariantArray)]
#[strum(prefix = "broker.", serialize_all = "snake_case")]
pub enum BrokerOp {
    Ping,
    Restart,
    ControlPlaneToken,
    LaneToken,
    ReviewerToken,
    ReviewerCredential,
    QaToken,
    QaEvidenceToken,
    QaEvidenceReadToken,
    WorkflowPushToken,
    WorkflowMergeToken,
    #[strum(serialize = "capability.mint")]
    CapabilityMint,
    #[strum(serialize = "capability.revoke")]
    CapabilityRevoke,
    #[strum(serialize = "capability.sync_secret")]
    CapabilitySyncSecret,
    #[strum(serialize = "capability.is_revoked")]
    CapabilityIsRevoked,
    #[strum(serialize = "capability.revocations")]
    CapabilityRevocations,
    #[strum(serialize = "rate_limit.snapshot")]
    RateLimitSnapshot,
}

impl BrokerOp {
    pub fn parse(op: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|v| v.as_str() == op)
    }

    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// All operations recognized by `foreman-brokerd`, useful for exhaustive matrix tests.
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

/// Returns `true` only for OS peer roles allowed to hold a socket connection to `foreman-brokerd`.
///
/// Unmapped UIDs (`None`), [`PeerRole::Diagnostic`], and [`PeerRole::Broker`] are hard-refused
/// immediately upon `accept()`.
pub const fn is_connection_allowed(role: Option<PeerRole>) -> bool {
    matches!(
        role,
        Some(
            PeerRole::Relay
                | PeerRole::Reviewer
                | PeerRole::Qa
                | PeerRole::LanePrimary
                | PeerRole::LaneRouted
                | PeerRole::Founder
        )
    )
}

/// Every `(PeerRole, BrokerOp)` pair not explicitly listed here returns `false` and MUST be
/// rejected with error code `"forbidden"`.
pub const fn is_op_allowed(role: PeerRole, op: BrokerOp) -> bool {
    match role {
        PeerRole::Relay => matches!(
            op,
            BrokerOp::Ping
                | BrokerOp::LaneToken
                | BrokerOp::WorkflowPushToken
                | BrokerOp::WorkflowMergeToken
                | BrokerOp::CapabilitySyncSecret
                | BrokerOp::CapabilityIsRevoked
                | BrokerOp::CapabilityRevocations
        ),
        PeerRole::Reviewer => matches!(
            op,
            BrokerOp::Ping
                | BrokerOp::ReviewerToken
                | BrokerOp::ReviewerCredential
                | BrokerOp::CapabilitySyncSecret
                | BrokerOp::CapabilityIsRevoked
                | BrokerOp::CapabilityRevocations
        ),
        PeerRole::Qa => matches!(
            op,
            BrokerOp::Ping
                | BrokerOp::QaToken
                | BrokerOp::QaEvidenceToken
                | BrokerOp::QaEvidenceReadToken
                | BrokerOp::CapabilitySyncSecret
                | BrokerOp::CapabilityIsRevoked
                | BrokerOp::CapabilityRevocations
        ),
        PeerRole::LanePrimary | PeerRole::LaneRouted => matches!(op, BrokerOp::Ping),
        PeerRole::Founder => matches!(
            op,
            BrokerOp::Ping
                | BrokerOp::Restart
                | BrokerOp::ControlPlaneToken
                | BrokerOp::CapabilityMint
                | BrokerOp::CapabilityRevoke
                | BrokerOp::RateLimitSnapshot
        ),
        PeerRole::Diagnostic | PeerRole::Broker => false,
    }
}

/// Re-arming auto-merge requires both contents and pull requests write access.
pub fn control_plane_permissions(
    organization_projects: Option<PermissionLevel>,
) -> BTreeMap<String, PermissionLevel> {
    let mut permissions = BTreeMap::from([
        ("checks".to_owned(), PermissionLevel::Write),
        ("contents".to_owned(), PermissionLevel::Write),
        ("issues".to_owned(), PermissionLevel::Write),
        ("metadata".to_owned(), PermissionLevel::Read),
        ("pull_requests".to_owned(), PermissionLevel::Write),
        ("statuses".to_owned(), PermissionLevel::Read),
    ]);
    if let Some(level) = organization_projects {
        permissions.insert("organization_projects".to_owned(), level);
    }
    permissions
}

/// Fixed GitHub App permissions allowed for lane installation tokens (`docs/isolation.md`).
///
/// Explicitly excludes `checks`, `administration`, `workflows`, `secrets`, `environments`,
/// and any org-level permissions.
pub fn default_lane_permissions() -> BTreeMap<String, PermissionLevel> {
    BTreeMap::from([
        ("contents".to_owned(), PermissionLevel::Write),
        ("issues".to_owned(), PermissionLevel::Write),
        ("pull_requests".to_owned(), PermissionLevel::Write),
        ("statuses".to_owned(), PermissionLevel::Write),
    ])
}

/// Validates that a configured lane permission map stays strictly within the allowed lane ceiling.
///
/// Refuses empty permission maps or any permission outside `{contents, issues, pull_requests,
/// statuses, actions, metadata:read}`. In particular, `checks`, `administration`, `workflows`,
/// `environments`, and `secrets` are always refused.
pub fn validate_lane_permissions(perms: &BTreeMap<String, PermissionLevel>) -> Result<(), String> {
    if perms.is_empty() {
        return Err("lane permissions must not be empty".to_owned());
    }
    for (name, level) in perms {
        let allowed = match name.as_str() {
            "contents" | "issues" | "pull_requests" | "statuses" | "actions" => true,
            "metadata" => matches!(level, PermissionLevel::Read),
            _ => false,
        };
        if !allowed {
            return Err(format!(
                "permission {name}:{} is forbidden for lane tokens",
                level.as_str()
            ));
        }
    }
    Ok(())
}

/// Fixed GitHub App permissions for `broker.reviewer_token`.
pub fn reviewer_permissions() -> BTreeMap<String, PermissionLevel> {
    BTreeMap::from([
        ("checks".to_owned(), PermissionLevel::Write),
        ("contents".to_owned(), PermissionLevel::Read),
        ("issues".to_owned(), PermissionLevel::Read),
        ("pull_requests".to_owned(), PermissionLevel::Write),
    ])
}

/// Fixed GitHub App permissions for `broker.qa_token`.
pub fn qa_permissions() -> BTreeMap<String, PermissionLevel> {
    BTreeMap::from([
        ("checks".to_owned(), PermissionLevel::Write),
        ("contents".to_owned(), PermissionLevel::Read),
        ("issues".to_owned(), PermissionLevel::Read),
        ("pull_requests".to_owned(), PermissionLevel::Write),
    ])
}

/// Fixed GitHub App permissions for `broker.qa_evidence_token`.
pub fn qa_evidence_write_permissions() -> BTreeMap<String, PermissionLevel> {
    BTreeMap::from([("contents".to_owned(), PermissionLevel::Write)])
}

/// Fixed GitHub App permissions for `broker.qa_evidence_read_token`.
pub fn qa_evidence_read_permissions() -> BTreeMap<String, PermissionLevel> {
    BTreeMap::from([("contents".to_owned(), PermissionLevel::Read)])
}

/// Fixed GitHub App permissions for `broker.workflow_push_token`.
pub fn workflow_push_permissions() -> BTreeMap<String, PermissionLevel> {
    BTreeMap::from([
        ("contents".to_owned(), PermissionLevel::Write),
        ("workflows".to_owned(), PermissionLevel::Write),
    ])
}

/// Fixed GitHub App permissions for `broker.workflow_merge_token`.
pub fn workflow_merge_permissions() -> BTreeMap<String, PermissionLevel> {
    let mut permissions = workflow_push_permissions();
    permissions.insert("pull_requests".to_owned(), PermissionLevel::Write);
    permissions
}

/// Validates an `owner/name` repository slug without path traversal or control characters.
pub fn validate_repo_slug(repo: &str) -> Result<String, String> {
    RepoSlug::parse(repo)
        .map(|s| s.canonical_key())
        .map_err(|e| e.to_string())
}
