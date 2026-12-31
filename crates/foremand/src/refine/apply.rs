use super::body_merge::{MergedDraft, merge_draft_into_body};
use super::coverage::coverage_gaps;
use super::draft::{DraftReading, ParsedDraft, parse_draft};
use super::edit::{
    check_live_record_exclusion, check_live_revision, empty_refine_result, extend_unique,
    has_spec_label, no_config, promote_labels, publish_body, record_gap_findings,
};
use super::evidence::{
    draft_structural_gaps, is_bug, preflight_warnings, production_effects_gap, refinement_path,
    touch_scope,
};
use super::lane::is_lane_base;
use super::live_checks::{
    design_extension_gaps, design_issue_exists, design_needed_gaps, is_owned_design,
    lane_path_gaps, screen_warnings,
};
use super::snapshot::{
    InFlight, apply_live_record_to_snapshot_issue, check_goal_scope, ensure_comparison,
    has_comparison, hydrate_visual_evidence, issue_refusal, live_open_pr_refusal,
    load_snapshot_and_running, missing_design_scenarios, replace_issue_in_snapshot, resolve_today,
    short_sha, validate_open_pr,
};
use super::visual::{
    acceptance_scope_gaps, allowlist_warning, visual_acceptance_inputs, visual_draft_gap,
    visual_evidence_gaps, visual_required_recipes,
};
use crate::admin::handle_authority_check;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::snapshot_builder::{base_names_commit, parse_goal_param};
use crate::tracker_body::{added_amendments, amendment_notices, amendment_refusals, body_revision};
use crate::tracker_ops::{
    check_rev_format, eval_authority, load_issue_for_write, norm_repo, require_pos,
};
use foreman_contract::body::PerformanceObligation;
use foreman_contract::config::ForemanConfig;
use foreman_contract::lint::{Severity, lint_snapshot};
use foreman_contract::planner::state::stale_base_reasons;
use foreman_contract::refine::check_body_choices;
use foreman_contract::sha256::sha256_hex;
use foreman_contract::snapshot::{Issue, Snapshot};
use foreman_protocol::observability::{RefineAttemptSummary, RefineFailureCode, RefineOutcome};
use foreman_protocol::{
    AuthorityAction, AuthorityCheckParams, AuthorityDecisionKind, OpenPrRefinement, RefineAction,
    RefineApplyParams, RefineDraftGap, RefineGapSection, RefineLabelChanges, RefineResult,
    StagingReason,
};
use foreman_store::{IssueRecord, StoreError, format_rfc3339_utc};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

use crate::tracker_body::DetectedAmendment;

pub async fn handle_refine_apply(
    core: &Arc<DaemonCore>,
    p: RefineApplyParams,
) -> ForemandResult<RefineResult> {
    let repo = norm_repo(&p.repo)?;
    require_pos(p.issue, "issue")?;
    validate_open_pr(p.open_pr.as_ref())?;
    let started_at_ms = core.clock.now_utc().timestamp_millis();
    let started = Instant::now();
    let mut published = None;
    let applied = apply_draft(core, &p, &repo, &mut published).await;
    let total_ms = elapsed_ms(started, Instant::now());
    let (outcome, failure_code) = classify(&applied);
    let result = applied.as_ref().ok();
    let attempt = RefineAttemptSummary {
        attempt_id: Uuid::new_v4().to_string(),
        repo,
        issue: p.issue,
        body_revision: result.and_then(|result| result.revision_before.clone()),
        started_at_ms,
        finished_at_ms: started_at_ms.saturating_add_unsigned(total_ms),
        outcome,
        failure_code,
        preview_ms: published.map_or(total_ms, |at| elapsed_ms(started, at)),
        apply_ms: published.map(|at| total_ms.saturating_sub(elapsed_ms(started, at))),
        total_ms,
        dry_run: p.dry_run,
        gap_count: result.map_or(0, |result| result.gaps.len() as u64),
        warning_count: result.map_or(0, |result| result.warnings.len() as u64),
    };
    if let Err(error) = core.store.record_refine_attempt(attempt).await {
        tracing::warn!(issue = p.issue, %error, "could not record a refinement attempt");
    }
    applied
}

fn elapsed_ms(from: Instant, to: Instant) -> u64 {
    u64::try_from(to.saturating_duration_since(from).as_millis()).unwrap_or(u64::MAX)
}

fn classify(applied: &ForemandResult<RefineResult>) -> (RefineOutcome, Option<RefineFailureCode>) {
    use RefineFailureCode as Code;
    let result = match applied {
        Ok(result) => result,
        Err(error) => return (RefineOutcome::Error, Some(error_code(error))),
    };
    let reason = |prefix: &str| result.reasons.iter().any(|text| text.starts_with(prefix));
    let (outcome, code) = match result.action {
        RefineAction::Partial => (RefineOutcome::Partial, Code::LabelWriteFailed),
        RefineAction::Failed => (RefineOutcome::Error, Code::BodyWriteUnconfirmed),
        RefineAction::Refused if reason(DRAFT_UNVERIFIED) => {
            (RefineOutcome::VerifierRejected, Code::DraftUnverified)
        }
        RefineAction::Refused if reason(REVISION_UNVERIFIED) => {
            (RefineOutcome::RefusedConflict, Code::RevisionUnverified)
        }
        RefineAction::Refused if reason(STALE_REVISION) => {
            (RefineOutcome::RefusedConflict, Code::RevisionStale)
        }
        RefineAction::Refused if reason(BASE_UNAVAILABLE) => {
            (RefineOutcome::RefusedIneligible, Code::BaseUnavailable)
        }
        RefineAction::Refused if !result.reasons.is_empty() => {
            (RefineOutcome::RefusedIneligible, Code::IssueIneligible)
        }
        RefineAction::Refused if result.revision_before.is_none() => {
            (RefineOutcome::RefusedGaps, Code::DraftMalformed)
        }
        RefineAction::Refused if result.gaps.iter().any(|gap| gap.rule == "draft-stale") => {
            (RefineOutcome::RefusedGaps, Code::DraftStale)
        }
        RefineAction::Refused if !result.gaps.is_empty() => {
            (RefineOutcome::RefusedGaps, Code::DraftGaps)
        }
        RefineAction::Refused => (RefineOutcome::RefusedGaps, Code::DraftFindings),
        RefineAction::Applied
        | RefineAction::Refreshed
        | RefineAction::DesignDeclared
        | RefineAction::Current => {
            let outcome = if result.dry_run {
                RefineOutcome::DryRunOk
            } else {
                RefineOutcome::Applied
            };
            return (outcome, None);
        }
    };
    (outcome, Some(code))
}

const fn error_code(error: &ForemandError) -> RefineFailureCode {
    match error {
        ForemandError::InvalidParams(_) | ForemandError::Plan(_) => {
            RefineFailureCode::InvalidParams
        }
        ForemandError::InvalidConfig { .. } => RefineFailureCode::InvalidConfig,
        ForemandError::NotFound { .. } | ForemandError::Store(StoreError::NotFound { .. }) => {
            RefineFailureCode::NotFound
        }
        ForemandError::Conflict(_) => RefineFailureCode::Conflict,
        ForemandError::GitHub(_) => RefineFailureCode::GithubError,
        ForemandError::Git(_) => RefineFailureCode::GitError,
        ForemandError::Store(_) => RefineFailureCode::StoreError,
        _ => RefineFailureCode::InternalError,
    }
}

const DRAFT_UNVERIFIED: &str = "draft-unverified: ";
const REVISION_UNVERIFIED: &str = "revision-unverified: ";
const STALE_REVISION: &str = "stale issue body: ";
const BASE_UNAVAILABLE: &str = "default branch SHA unavailable";

async fn apply_draft(
    core: &Arc<DaemonCore>,
    p: &RefineApplyParams,
    repo: &str,
    published: &mut Option<Instant>,
) -> ForemandResult<RefineResult> {
    let expect_rev = check_rev_format(p.expect_revision.as_deref())?;
    resolve_today(core, p.today.as_deref())?;
    let (_repo_rec, config, snapshot, running) = load_snapshot_and_running(core, repo).await?;
    let cfg = config.ok_or_else(no_config)?;
    let base = short_sha(snapshot.default_branch_sha.as_deref());
    let result = empty_refine_result(p.issue, base, p.dry_run);
    let reading = parse_draft(&p.draft_body, cfg.design.is_some());
    let loaded = (&cfg, snapshot, (&running, p.open_pr.as_ref()));
    let request = (p, repo, expect_rev);
    let reviewed =
        review_request(core, request, loaded, &reading, (result.clone(), published)).await;
    let (pr_only, draft) = (core.config.disable_auto_merge, reading.draft.as_ref().ok());
    log_apply(pr_only, draft, reviewed.as_ref().unwrap_or(&result));
    reviewed
}

async fn review_request(
    core: &DaemonCore,
    (p, repo, expect_rev): (&RefineApplyParams, &str, Option<&str>),
    (cfg, mut snapshot, in_flight): (&ForemanConfig, Snapshot, InFlight<'_>),
    reading: &DraftReading,
    (mut result, published): (RefineResult, &mut Option<Instant>),
) -> ForemandResult<RefineResult> {
    if let Some(unverified) = unverified_draft(p) {
        result.reasons.push(unverified);
        return Ok(result);
    }
    if let Some(outside) = check_goal_scope(&snapshot, p.goal.as_ref(), p.issue)? {
        result.reasons.push(outside);
        return Ok(result);
    }
    let goal = parse_goal_param(p.goal.as_ref())?;
    if let Some(prior) = snapshot.issues.iter().find(|i| i.number == p.issue)
        && let Some(excluded) =
            core.excluded_issue_reason(repo, prior.number, &prior.labels, goal.as_ref())
    {
        result.reasons.push(excluded);
        return Ok(result);
    }

    let design_gaps = design_needed_gaps(core, repo, p.issue, cfg, &reading.design_needed).await?;
    let prior = snapshot.issues.iter().find(|i| i.number == p.issue);
    let draft = match &reading.draft {
        Ok(draft) => draft,
        Err(findings) => {
            result.gaps = design_gaps;
            record_gap_findings(&mut result);
            extend_unique(&mut result.findings, findings.iter().cloned());
            extend_unique(&mut result.findings, reading.open_question.clone());
            if let Some(prior) = prior {
                extend_unique(&mut result.findings, reading.changed_read_only(&prior.body));
            }
            return Ok(result);
        }
    };
    result.reasons = issue_refusal(prior, in_flight, &snapshot, Some(cfg), true);
    let Some(prior) = prior.filter(|_| result.reasons.is_empty()) else {
        return Ok(result);
    };

    let (live_rec, live_meta) = load_issue_for_write(core, repo, p.issue, p.dry_run).await?;
    if let Some(excluded) =
        check_live_record_exclusion(core, &live_rec, live_meta.as_ref(), goal.as_ref())
    {
        result.reasons.push(excluded);
        return Ok(result);
    }
    if let Some(reason) = check_live_revision(&live_rec.body, expect_rev, &mut result) {
        result.reasons.push(reason);
        return Ok(result);
    }
    let live_issue = live_rec
        .state
        .eq_ignore_ascii_case("open")
        .then(|| apply_live_record_to_snapshot_issue(prior, &live_rec));
    result.reasons = issue_refusal(live_issue.as_ref(), in_flight, &snapshot, Some(cfg), true);
    let Some(live_issue) = live_issue.filter(|_| result.reasons.is_empty()) else {
        return Ok(result);
    };

    let review = ApplyReview {
        core,
        snapshot: &mut snapshot,
        cfg,
        draft,
        goal: goal.as_ref(),
        open_pr: p.open_pr.as_ref(),
        validate_visual: p.validate_visual,
        published,
    };
    result.findings = reading.changed_read_only(&live_issue.body);
    extend_unique(&mut result.findings, reading.open_question.clone());
    review.run(live_issue, live_rec, design_gaps, result).await
}

/// Only a PR-only host can run `foreman-coordinatord`, whose applies look like interactive ones.
const fn coordinator_route(pr_only: bool) -> &'static str {
    if pr_only {
        "unattributed"
    } else {
        "interactive_roles"
    }
}

fn log_apply(pr_only: bool, draft: Option<&ParsedDraft>, result: &RefineResult) {
    let touches = draft.map_or(&[][..], |draft| &draft.lane.touches);
    let reads = draft.and_then(|draft| draft.lane.reads.as_ref());
    let scope = touch_scope(touches);
    tracing::info!(
        target: "foremand::refine",
        coordinator_route = coordinator_route(pr_only),
        issue = result.issue,
        dry_run = result.dry_run,
        refinement_path = draft
            .and_then(|draft| refinement_path(&draft.bullets))
            .unwrap_or("unknown"),
        parse_failed = draft.is_none(),
        touches_count = touches.len(),
        unique_touch_files = scope.files,
        touched_crates_count = scope.crates,
        scope_fanout_triggered = scope.fans_out(),
        reads_count = reads.map_or(0, Vec::len),
        gaps_count = result.gaps.len(),
        findings_count = result.findings.len(),
        applied = result.action == RefineAction::Applied,
        "reviewed a draft"
    );
}

fn unverified_draft(p: &RefineApplyParams) -> Option<String> {
    let Some(verified) = p.verified_sha256.as_deref() else {
        return (!p.dry_run).then(|| {
            format!("{DRAFT_UNVERIFIED}live apply requires the verified draft's SHA-256")
        });
    };
    let received = sha256_hex(p.draft_body.as_bytes());
    if verified != received {
        return Some(format!(
            "{DRAFT_UNVERIFIED}verified SHA-256 {verified} does not match draft {received}"
        ));
    }
    (!p.dry_run && p.expect_revision.is_none()).then(|| {
        format!("{REVISION_UNVERIFIED}live apply requires the expected issue body revision")
    })
}

struct ApplyReview<'a> {
    core: &'a DaemonCore,
    snapshot: &'a mut Snapshot,
    cfg: &'a ForemanConfig,
    draft: &'a ParsedDraft,
    goal: Option<&'a foreman_contract::goal::GoalInput>,
    open_pr: Option<&'a OpenPrRefinement>,
    validate_visual: bool,
    /// Set when the attempt starts to write to GitHub.
    published: &'a mut Option<Instant>,
}

impl ApplyReview<'_> {
    async fn run(
        mut self,
        live_issue: Issue,
        live_rec: IssueRecord,
        design_gaps: Vec<RefineDraftGap>,
        mut result: RefineResult,
    ) -> ForemandResult<RefineResult> {
        if !is_lane_base(&result.base) {
            result.reasons.push(BASE_UNAVAILABLE.to_owned());
            return Ok(result);
        }
        let repo = live_rec.repo.as_str();
        let visual_gaps = self
            .visual_gaps(&live_issue, design_gaps.is_empty())
            .await?;
        result.gaps = design_gaps;
        let policy = self.cfg.visual_qa.as_ref();
        let evidence = self.snapshot.visual_evidence.as_ref();
        let owns = |path: &str| {
            let dir = policy.map(|policy| policy.scenario_dir.as_str());
            dir.is_some_and(|dir| is_owned_design(path, dir, live_issue.number, evidence))
        };
        let bug = is_bug(live_issue.issue_type.as_deref());
        let structural = draft_structural_gaps(self.draft, bug, policy, &owns);
        result.gaps.extend(structural);
        result.gaps.extend(visual_gaps);
        result.gaps.extend(production_effects_gap(
            &self.draft.lane.touches,
            &live_issue.body,
            &self.cfg.lanes.production_effect_paths,
        ));
        if let Some(policy) = policy {
            let touches = &self.draft.lane.touches;
            result.gaps.extend(acceptance_scope_gaps(touches, policy));
            result.warnings.extend(allowlist_warning(touches));
            if self.validate_visual {
                let issue = live_issue.number;
                let warnings = screen_warnings(self.core, self.snapshot, touches, policy, issue);
                result.warnings.extend(warnings.await);
            }
        }
        if let Some(gap) = self.stale_draft(&result.base).await {
            result.gaps.push(gap);
        }
        match lane_path_gaps(self.core, self.snapshot, self.draft, &result.base).await {
            Ok((gaps, warnings)) => {
                extend_unique(&mut result.gaps, gaps);
                extend_unique(&mut result.warnings, warnings);
            }
            Err(error) => result.warnings.push(format!(
                "lane-path-unverified: cannot read the tree at {}: {error}",
                result.base
            )),
        }
        result.warnings.extend(preflight_warnings(
            self.draft,
            &live_issue.body,
            &self.cfg.lanes,
        ));
        validate_staging(
            self.core,
            repo,
            live_rec.number,
            self.draft.lane.performance.as_deref().unwrap_or_default(),
            &mut result,
        )
        .await?;

        let edit = self.prepare_edit(&live_issue, &mut result).await?;
        record_gap_findings(&mut result);
        let Some(edit) = edit else {
            return Ok(result);
        };
        if !result.dry_run {
            let reasons = self.open_pr_refusal(&live_rec).await?;
            if !reasons.is_empty() {
                return Ok(refused_recheck(result, reasons));
            }
        }
        result.action = RefineAction::Applied;
        if !result.dry_run {
            *self.published = Some(Instant::now());
            publish_apply(self.core, live_rec, edit, self.goal, &mut result).await?;
        }
        Ok(result)
    }

    async fn open_pr_refusal(&self, issue: &IssueRecord) -> ForemandResult<Vec<String>> {
        let Some(target) = self.open_pr else {
            return Ok(Vec::new());
        };
        live_open_pr_refusal(self.core, issue, self.cfg, target).await
    }

    async fn visual_gaps(
        &mut self,
        live_issue: &Issue,
        check_design: bool,
    ) -> ForemandResult<Vec<RefineDraftGap>> {
        let Some(policy) = self.cfg.visual_qa.as_ref().filter(|_| self.validate_visual) else {
            return Ok(Vec::new());
        };
        let issue = live_issue.number;
        let declared = &self.draft.declared;
        let mut gaps: Vec<_> = missing_design_scenarios(
            self.core,
            self.snapshot,
            &policy.scenario_dir,
            issue,
            declared,
        )
        .await?
        .into_iter()
        .map(|path| visual_draft_gap("visual-design-undeclared", path))
        .collect();
        let touches = &self.draft.lane.touches;
        let acceptance = visual_acceptance_inputs(touches, policy);
        let required = visual_required_recipes(touches, policy);
        if !declared.is_empty() {
            hydrate_visual_evidence(
                self.core,
                self.snapshot,
                &policy.scenario_dir,
                declared,
                &required,
            )
            .await?;
        } else if required.is_empty() || acceptance.len() == touches.len() {
            return Ok(gaps);
        }
        gaps.extend(visual_evidence_gaps(
            self.snapshot.visual_evidence.as_ref(),
            declared,
            issue,
            acceptance.is_empty().then_some(&required),
        ));
        let repo = &self.snapshot.repo;
        if check_design
            && self.cfg.design.is_some()
            && !is_bug(live_issue.issue_type.as_deref())
            && let Some(evidence) = &self.snapshot.visual_evidence
            && !design_issue_exists(self.core, repo, issue).await?
        {
            gaps.extend(design_extension_gaps(
                self.draft, live_issue, policy, evidence, repo,
            ));
        }
        Ok(gaps)
    }

    async fn stale_draft(&mut self, current_base: &str) -> Option<RefineDraftGap> {
        let base = &self.draft.lane.base;
        let head = self.snapshot.default_branch_sha.as_deref();
        if head.is_some_and(|head| base_names_commit(base, head)) {
            return None;
        }
        if let Err(error) =
            ensure_comparison(self.core, self.snapshot, &self.draft.lane, self.cfg).await
        {
            tracing::warn!(repo = %self.snapshot.repo, %base, head = current_base, %error, "lane base comparison unavailable");
        }
        if !has_comparison(self.snapshot, base) {
            return Some(stale_gap(format!(
                "draft stale: lane base freshness comparison unavailable for {base} against {current_base}; re-draft or compare live"
            )));
        }
        let stale = stale_base_reasons(self.snapshot, &self.draft.lane, Some(self.cfg));
        (!stale.is_empty())
            .then(|| stale_gap(format!("draft stale: {}; re-draft", stale.join("; "))))
    }

    async fn prepare_edit(
        &self,
        live_issue: &Issue,
        result: &mut RefineResult,
    ) -> ForemandResult<Option<ApplyEdit>> {
        let draft = self.draft;
        let Some(choices) = check_body_choices(
            &live_issue.body,
            draft,
            &mut result.findings,
            &mut result.gaps,
        ) else {
            return Ok(None);
        };
        let refreshed_at = format_rfc3339_utc(self.core.clock.now_unix());
        let merged = merge_draft_into_body(&live_issue.body, draft, &result.base, &refreshed_at);
        let MergedDraft {
            body,
            changes,
            skipped,
            refused,
            decisions,
        } = match merged {
            Err(error) if is_refused(result) => {
                result.findings.push(error.to_string());
                return Ok(None);
            }
            merged => merged?,
        };
        result.findings.extend(refused);
        let gaps = coverage_gaps(&body, &draft.own_choices, &draft.lane, &body);
        extend_unique(&mut result.gaps, gaps);

        let amendments = added_amendments(&live_issue.body, &body);
        if !amendments.is_empty() {
            let auth = eval_authority(
                self.core,
                &self.snapshot.repo,
                AuthorityAction::ScopeAmendment,
                Some(live_issue.number),
                None,
            )
            .await?;
            result.gaps.extend(
                amendment_refusals(&amendments, Some(&auth))
                    .into_iter()
                    .map(|message| RefineDraftGap {
                        section: RefineGapSection::ChoicesMade,
                        rule: "scope-amendment-unauthorized".to_owned(),
                        message,
                    }),
            );
        }

        let labels = ready_labels(live_issue);
        edited_lint(self.snapshot, live_issue, &body, labels.as_deref(), result);
        if is_refused(result) {
            return Ok(None);
        }
        result.refreshed_at = Some(refreshed_at);
        result.revision_after = Some(body_revision(&body));
        result.choices = choices;
        result.decisions = Some(decisions);
        result.changes = changes;
        if draft.has_decisions {
            result.dropped.push("Decisions".to_owned());
        }
        result
            .dropped
            .extend(skipped.into_iter().map(|h| format!("Decision: {h}")));
        if draft.has_open_questions {
            result.dropped.push("Open questions".to_owned());
        }
        let promote = labels.is_some();
        if promote {
            result.labels = RefineLabelChanges {
                add: vec!["spec: ready".to_owned()],
                remove: vec!["spec: draft".to_owned()],
            };
        }
        Ok(Some(ApplyEdit {
            body,
            amendments,
            promote,
        }))
    }
}

fn refused_recheck(planned: RefineResult, reasons: Vec<String>) -> RefineResult {
    RefineResult {
        reasons,
        revision_before: planned.revision_before,
        warnings: planned.warnings,
        ..empty_refine_result(planned.issue, planned.base, planned.dry_run)
    }
}

fn stale_gap(message: String) -> RefineDraftGap {
    RefineDraftGap {
        section: RefineGapSection::Foreman,
        rule: "draft-stale".to_owned(),
        message,
    }
}

fn is_refused(result: &RefineResult) -> bool {
    !(result.gaps.is_empty() && result.findings.is_empty())
}

fn ready_labels(issue: &Issue) -> Option<Vec<String>> {
    has_spec_label(&issue.labels, "spec: draft").then(|| {
        let mut labels: Vec<_> = issue
            .labels
            .iter()
            .filter(|lbl| !lbl.eq_ignore_ascii_case("spec: draft"))
            .cloned()
            .collect();
        if !has_spec_label(&labels, "spec: ready") {
            labels.push("spec: ready".to_owned());
        }
        labels
    })
}

fn edited_lint(
    snapshot: &Snapshot,
    issue: &Issue,
    body: &str,
    labels: Option<&[String]>,
    result: &mut RefineResult,
) {
    let mut patched_issue = issue.clone();
    patched_issue.body = body.to_owned();
    if let Some(labels) = labels {
        patched_issue.labels = labels.to_vec();
    }
    let snapshot = replace_issue_in_snapshot(snapshot, &patched_issue);
    let subject = format!("#{}", issue.number);
    for finding in lint_snapshot(&snapshot, None).findings {
        let list = match finding.severity {
            _ if finding.subject != subject => continue,
            Severity::Error => &mut result.findings,
            Severity::Warning => &mut result.warnings,
        };
        let text = format!("{}: {}", finding.rule.as_str(), finding.message);
        extend_unique(list, [text]);
    }
}

struct ApplyEdit {
    body: String,
    amendments: Vec<DetectedAmendment>,
    promote: bool,
}

async fn publish_apply(
    core: &DaemonCore,
    mut issue: IssueRecord,
    edit: ApplyEdit,
    goal: Option<&foreman_contract::goal::GoalInput>,
    result: &mut RefineResult,
) -> ForemandResult<()> {
    let repo = issue.repo.clone();
    let github = GitHubGateway::for_repo(core, &repo)?;
    let Some(labels_complete) = publish_body(core, &github, &mut issue, edit.body, result).await?
    else {
        return Ok(());
    };
    result.founder_notices = amendment_notices(&repo, issue.number, &edit.amendments);
    if edit.promote {
        promote_labels(core, &github, issue, (goal, labels_complete), result).await?;
    }
    Ok(())
}

async fn validate_staging(
    core: &DaemonCore,
    repo: &str,
    issue: u64,
    obligations: &[PerformanceObligation],
    result: &mut RefineResult,
) -> ForemandResult<()> {
    for ob in obligations {
        if ob.pre_arm != "staged" {
            continue;
        }
        let reason_enum = ob
            .staged
            .as_ref()
            .and_then(|s| s.reason.as_deref())
            .and_then(|r| r.parse::<StagingReason>().ok());
        match reason_enum {
            None => result.gaps.push(RefineDraftGap {
                section: RefineGapSection::Foreman,
                rule: "performance-grant-missing".to_owned(),
                message: format!(
                    "performance-grant-missing: {}: invalid or missing staging reason",
                    ob.id
                ),
            }),
            Some(sr) => {
                let auth = handle_authority_check(
                    core,
                    AuthorityCheckParams {
                        repo: repo.to_owned(),
                        action: AuthorityAction::StagedVerification,
                        subject: Some(issue),
                        destination: None,
                        environment: None,
                        workload: None,
                        staging_reason: Some(sr),
                    },
                )
                .await?;
                if auth.decision != AuthorityDecisionKind::Allow || auth.grant_id.is_none() {
                    let detail = auth
                        .reasons
                        .iter()
                        .map(|r| r.reason.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    result.gaps.push(RefineDraftGap {
                        section: RefineGapSection::Foreman,
                        rule: "performance-grant-missing".to_owned(),
                        message: format!(
                            "performance-grant-missing: {}: {}",
                            ob.id,
                            if detail.is_empty() {
                                "no covering grant"
                            } else {
                                detail.as_str()
                            }
                        ),
                    });
                } else {
                    result.warnings.push(format!(
                        "performance staging {}: grant {} revision {}",
                        ob.id,
                        auth.grant_id.as_deref().unwrap_or(""),
                        auth.policy_revision
                    ));
                }
            }
        }
    }

    Ok(())
}
