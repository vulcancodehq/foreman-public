use std::collections::BTreeSet;

use foreman_contract::body::section;
use foreman_contract::config::{DesignConfig, ForemanConfig, VisualQaPolicy};
use foreman_contract::snapshot::{Issue, IssueState};
use foreman_protocol::{DesignLaneView, DesignWouldCreate};
use foreman_store::{IssueRecord, RepoRecord, format_rfc3339_utc};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::{format_design_foreman_yaml, replace_foreman_section};

fn design_slug(title: &str) -> String {
    let mut slug = String::new();
    let mut dash = true;
    for c in title.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
            dash = false;
        } else if !dash {
            slug.push('-');
            dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() > 40 {
        slug.truncate(40);
        if let Some(pos) = slug.rfind('-') {
            slug.truncate(pos);
        }
    }
    if slug.is_empty() {
        "design".into()
    } else {
        slug
    }
}

pub(super) fn design_directory<'a>(
    policy: &VisualQaPolicy,
    product: u64,
    title: &str,
    candidates: impl Iterator<Item = &'a IssueRecord>,
) -> String {
    let prefix = format!("{}/designs/{product}-", policy.scenario_dir);
    candidates
        .filter_map(|issue| section(&issue.body, "Goal"))
        .find_map(|goal| {
            goal.content
                .split('`')
                .skip(1)
                .step_by(2)
                .find(|segment| {
                    segment
                        .strip_prefix(&prefix)
                        .and_then(|r| r.strip_suffix('/'))
                        .is_some_and(|slug| {
                            !slug.is_empty()
                                && slug.bytes().all(|b| {
                                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
                                })
                        })
                })
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("{prefix}{}/", design_slug(title)))
}

pub(super) struct DraftTarget<'a> {
    pub product: &'a Issue,
    pub directory: &'a str,
    pub adopted: Option<&'a IssueRecord>,
}

pub(super) enum DesignDraft {
    Adopt(String),
    Create {
        issue: Box<DesignWouldCreate>,
        body: String,
    },
}

impl DesignDraft {
    pub(super) fn would_create(&self) -> Option<DesignWouldCreate> {
        match self {
            Self::Create { issue, .. } => Some((**issue).clone()),
            Self::Adopt(_) => None,
        }
    }
}

pub(super) fn draft_design(
    core: &DaemonCore,
    repo: &RepoRecord,
    cfg: &ForemanConfig,
    target: DraftTarget<'_>,
) -> ForemandResult<Option<DesignDraft>> {
    let (Some(config), Some(policy)) = (&cfg.design, &cfg.visual_qa) else {
        return Ok(None);
    };
    let lane = design_lane(core, repo, target.directory, policy)?;
    let yaml = format_design_foreman_yaml(
        target.product.number,
        &lane.base,
        &lane.refreshed_at,
        &lane.touches,
    );
    let draft = if let Some(adopted) = target.adopted {
        DesignDraft::Adopt(
            replace_foreman_section(&adopted.body, &yaml).map_err(ForemandError::Plan)?,
        )
    } else {
        DesignDraft::Create {
            issue: Box::new(creation_details(target.product, lane)),
            body: design_body(repo, target.product.number, target.directory, config, &yaml),
        }
    };
    Ok(Some(draft))
}

fn design_lane(
    core: &DaemonCore,
    repo: &RepoRecord,
    directory: &str,
    policy: &VisualQaPolicy,
) -> ForemandResult<DesignLaneView> {
    let base = repo
        .default_sha
        .as_deref()
        .and_then(|s| s.get(..7))
        .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| ForemandError::InvalidConfig {
            reason: "default-branch SHA is unavailable".into(),
        })?
        .to_ascii_lowercase();
    let recipes: BTreeSet<_> = policy
        .ui_paths
        .iter()
        .flat_map(|u| &u.recipes)
        .chain(policy.shared_paths.iter().flat_map(|s| &s.affects))
        .map(|r| r.split('#').next().unwrap_or(r))
        .collect();
    let mut touches = vec![directory.to_owned()];
    for recipe in recipes {
        touches.extend([
            format!("{recipe}/checks.json"),
            format!("{recipe}/SKILL.md"),
        ]);
    }
    Ok(DesignLaneView {
        base,
        touches,
        reads: vec![],
        resources: vec![],
        run_surface: "none".into(),
        refreshed_at: format_rfc3339_utc(core.clock.now_unix()),
    })
}

fn creation_details(product: &Issue, lane: DesignLaneView) -> DesignWouldCreate {
    let family = |prefix| {
        product
            .labels
            .iter()
            .filter(move |l| l.to_ascii_lowercase().starts_with(prefix))
            .cloned()
    };
    let mut labels: Vec<_> = family("area: ").chain(family("priority: ")).collect();
    labels.push("spec: ready".into());
    DesignWouldCreate {
        title: format!("Design: {}", product.title),
        issue_type: "Task".into(),
        labels,
        milestone: product
            .milestone
            .as_ref()
            .filter(|m| m.state == IssueState::Open)
            .map(|m| m.title.clone()),
        parent: product.parent,
        lane,
    }
}

fn design_body(
    repo: &RepoRecord,
    product: u64,
    dir: &str,
    config: &DesignConfig,
    yaml: &str,
) -> String {
    let sources = if config.sources.is_empty() {
        "none configured".into()
    } else {
        config
            .sources
            .iter()
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let seed = config.seed_export.as_deref().map_or_else(
        || "none configured".into(),
        |s| format!("`{s}` (read from the current default-branch head)"),
    );
    let repo = &repo.repo;
    format!(
        "## Goal\n\nDesign product issue {product} in `{dir}`.\n\n## Done when\n\n\
         - [ ] The mockup source and reference images are in the design directory.\n\
         - [ ] The policy recipes declare checks for the design scenarios.\n\
         - [ ] Valid scenario declarations reference the images and recipe checks.\n\
         - [ ] The design note records the intended appearance and decisions.\n\
         - [ ] One acceptance-only PR contains these design inputs.\n\n\
         ## Out of scope\n\nApplication code.\n\n## Choices made\n\n\
         - Product issue: https://github.com/{repo}/issues/{product}\n- Design sources: {sources}.\n- Seed export: {seed}.\n\n\
         ## Foreman\n\n```yaml\n{yaml}```\n"
    )
}
