use foreman_protocol::{
    AuthorityAction, AuthorityGrantParams, AuthorityGrantView, AuthorityMutationResult,
    AuthorityMutationStatus, AuthorityRefusalReason, AuthorityRevokeParams, AuthorityUpdateParams,
    Recorded, RecordedAuthorityAction, StagingReason,
};
use foreman_store::{
    AuthorityGrantRecord, AuthorityGrantRevokeRequest, AuthorityGrantUpdateRequest,
    AuthorityMutationOutcome, format_rfc3339_utc,
};
use serde::{Deserialize, Serialize};

use super::{
    AuthorityQuery, check_dry_run_revision, founder_actor, normalize_measurement_name,
    normalize_org_login, parse_expiry_unix, revision_conflict, validate_expiry_bounds,
};
use crate::admin::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "authority.grant" => call!(op, params, handle_authority_grant(core)),
        "authority.update" => call!(op, params, handle_authority_update(core)),
        "authority.revoke" => call!(op, params, handle_authority_revoke(core)),
        _ => None,
    }
}

fn validate_grant_id(id: &str) -> ForemandResult<String> {
    if id.is_empty()
        || id.len() > 128
        || id.starts_with('-')
        || id.ends_with('-')
        || id.contains("--")
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(ForemandError::InvalidParams(
            "grant id must be a lowercase slug".to_owned(),
        ));
    }
    Ok(id.to_owned())
}

#[derive(Serialize, Deserialize)]
struct StoredGrantScope<A> {
    revision: i64,
    updated_at: String,
    #[serde(flatten)]
    spec: GrantScopeSpec<A>,
}

#[derive(Serialize, Deserialize)]
struct GrantScopeSpec<A> {
    actions: Vec<A>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subjects: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_allowance: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    intake_org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workload: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    staging_reasons: Vec<StagingReason>,
}

fn build_grant_scope(
    mut spec: GrantScopeSpec<AuthorityAction>,
    revision: i64,
    updated_at: String,
) -> ForemandResult<StoredGrantScope<AuthorityAction>> {
    use AuthorityAction as Action;

    if spec.actions.is_empty() {
        return Err(ForemandError::InvalidParams(
            "grant actions must be non-empty".to_owned(),
        ));
    }
    if let Some(action) = spec.actions.iter().find(|action| action.is_reserved()) {
        return Err(ForemandError::InvalidParams(format!(
            "reserved-action: {} cannot be delegated",
            action.as_str()
        )));
    }
    if (spec.actions.contains(&Action::RetryExtension)
        && spec.retry_allowance.is_none_or(|n| n == 0))
        || spec.retry_allowance == Some(0)
    {
        return Err(ForemandError::InvalidParams(
            "retry-extension requires a positive retry_allowance".to_owned(),
        ));
    }
    spec.intake_org = spec
        .intake_org
        .as_deref()
        .map(|org| normalize_org_login(org, "intake_org"))
        .transpose()?;
    if spec.actions.contains(&Action::OrganizationIssueIntake) != spec.intake_org.is_some() {
        return Err(ForemandError::InvalidParams(
            "organization-issue-intake requires intake_org and vice versa".to_owned(),
        ));
    }
    spec.environment = spec
        .environment
        .as_deref()
        .map(|value| normalize_measurement_name(value, "environment"))
        .transpose()?;
    spec.workload = spec
        .workload
        .as_deref()
        .map(|value| normalize_measurement_name(value, "workload"))
        .transpose()?;
    let has_pm = spec.actions.contains(&Action::ProductionMeasurement);
    if has_pm != spec.environment.is_some() || has_pm != spec.workload.is_some() {
        return Err(ForemandError::InvalidParams(
            "production-measurement requires both environment and workload".to_owned(),
        ));
    }
    if spec.actions.contains(&Action::StagedVerification) != !spec.staging_reasons.is_empty() {
        return Err(ForemandError::InvalidParams(
            "staged-verification requires staging_reasons and vice versa".to_owned(),
        ));
    }
    if spec.subjects.contains(&0) {
        return Err(ForemandError::InvalidParams(
            "subject issue numbers must be positive".to_owned(),
        ));
    }
    spec.actions.sort_unstable();
    spec.actions.dedup();
    spec.subjects.sort_unstable();
    spec.subjects.dedup();
    spec.staging_reasons.sort_unstable();
    spec.staging_reasons.dedup();
    Ok(StoredGrantScope {
        revision,
        updated_at,
        spec,
    })
}

pub(super) fn grant_to_view(rec: &AuthorityGrantRecord) -> ForemandResult<AuthorityGrantView> {
    let StoredGrantScope::<RecordedAuthorityAction> {
        revision,
        updated_at,
        spec,
    } = serde_json::from_str(&rec.scope)?;
    Ok(AuthorityGrantView {
        grant_id: rec.grant_id.clone(),
        repo: rec.repo.clone(),
        actions: spec.actions,
        granted_by: rec.granted_by.clone(),
        revision,
        expires_at: rec.expires_at.map(format_rfc3339_utc),
        revoked_at: rec.revoked_at.map(format_rfc3339_utc),
        created_at: format_rfc3339_utc(rec.created_at),
        updated_at,
        subjects: spec.subjects,
        retry_allowance: spec.retry_allowance,
        intake_org: spec.intake_org,
        environment: spec.environment,
        workload: spec.workload,
        staging_reasons: spec.staging_reasons,
    })
}

fn grant_result(
    status: AuthorityMutationStatus,
    dry_run: bool,
    revision: i64,
    record: Option<&AuthorityGrantRecord>,
) -> ForemandResult<AuthorityMutationResult> {
    Ok(AuthorityMutationResult {
        status,
        dry_run,
        revision,
        grant: record.map(grant_to_view).transpose()?,
        role: None,
    })
}

fn grant_already_exists(grant_id: &str) -> ForemandError {
    ForemandError::Conflict(format!("authority grant {grant_id:?} already exists"))
}

fn grant_not_found(grant_id: String) -> ForemandError {
    ForemandError::NotFound {
        entity: "authority_grant",
        key: grant_id,
    }
}

pub async fn handle_authority_grant(
    core: &DaemonCore,
    params: AuthorityGrantParams,
) -> ForemandResult<AuthorityMutationResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    let grant_id = validate_grant_id(&params.id)?;
    let now = core.clock.now_unix();
    let now_str = format_rfc3339_utc(now);
    let expires_unix = parse_expiry_unix(&params.expires, now)?;
    let scope = build_grant_scope(
        GrantScopeSpec {
            actions: params.allow,
            subjects: params.subjects,
            retry_allowance: params.retry_allowance,
            intake_org: params.intake_org,
            environment: params.environment,
            workload: params.workload,
            staging_reasons: params.staging_reasons,
        },
        1,
        now_str.clone(),
    )?;
    let record = AuthorityGrantRecord {
        grant_id: grant_id.clone(),
        repo,
        scope: serde_json::to_string(&scope)?,
        granted_by: founder_actor(params.actor),
        expires_at: Some(expires_unix),
        revoked_at: None,
        created_at: now,
    };
    if params.dry_run {
        let revision = check_dry_run_revision(core, params.expect_revision).await?;
        if core.store.get_authority_grant(&grant_id).await?.is_some() {
            return Err(grant_already_exists(&grant_id));
        }
        return grant_result(
            AuthorityMutationStatus::Granted,
            true,
            revision,
            Some(&record),
        );
    }
    match core
        .store
        .create_authority_grant_checked(record, params.expect_revision, now_str)
        .await?
    {
        AuthorityMutationOutcome::Applied { revision, record } => grant_result(
            AuthorityMutationStatus::Granted,
            false,
            revision,
            Some(&record),
        ),
        AuthorityMutationOutcome::AlreadyExists => Err(grant_already_exists(&grant_id)),
        AuthorityMutationOutcome::RevisionConflict { expected, current } => {
            Err(revision_conflict(expected, current))
        }
        _ => unreachable!(),
    }
}

fn updated_grant_scope(
    previous: &AuthorityGrantRecord,
    params: AuthorityUpdateParams,
    parsed_expires: Option<i64>,
    now: i64,
    updated_at: String,
) -> ForemandResult<(String, Option<i64>)> {
    use AuthorityAction as Action;

    let StoredGrantScope::<RecordedAuthorityAction> {
        revision,
        spec: previous_spec,
        ..
    } = serde_json::from_str(&previous.scope)?;
    let actions: Vec<Action> = params.allow.unwrap_or_else(|| {
        previous_spec
            .actions
            .into_iter()
            .filter_map(Recorded::active)
            .chain(params.add_allow)
            .collect()
    });
    let has_retry = actions.contains(&Action::RetryExtension);
    let has_org = actions.contains(&Action::OrganizationIssueIntake);
    let has_pm = actions.contains(&Action::ProductionMeasurement);
    let has_staged = actions.contains(&Action::StagedVerification);
    let subjects = if params.no_goal {
        Vec::new()
    } else {
        params.subjects.unwrap_or(previous_spec.subjects)
    };
    let retry_allowance = params
        .retry_allowance
        .or(has_retry.then_some(previous_spec.retry_allowance).flatten());
    let intake_org = params
        .intake_org
        .or(has_org.then_some(previous_spec.intake_org).flatten());
    let environment = params
        .environment
        .or(has_pm.then_some(previous_spec.environment).flatten());
    let workload = params
        .workload
        .or(has_pm.then_some(previous_spec.workload).flatten());
    let staging_reasons = params.staging_reasons.unwrap_or_else(|| {
        if has_staged {
            previous_spec.staging_reasons
        } else {
            Vec::new()
        }
    });
    let expires = match parsed_expires {
        Some(expires) => expires,
        None => {
            let existing = previous.expires_at.ok_or_else(|| {
                ForemandError::InvalidParams(
                    "existing grant lacks a valid expires_at; supply --expires".to_owned(),
                )
            })?;
            validate_expiry_bounds(existing, now)?
        }
    };
    let scope = build_grant_scope(
        GrantScopeSpec {
            actions,
            subjects,
            retry_allowance,
            intake_org,
            environment,
            workload,
            staging_reasons,
        },
        revision.saturating_add(1),
        updated_at,
    )?;
    Ok((serde_json::to_string(&scope)?, Some(expires)))
}

pub async fn handle_authority_update(
    core: &DaemonCore,
    params: AuthorityUpdateParams,
) -> ForemandResult<AuthorityMutationResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    let grant_id = validate_grant_id(&params.id)?;
    if params.allow.is_some() && !params.add_allow.is_empty() {
        return Err(ForemandError::InvalidParams(
            "allow and add_allow are mutually exclusive".to_owned(),
        ));
    }
    if params.no_goal && params.subjects.is_some() {
        return Err(ForemandError::InvalidParams(
            "no_goal and subjects are mutually exclusive".to_owned(),
        ));
    }
    let now = core.clock.now_unix();
    let updated_at = format_rfc3339_utc(now);
    let parsed_expires = params
        .expires
        .as_deref()
        .map(|value| parse_expiry_unix(value, now))
        .transpose()?;
    let dry_run = params.dry_run;
    let outcome = core
        .store
        .update_authority_grant_checked(
            AuthorityGrantUpdateRequest {
                grant_id: &grant_id,
                repo: &repo,
                expect_revision: params.expect_revision,
                updated_at: updated_at.clone(),
                dry_run,
            },
            move |previous| updated_grant_scope(previous, params, parsed_expires, now, updated_at),
        )
        .await??;
    match outcome {
        AuthorityMutationOutcome::Applied { revision, record } => grant_result(
            AuthorityMutationStatus::Updated,
            dry_run,
            revision,
            Some(&record),
        ),
        AuthorityMutationOutcome::NotFound => Err(grant_not_found(grant_id)),
        AuthorityMutationOutcome::Revoked => Err(ForemandError::Conflict(format!(
            "cannot update revoked authority grant {grant_id:?}"
        ))),
        AuthorityMutationOutcome::RevisionConflict { expected, current } => {
            Err(revision_conflict(expected, current))
        }
        _ => unreachable!(),
    }
}

pub async fn handle_authority_revoke(
    core: &DaemonCore,
    params: AuthorityRevokeParams,
) -> ForemandResult<AuthorityMutationResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    let grant_id = validate_grant_id(&params.id)?;
    let now = core.clock.now_unix();
    let now_str = format_rfc3339_utc(now);
    if params.dry_run {
        let revision = check_dry_run_revision(core, params.expect_revision).await?;
        let mut existing = core
            .store
            .get_authority_grant(&grant_id)
            .await?
            .filter(|grant| grant.repo == repo)
            .ok_or_else(|| grant_not_found(grant_id))?;
        let status = if existing.revoked_at.is_some() {
            AuthorityMutationStatus::NoChange
        } else {
            existing.revoked_at = Some(now);
            AuthorityMutationStatus::Revoked
        };
        return grant_result(status, true, revision, Some(&existing));
    }
    match core
        .store
        .revoke_authority_grant_checked(AuthorityGrantRevokeRequest {
            grant_id: &grant_id,
            repo: &repo,
            expect_revision: params.expect_revision,
            revoked_at: now,
            updated_at: now_str,
        })
        .await?
    {
        AuthorityMutationOutcome::Applied { revision, record } => grant_result(
            AuthorityMutationStatus::Revoked,
            false,
            revision,
            Some(&record),
        ),
        AuthorityMutationOutcome::NoChange { revision, record } => grant_result(
            AuthorityMutationStatus::NoChange,
            false,
            revision,
            record.as_ref(),
        ),
        AuthorityMutationOutcome::NotFound => Err(grant_not_found(grant_id)),
        AuthorityMutationOutcome::RevisionConflict { expected, current } => {
            Err(revision_conflict(expected, current))
        }
        _ => unreachable!(),
    }
}

pub(super) fn grant_refusal(
    record: &AuthorityGrantRecord,
    query: &AuthorityQuery<'_>,
    now: i64,
) -> Result<i64, AuthorityRefusalReason> {
    use AuthorityAction as Action;
    use AuthorityRefusalReason as Reason;

    if record.repo != query.repo {
        return Err(Reason::WrongRepo);
    }
    if record.revoked_at.is_some() {
        return Err(Reason::Revoked);
    }
    if record.expires_at.is_none_or(|exp| now >= exp) || now < record.created_at {
        return Err(Reason::Expired);
    }
    let scope: StoredGrantScope<RecordedAuthorityAction> =
        serde_json::from_str(&record.scope).map_err(|_| Reason::ActionNotGranted)?;
    let spec = &scope.spec;
    if !spec.actions.contains(&Recorded::Active(query.action)) {
        return Err(Reason::ActionNotGranted);
    }
    match query.action {
        Action::OrganizationIssueIntake if !query.within_intake_org(spec.intake_org.as_deref()) => {
            return Err(Reason::OutsideIntakeOrg);
        }
        Action::ProductionMeasurement if spec.environment.as_deref() != query.environment => {
            return Err(Reason::OutsideEnvironment);
        }
        Action::ProductionMeasurement if spec.workload.as_deref() != query.workload => {
            return Err(Reason::OutsideWorkload);
        }
        Action::StagedVerification
            if !query
                .staging_reason
                .is_some_and(|reason| spec.staging_reasons.contains(&reason)) =>
        {
            return Err(Reason::OutsideStagingReason);
        }
        _ => {}
    }
    if spec.subjects.is_empty() {
        return Ok(scope.revision);
    }
    let subject = query.subject.ok_or(Reason::SubjectRequired)?;
    if !spec.subjects.contains(&subject) {
        return Err(Reason::OutsideSubject);
    }
    Ok(scope.revision)
}
