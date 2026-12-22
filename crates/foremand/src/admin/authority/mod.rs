mod grants;
mod roles;

use chrono::{DateTime, NaiveDate, NaiveTime};
use foreman_protocol::{
    AuthorityAction, AuthorityCheckParams, AuthorityCheckResult, AuthorityDecisionKind,
    AuthorityReadinessCoverage, AuthorityReadinessParams, AuthorityReadinessProfile,
    AuthorityReadinessResult, AuthorityRefusalEntry, AuthorityRefusalReason, AuthorityRole,
    AuthorityShowParams, AuthorityShowResult, StagingReason,
};
use foreman_store::{AuthorityGrantRecord, AuthorityRoleRecord, format_rfc3339_utc};
use sha2::{Digest, Sha256};

use self::grants::{grant_refusal, grant_to_view};
use self::roles::{role_refusal, role_to_view};
use super::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;
use crate::tracker_body::format_authority_receipt;

pub use grants::{handle_authority_grant, handle_authority_revoke, handle_authority_update};
pub use roles::{handle_authority_role_clear, handle_authority_role_set};

const GRANT_MAX_EXPIRY_SECS: i64 = 365 * 86_400;

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "authority.show" => call!(opt op, params, handle_authority_show(core)),
        "authority.readiness" => call!(op, params, handle_authority_readiness(core)),
        "authority.check" => call!(op, params, handle_authority_check(core)),
        role_op if role_op.starts_with("authority.role.") => {
            roles::dispatch(core, op, params).await
        }
        _ => grants::dispatch(core, op, params).await,
    }
}

fn founder_actor(actor: Option<String>) -> String {
    actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("founder")
        .to_owned()
}

fn normalize_org_login(raw: &str, field: &str) -> ForemandResult<String> {
    let t = raw.trim();
    if t.is_empty()
        || t.len() > 39
        || t.starts_with('-')
        || t.ends_with('-')
        || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(ForemandError::InvalidParams(format!(
            "{field} must be a valid organization login"
        )));
    }
    Ok(t.to_ascii_lowercase())
}

fn normalize_measurement_name(raw: &str, field: &str) -> ForemandResult<String> {
    let bytes = raw.as_bytes();
    let is_sep = |b: u8| matches!(b, b'.' | b'_' | b'-');
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || is_sep(b))
        || bytes.windows(2).any(|w| is_sep(w[0]) && is_sep(w[1]))
    {
        return Err(ForemandError::InvalidParams(format!(
            "{field} must be 1..=64 ASCII alnum chars with single . _ - separators"
        )));
    }
    Ok(raw.to_ascii_lowercase())
}

fn validate_expiry_bounds(ts: i64, now_unix: i64) -> ForemandResult<i64> {
    if ts <= now_unix {
        return Err(ForemandError::InvalidParams(
            "expires must be strictly in the future".to_owned(),
        ));
    }
    if ts > now_unix.saturating_add(GRANT_MAX_EXPIRY_SECS) {
        return Err(ForemandError::InvalidParams(
            "expires must be within 365 days".to_owned(),
        ));
    }
    Ok(ts)
}

fn parse_expiry_unix(raw: &str, now_unix: i64) -> ForemandResult<i64> {
    let trimmed = raw.trim();
    let bad = || {
        ForemandError::InvalidParams(
            "expires must be YYYY-MM-DD or RFC 3339 datetime with timezone".to_owned(),
        )
    };
    let ts = if trimmed.len() == 10 {
        let d = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|_| bad())?;
        d.and_time(NaiveTime::MIN).and_utc().timestamp()
    } else {
        DateTime::parse_from_rfc3339(trimmed)
            .map_err(|_| bad())?
            .timestamp()
    };
    validate_expiry_bounds(ts, now_unix)
}

fn revision_conflict(expected: i64, current: i64) -> ForemandError {
    ForemandError::Conflict(format!(
        "authority revision conflict: expected {expected}, current {current}"
    ))
}

async fn check_dry_run_revision(
    core: &DaemonCore,
    expect_revision: Option<i64>,
) -> ForemandResult<i64> {
    let current = core.store.authority_revision().await?;
    if let Some(expected) = expect_revision
        && expected != current
    {
        return Err(revision_conflict(expected, current));
    }
    Ok(current)
}

pub(super) fn format_covered_reason(check: &AuthorityCheckResult) -> String {
    let holder = match (check.role, check.grant_id.as_deref()) {
        (Some(r), Some(g)) => format!("role {} ({g})", r.as_str()),
        (_, Some(g)) => format!("grant {g}"),
        _ => "authority".to_owned(),
    };
    format!("covered by {holder} revision {}", check.policy_revision)
}

pub async fn handle_authority_show(
    core: &DaemonCore,
    params: AuthorityShowParams,
) -> ForemandResult<AuthorityShowResult> {
    let repo = params
        .repo
        .as_deref()
        .map(normalize_repo_slug)
        .transpose()?;
    let now = core.clock.now_unix();
    let revision = core.store.authority_revision().await?;
    let mut roles = Vec::new();
    for rec in core.store.list_authority_roles(None).await? {
        if let Some(ref filter) = repo
            && rec.repo != *filter
            && rec.repo != repo_owner(filter)
        {
            continue;
        }
        if !params.include_inactive && rec.expires_at.is_none_or(|exp| now >= exp) {
            continue;
        }
        roles.push(role_to_view(&rec)?);
    }
    let grants = core
        .store
        .list_authority_grants(repo.as_deref(), params.include_inactive, now)
        .await?
        .iter()
        .map(grant_to_view)
        .collect::<ForemandResult<Vec<_>>>()?;
    Ok(AuthorityShowResult {
        revision,
        repo,
        roles,
        grants,
    })
}

fn repo_owner(repo: &str) -> &str {
    repo.split('/').next().unwrap_or("")
}

struct AuthorityQuery<'a> {
    repo: &'a str,
    action: AuthorityAction,
    subject: Option<u64>,
    destination: Option<&'a str>,
    environment: Option<&'a str>,
    workload: Option<&'a str>,
    staging_reason: Option<StagingReason>,
}

impl AuthorityQuery<'_> {
    fn within_intake_org(&self, org: Option<&str>) -> bool {
        self.destination
            .is_some_and(|dest| dest != self.repo && Some(repo_owner(dest)) == org)
    }

    fn precheck(&self) -> Option<AuthorityRefusalReason> {
        use AuthorityRefusalReason as Reason;

        match self.action {
            action if action.is_reserved() => Some(Reason::ReservedAction),
            AuthorityAction::ProductionMeasurement if self.environment.is_none() => {
                Some(Reason::EnvironmentRequired)
            }
            AuthorityAction::ProductionMeasurement if self.workload.is_none() => {
                Some(Reason::WorkloadRequired)
            }
            AuthorityAction::StagedVerification if self.staging_reason.is_none() => {
                Some(Reason::StagingReasonRequired)
            }
            AuthorityAction::OrganizationIssueIntake if self.subject.is_none() => {
                Some(Reason::SubjectRequired)
            }
            AuthorityAction::OrganizationIssueIntake if self.destination.is_none() => {
                Some(Reason::DestinationRequired)
            }
            _ => None,
        }
    }

    fn decision_id(&self, evidence: Option<&AuthorityEvidence>, policy_revision: i64) -> String {
        let subject = self.subject.map(|subject| subject.to_string());
        let revision = evidence.map_or(policy_revision, |e| e.revision).to_string();
        let mut digest = Sha256::new();
        for field in [
            Some(self.repo),
            Some(self.action.as_str()),
            subject.as_deref(),
            self.destination,
            self.environment,
            self.workload,
            self.staging_reason.map(StagingReason::as_str),
            evidence.map(|e| e.grant_id.as_str()),
            evidence.and_then(|e| e.role.map(AuthorityRole::as_str)),
            Some(revision.as_str()),
        ] {
            match field {
                Some(value) => {
                    digest.update([1]);
                    digest.update((value.len() as u64).to_be_bytes());
                    digest.update(value.as_bytes());
                }
                None => digest.update([0]),
            }
        }
        format!("{:x}", digest.finalize())
    }
}

struct AuthorityPolicy {
    revision: i64,
    now: i64,
    roles: Vec<AuthorityRoleRecord>,
    grants: Vec<AuthorityGrantRecord>,
}

impl AuthorityPolicy {
    async fn load(core: &DaemonCore, repo: &str) -> ForemandResult<Self> {
        let now = core.clock.now_unix();
        Ok(Self {
            revision: core.store.authority_revision().await?,
            now,
            roles: core.store.list_authority_roles(None).await?,
            grants: core
                .store
                .list_authority_grants(Some(repo), true, now)
                .await?,
        })
    }
}

struct AuthorityEvidence {
    grant_id: String,
    role: Option<AuthorityRole>,
    revision: i64,
    expires_at: Option<i64>,
}

fn find_evidence(
    query: &AuthorityQuery<'_>,
    policy: &AuthorityPolicy,
    reasons: &mut Vec<AuthorityRefusalEntry>,
) -> Option<AuthorityEvidence> {
    if let Some(reason) = query.precheck() {
        reasons.push(AuthorityRefusalEntry {
            grant: None,
            reason,
        });
        return None;
    }
    let role = policy
        .roles
        .iter()
        .find(|r| r.repo == query.repo)
        .or_else(|| {
            let owner = repo_owner(query.repo);
            policy.roles.iter().find(|r| r.repo == owner)
        });
    if let Some(record) = role {
        let grant_id = format!("role:{}", record.repo);
        match role_refusal(record, query, policy.now) {
            Ok(role) => {
                return Some(AuthorityEvidence {
                    grant_id,
                    role: Some(role),
                    revision: policy.revision,
                    expires_at: record.expires_at,
                });
            }
            Err(reason) => reasons.push(AuthorityRefusalEntry {
                grant: Some(grant_id),
                reason,
            }),
        }
    }
    for grant in &policy.grants {
        match grant_refusal(grant, query, policy.now) {
            Ok(revision) => {
                return Some(AuthorityEvidence {
                    grant_id: grant.grant_id.clone(),
                    role: None,
                    revision,
                    expires_at: grant.expires_at,
                });
            }
            Err(reason) => reasons.push(AuthorityRefusalEntry {
                grant: Some(grant.grant_id.clone()),
                reason,
            }),
        }
    }
    if reasons.is_empty() {
        reasons.push(AuthorityRefusalEntry {
            grant: None,
            reason: AuthorityRefusalReason::NoGrant,
        });
    }
    None
}

fn evaluate_authority(
    query: &AuthorityQuery<'_>,
    policy: &AuthorityPolicy,
) -> AuthorityCheckResult {
    let mut reasons = Vec::new();
    let evidence = find_evidence(query, policy, &mut reasons);
    let decision_id = query.decision_id(evidence.as_ref(), policy.revision);
    let mut result = AuthorityCheckResult {
        repo: query.repo.to_owned(),
        action: query.action,
        subject: query.subject,
        destination: query.destination.map(ToOwned::to_owned),
        decision: AuthorityDecisionKind::Refuse,
        grant_id: None,
        role: None,
        expires_at: None,
        receipt: None,
        reasons,
        policy_revision: policy.revision,
        decision_id,
    };
    if let Some(evidence) = evidence {
        result.decision = AuthorityDecisionKind::Allow;
        result.grant_id = Some(evidence.grant_id);
        result.role = evidence.role;
        result.expires_at = evidence.expires_at.map(format_rfc3339_utc);
        result.reasons.clear();
        result.receipt = Some(format_authority_receipt(&result));
    }
    result
}

pub async fn handle_authority_check(
    core: &DaemonCore,
    params: AuthorityCheckParams,
) -> ForemandResult<AuthorityCheckResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    if params.subject == Some(0) {
        return Err(ForemandError::InvalidParams(
            "subject must be positive".to_owned(),
        ));
    }
    if params.destination.is_some() && params.action != AuthorityAction::OrganizationIssueIntake {
        return Err(ForemandError::InvalidParams(
            "destination is accepted only for organization-issue-intake".to_owned(),
        ));
    }
    if (params.environment.is_some() || params.workload.is_some())
        && params.action != AuthorityAction::ProductionMeasurement
    {
        return Err(ForemandError::InvalidParams(
            "environment and workload are accepted only for production-measurement".to_owned(),
        ));
    }
    if params.staging_reason.is_some() && params.action != AuthorityAction::StagedVerification {
        return Err(ForemandError::InvalidParams(
            "staging_reason is accepted only for staged-verification".to_owned(),
        ));
    }
    let destination = params
        .destination
        .as_deref()
        .map(normalize_repo_slug)
        .transpose()?;
    let environment = params
        .environment
        .as_deref()
        .map(|value| normalize_measurement_name(value, "environment"))
        .transpose()?;
    let workload = params
        .workload
        .as_deref()
        .map(|value| normalize_measurement_name(value, "workload"))
        .transpose()?;
    let query = AuthorityQuery {
        repo: &repo,
        action: params.action,
        subject: params.subject,
        destination: destination.as_deref(),
        environment: environment.as_deref(),
        workload: workload.as_deref(),
        staging_reason: params.staging_reason,
    };
    let policy = AuthorityPolicy::load(core, &repo).await?;
    Ok(evaluate_authority(&query, &policy))
}

pub async fn handle_authority_readiness(
    core: &DaemonCore,
    params: AuthorityReadinessParams,
) -> ForemandResult<AuthorityReadinessResult> {
    let AuthorityReadinessProfile::Routine = params.profile;
    let repo = normalize_repo_slug(&params.repo)?;
    if params.subjects.contains(&0) {
        return Err(ForemandError::InvalidParams(
            "subject issue numbers must be positive".to_owned(),
        ));
    }
    let policy = AuthorityPolicy::load(core, &repo).await?;
    let subjects: Vec<Option<u64>> = if params.subjects.is_empty() {
        vec![None]
    } else {
        params.subjects.into_iter().map(Some).collect()
    };
    let mut coverage = Vec::new();
    for action in [
        AuthorityAction::ImplementationChoice,
        AuthorityAction::ScopeAmendment,
        AuthorityAction::RecoveryFollowup,
        AuthorityAction::DesignApproval,
    ] {
        for &subject in &subjects {
            let query = AuthorityQuery {
                repo: &repo,
                action,
                subject,
                destination: None,
                environment: None,
                workload: None,
                staging_reason: None,
            };
            let check = evaluate_authority(&query, &policy);
            coverage.push(AuthorityReadinessCoverage {
                action,
                subject,
                decision: check.decision,
                grant_id: check.grant_id,
                role: check.role,
                expires_at: check.expires_at,
                reasons: check.reasons,
            });
        }
    }
    let ready = coverage.iter().all(|c| {
        c.action == AuthorityAction::DesignApproval || c.decision == AuthorityDecisionKind::Allow
    });
    Ok(AuthorityReadinessResult {
        repo,
        profile: params.profile,
        actions: AuthorityAction::ROUTINE_ACTIONS.to_vec(),
        checked_at: format_rfc3339_utc(policy.now),
        policy_revision: policy.revision,
        ready,
        coverage,
    })
}
