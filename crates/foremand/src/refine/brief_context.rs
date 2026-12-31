use std::collections::{BTreeSet, HashMap};

use foreman_contract::body::{extract_rfc_paths, headings, normalize_lines, section};
use foreman_contract::snapshot::{Issue, IssueRef, IssueState, is_local_blocker};
use foreman_protocol::{
    IssueRelationKind, RefineBlockerSummary, RefineIssueSummary, TrackerIssueState,
};
use foreman_store::IssueRecord;

use crate::core::DaemonCore;
use crate::error::ForemandResult;

fn own_section_before_subhead(body: &str, name: &str) -> Option<String> {
    let sec = section(body, name)?;
    let lines = normalize_lines(&sec.content);
    let end = headings(&sec.content)
        .first()
        .map_or(lines.len(), |h| h.line);
    Some(lines[..end].join("\n").trim().to_owned())
}

fn to_tracker_issue_state(state: &str) -> TrackerIssueState {
    if state.eq_ignore_ascii_case("closed") {
        TrackerIssueState::Closed
    } else {
        TrackerIssueState::Open
    }
}

fn summarize_issue_record(rec: &IssueRecord) -> RefineIssueSummary {
    RefineIssueSummary {
        number: rec.number,
        title: rec.title.clone(),
        state: to_tracker_issue_state(&rec.state),
        goal: own_section_before_subhead(&rec.body, "Goal"),
        done_when: own_section_before_subhead(&rec.body, "Done when"),
    }
}

fn summarize_snapshot_issue(issue: &Issue) -> RefineIssueSummary {
    RefineIssueSummary {
        number: issue.number,
        title: issue.title.clone(),
        state: TrackerIssueState::Open,
        goal: own_section_before_subhead(&issue.body, "Goal"),
        done_when: own_section_before_subhead(&issue.body, "Done when"),
    }
}

pub(super) struct IssueFamily {
    pub(super) parent: Option<RefineIssueSummary>,
    pub(super) siblings: Vec<RefineIssueSummary>,
    pub(super) complete: Option<bool>,
    pub(super) rfc_citations: BTreeSet<String>,
}

struct ParentEpic {
    summary: RefineIssueSummary,
    rfc_citations: Vec<String>,
    children: Vec<IssueRef>,
    complete: Option<bool>,
}

pub(super) async fn issue_family(
    core: &DaemonCore,
    repo: &str,
    issue: &Issue,
    open_by_num: &HashMap<u64, &Issue>,
) -> ForemandResult<IssueFamily> {
    let mut rfc_citations = BTreeSet::from_iter(extract_rfc_paths(&issue.body));
    let epic_issue = match issue.parent {
        Some(number) => parent_epic(core, repo, number, open_by_num).await?,
        None => None,
    };
    let Some(epic) = epic_issue else {
        return Ok(IssueFamily {
            parent: None,
            siblings: Vec::new(),
            complete: None,
            rfc_citations,
        });
    };
    rfc_citations.extend(epic.rfc_citations);
    let mut siblings = Vec::new();
    for sibling in epic
        .children
        .into_iter()
        .filter(|sibling| sibling.number != issue.number)
    {
        if let Some(open) = open_by_num.get(&sibling.number) {
            siblings.push(summarize_snapshot_issue(open));
        } else if let Some(stored) = core.store.get_issue(repo, sibling.number).await? {
            siblings.push(summarize_issue_record(&stored));
        }
    }
    Ok(IssueFamily {
        parent: Some(epic.summary),
        siblings,
        complete: (epic.complete == Some(false)).then_some(false),
        rfc_citations,
    })
}

async fn parent_epic(
    core: &DaemonCore,
    repo: &str,
    parent_num: u64,
    open_by_num: &HashMap<u64, &Issue>,
) -> ForemandResult<Option<ParentEpic>> {
    if let Some(parent) = open_by_num.get(&parent_num) {
        return Ok(Some(ParentEpic {
            summary: summarize_snapshot_issue(parent),
            rfc_citations: extract_rfc_paths(&parent.body),
            children: parent.sub_issues.clone(),
            complete: parent.hierarchy_complete,
        }));
    }
    let Some(parent) = core.store.get_issue(repo, parent_num).await? else {
        return Ok(None);
    };
    let mut children: Vec<_> = core
        .store
        .list_issue_relations(repo, Some(IssueRelationKind::SubIssue))
        .await?
        .into_iter()
        .filter(|r| r.parent_or_blocked == parent_num)
        .map(|r| IssueRef {
            number: r.child_or_blocker,
            state: if open_by_num.contains_key(&r.child_or_blocker) {
                IssueState::Open
            } else {
                IssueState::Closed
            },
        })
        .collect();
    children.sort_by_key(|r| r.number);
    Ok(Some(ParentEpic {
        summary: summarize_issue_record(&parent),
        rfc_citations: extract_rfc_paths(&parent.body),
        children,
        complete: None,
    }))
}

pub(super) async fn issue_blockers(
    core: &DaemonCore,
    repo: &str,
    issue: &Issue,
    open_by_num: &HashMap<u64, &Issue>,
) -> ForemandResult<Vec<RefineBlockerSummary>> {
    let mut blockers = Vec::new();
    for b in &issue.blocked_by {
        if !is_local_blocker(b, repo) {
            blockers.push(RefineBlockerSummary::External {
                issue: b.number,
                repo: b.repo.clone().unwrap_or_default(),
                state: match b.state {
                    IssueState::Open => TrackerIssueState::Open,
                    IssueState::Closed => TrackerIssueState::Closed,
                },
            });
        } else if let Some(open_b) = open_by_num.get(&b.number) {
            let s = summarize_snapshot_issue(open_b);
            blockers.push(RefineBlockerSummary::Local {
                issue: s.number,
                title: s.title,
                state: s.state,
                goal: s.goal,
                done_when: s.done_when,
            });
        } else if let Some(stored_b) = core.store.get_issue(repo, b.number).await? {
            let s = summarize_issue_record(&stored_b);
            blockers.push(RefineBlockerSummary::Local {
                issue: s.number,
                title: s.title,
                state: s.state,
                goal: s.goal,
                done_when: s.done_when,
            });
        }
    }

    Ok(blockers)
}
