use super::choices::is_decision_heading;
use super::edit::{
    check_live_record_exclusion, check_live_revision, empty_refine_result, has_spec_label,
    no_config, publish_body,
};
use super::lane::{is_lane_base, refreshed_foreman_section, update_current_spec_hash};
use super::section_bytes;
use super::snapshot::{
    apply_live_record_to_snapshot_issue, check_goal_scope, ensure_comparison, in_flight_refusal,
    issue_refusal, load_snapshot_and_running, missing_design_scenarios, resolve_today, short_sha,
};
use super::visual::declared_scenarios;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::snapshot_builder::{base_names_commit, parse_goal_param};
use crate::tracker_body::{body_revision, line_starts, newline_of, splice};
use crate::tracker_ops::{check_rev_format, load_issue_for_write, norm_repo, require_pos};
use foreman_contract::body::{heading_matches, headings, section, valid_foreman_block};
use foreman_contract::config::ForemanConfig;
use foreman_contract::planner::state::{design_for, stale_base_reasons};
use foreman_contract::snapshot::Snapshot;
use foreman_protocol::{RefineAction, RefineRefreshParams, RefineResult, RefineSectionChange};
use foreman_store::{IssueRecord, format_rfc3339_utc};
use std::sync::Arc;

pub async fn handle_refine_refresh(
    core: &Arc<DaemonCore>,
    p: RefineRefreshParams,
) -> ForemandResult<RefineResult> {
    let repo = norm_repo(&p.repo)?;
    require_pos(p.issue, "issue")?;
    let expected = check_rev_format(p.expect_revision.as_deref())?;
    resolve_today(core, p.today.as_deref())?;

    let (_, config, mut snapshot, running) = load_snapshot_and_running(core, &repo).await?;
    let cfg = config.ok_or_else(no_config)?;
    let base = short_sha(snapshot.default_branch_sha.as_deref());
    let mut result = empty_refine_result(p.issue, base, p.dry_run);
    if let Some(outside) = check_goal_scope(&snapshot, p.goal.as_ref(), p.issue)? {
        result.reasons.push(outside);
        return Ok(result);
    }
    let goal = parse_goal_param(p.goal.as_ref())?;
    if let Some(prior) = snapshot.issues.iter().find(|i| i.number == p.issue)
        && let Some(excluded) =
            core.excluded_issue_reason(&repo, prior.number, &prior.labels, goal.as_ref())
    {
        result.reasons.push(excluded);
        return Ok(result);
    }

    let (mut record, live_meta) = match load_issue_for_write(core, &repo, p.issue, p.dry_run).await
    {
        Ok(loaded) => loaded,
        Err(ForemandError::NotFound {
            entity: "issue", ..
        }) => {
            result.reasons.push("issue is not open".to_owned());
            return Ok(result);
        }
        Err(err) => return Err(err),
    };
    if let Some(excluded) =
        check_live_record_exclusion(core, &record, live_meta.as_ref(), goal.as_ref())
    {
        result.reasons.push(excluded);
        return Ok(result);
    }
    if let Some(reason) = check_live_revision(&record.body, expected, &mut result) {
        result.reasons.push(reason);
        return Ok(result);
    }

    let live_issue = snapshot
        .issues
        .iter()
        .find(|i| i.number == p.issue && record.state.eq_ignore_ascii_case("open"))
        .map(|orig| apply_live_record_to_snapshot_issue(orig, &record));
    result.reasons = issue_refusal(live_issue.as_ref(), &running, &snapshot, Some(&cfg), false);
    let Some(issue) = live_issue else {
        return Ok(result);
    };
    if !result.reasons.is_empty() {
        if design_for(&issue.body).is_none()
            && let Some(reason) = in_flight_refusal(issue.number, &running, &snapshot)
            && result.reasons == [reason]
            && let Some(visual) = &cfg.visual_qa
        {
            declare_scenarios(
                core,
                ScenarioRefresh {
                    snapshot: &snapshot,
                    scenario_dir: &visual.scenario_dir,
                    goal: goal.as_ref(),
                },
                &mut record,
                &mut result,
            )
            .await?;
        }
        return Ok(result);
    }
    refresh_base(core, &cfg, &mut snapshot, &mut record, &mut result).await?;
    Ok(result)
}

async fn refresh_base(
    core: &DaemonCore,
    cfg: &ForemanConfig,
    snapshot: &mut Snapshot,
    record: &mut IssueRecord,
    result: &mut RefineResult,
) -> ForemandResult<()> {
    let Some(lane) = valid_foreman_block(&record.body)
        .and_then(|block| block.lane)
        .filter(|_| has_spec_label(&record.labels, "spec: ready"))
    else {
        result
            .reasons
            .push("refresh needs a valid lane and spec: ready".to_owned());
        return Ok(());
    };
    if !is_lane_base(&result.base) {
        result
            .reasons
            .push("default branch SHA unavailable".to_owned());
        return Ok(());
    }
    if snapshot
        .default_branch_sha
        .as_deref()
        .is_some_and(|head| base_names_commit(&lane.base, head))
    {
        result.action = RefineAction::Current;
        result.revision_after.clone_from(&result.revision_before);
        return Ok(());
    }

    ensure_comparison(core, snapshot, &lane, cfg).await?;
    result.cleared = stale_base_reasons(snapshot, &lane, Some(cfg));
    let body = refresh_body(core, &record.body, result)?;
    result.action = RefineAction::Refreshed;
    if !result.dry_run {
        let github = GitHubGateway::for_repo(core, &snapshot.repo)?;
        publish_body(core, &github, record, body, result).await?;
    }
    Ok(())
}

struct ScenarioRefresh<'a> {
    snapshot: &'a Snapshot,
    scenario_dir: &'a str,
    goal: Option<&'a foreman_contract::goal::GoalInput>,
}

async fn declare_scenarios(
    core: &DaemonCore,
    target: ScenarioRefresh<'_>,
    record: &mut IssueRecord,
    result: &mut RefineResult,
) -> ForemandResult<()> {
    let missing = missing_design_scenarios(
        core,
        target.snapshot,
        target.scenario_dir,
        record.number,
        &declared_scenarios(&record.body),
    )
    .await?;
    if missing.is_empty() {
        return Ok(());
    }
    let Some((body, change)) = insert_scenarios(&record.body, &missing) else {
        result.reasons = vec!["refresh needs one Choices made section".to_owned()];
        return Ok(());
    };
    let body = update_current_spec_hash(&record.body, body)?;
    let github = (!result.dry_run)
        .then(|| GitHubGateway::for_repo(core, &target.snapshot.repo))
        .transpose()?;
    if let Some(github) = &github
        && let Some(reason) = verify_scenario_refresh_live(core, github, &target, record).await?
    {
        result.reasons = vec![reason];
        return Ok(());
    }

    result.reasons.clear();
    result.action = RefineAction::DesignDeclared;
    result.refreshed_at = Some(format_rfc3339_utc(core.clock.now_unix()));
    result.revision_after = Some(body_revision(&body));
    result.changes.push(change);
    result.warnings.extend(
        missing
            .iter()
            .map(|path| format!("optional Visual scenario {path} has no Rendered element")),
    );
    if let Some(github) = github {
        publish_body(core, &github, record, body, result).await?;
    }
    Ok(())
}

async fn verify_scenario_refresh_live(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    target: &ScenarioRefresh<'_>,
    record: &IssueRecord,
) -> ForemandResult<Option<String>> {
    let live = match github.live_issue(record.number).await {
        Ok(live) => live,
        Err(ForemandError::NotFound {
            entity: "issue", ..
        }) => {
            return Ok(Some(
                "stale issue body; retry with fresh evidence".to_owned(),
            ));
        }
        Err(error) => return Err(error),
    };
    if !live.state.eq_ignore_ascii_case("open") || live.body != record.body {
        return Ok(Some(
            "stale issue body; retry with fresh evidence".to_owned(),
        ));
    }
    if !core
        .effective_exclude_labels(&target.snapshot.repo, target.goal)
        .is_empty()
        && !live.labels_complete
    {
        return Ok(Some(format!(
            "#{} labels are incomplete on GitHub; cannot verify default_exclude_labels",
            record.number
        )));
    }
    Ok(core.excluded_issue_reason(
        &target.snapshot.repo,
        record.number,
        &live.labels,
        target.goal,
    ))
}

fn insert_scenarios(body: &str, paths: &[String]) -> Option<(String, RefineSectionChange)> {
    let all = headings(body);
    let mut choices = all
        .iter()
        .enumerate()
        .filter(|(_, h)| h.level == 2 && heading_matches(&h.text, "Choices made"));
    let (index, _) = choices.next()?;
    if choices.next().is_some() {
        return None;
    }
    let starts = line_starts(body);
    let offset = all[index + 1..]
        .iter()
        .find(|heading| heading.level <= 2 || is_decision_heading(&heading.text))
        .map_or(body.len(), |heading| starts[heading.line]);
    let eol = newline_of(body);
    let bullets = paths
        .iter()
        .map(|path| format!("- Visual scenario: {path}"))
        .collect::<Vec<_>>()
        .join(eol);
    let prefix = if body[..offset].ends_with(eol) {
        ""
    } else {
        eol
    };
    let updated = splice(
        body,
        offset,
        offset,
        &format!("{prefix}{bullets}{eol}{eol}"),
    );
    let change = RefineSectionChange {
        section: "Choices made".to_owned(),
        before: section(body, "Choices made")?.content,
        after: section(&updated, "Choices made")?.content,
    };
    Some((updated, change))
}

fn refresh_body(
    core: &DaemonCore,
    body: &str,
    result: &mut RefineResult,
) -> ForemandResult<String> {
    let refreshed_at = format_rfc3339_utc(core.clock.now_unix());
    let span = section_bytes(body, "Foreman")
        .ok_or_else(|| ForemandError::Plan("existing Foreman section missing".to_owned()))?;
    let before = &body[span.clone()];
    let after = refreshed_foreman_section(before, &result.base, &refreshed_at)?;
    let next = splice(body, span.start, span.end, &after);
    result.refreshed_at = Some(refreshed_at);
    result.revision_after = Some(body_revision(&next));
    result.changes.push(RefineSectionChange {
        section: "Foreman".to_owned(),
        before: before.to_owned(),
        after,
    });
    Ok(next)
}
