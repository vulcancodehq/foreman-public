use super::ticket_state::TicketAuthority;
use crate::admin::handle_authority_check;
use crate::core::DaemonCore;
use crate::error::ForemandResult;
use foreman_contract::body::PerformanceObligation;
use foreman_protocol::{
    AuthorityAction, AuthorityCheckParams, AuthorityDecisionKind, MeasureGrantRevisionRef,
    StagingReason,
};
use foreman_store::parse_rfc3339_to_unix;

pub(super) struct ProductionMeasurement<'a> {
    pub(super) issue: u64,
    pub(super) environment: &'a str,
    pub(super) workload: &'a str,
}

pub(super) async fn check_production_authority(
    core: &DaemonCore,
    repo: &str,
    scope: Option<ProductionMeasurement<'_>>,
) -> ForemandResult<Result<(Option<TicketAuthority>, i64), Vec<String>>> {
    let Some(ProductionMeasurement {
        issue,
        environment,
        workload,
    }) = scope
    else {
        return Ok(Ok((None, i64::MAX)));
    };
    let check = handle_authority_check(
        core,
        AuthorityCheckParams {
            repo: repo.to_owned(),
            action: AuthorityAction::ProductionMeasurement,
            subject: Some(issue),
            destination: None,
            environment: Some(environment.to_owned()),
            workload: Some(workload.to_owned()),
            staging_reason: None,
        },
    )
    .await?;
    if check.decision != AuthorityDecisionKind::Allow || check.grant_id.is_none() {
        let reasons: Vec<String> = if check.reasons.is_empty() {
            vec!["authority-refused".to_owned()]
        } else {
            check
                .reasons
                .iter()
                .map(|r| r.reason.as_str().to_owned())
                .collect()
        };
        return Ok(Err(reasons));
    }
    let grant_exp = check
        .expires_at
        .as_deref()
        .and_then(parse_rfc3339_to_unix)
        .unwrap_or(i64::MAX);
    Ok(Ok((
        Some(TicketAuthority {
            grant_id: check.grant_id.unwrap_or_default(),
            revision: u64::try_from(check.policy_revision.max(1)).unwrap_or(1),
            receipt: check.receipt,
        }),
        grant_exp,
    )))
}

pub(super) async fn staged_grant(
    core: &DaemonCore,
    repo: &str,
    issue: u64,
    obligation: &PerformanceObligation,
) -> ForemandResult<Option<MeasureGrantRevisionRef>> {
    let Some(reason) = obligation
        .staged
        .as_ref()
        .filter(|_| obligation.pre_arm == "staged")
        .and_then(|stage| stage.reason.as_deref())
        .and_then(|reason| reason.parse::<StagingReason>().ok())
    else {
        return Ok(None);
    };
    let auth = handle_authority_check(
        core,
        AuthorityCheckParams {
            repo: repo.to_owned(),
            action: AuthorityAction::StagedVerification,
            subject: Some(issue),
            destination: None,
            environment: None,
            workload: None,
            staging_reason: Some(reason),
        },
    )
    .await?;
    Ok(auth
        .grant_id
        .filter(|_| auth.decision == AuthorityDecisionKind::Allow)
        .map(|id| MeasureGrantRevisionRef {
            id,
            revision: u64::try_from(auth.policy_revision.max(1)).unwrap_or(1),
        }))
}
