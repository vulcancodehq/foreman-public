use std::str::FromStr;

use foreman_protocol::{
    AuthorityAction, AuthorityMutationResult, AuthorityMutationStatus, AuthorityRefusalReason,
    AuthorityRole, AuthorityRoleClearParams, AuthorityRoleSetParams, AuthorityRoleView,
};
use foreman_store::{AuthorityMutationOutcome, AuthorityRoleRecord, format_rfc3339_utc};

use super::{
    AuthorityQuery, GRANT_MAX_EXPIRY_SECS, check_dry_run_revision, founder_actor,
    normalize_org_login, parse_expiry_unix, repo_owner, revision_conflict,
};
use crate::admin::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "authority.role.set" => call!(op, params, handle_authority_role_set(core)),
        "authority.role.clear" => call!(op, params, handle_authority_role_clear(core)),
        _ => None,
    }
}

fn normalize_authority_scope(raw: &str) -> ForemandResult<String> {
    if raw.contains('/') {
        normalize_repo_slug(raw)
    } else {
        normalize_org_login(raw, "scope")
    }
}

pub(super) fn role_to_view(rec: &AuthorityRoleRecord) -> ForemandResult<AuthorityRoleView> {
    let role = AuthorityRole::from_str(&rec.role)
        .map_err(|e| ForemandError::InvalidParams(format!("invalid stored authority role: {e}")))?;
    Ok(AuthorityRoleView {
        scope: rec.repo.clone(),
        role,
        actor: rec.actor.clone(),
        expires_at: rec.expires_at.map(format_rfc3339_utc),
        retry_cap: rec.retry_cap,
        updated_at: rec.updated_at.clone(),
    })
}

pub(super) fn role_refusal(
    record: &AuthorityRoleRecord,
    query: &AuthorityQuery<'_>,
    now: i64,
) -> Result<AuthorityRole, AuthorityRefusalReason> {
    use AuthorityRefusalReason as Reason;

    let role = AuthorityRole::from_str(&record.role).map_err(|_| Reason::RoleNotGranted)?;
    if record.expires_at.is_none_or(|expires| now >= expires) {
        return Err(Reason::RoleExpired);
    }
    if !role.actions().contains(&query.action) {
        return Err(Reason::RoleNotGranted);
    }
    if query.action == AuthorityAction::OrganizationIssueIntake
        && !query.within_intake_org(Some(repo_owner(query.repo)))
    {
        return Err(Reason::OutsideIntakeOrg);
    }
    Ok(role)
}

pub async fn handle_authority_role_set(
    core: &DaemonCore,
    params: AuthorityRoleSetParams,
) -> ForemandResult<AuthorityMutationResult> {
    let scope = normalize_authority_scope(&params.scope)?;
    let now = core.clock.now_unix();
    let expires_at = match params.expires_at.as_deref() {
        Some(raw) => parse_expiry_unix(raw, now)?,
        None => now.saturating_add(GRANT_MAX_EXPIRY_SECS),
    };
    if let Some(cap) = params.retry_cap
        && (cap == 0
            || !params
                .role
                .actions()
                .contains(&AuthorityAction::RetryExtension))
    {
        return Err(ForemandError::InvalidParams(
            "retry_cap must be positive and is only valid on roles granting retry-extension"
                .to_owned(),
        ));
    }
    let record = AuthorityRoleRecord {
        repo: scope,
        role: params.role.as_str().to_owned(),
        actor: founder_actor(params.actor),
        expires_at: Some(expires_at),
        retry_cap: params.retry_cap,
        updated_at: format_rfc3339_utc(now),
    };
    if params.dry_run {
        let rev = check_dry_run_revision(core, params.expect_revision).await?;
        return Ok(AuthorityMutationResult {
            status: AuthorityMutationStatus::RoleSet,
            dry_run: true,
            revision: rev,
            grant: None,
            role: Some(role_to_view(&record)?),
        });
    }
    match core
        .store
        .set_authority_role_checked(record, params.expect_revision)
        .await?
    {
        AuthorityMutationOutcome::Applied { revision, record } => Ok(AuthorityMutationResult {
            status: AuthorityMutationStatus::RoleSet,
            dry_run: false,
            revision,
            grant: None,
            role: Some(role_to_view(&record)?),
        }),
        AuthorityMutationOutcome::RevisionConflict { expected, current } => {
            Err(revision_conflict(expected, current))
        }
        _ => unreachable!(),
    }
}

pub async fn handle_authority_role_clear(
    core: &DaemonCore,
    params: AuthorityRoleClearParams,
) -> ForemandResult<AuthorityMutationResult> {
    let scope = normalize_authority_scope(&params.scope)?;
    let now_str = format_rfc3339_utc(core.clock.now_unix());
    if params.dry_run {
        let rev = check_dry_run_revision(core, params.expect_revision).await?;
        let existing = core.store.list_authority_roles(Some(&scope)).await?;
        return Ok(AuthorityMutationResult {
            status: if existing.is_empty() {
                AuthorityMutationStatus::NoChange
            } else {
                AuthorityMutationStatus::RoleCleared
            },
            dry_run: true,
            revision: rev,
            grant: None,
            role: existing.first().map(role_to_view).transpose()?,
        });
    }
    match core
        .store
        .clear_authority_role_checked(&scope, params.expect_revision, now_str)
        .await?
    {
        AuthorityMutationOutcome::Applied { revision, record } => Ok(AuthorityMutationResult {
            status: AuthorityMutationStatus::RoleCleared,
            dry_run: false,
            revision,
            grant: None,
            role: Some(role_to_view(&record)?),
        }),
        AuthorityMutationOutcome::NoChange { revision, record } => Ok(AuthorityMutationResult {
            status: AuthorityMutationStatus::NoChange,
            dry_run: false,
            revision,
            grant: None,
            role: record.as_ref().map(role_to_view).transpose()?,
        }),
        AuthorityMutationOutcome::RevisionConflict { expected, current } => {
            Err(revision_conflict(expected, current))
        }
        _ => unreachable!(),
    }
}
