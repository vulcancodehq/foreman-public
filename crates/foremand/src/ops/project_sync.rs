use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use foreman_contract::planner::state::{DerivedState, derive_states};
use foreman_protocol::{
    ProjectBoardStatus, ProjectSyncEntry, ProjectSyncOpKind, ProjectSyncParams, ProjectSyncResult,
};
use foreman_store::RepoRecord;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, ProjectItem};

use super::{load_repo, normalize_repo, validate_today};

fn board_status_for_derived(state: DerivedState) -> ProjectBoardStatus {
    match state {
        DerivedState::Ready => ProjectBoardStatus::Ready,
        DerivedState::InProgress => ProjectBoardStatus::InProgress,
        DerivedState::InReview => ProjectBoardStatus::InReview,
        DerivedState::Invalid
        | DerivedState::Container
        | DerivedState::Human
        | DerivedState::Held
        | DerivedState::Gated
        | DerivedState::Blocked
        | DerivedState::Refinable => ProjectBoardStatus::Backlog,
    }
}

pub(super) async fn handle_project_sync(
    core: &DaemonCore,
    p: ProjectSyncParams,
) -> ForemandResult<ProjectSyncResult> {
    let slug = normalize_repo(&p.repo)?;
    let name = slug.as_str();
    if p.project == 0 {
        return Err(ForemandError::InvalidParams(
            "project number must be positive".to_owned(),
        ));
    }
    let record = load_repo(core, name).await?;
    let writer = core
        .tracker_write()
        .ok_or_else(|| ForemandError::InvalidConfig {
            reason: "project.sync requires a configured GitHub TrackerWriteClient".to_owned(),
        })?;
    let derived = derive_project_states(core, &record, p.today.as_deref()).await?;
    let github = GitHubGateway::new(writer.as_ref(), name);
    let board = github.project_board(p.project).await?;
    let mut entries = plan_project_sync(
        &board.items,
        &derived,
        |status| board.option_id(status),
        p.dry_run,
    );
    let mut failed_count = 0;
    for entry in &mut entries {
        let Some(status) = entry.status.filter(|_| !p.dry_run) else {
            continue;
        };
        let result: ForemandResult<Cow<'_, str>> = async {
            let item_id = match entry.item_id.as_deref() {
                Some(id) => Cow::Borrowed(id),
                None => Cow::Owned(github.add_project_item(&board, entry.issue).await?),
            };
            github.set_project_status(&board, &item_id, status).await?;
            Ok(item_id)
        }
        .await;
        match result {
            Ok(Cow::Owned(id)) => entry.item_id = Some(id),
            Ok(Cow::Borrowed(_)) => {}
            Err(err) => {
                entry.kind = ProjectSyncOpKind::Failed;
                entry.reason = Some(err.to_string());
                failed_count += 1;
            }
        }
    }
    Ok(ProjectSyncResult {
        repo: name.to_owned(),
        project: p.project,
        project_id: board.id,
        dry_run: p.dry_run,
        entries,
        failed_count,
    })
}

async fn derive_project_states(
    core: &DaemonCore,
    record: &RepoRecord,
    today: Option<&str>,
) -> ForemandResult<BTreeMap<u64, DerivedState>> {
    let loaded = core.load_repo_state(record, false).await?;
    let snapshot = loaded.build_snapshot(record);
    let default_today = snapshot.fetched_at.get(..10).unwrap_or("1970-01-01");
    let today = validate_today(today, default_today)?;
    let running: HashSet<_> = loaded
        .lanes
        .iter()
        .filter(|lane| lane.state.is_live())
        .map(|lane| lane.issue)
        .collect();
    Ok(derive_states(&snapshot, None, &running, &today, None)
        .into_iter()
        .map(|row| (row.number, row.state))
        .collect())
}

fn plan_project_sync<'a>(
    items: &[ProjectItem],
    derived: &BTreeMap<u64, DerivedState>,
    option_id: impl Fn(ProjectBoardStatus) -> &'a str,
    dry_run: bool,
) -> Vec<ProjectSyncEntry> {
    let mut by_issue: BTreeMap<u64, Vec<&ProjectItem>> = BTreeMap::new();
    for item in items {
        by_issue.entry(item.issue_number).or_default().push(item);
    }
    let skipped = |issue, reason: &str| ProjectSyncEntry {
        issue,
        dry_run,
        kind: ProjectSyncOpKind::Skipped,
        status: None,
        item_id: None,
        reason: Some(reason.to_owned()),
    };
    let plan_status = |item: &ProjectItem, status| {
        if item.current_status_option_id.as_deref() == Some(option_id(status)) {
            skipped(item.issue_number, "already up to date")
        } else {
            ProjectSyncEntry {
                issue: item.issue_number,
                dry_run,
                kind: ProjectSyncOpKind::Set,
                status: Some(status),
                item_id: Some(item.id.clone()),
                reason: None,
            }
        }
    };
    let mut plan = Vec::new();
    for (&issue, group) in &by_issue {
        for item in group {
            if item.is_archived {
                plan.push(skipped(issue, "archived"));
            } else if item.closed {
                plan.push(plan_status(item, ProjectBoardStatus::Done));
            }
        }
    }
    for (&issue, &state) in derived {
        let target = board_status_for_derived(state);
        let Some(group) = by_issue.get(&issue) else {
            plan.push(ProjectSyncEntry {
                issue,
                dry_run,
                kind: ProjectSyncOpKind::AddAndSet,
                status: Some(target),
                item_id: None,
                reason: None,
            });
            continue;
        };
        if !group.iter().any(|item| item.closed) {
            plan.extend(
                group
                    .iter()
                    .filter(|item| !item.is_archived)
                    .map(|item| plan_status(item, target)),
            );
        }
    }
    for (issue, group) in by_issue {
        if !derived.contains_key(&issue) {
            plan.extend(
                group
                    .iter()
                    .filter(|item| !item.is_archived && !item.closed)
                    .map(|_| skipped(issue, "no derived state")),
            );
        }
    }
    plan.sort_by_key(|entry| entry.issue);
    plan
}
