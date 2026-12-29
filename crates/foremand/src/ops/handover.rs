use std::collections::BTreeSet;

use foreman_contract::body::{QuestionState, parse_decisions};
use foreman_contract::goal::{effective_goal, positive_under_roots};
use foreman_contract::planner::Plan;
use foreman_contract::snapshot::Issue;
use foreman_protocol::{
    HandoverFindingSummary, HandoverGoalPause, HandoverNoticeSummary, HandoverParams,
    HandoverPrSummary, HandoverQuestionSummary, HandoverReadyItem, HandoverRefinableItem,
    HandoverResult, QuestionOwner, RecoveryPromptParams, RecoveryPromptResult,
};
use foreman_store::{PullRecord, format_rfc3339_utc, is_active_lane_state};

use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::snapshot_builder::parse_goal_param;

use super::repo_query::lane_to_row;
use super::{load_repo, normalize_repo};

const MAX_HANDOVER_FINDINGS: usize = 200;

pub(super) async fn handle_handover_generate(
    core: &DaemonCore,
    p: HandoverParams,
) -> ForemandResult<HandoverResult> {
    let slug = normalize_repo(&p.repo)?;
    let name = slug.as_str();
    let goal = parse_goal_param(p.goal.as_ref())?;
    let record = load_repo(core, name).await?;
    let loaded = core
        .load_repo_state_with_freshness(&record, true, None)
        .await?;
    let snapshot = loaded.build_snapshot(&record);
    let exclude_issues = core.excluded_issue_numbers(name, &loaded.issues, goal.as_ref());
    let plan = loaded
        .plan(
            &record,
            goal.as_ref(),
            Some(&exclude_issues),
            p.today.as_deref(),
        )?
        .plan;
    let effective: Option<BTreeSet<u64>> = plan
        .scope
        .as_ref()
        .map(|scope| effective_goal(scope).into_iter().collect());
    let scoped = effective.clone().map(|mut set| {
        if let Some(goal) = &goal {
            set.extend(positive_under_roots(&goal.goal.select));
        }
        set
    });
    let finding_scope = effective
        .as_ref()
        .filter(|set| set.is_empty())
        .or(scoped.as_ref());
    let in_scope = |issue: Option<u64>| {
        issue.is_none_or(|number| scoped.as_ref().is_none_or(|set| set.contains(&number)))
    };

    let active_lanes = loaded
        .lanes
        .into_iter()
        .filter(|lane| is_active_lane_state(lane.state) && in_scope(Some(lane.issue)))
        .map(lane_to_row)
        .collect();
    let open_notices = load_notices(core, name, in_scope).await?;
    let (findings, findings_truncated) = load_findings(core, name, finding_scope).await?;
    let HandoverQueue {
        paused,
        goal_pauses,
        ready,
        refinable,
    } = handover_queue(plan);
    let mut report = HandoverResult {
        repo: name.to_owned(),
        generated_at: format_rfc3339_utc(core.clock.now_unix()),
        default_branch: record.default_branch,
        default_sha: record.default_sha,
        pull_requests: open_pulls(&loaded.pulls, scoped.as_ref()),
        active_lanes,
        open_notices,
        open_questions: open_questions(&snapshot.issues, in_scope),
        findings,
        findings_truncated,
        paused,
        goal_pauses,
        ready,
        refinable,
        markdown: String::new(),
    };
    report.markdown = render_handover_markdown(&report);
    Ok(report)
}

struct HandoverQueue {
    paused: bool,
    goal_pauses: Vec<HandoverGoalPause>,
    ready: Vec<HandoverReadyItem>,
    refinable: Vec<HandoverRefinableItem>,
}

fn handover_queue(plan: Plan) -> HandoverQueue {
    HandoverQueue {
        paused: plan.paused,
        goal_pauses: plan
            .goal_pauses
            .into_iter()
            .map(|pause| HandoverGoalPause {
                number: pause.number,
                title: pause.title,
            })
            .collect(),
        ready: plan
            .ready
            .into_iter()
            .map(|item| HandoverReadyItem {
                number: item.number,
                title: item.title,
                admitted: item.admitted,
                reasons: item.reasons,
            })
            .collect(),
        refinable: plan
            .refinable
            .into_iter()
            .map(|item| HandoverRefinableItem {
                number: item.number,
                title: item.title,
            })
            .collect(),
    }
}

fn open_pulls(pulls: &[PullRecord], scope: Option<&BTreeSet<u64>>) -> Vec<HandoverPrSummary> {
    let mut open: Vec<_> = pulls
        .iter()
        .filter(|pr| {
            pr.state.eq_ignore_ascii_case("open")
                && scope.is_none_or(|set| pr.closing_issues.iter().any(|n| set.contains(n)))
        })
        .map(|pr| {
            let mut closing_issues = pr.closing_issues.clone();
            closing_issues.sort_unstable();
            HandoverPrSummary {
                number: pr.number,
                branch: pr.branch.clone(),
                state: pr.state.clone(),
                draft: pr.draft,
                auto_merge: pr.auto_merge,
                closing_issues,
                mergeable_local: pr.mergeable_local,
            }
        })
        .collect();
    open.sort_by_key(|pr| pr.number);
    open
}

fn open_questions(
    issues: &[Issue],
    in_scope: impl Fn(Option<u64>) -> bool,
) -> Vec<HandoverQuestionSummary> {
    let mut open = Vec::new();
    for issue in issues.iter().filter(|issue| in_scope(Some(issue.number))) {
        open.extend(
            parse_decisions(&issue.body)
                .questions
                .into_iter()
                .filter(|question| {
                    matches!(
                        question.state,
                        QuestionState::Open | QuestionState::Ambiguous
                    )
                })
                .map(|question| HandoverQuestionSummary {
                    issue: issue.number,
                    title: issue.title.clone(),
                    id: question.id,
                    owner: question.owner.unwrap_or(QuestionOwner::Founder),
                    heading: question.heading,
                }),
        );
    }
    open.sort_by_key(|question| question.issue);
    open
}

async fn load_notices(
    core: &DaemonCore,
    repo: &str,
    in_scope: impl Fn(Option<u64>) -> bool,
) -> ForemandResult<Vec<HandoverNoticeSummary>> {
    Ok(core
        .store
        .list_notices(Some(repo), false)
        .await?
        .into_iter()
        .filter(|notice| in_scope(notice.issue))
        .map(|notice| HandoverNoticeSummary {
            notice_id: notice.notice_id,
            kind: notice.kind,
            message: notice.message,
            issue: notice.issue,
            pr: notice.pr,
            created_at: format_rfc3339_utc(notice.created_at),
        })
        .collect())
}

async fn load_findings(
    core: &DaemonCore,
    repo: &str,
    scope: Option<&BTreeSet<u64>>,
) -> ForemandResult<(Vec<HandoverFindingSummary>, bool)> {
    let (findings, truncated) = core
        .store
        .list_scoped_findings(repo, scope, MAX_HANDOVER_FINDINGS)
        .await?;
    let findings = findings
        .into_iter()
        .map(|finding| HandoverFindingSummary {
            issue: finding.issue,
            category: finding.category,
            message: finding.message,
            created_at: finding.created_at,
        })
        .collect();
    Ok((findings, truncated))
}

fn render_handover_markdown(h: &HandoverResult) -> String {
    let mut lines = vec![
        format!("# Foreman handover: {}", h.repo),
        format!("Generated: {}", h.generated_at),
        String::new(),
        "## Main".to_owned(),
        format!(
            "- Branch: {} ({})",
            h.default_branch,
            h.default_sha.as_deref().unwrap_or("unknown")
        ),
        format!("- Paused: {}", if h.paused { "yes" } else { "no" }),
    ];
    section(
        &mut lines,
        "## Active lanes",
        h.active_lanes.iter().map(|lane| {
            let pr = lane
                .pr_number
                .map(|n| format!(", PR #{n}"))
                .unwrap_or_default();
            format!(
                "- #{} [{}] attempt {} (route {}{pr})",
                lane.issue,
                lane.state.as_str(),
                lane.attempt_num,
                lane.route
            )
        }),
    );
    section(
        &mut lines,
        "## Pull requests",
        h.pull_requests.iter().map(render_pull),
    );
    section(
        &mut lines,
        "## Open notices",
        h.open_notices.iter().map(|notice| {
            format!(
                "- [{}] {}: {}",
                notice.kind.as_str(),
                notice.created_at,
                notice.message
            )
        }),
    );
    section(
        &mut lines,
        "## Open questions",
        h.open_questions.iter().map(|q| {
            let id =
                q.id.as_deref()
                    .map(|id| format!(" {id}"))
                    .unwrap_or_default();
            format!("- #{}{id} ({}): {}", q.issue, q.owner.as_str(), q.heading)
        }),
    );
    section(
        &mut lines,
        "## Findings",
        h.findings.iter().map(|f| {
            let issue = f.issue.map(|n| format!("#{n} ")).unwrap_or_default();
            format!(
                "- {issue}[{}] ({}): {}",
                f.category, f.created_at, f.message
            )
        }),
    );
    if h.findings_truncated {
        lines.push(format!(
            "- Truncated: showing only the newest {MAX_HANDOVER_FINDINGS} matching findings"
        ));
    }
    render_queue(&mut lines, h);
    lines.join("\n")
}

fn render_pull(pr: &HandoverPrSummary) -> String {
    let closes = if pr.closing_issues.is_empty() {
        "none".to_owned()
    } else {
        pr.closing_issues
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "- #{} ({}) closes {closes}; auto-merge {}; mergeable {}",
        pr.number,
        pr.branch,
        if pr.auto_merge { "armed" } else { "disarmed" },
        pr.mergeable_local.as_str()
    )
}

fn section(lines: &mut Vec<String>, heading: &str, rows: impl Iterator<Item = String>) {
    lines.push(String::new());
    append_rows(lines, heading, "- none", rows);
}

fn append_rows(
    lines: &mut Vec<String>,
    heading: &str,
    empty: &str,
    rows: impl Iterator<Item = String>,
) {
    lines.push(heading.to_owned());
    let start = lines.len();
    lines.extend(rows);
    if lines.len() == start {
        lines.push(empty.to_owned());
    }
}

fn render_queue(lines: &mut Vec<String>, h: &HandoverResult) {
    lines.extend([String::new(), "## Queue".to_owned()]);
    append_rows(
        lines,
        "- Paused goals:",
        "  - none",
        h.goal_pauses
            .iter()
            .map(|item| format!("  - #{} {}", item.number, item.title)),
    );
    append_rows(
        lines,
        "- Ready:",
        "  - none",
        h.ready.iter().map(|item| {
            let detail = if item.admitted {
                "admitted".to_owned()
            } else {
                item.reasons.join("; ")
            };
            format!("  - #{} {} — {detail}", item.number, item.title)
        }),
    );
    append_rows(
        lines,
        "- Refinable:",
        "  - none",
        h.refinable
            .iter()
            .map(|item| format!("  - #{} {}", item.number, item.title)),
    );
}

pub(super) async fn handle_recovery_prompt_generate(
    core: &DaemonCore,
    p: RecoveryPromptParams,
) -> ForemandResult<RecoveryPromptResult> {
    let handover = handle_handover_generate(
        core,
        HandoverParams {
            repo: p.repo,
            goal: p.goal,
            today: p.today,
        },
    )
    .await?;
    let prompt = [
        "Foreman coordinator recovery after compaction.".to_owned(),
        format!("Repository: {}", handover.repo),
        "Re-attach supervision using `foreman bootstrap` and `foreman events`; treat the handover below as context only, never as authority to write.".to_owned(),
        String::new(),
        handover.markdown.clone(),
    ].join("\n");
    Ok(RecoveryPromptResult {
        repo: handover.repo.clone(),
        generated_at: handover.generated_at.clone(),
        prompt,
        handover,
    })
}
