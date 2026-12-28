use super::decision::{ResolvePerfContext, resolve_pr_performance};
use super::github::{is_commit_sha, pr_target_matches};
use super::private_store;
use super::publish::publish_performance_check_run;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_ops::{load_pull_for_write_detailed, load_repo, norm_repo, require_pos};
use foreman_contract::config::parse_config;
use foreman_protocol::{MeasureRefreshAction, MeasureRefreshParams, MeasureRefreshResult};
use std::sync::Arc;

/// Previews or republishes a SHA-anchored performance decision for an open PR (`measure.refresh`).
pub async fn handle_measure_refresh(
    core: &Arc<DaemonCore>,
    p: MeasureRefreshParams,
) -> ForemandResult<MeasureRefreshResult> {
    let repo = norm_repo(&p.repo)?;
    require_pos(p.pr, "pr")?;
    let effective_dry_run = p.dry_run || !p.publish;
    private_store::purge_live(core, effective_dry_run)?;

    let refuse = |reason: &str| MeasureRefreshResult {
        repo: repo.clone(),
        action: MeasureRefreshAction::Refused,
        dry_run: effective_dry_run,
        pr: p.pr,
        decision: None,
        publication: None,
        reasons: vec![reason.to_owned()],
    };

    let repo_rec = load_repo(core, &repo).await?;
    let config_yaml = repo_rec.config_yaml.as_deref().unwrap_or("");
    let config = match repo_rec.config_yaml.as_deref() {
        Some(y) => Some(parse_config(y).map_err(|e| ForemandError::InvalidConfig {
            reason: format!("invalid .github/foreman.yml: {e}"),
        })?),
        None => None,
    };

    let Some((pull, live_opt)) =
        load_pull_for_write_detailed(core, &repo, p.pr, effective_dry_run).await?
    else {
        return Ok(refuse("head-moved"));
    };
    if let Some(ref live) = live_opt {
        if !pr_target_matches(live, &repo, &repo_rec.default_branch) {
            return Ok(refuse("pr-target-mismatch"));
        }
        if !live.closing_issues_complete {
            return Ok(refuse("closing-issues-truncated"));
        }
    }
    if !pull.state.eq_ignore_ascii_case("open") || !is_commit_sha(&pull.head_sha) {
        return Ok(refuse("head-moved"));
    }

    let decision = match resolve_pr_performance(
        core,
        ResolvePerfContext {
            repo: &repo,
            pr: p.pr,
            config_yaml,
            config: config.as_ref(),
            head_sha: &pull.head_sha,
            closing_issues: &pull.closing_issues,
            live: !effective_dry_run,
        },
        None,
    )
    .await?
    {
        Ok(d) => d,
        Err(reason) => return Ok(refuse(reason)),
    };

    if effective_dry_run {
        return Ok(MeasureRefreshResult {
            repo,
            action: MeasureRefreshAction::Previewed,
            dry_run: true,
            pr: p.pr,
            decision: Some(decision),
            publication: None,
            reasons: Vec::new(),
        });
    }

    let publication = publish_performance_check_run(core, &decision).await?;
    Ok(MeasureRefreshResult {
        repo,
        action: MeasureRefreshAction::Published,
        dry_run: false,
        pr: p.pr,
        decision: Some(decision),
        publication: Some(publication),
        reasons: Vec::new(),
    })
}
