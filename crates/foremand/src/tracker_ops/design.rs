mod draft;
mod write;

use std::collections::HashSet;

use foreman_contract::body::{ForemanBlock, valid_foreman_block};
use foreman_contract::config::ForemanConfig;
use foreman_contract::lint::{ItemClass, classify};
use foreman_contract::planner::state::{design_for, lane_spec};
use foreman_contract::snapshot::{Issue, Snapshot};
use foreman_protocol::{
    AuthorityAction, AuthorityBasis, DesignAction, DesignIssueView, DesignMode, DesignParams,
    DesignResult, IssueRelationKind, TrackerAuthorityView, TrackerIssueState,
};
use foreman_store::{IssueRecord, IssueRelation, LaneRecord};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};

use super::{
    authorize_basis, has_label, invalid, is_open, load_repo, norm_repo, parse_repo_cfg, require_pos,
};
use draft::{DesignDraft, DraftTarget, design_directory, draft_design};
use write::DesignWrite;

pub(super) fn is_trusted_design(issue_type: Option<&str>, labels: &[String]) -> bool {
    issue_type.is_some_and(|t| t.eq_ignore_ascii_case("task")) && has_label(labels, "spec: ready")
}

pub(crate) fn trusted_design_block(
    body: &str,
    issue_type: Option<&str>,
    labels: &[String],
) -> Option<ForemanBlock> {
    if !is_trusted_design(issue_type, labels) {
        return None;
    }
    valid_foreman_block(body).filter(|block| block.design.is_some())
}

pub async fn handle_design(
    core: &DaemonCore,
    params: DesignParams,
) -> ForemandResult<DesignResult> {
    let repo = norm_repo(&params.repo)?;
    let (adopt_issue, basis) = validate_mode(&params)?;
    let repo_rec = load_repo(core, &repo).await?;
    let state = core.load_repo_state(&repo_rec, false).await?;
    let snapshot = state.build_snapshot(&repo_rec);
    let cfg = parse_repo_cfg(&repo_rec)?;
    let policy = design_policy(cfg.as_ref())?;
    let active = ActiveWork::from_snapshot(&state.lanes, &snapshot);
    let product = snapshot.issues.iter().find(|i| i.number == params.product);
    let (existing, adopted) = design_candidates(&state.issues, params.product, adopt_issue);
    let in_flight = active.contains(params.product);
    let basis = basis.filter(|_| adopt_issue.is_some() || in_flight);
    let authorization = design_authority(core, &repo, params.product, basis).await?;
    let allow_in_flight = matches!(authorization, DesignAuthority::Allowed(_));
    let authorized = !matches!(authorization, DesignAuthority::Refused(..));
    let (auth_view, auth_refusals) = authorization.evidence();
    let mut reasons = design_refusals(&params, product, adopted, &active, allow_in_flight);
    if policy.is_none() {
        reasons.insert(0, "repository has no design configuration".into());
    }
    reasons.extend(auth_refusals);
    let directory = policy.map(|policy| {
        design_directory(
            policy,
            params.product,
            product.map_or("", |i| i.title.as_str()),
            adopted.into_iter().chain(existing.iter().rev().copied()),
        )
    });
    let trusted = trusted_design(adopt_issue, adopted, &existing, product);
    let eligible = reasons.is_empty();
    let draft = if eligible
        && trusted.is_none()
        && let (Some(config), Some(directory), Some(product)) =
            (&cfg, directory.as_deref(), product)
    {
        draft_design(
            core,
            &repo_rec,
            config,
            DraftTarget {
                product,
                directory,
                adopted,
            },
        )?
    } else {
        None
    };
    let mut res = DesignResult {
        version: 1,
        repo,
        product: params.product,
        action: DesignAction::Reported,
        dry_run: params.dry_run,
        adopted_issue: adopt_issue,
        in_flight,
        authority: auth_view,
        configured: policy.is_some(),
        eligibility: eligible.into(),
        reasons,
        design_issues: design_views(&existing, &state.relations, params.product),
        design_directory: directory,
        scenarios: core
            .design_scenario_paths(&snapshot, policy, params.product)
            .await?,
        would_create: draft.as_ref().and_then(DesignDraft::would_create),
        body: None,
        planned_ops: vec![],
    };
    match params.mode {
        DesignMode::Report => {}
        _ if eligible && authorized => {
            apply_design(core, trusted, adopted, draft, &mut res).await?;
        }
        _ => res.action = DesignAction::Refused,
    }
    Ok(res)
}

type DesignModeRequest = (Option<u64>, Option<AuthorityBasis>);

fn validate_mode(params: &DesignParams) -> ForemandResult<DesignModeRequest> {
    require_pos(params.product, "product issue")?;
    let (adopt, basis) = match params.mode {
        DesignMode::Report if params.dry_run => {
            return Err(invalid("--dry-run requires --file or --adopt"));
        }
        DesignMode::Report => (None, None),
        DesignMode::File { basis } => (None, basis),
        DesignMode::Adopt { adopt_issue, basis } => {
            require_pos(adopt_issue, "--adopt")?;
            (Some(adopt_issue), Some(basis))
        }
    };
    if let Some(AuthorityBasis::Action { action }) = basis
        && action != AuthorityAction::DesignAdoption
    {
        return Err(invalid(format!(
            "design requires --founder or --action design-adoption, got {}",
            action.as_str()
        )));
    }
    Ok((adopt, basis))
}

fn design_policy(
    config: Option<&ForemanConfig>,
) -> ForemandResult<Option<&foreman_contract::config::VisualQaPolicy>> {
    let Some(config) = config.filter(|c| c.design.is_some()) else {
        return Ok(None);
    };
    config
        .visual_qa
        .as_ref()
        .map(Some)
        .ok_or_else(|| ForemandError::InvalidConfig {
            reason: "design requires visual_qa".into(),
        })
}

struct ActiveWork {
    running: HashSet<u64>,
    closing: HashSet<u64>,
}

impl ActiveWork {
    fn from_snapshot(lanes: &[LaneRecord], snapshot: &Snapshot) -> Self {
        Self {
            running: lanes
                .iter()
                .filter(|l| l.state.is_live())
                .map(|l| l.issue)
                .collect(),
            closing: snapshot
                .pull_requests
                .iter()
                .flat_map(|p| p.closing_issues.iter().copied())
                .collect(),
        }
    }

    fn contains(&self, issue: u64) -> bool {
        self.running.contains(&issue) || self.closing.contains(&issue)
    }

    fn refusal_reasons(&self, number: u64, subject: &str) -> impl Iterator<Item = String> {
        [
            self.running
                .contains(&number)
                .then(|| format!("{subject} issue has a running lane")),
            self.closing
                .contains(&number)
                .then(|| format!("open PR closes {subject} issue")),
        ]
        .into_iter()
        .flatten()
    }
}

fn design_refusals(
    params: &DesignParams,
    product: Option<&Issue>,
    adopted: Option<&IssueRecord>,
    active: &ActiveWork,
    allow_in_flight: bool,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if let Some(product) = product {
        if classify(product) != ItemClass::Agent {
            reasons.push("product issue is not an agent item".into());
        }
        if design_for(&product.body).is_some() {
            reasons.push("product issue is itself a design issue".into());
        }
    } else {
        reasons.push("product issue is closed".into());
    }
    if !allow_in_flight {
        reasons.extend(active.refusal_reasons(params.product, "product"));
    }
    if let DesignMode::Adopt { adopt_issue, .. } = params.mode {
        if !adopted.is_some_and(|i| is_open(&i.state)) {
            reasons.push("adopted design issue is not open".into());
        }
        if !adopted.is_some_and(|i| design_for(&i.body) == Some(params.product)) {
            reasons.push("adopted issue does not identify this product design".into());
        }
        reasons.extend(active.refusal_reasons(adopt_issue, "design"));
    }
    reasons
}

fn design_candidates(
    issues: &[IssueRecord],
    product: u64,
    adopt: Option<u64>,
) -> (Vec<&IssueRecord>, Option<&IssueRecord>) {
    let adopted = adopt.and_then(|number| issues.iter().find(|i| i.number == number));
    let mut existing: Vec<_> = issues
        .iter()
        .filter(|i| design_for(&i.body) == Some(product))
        .collect();
    existing.sort_by_key(|i| i.number);
    (existing, adopted)
}

enum DesignAuthority {
    NotRequired,
    Allowed(TrackerAuthorityView),
    Refused(Option<TrackerAuthorityView>, Vec<String>),
}

impl DesignAuthority {
    fn evidence(self) -> (Option<TrackerAuthorityView>, Vec<String>) {
        match self {
            Self::NotRequired => (None, Vec::new()),
            Self::Allowed(view) => (Some(view), Vec::new()),
            Self::Refused(view, reasons) => (view, reasons),
        }
    }
}

async fn design_authority(
    core: &DaemonCore,
    repo: &str,
    product: u64,
    basis: Option<AuthorityBasis>,
) -> ForemandResult<DesignAuthority> {
    let Some(basis) = basis else {
        return Ok(DesignAuthority::NotRequired);
    };
    Ok(
        match authorize_basis(
            core,
            repo,
            basis,
            Some(AuthorityAction::DesignAdoption),
            Some(product),
        )
        .await?
        {
            Ok(view) => DesignAuthority::Allowed(view),
            Err((view, reasons)) => DesignAuthority::Refused(view, reasons),
        },
    )
}

fn design_views(
    existing: &[&IssueRecord],
    relations: &[IssueRelation],
    product: u64,
) -> Vec<DesignIssueView> {
    let blockers: HashSet<_> = relations
        .iter()
        .filter(|r| r.kind == IssueRelationKind::BlockedBy && r.parent_or_blocked == product)
        .map(|r| r.child_or_blocker)
        .collect();
    existing
        .iter()
        .map(|issue| DesignIssueView {
            number: issue.number,
            state: if is_open(&issue.state) {
                TrackerIssueState::Open
            } else {
                TrackerIssueState::Closed
            },
            blocks_product: blockers.contains(&issue.number),
            trusted: is_trusted_design(issue.issue_type.as_deref(), &issue.labels),
        })
        .collect()
}

fn trusted_design<'a>(
    adopt: Option<u64>,
    adopted: Option<&'a IssueRecord>,
    existing: &[&'a IssueRecord],
    product: Option<&Issue>,
) -> Option<&'a IssueRecord> {
    if adopt.is_none() {
        return existing
            .iter()
            .copied()
            .find(|i| is_open(&i.state) && is_trusted_design(i.issue_type.as_deref(), &i.labels));
    }
    adopted.filter(|record| {
        is_trusted_design(record.issue_type.as_deref(), &record.labels)
            && product.is_some_and(|p| {
                let mut design = p.clone();
                design.body.clone_from(&record.body);
                lane_spec(&design).is_some()
            })
    })
}

async fn apply_design(
    core: &DaemonCore,
    trusted: Option<&IssueRecord>,
    adopted: Option<&IssueRecord>,
    draft: Option<DesignDraft>,
    res: &mut DesignResult,
) -> ForemandResult<()> {
    let plan = match (trusted, adopted, draft) {
        (Some(existing), _, _) => {
            if res
                .design_issues
                .iter()
                .any(|d| d.number == existing.number && d.blocks_product)
            {
                res.action = DesignAction::AlreadyFiled;
                return Ok(());
            }
            DesignWrite::Link(existing.number)
        }
        (None, Some(adopted), Some(DesignDraft::Adopt(body))) => {
            let linked = res
                .design_issues
                .iter()
                .any(|d| d.number == adopted.number && d.blocks_product);
            DesignWrite::Adopt {
                issue: adopted.clone(),
                linked,
                body,
            }
        }
        (None, None, Some(DesignDraft::Create { issue, body })) => DesignWrite::Create {
            issue: *issue,
            body,
        },
        _ => return Err(ForemandError::Plan("design draft is unavailable".into())),
    };
    plan.apply(core, res).await
}
