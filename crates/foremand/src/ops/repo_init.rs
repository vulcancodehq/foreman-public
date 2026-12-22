use foreman_contract::vocab::vocabulary;
use foreman_git::validate_git_ref;
use foreman_protocol::{
    RegisterRepoParams, RepoInitAction, RepoInitLabelEntry, RepoInitLabelStatus, RepoInitParams,
    RepoInitResult,
};

use crate::core::{DaemonCore, validate_checkout_path};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, is_label_already_exists};

use super::normalize_repo;

fn is_valid_area(area: &str) -> bool {
    let bytes = area.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b' ')
}

fn label_spec(name: &str) -> (&'static str, &'static str) {
    match name {
        "priority: p0" => ("b60205", "Critical outage or blocking defect"),
        "priority: p1" => ("d93f0b", "High-priority work"),
        "priority: p2" => ("fbca04", "Standard priority work"),
        "priority: p3" => ("c5def5", "Low priority work"),
        "spec: draft" => ("ededed", "Needs specification refinement before dispatch"),
        "spec: ready" => ("0e8a16", "Specification ready for agent implementation"),
        "needs: decision" => ("5319e7", "Blocked pending an open decision"),
        "needs: human" => ("d93f0b", "Requires human action"),
        "needs: approval" => ("fbca04", "Awaiting founder approval"),
        "foreman: hold" => ("bfd4f2", "Held from dispatch"),
        "foreman: paused" => ("d4c5f9", "Repository or goal paused from dispatch"),
        _ if name.starts_with("area: ") => ("1d76db", "Repository work area"),
        _ => ("ededed", "Foreman contract label"),
    }
}

pub(super) async fn handle_repo_init(
    core: &DaemonCore,
    p: RepoInitParams,
) -> ForemandResult<RepoInitResult> {
    let slug = normalize_repo(&p.repo)?;
    let name = slug.as_str();
    let checkout_path = p
        .checkout_path
        .as_deref()
        .map(validate_checkout_path)
        .transpose()?;
    if let Some(branch) = &p.default_branch {
        validate_git_ref(branch).map_err(|e| ForemandError::InvalidParams(e.to_string()))?;
    }
    let mut areas = p.areas;
    if let Some(area) = areas.iter().find(|area| !is_valid_area(area)) {
        return Err(ForemandError::InvalidParams(format!(
            "invalid area slug {area:?}: expected lowercase alphanumeric, hyphen, or space"
        )));
    }
    areas.sort();
    areas.dedup();

    let writer = core
        .tracker_write()
        .ok_or_else(|| ForemandError::InvalidConfig {
            reason: "repo.init requires a configured GitHub TrackerWriteClient".to_owned(),
        })?;
    let github = GitHubGateway::new(writer.as_ref(), name);
    let existing = github.existing_labels().await?;
    let mut entries = Vec::new();
    for label in vocabulary(&areas) {
        let present = existing.contains(&label.to_ascii_lowercase());
        entries.push(init_label(&github, label, present, p.dry_run).await);
    }
    let reasons: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .error
                .as_ref()
                .map(|message| format!("label {:?}: {message}", entry.name))
        })
        .collect();
    let registered = if !p.dry_run && reasons.is_empty() {
        core.register_repo(RegisterRepoParams {
            repo: name.to_owned(),
            checkout_path,
            default_branch: p.default_branch,
            default_sha: None,
            config_yaml: None,
            config_sha: None,
        })
        .await?;
        true
    } else {
        core.store.get_repo(name).await?.is_some()
    };
    let action = if p.dry_run {
        RepoInitAction::Previewed
    } else if !reasons.is_empty() {
        RepoInitAction::Failed
    } else if entries
        .iter()
        .any(|entry| entry.status == RepoInitLabelStatus::Created)
    {
        RepoInitAction::Initialized
    } else {
        RepoInitAction::AlreadyInitialized
    };
    Ok(RepoInitResult {
        repo: name.to_owned(),
        dry_run: p.dry_run,
        action,
        registered,
        labels: entries,
        reasons,
    })
}

async fn init_label(
    github: &GitHubGateway<'_>,
    name: String,
    present: bool,
    dry_run: bool,
) -> RepoInitLabelEntry {
    let (color, description) = label_spec(&name);
    let (status, error) = if present {
        (RepoInitLabelStatus::Present, None)
    } else if dry_run {
        (RepoInitLabelStatus::WouldCreate, None)
    } else {
        match github.create_repo_label(&name, color, description).await {
            Ok(_) => (RepoInitLabelStatus::Created, None),
            Err(err) if is_label_already_exists(&err) => (RepoInitLabelStatus::Present, None),
            Err(err) => (RepoInitLabelStatus::Failed, Some(err.to_string())),
        }
    };
    RepoInitLabelEntry {
        name,
        color: color.to_owned(),
        description: description.to_owned(),
        status,
        error,
    }
}
