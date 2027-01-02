use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, Utc};
use foreman_contract::config::ForemanConfig;
use foreman_contract::goal::{
    ClosedGoalSelection, Expression, GoalInput, effective_goal, offline_goal_closure_review,
    resolve_goal, resolve_goal_including_closed, under_only_roots,
};
use foreman_contract::planner::{GoalOutcome, Plan};
use foreman_contract::snapshot::{BaseComparison, MainCommit, Snapshot};
use foreman_contract::{GOAL_CLOSURE_CANDIDATE_LIMIT, GoalClosureReview, goal_closure_review};
use foreman_git::RepoSlug;
use foreman_github::GitHubError;
use foreman_protocol::{LaneState, MergeableLocal};
use foreman_store::snapshots::{RepoPlanRows, RepoSnapshot};
use foreman_store::{
    GLOBAL_EVENT_REPO, IssueRecord, IssueRelation, LaneRecord, LateConflictDisarmRecord,
    NoticeRecord, PullRecord, RepoRecord, can_transition_lane_state,
};

use super::reconcile_guide::reconcile_action_entry;
use super::{DaemonCore, ReconcileAction, ReconcileResult, canonical_repo_key};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, RepoCatalog};
use crate::scheduler::is_coding_lane_state;
use crate::sidecar::{PrAttentionTimestamp, main_commits_from_stored};
use crate::snapshot_builder::{
    ComputedRepoPlan, RelationCompleteness, RepoPlanInput, SnapshotInput, build_snapshot,
    build_snapshot_with_config, compute_repo_plan, extract_failed_check_names, summarize_reviews,
};
use crate::tracker_body::body_revision;

#[derive(Debug, Clone, Copy)]
pub(crate) enum AdmissionTrigger {
    Plan,
    Bootstrap,
    EventsWake,
}

impl AdmissionTrigger {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Bootstrap => "bootstrap",
            Self::EventsWake => "events_wake",
        }
    }
}

/// A change to the drafts one coordinator session has in flight.
pub(crate) enum RefinementProgress {
    Listed(BTreeSet<u64>),
    Drafting(u64),
    Settled(u64),
}

/// What the daemon has observed of each coordinator session, for admission evidence only.
#[derive(Default)]
pub(super) struct AdmissionSessions {
    last_goal: HashMap<String, Option<GoalInput>>,
    refinements: HashMap<String, BTreeSet<u64>>,
    empty_expiries: HashMap<String, u32>,
}

struct WaitInputs {
    now_unix: i64,
    active_lanes: usize,
    quota_reset_unix: Option<i64>,
    refinable: bool,
    empty_expiries: u32,
}

/// Mirrors the coordinator skill's "Bounded wait" rules, in the same order.
fn recommended_wait_secs(inputs: &WaitInputs) -> u64 {
    let quota_wait = (inputs.quota_reset_unix)
        .and_then(|reset| u64::try_from(reset.saturating_sub(inputs.now_unix)).ok())
        .filter(|secs| *secs > 0);
    if inputs.active_lanes > 0 {
        600
    } else if let Some(secs) = quota_wait {
        secs.clamp(30, 600)
    } else if inputs.refinable {
        (30 << inputs.empty_expiries.min(4)).min(300)
    } else {
        600
    }
}

fn admission_session(repo: &str, goal: Option<&GoalInput>) -> String {
    let repo = canonical_repo_key(repo);
    match goal {
        Some(goal) => format!("{repo} {}", serde_json::json!(goal.goal)),
        None => repo,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AdmissionEvidence {
    eligible: Vec<u64>,
    refinable: bool,
    occupied_slots: usize,
    hold_reason: String,
}

impl AdmissionEvidence {
    fn new(plan: &Plan, exhausted: &HashSet<u64>) -> Self {
        let scope = plan.scope.as_ref().map(effective_goal);
        let in_scope = |number: &u64| scope.as_ref().is_none_or(|scope| scope.contains(number));
        let eligible: BTreeSet<u64> = (plan.ready.iter().map(|item| item.number))
            .chain(plan.refinable.iter().map(|item| item.number))
            .chain(plan.refine_ahead_candidates.iter().map(|item| item.number))
            .filter(in_scope)
            .collect();
        let held: BTreeSet<&str> = (plan.ready.iter().map(|item| (item.number, &item.reasons)))
            .chain((plan.paused_refinable.iter()).map(|item| (item.number, &item.reasons)))
            .filter(|(number, _)| in_scope(number))
            .flat_map(|(_, reasons)| reasons.iter().map(String::as_str))
            .collect();
        let hold_reason = if plan.paused {
            "paused".to_owned()
        } else if !held.is_empty() {
            Vec::from_iter(held).join("; ")
        } else if !plan.batch.is_empty() {
            "none".to_owned()
        } else if eligible.is_empty() {
            "no eligible work".to_owned()
        } else if eligible.iter().all(|number| exhausted.contains(number)) {
            "refinement exhausted".to_owned()
        } else {
            "awaiting refinement".to_owned()
        };
        Self {
            eligible: eligible.into_iter().collect(),
            refinable: !plan.paused
                && (plan.refinable.iter())
                    .any(|item| in_scope(&item.number) && !exhausted.contains(&item.number)),
            occupied_slots: (plan.running.iter())
                .filter(|item| item.issue.is_some())
                .count(),
            hold_reason,
        }
    }
}

pub(crate) struct LoadedRepoState {
    pub issues: Vec<IssueRecord>,
    pub relations: Vec<IssueRelation>,
    pub pulls: Vec<PullRecord>,
    pub lanes: Vec<LaneRecord>,
    pub pr_files: HashMap<u64, Vec<String>>,
    pub pr_timestamps: HashMap<u64, PrAttentionTimestamp>,
    pub base_comparisons: HashMap<String, BaseComparison>,
    pub main_commits: Option<Vec<MainCommit>>,
    pub late_conflict_disarms: BTreeMap<u64, LateConflictDisarmRecord>,
    pub relation_completeness: RelationCompleteness,
    pub repo_catalog: Option<RepoCatalog>,
    pub repo_catalog_fresh: bool,
    pub now_utc: DateTime<Utc>,
    pub reviewer_app_id: Option<u64>,
}

#[derive(Default)]
pub(crate) struct RepoCatalogCache {
    next_generation: u64,
    entries: HashMap<String, CachedRepoCatalog>,
}

struct CachedRepoCatalog {
    generation: u64,
    published_generation: Option<u64>,
    catalog: Option<RepoCatalog>,
}

impl RepoCatalogCache {
    /// The last published catalog, and whether no newer refresh has started since.
    fn snapshot(&self, key: &str) -> (Option<RepoCatalog>, bool) {
        self.entries.get(key).map_or((None, false), |entry| {
            let is_fresh = entry.published_generation == Some(entry.generation);
            (entry.catalog.clone(), is_fresh)
        })
    }

    fn set(&mut self, key: String, catalog: Option<RepoCatalog>) {
        let generation = self.next_generation.wrapping_add(1);
        self.next_generation = generation;
        match catalog {
            Some(catalog) => {
                self.entries.insert(
                    key,
                    CachedRepoCatalog {
                        generation,
                        published_generation: Some(generation),
                        catalog: Some(catalog),
                    },
                );
            }
            None => {
                self.entries.remove(&key);
            }
        }
    }

    fn begin(&mut self, key: String) -> u64 {
        let generation = self.next_generation.wrapping_add(1);
        self.next_generation = generation;
        let entry = self.entries.entry(key).or_insert(CachedRepoCatalog {
            generation,
            published_generation: None,
            catalog: None,
        });
        entry.generation = generation;
        generation
    }

    fn publish(&mut self, key: &str, generation: u64, catalog: Option<RepoCatalog>) -> bool {
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        entry.published_generation = Some(generation);
        entry.catalog = catalog;
        true
    }
}

impl LoadedRepoState {
    /// Whether the catalog may authorize arming: usable for `default_branch`, with no newer
    /// refresh started when this state was loaded.
    pub(crate) fn catalog_authorizes_arming(&self, default_branch: &str) -> bool {
        self.repo_catalog_fresh
            && (self.repo_catalog.as_ref())
                .is_some_and(|catalog| catalog.usable_for(default_branch))
    }

    pub(crate) fn build_snapshot(&self, repo: &RepoRecord) -> Snapshot {
        build_snapshot(self.snapshot_input(repo))
    }

    pub(crate) fn build_snapshot_with_config(
        &self,
        repo: &RepoRecord,
        config: Option<&ForemanConfig>,
    ) -> Snapshot {
        build_snapshot_with_config(self.snapshot_input(repo), config)
    }

    fn snapshot_input<'a>(&'a self, repo: &'a RepoRecord) -> SnapshotInput<'a> {
        SnapshotInput {
            repo,
            issues: &self.issues,
            relations: &self.relations,
            pulls: &self.pulls,
            pr_files: &self.pr_files,
            base_comparisons: (!self.base_comparisons.is_empty()).then_some(&self.base_comparisons),
            main_commits: self.main_commits.as_deref(),
            relation_completeness: self.relation_completeness,
            now_utc: self.now_utc,
            catalog: self.repo_catalog.as_ref(),
            reviewer_app_id: self.reviewer_app_id,
        }
    }

    pub(crate) fn plan(
        &self,
        repo: &RepoRecord,
        goal: Option<&GoalInput>,
        exclude_issues: Option<&HashSet<u64>>,
        today: Option<&str>,
    ) -> ForemandResult<ComputedRepoPlan> {
        compute_repo_plan(RepoPlanInput {
            repo,
            issues: &self.issues,
            relations: &self.relations,
            pulls: &self.pulls,
            pr_files: &self.pr_files,
            pr_timestamps: &self.pr_timestamps,
            base_comparisons: (!self.base_comparisons.is_empty()).then_some(&self.base_comparisons),
            main_commits: self.main_commits.as_deref(),
            lanes: &self.lanes,
            late_conflict_disarms: &self.late_conflict_disarms,
            goal,
            exclude_issues,
            today_override: today,
            now_utc: self.now_utc,
            relation_completeness: self.relation_completeness,
            repo_catalog: self.repo_catalog.as_ref(),
            reviewer_app_id: self.reviewer_app_id,
        })
    }

    pub(crate) fn reconcile_rows(
        &self,
        repo: &RepoRecord,
        goal: Option<&GoalInput>,
        scoped_descendants: &BTreeSet<u64>,
        excluded_issues: HashSet<u64>,
    ) -> ForemandResult<ReconcileRows<'_>> {
        let issues = if let Some(goal) = goal {
            let snapshot = self.build_snapshot(repo);
            let roots = under_only_roots(&goal.goal);
            let scope = if roots.is_some() {
                resolve_goal(&snapshot, goal)
            } else {
                resolve_goal_including_closed(&snapshot, goal)
            }
            .map_err(|e| ForemandError::Plan(e.to_string()))?;
            let mut issues = effective_goal(&scope);
            if let Some(roots) = roots {
                issues.extend(roots);
                issues.extend(scoped_descendants.iter().copied());
            }
            Some(issues)
        } else {
            None
        };
        Ok(ReconcileRows {
            issues,
            excluded: excluded_issues,
            pulls: &self.pulls,
            lanes: &self.lanes,
            reviewer_app_id: self.reviewer_app_id,
        })
    }
}

#[derive(Default)]
struct GoalOverrides {
    labels: HashSet<String>,
    issues: HashSet<u64>,
}

fn positive_goal_overrides(goal: Option<&GoalInput>) -> GoalOverrides {
    fn walk(expr: &Expression, negated: bool, out: &mut GoalOverrides) {
        match expr {
            Expression::Not(inner) => walk(inner, !negated, out),
            Expression::All(children) | Expression::Any(children) => {
                for child in children {
                    walk(child, negated, out);
                }
            }
            Expression::Label(label) if !negated => {
                out.labels.insert(label.to_ascii_lowercase());
            }
            Expression::Issue(number) if !negated => {
                out.issues.insert(*number);
            }
            _ => {}
        }
    }
    let mut out = GoalOverrides::default();
    if let Some(goal) = goal {
        walk(&goal.goal.select, false, &mut out);
    }
    out
}

/// Effective `default_exclude_labels` policy for one `(repo, goal)` evaluation, computed in a
/// single pass over the goal AST.
pub(crate) struct LabelExclusionPolicy {
    labels: Vec<String>,
    overridden_issues: HashSet<u64>,
}

impl LabelExclusionPolicy {
    pub(crate) fn labels(&self) -> &[String] {
        &self.labels
    }

    pub(crate) fn into_labels(self) -> Vec<String> {
        self.labels
    }

    fn matching_label(&self, issue: u64, labels: &[String]) -> Option<&str> {
        if self.labels.is_empty() || self.overridden_issues.contains(&issue) {
            return None;
        }
        self.labels
            .iter()
            .find(|target| labels.iter().any(|lbl| lbl.eq_ignore_ascii_case(target)))
            .map(String::as_str)
    }

    pub(crate) fn reason_for(&self, issue: u64, labels: &[String]) -> Option<String> {
        self.matching_label(issue, labels)
            .map(|label| format!("#{issue} is excluded by default_exclude_labels (`{label}`)"))
    }

    pub(crate) fn excluded_numbers<'a>(
        &self,
        issues: impl IntoIterator<Item = (u64, &'a [String])>,
    ) -> HashSet<u64> {
        if self.labels.is_empty() {
            return HashSet::new();
        }
        issues
            .into_iter()
            .filter(|(number, labels)| self.matching_label(*number, labels).is_some())
            .map(|(number, _)| number)
            .collect()
    }
}

#[derive(Default)]
pub(super) struct RelationStates {
    completeness: HashMap<String, RelationCompleteness>,
    following_up: HashSet<String>,
}

pub(crate) struct RelationFollowUp<'a> {
    core: &'a DaemonCore,
    repo: String,
}

impl Drop for RelationFollowUp<'_> {
    fn drop(&mut self) {
        self.core
            .relations
            .send_if_modified(|relations| relations.following_up.remove(&self.repo));
    }
}

impl DaemonCore {
    pub(crate) fn label_exclusion_policy(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
    ) -> LabelExclusionPolicy {
        let configured = self.config.default_exclude_labels_for(repo);
        if configured.is_empty() {
            return LabelExclusionPolicy {
                labels: Vec::new(),
                overridden_issues: HashSet::new(),
            };
        }
        let overrides = positive_goal_overrides(goal);
        let labels = configured
            .into_iter()
            .filter(|label| !overrides.labels.contains(&label.to_ascii_lowercase()))
            .collect();
        LabelExclusionPolicy {
            labels,
            overridden_issues: overrides.issues,
        }
    }

    /// Active `default_exclude_labels` for `repo` after removing labels explicitly selected by `goal`.
    pub(crate) fn effective_exclude_labels(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
    ) -> Vec<String> {
        self.label_exclusion_policy(repo, goal).into_labels()
    }

    /// Returns a human-readable refusal reason if `issue` carries an active excluded label not
    /// explicitly overridden by `--issue <N>` or `--label <L>` in `goal`.
    pub(crate) fn excluded_issue_reason(
        &self,
        repo: &str,
        issue: u64,
        labels: &[String],
        goal: Option<&GoalInput>,
    ) -> Option<String> {
        self.label_exclusion_policy(repo, goal)
            .reason_for(issue, labels)
    }

    /// Verifies live GitHub labels for `issues` whenever `default_exclude_labels` is active for
    /// `repo` (after `goal` overrides). Fails closed when GitHub access is unavailable.
    pub(crate) async fn check_live_exclude_labels(
        &self,
        repo: &str,
        issues: &[u64],
        goal: Option<&GoalInput>,
    ) -> ForemandResult<()> {
        let policy = self.label_exclusion_policy(repo, goal);
        if policy.labels().is_empty() {
            return Ok(());
        }
        let to_check: Vec<u64> = issues
            .iter()
            .copied()
            .filter(|number| !policy.overridden_issues.contains(number))
            .collect();
        if to_check.is_empty() {
            return Ok(());
        }
        let github = GitHubGateway::for_repo(self, repo)?;
        for number in to_check {
            let live = github.live_issue(number).await?;
            if !live.labels_complete {
                return Err(ForemandError::OutsideGoal(format!(
                    "#{number} labels are incomplete on GitHub; cannot verify default_exclude_labels"
                )));
            }
            if let Some(reason) = policy.reason_for(number, &live.labels) {
                return Err(ForemandError::OutsideGoal(reason));
            }
        }
        Ok(())
    }

    pub(crate) fn excluded_issue_numbers(
        &self,
        repo: &str,
        issues: &[IssueRecord],
        goal: Option<&GoalInput>,
    ) -> HashSet<u64> {
        self.label_exclusion_policy(repo, goal)
            .excluded_numbers(issues.iter().map(|i| (i.number, i.labels.as_slice())))
    }
    pub fn relation_completeness(&self, repo: &str) -> RelationCompleteness {
        let key = canonical_repo_key(repo);
        let relations = self.relations.borrow();
        relations
            .completeness
            .get(&key)
            .copied()
            .unwrap_or_default()
    }

    /// Returns the last published repository catalog, which a refresh in flight may be about to
    /// replace. It does not authorize arming.
    pub fn repo_catalog(&self, repo: &str) -> Option<RepoCatalog> {
        self.repo_catalog_snapshot(repo).0
    }

    fn repo_catalog_snapshot(&self, repo: &str) -> (Option<RepoCatalog>, bool) {
        let key = canonical_repo_key(repo);
        self.repo_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot(&key)
    }

    /// Replaces the in-memory repository catalog cache entry for `repo`.
    pub fn set_repo_catalog(&self, repo: &str, catalog: Option<RepoCatalog>) {
        let key = canonical_repo_key(repo);
        self.repo_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set(key, catalog);
    }

    /// Fetches the live catalog for `repo_rec.default_branch` and publishes it only if no newer
    /// refresh started meanwhile. Until then planning keeps the previous catalog. A failed read
    /// clears it, and a superseded one changes nothing.
    pub(crate) async fn refresh_repo_catalog(
        &self,
        repo_rec: &RepoRecord,
    ) -> ForemandResult<RepoCatalog> {
        let github = GitHubGateway::for_repo(self, &repo_rec.repo)?;
        let generation = self
            .repo_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin(canonical_repo_key(&repo_rec.repo));
        let result = github.repo_catalog(&repo_rec.default_branch).await;
        match result {
            Ok(catalog) => {
                let published = self
                    .repo_catalog
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .publish(
                        &canonical_repo_key(&repo_rec.repo),
                        generation,
                        Some(catalog.clone()),
                    );
                if !published {
                    return Err(ForemandError::Plan(
                        "repo-catalog-unavailable: repository catalog refresh was superseded"
                            .into(),
                    ));
                }
                Ok(catalog)
            }
            Err(error) => {
                self.repo_catalog
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .publish(&canonical_repo_key(&repo_rec.repo), generation, None);
                Err(error)
            }
        }
    }

    /// Requires a complete live catalog matching `repo_rec.default_branch`, refreshing it from
    /// GitHub when a tracker write client is configured or failing closed otherwise.
    pub(crate) async fn require_live_repo_catalog(
        &self,
        repo_rec: &RepoRecord,
    ) -> ForemandResult<RepoCatalog> {
        let catalog = if self.tracker_write().is_some() {
            self.refresh_repo_catalog(repo_rec).await.map_err(|error| {
                ForemandError::Plan(format!(
                    "repo-catalog-unavailable: repository catalog read failed: {error}"
                ))
            })?
        } else {
            self.repo_catalog(&repo_rec.repo).ok_or_else(|| {
                ForemandError::Plan(format!(
                    "repo-catalog-unavailable: repository catalog metadata is unavailable for {}",
                    repo_rec.repo
                ))
            })?
        };
        if catalog.usable_for(&repo_rec.default_branch) {
            Ok(catalog)
        } else if !catalog.is_complete() {
            Err(ForemandError::Plan(format!(
                "repo-catalog-unavailable: repository catalog metadata for {} on {} is incomplete",
                repo_rec.repo, repo_rec.default_branch
            )))
        } else {
            Err(ForemandError::Plan(format!(
                "repo-catalog-unavailable: repository catalog metadata for {} is bound to {} not {}",
                repo_rec.repo, catalog.default_branch, repo_rec.default_branch
            )))
        }
    }

    pub fn set_relation_completeness(&self, repo: &str, completeness: RelationCompleteness) {
        let key = canonical_repo_key(repo);
        self.relations.send_modify(|relations| {
            relations.completeness.insert(key, completeness);
        });
    }

    /// Withdraws completeness while a sync reads the relations of issues that opened during it.
    /// Goal-scoped reads wait until the result is dropped.
    pub(crate) fn begin_relation_follow_up(&self, repo: &str) -> RelationFollowUp<'_> {
        let repo = canonical_repo_key(repo);
        self.relations.send_modify(|relations| {
            relations
                .completeness
                .insert(repo.clone(), RelationCompleteness::default());
            relations.following_up.insert(repo.clone());
        });
        RelationFollowUp { core: self, repo }
    }

    pub(crate) async fn relations_settled(&self, repo: &str) {
        let repo = canonical_repo_key(repo);
        let mut relations = self.relations.subscribe();
        let _ = relations
            .wait_for(|relations| !relations.following_up.contains(&repo))
            .await;
    }

    /// Ends every wait for a follow-up read, which may be sleeping until the GitHub quota resets.
    pub(crate) fn release_relation_waits(&self) {
        self.relations
            .send_if_modified(|relations| !std::mem::take(&mut relations.following_up).is_empty());
    }

    pub(crate) async fn load_repo_state(
        &self,
        repo_rec: &RepoRecord,
        observe_timestamps: bool,
    ) -> ForemandResult<LoadedRepoState> {
        let (rows, pr_timestamps) = self.repo_plan_rows(repo_rec, observe_timestamps).await?;
        Ok(self.prepare_repo_state(repo_rec, rows, pr_timestamps))
    }

    pub(crate) async fn load_repo_state_with_freshness(
        &self,
        repo_rec: &RepoRecord,
        observe_timestamps: bool,
        config_override: Option<&str>,
    ) -> ForemandResult<LoadedRepoState> {
        let (rows, pr_timestamps) = self.repo_plan_rows(repo_rec, observe_timestamps).await?;
        self.hydrate_repo_base_comparisons(repo_rec, &rows.issues, config_override)
            .await?;
        Ok(self.prepare_repo_state(repo_rec, rows, pr_timestamps))
    }

    async fn repo_plan_rows(
        &self,
        repo_rec: &RepoRecord,
        observe_timestamps: bool,
    ) -> ForemandResult<(RepoPlanRows, HashMap<u64, PrAttentionTimestamp>)> {
        let name = &repo_rec.repo;
        let rows = self.store.load_repo_plan_rows(name).await?;
        let pr_timestamps = if observe_timestamps {
            self.store
                .observe_open_pulls(name, rows.pulls.clone(), self.clock.now_unix())
                .await?
        } else {
            HashMap::new()
        };
        Ok((rows, pr_timestamps))
    }

    pub(crate) fn prepare_repo_state(
        &self,
        repo_rec: &RepoRecord,
        rows: RepoPlanRows,
        pr_timestamps: HashMap<u64, PrAttentionTimestamp>,
    ) -> LoadedRepoState {
        let RepoPlanRows {
            issues,
            relations,
            pulls,
            lanes,
            pr_files: mut cached,
            main_commits,
            late_conflict_disarms,
        } = rows;
        let pr_files: HashMap<u64, Vec<String>> = pulls
            .iter()
            .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
            .filter_map(|pr| {
                let e = cached.remove(&pr.number)?;
                e.head_sha
                    .eq_ignore_ascii_case(&pr.head_sha)
                    .then_some((pr.number, e.files))
            })
            .collect();
        let (repo_catalog, repo_catalog_fresh) = self.repo_catalog_snapshot(&repo_rec.repo);
        LoadedRepoState {
            issues,
            relations,
            pulls,
            lanes,
            pr_files,
            pr_timestamps,
            base_comparisons: self.cached_base_comparisons(repo_rec),
            main_commits: main_commits.map(main_commits_from_stored),
            late_conflict_disarms,
            relation_completeness: self.relation_completeness(&repo_rec.repo),
            repo_catalog,
            repo_catalog_fresh,
            now_utc: self.clock.now_utc(),
            reviewer_app_id: self.reviewer_app_id(),
        }
    }

    pub async fn plan_repo(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
        today: Option<&str>,
    ) -> ForemandResult<ComputedRepoPlan> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let name = slug.as_str();
        let repo_rec = self
            .store
            .get_repo(name)
            .await?
            .ok_or_else(|| ForemandError::NotFound {
                entity: "repo",
                key: name.to_owned(),
            })?;
        let loaded = self
            .load_repo_state_with_freshness(&repo_rec, true, None)
            .await?;
        let excluded_labels = self.effective_exclude_labels(name, goal);
        let exclude_issues = self.excluded_issue_numbers(name, &loaded.issues, goal);
        let mut computed = loaded.plan(&repo_rec, goal, Some(&exclude_issues), today)?;
        computed.plan.excluded_labels = excluded_labels;
        self.silence_handed_back(&repo_rec, &loaded.pulls, &mut computed.pr_attention)
            .await?;
        if let Some(goal) = goal {
            let snapshot = loaded.build_snapshot(&repo_rec);
            let verification = goal_verification(&loaded.lanes);
            computed.plan.apply_goal_verification(&snapshot, |issue| {
                verification
                    .get(&issue)
                    .map(|lane| lane.state == LaneState::Merged)
            });
            if let Some(progress) = computed
                .plan
                .goal
                .as_mut()
                .filter(|goal| goal.outcome == GoalOutcome::Completed)
            {
                let gateway = self
                    .tracker_write()
                    .map(|client| GitHubGateway::new(client.as_ref(), name));
                progress.closure_review = Some(
                    read_goal_closure(&snapshot, goal, &computed.plan.today, gateway.as_ref())
                        .await,
                );
            }
        }
        if today.is_none() {
            self.record_admission(AdmissionTrigger::Plan, goal, &computed.plan, &loaded)
                .await;
        }
        Ok(computed)
    }

    fn admission_sessions(&self) -> std::sync::MutexGuard<'_, AdmissionSessions> {
        self.admission_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn observe_refinement(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
        progress: RefinementProgress,
    ) {
        let session = admission_session(repo, goal);
        let mut sessions = self.admission_sessions();
        let drafts = sessions.refinements.entry(session.clone()).or_default();
        match progress {
            RefinementProgress::Listed(issues) => *drafts = issues,
            RefinementProgress::Drafting(issue) => {
                drafts.insert(issue);
            }
            RefinementProgress::Settled(issue) => {
                drafts.remove(&issue);
                sessions.empty_expiries.remove(&session);
            }
        }
    }

    /// Logs the evidence that a later reader needs to tell held work from an idle coordinator.
    /// List fields hold JSON arrays.
    pub(crate) async fn record_admission(
        &self,
        trigger: AdmissionTrigger,
        goal: Option<&GoalInput>,
        plan: &Plan,
        state: &LoadedRepoState,
    ) {
        let session = admission_session(&plan.repo, goal);
        let quota_reset_unix = self.quota_reset_unix().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read quota windows for admission evidence");
            None
        });
        let (in_flight, empty_expiries) = {
            let mut sessions = self.admission_sessions();
            if !matches!(trigger, AdmissionTrigger::EventsWake) {
                sessions
                    .last_goal
                    .insert(canonical_repo_key(&plan.repo), goal.cloned());
            }
            (
                (sessions.refinements.get(&session).cloned()).unwrap_or_default(),
                (sessions.empty_expiries.get(&session).copied()).unwrap_or_default(),
            )
        };
        let body_of = |number| {
            let issue = state.issues.iter().find(|issue| issue.number == number);
            issue.map(|issue| issue.body.as_str())
        };
        let exhausted = (self
            .exhausted_drafts(&canonical_repo_key(&plan.repo), body_of)
            .await)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not read exhausted drafts for admission evidence");
                HashSet::new()
            });
        let evidence = AdmissionEvidence::new(plan, &exhausted);
        let revisions: Vec<_> = (state.issues.iter())
            .filter(|issue| evidence.eligible.binary_search(&issue.number).is_ok())
            .map(|issue| {
                serde_json::json!({
                    "issue": issue.number, "revision": body_revision(&issue.body)
                })
            })
            .collect();
        let active_lanes = (state.lanes.iter())
            .filter(|lane| is_coding_lane_state(lane.state))
            .count();
        let recommended_wait_secs = recommended_wait_secs(&WaitInputs {
            now_unix: state.now_utc.timestamp(),
            active_lanes,
            quota_reset_unix,
            refinable: evidence.refinable,
            empty_expiries,
        });
        tracing::info!(
            target: "foremand::admission",
            trigger = trigger.as_str(),
            session,
            observed_unix = state.now_utc.timestamp(),
            eligible_issue_revisions = serde_json::json!(revisions).to_string(),
            occupied_slots = evidence.occupied_slots,
            active_lanes,
            admitted_batch = serde_json::json!(plan.batch).to_string(),
            in_flight_refinements = serde_json::json!(in_flight).to_string(),
            hold_reason = evidence.hold_reason,
            recommended_wait_secs,
            "admission evidence"
        );
    }

    /// Returns the earliest reset among the quota windows that raised a `rate_limit_alert`.
    async fn quota_reset_unix(&self) -> ForemandResult<Option<i64>> {
        let windows: Option<String> = self
            .store
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT (SELECT state_json FROM repo_watch_state WHERE repo = ?1)",
                    [GLOBAL_EVENT_REPO],
                    |row| row.get(0),
                )?)
            })
            .await?;
        let now = self.clock.now_unix();
        Ok(windows
            .and_then(|json| serde_json::from_str::<BTreeMap<String, i64>>(&json).ok())
            .and_then(|windows| windows.into_values().filter(|reset| *reset > now).min()))
    }

    /// Records evidence for the goal last planned in `repo`, from stored state only.
    /// Records nothing before the first plan.
    pub(crate) async fn record_wake_admission(&self, repo: &str, expired_empty: bool) {
        let goal = {
            let mut sessions = self.admission_sessions();
            let Some(goal) = sessions.last_goal.get(&canonical_repo_key(repo)).cloned() else {
                return;
            };
            let session = admission_session(repo, goal.as_ref());
            let expiries = sessions.empty_expiries.entry(session).or_default();
            *expiries = if expired_empty {
                expiries.saturating_add(1)
            } else {
                0
            };
            goal
        };
        if let Err(error) = self.plan_wake_admission(repo, goal.as_ref()).await {
            tracing::warn!(repo, %error, "could not record admission evidence for a wake");
        }
    }

    async fn plan_wake_admission(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
    ) -> ForemandResult<()> {
        let Some(repo_rec) = self.store.get_repo(repo).await? else {
            return Ok(());
        };
        let state = self.load_repo_state(&repo_rec, false).await?;
        let excluded = self.excluded_issue_numbers(repo, &state.issues, goal);
        let plan = state.plan(&repo_rec, goal, Some(&excluded), None)?.plan;
        self.record_admission(AdmissionTrigger::EventsWake, goal, &plan, &state)
            .await;
        Ok(())
    }

    pub async fn reconcile(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
    ) -> ForemandResult<ReconcileResult> {
        self.reconcile_with_tracked(repo, goal, &HashSet::new())
            .await
    }

    pub async fn reconcile_with_tracked(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
        tracked: &HashSet<String>,
    ) -> ForemandResult<ReconcileResult> {
        let owned = tracked.clone();
        self.reconcile_with_tracker(repo, goal, || async move { owned })
            .await
    }

    pub async fn reconcile_with_tracker<F, Fut>(
        &self,
        repo: &str,
        goal: Option<&GoalInput>,
        snapshot_tracked: F,
    ) -> ForemandResult<ReconcileResult>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = HashSet<String>>,
    {
        let slug = RepoSlug::parse(repo)?.canonical();
        let name = slug.as_str();
        let roots = goal
            .and_then(|goal| under_only_roots(&goal.goal))
            .unwrap_or_default();
        let RepoSnapshot {
            repo,
            mut plan,
            pr_timestamps,
            open_notices,
            scoped_descendants,
            ..
        } = self.store.load_repo_snapshot_tx(name, roots).await?;
        if let Some(goal) = goal {
            let state = self.prepare_repo_state(&repo, plan, pr_timestamps);
            let excluded = self.excluded_issue_numbers(name, &state.issues, Some(goal));
            let rows = state.reconcile_rows(&repo, Some(goal), &scoped_descendants, excluded)?;
            let tracked = snapshot_tracked().await;
            return Ok(rows.result(name, &open_notices, &tracked));
        }
        plan.issues
            .retain(|issue| issue.state.eq_ignore_ascii_case("open"));
        let excluded = self.excluded_issue_numbers(name, &plan.issues, None);
        let tracked = snapshot_tracked().await;
        Ok(ReconcileRows {
            issues: None,
            excluded,
            pulls: &plan.pulls,
            lanes: &plan.lanes,
            reviewer_app_id: self.reviewer_app_id(),
        }
        .result(name, &open_notices, &tracked))
    }

    pub async fn list_all_lanes_for_repo(&self, repo: &str) -> ForemandResult<Vec<LaneRecord>> {
        let slug = RepoSlug::parse(repo)?.canonical();
        Ok(self.store.list_lanes_for_repo(slug.as_str()).await?)
    }
}

fn goal_verification(lanes: &[LaneRecord]) -> HashMap<u64, &LaneRecord> {
    let mut latest = HashMap::<u64, &LaneRecord>::new();
    for lane in lanes.iter().filter(|lane| lane.state != LaneState::Retired) {
        if latest.get(&lane.issue).is_none_or(|current| {
            (lane.attempt_num, lane.started_at) > (current.attempt_num, current.started_at)
        }) {
            latest.insert(lane.issue, lane);
        }
    }
    latest
}

async fn read_goal_closure(
    snapshot: &Snapshot,
    goal: &GoalInput,
    today: &str,
    gateway: Option<&GitHubGateway<'_>>,
) -> GoalClosureReview {
    let Some(gateway) = gateway else {
        return offline_goal_closure_review(snapshot, goal);
    };
    match tokio::time::timeout(
        Duration::from_secs(10),
        read_live_goal_closure(snapshot, goal, today, gateway),
    )
    .await
    {
        Ok(Ok(review)) => review,
        Ok(Err(error)) => unavailable_goal_closure(error),
        Err(_) => GoalClosureReview::transient("closed-issue read timed out", None),
    }
}

async fn read_live_goal_closure(
    snapshot: &Snapshot,
    goal: &GoalInput,
    today: &str,
    gateway: &GitHubGateway<'_>,
) -> ForemandResult<GoalClosureReview> {
    let Some(selection) = ClosedGoalSelection::resolve(snapshot, goal)
        .map_err(|e| ForemandError::Plan(e.to_string()))?
    else {
        return Ok(GoalClosureReview::permanent("unbounded-expression"));
    };
    let limit = || GoalClosureReview::permanent("more than 1000 candidates");
    if selection.numbers.len() > GOAL_CLOSURE_CANDIDATE_LIMIT {
        return Ok(limit());
    }
    let mut evidence = BTreeMap::new();
    for dimension in &selection.dimensions {
        let Some(issues) = gateway.closed_goal_dimension(dimension).await? else {
            return Ok(limit());
        };
        evidence.extend(issues);
        if evidence.len() > GOAL_CLOSURE_CANDIDATE_LIMIT {
            return Ok(limit());
        }
    }
    let numbers: Vec<_> = selection
        .numbers
        .iter()
        .copied()
        .filter(|number| !evidence.contains_key(number))
        .collect();
    if numbers.len() + evidence.len() > GOAL_CLOSURE_CANDIDATE_LIMIT {
        return Ok(limit());
    }
    evidence.extend(gateway.goal_closure_issues(&numbers).await?);
    let targets: Vec<_> = evidence
        .values()
        .filter(|issue| selection.matches(&issue.issue))
        .map(|issue| issue.issue.number)
        .collect();
    loop {
        match goal_closure_review(&targets, &evidence, today) {
            Ok(review) => return Ok(review),
            Err(missing) => {
                let missing: Vec<_> = missing.into_iter().collect();
                evidence.extend(gateway.goal_closure_issues(&missing).await?);
            }
        }
    }
}

fn unavailable_goal_closure(error: ForemandError) -> GoalClosureReview {
    let retry_at = match &error {
        ForemandError::GitHub(error) => match error.root_cause() {
            GitHubError::RateLimited { retry_at, .. }
            | GitHubError::SecondaryRateLimited { retry_at, .. } => {
                Some(retry_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            }
            _ => None,
        },
        _ => None,
    };
    GoalClosureReview::transient(error.to_string(), retry_at)
}

pub(crate) struct ReconcileRows<'a> {
    issues: Option<HashSet<u64>>,
    excluded: HashSet<u64>,
    pulls: &'a [PullRecord],
    lanes: &'a [LaneRecord],
    reviewer_app_id: Option<u64>,
}

impl ReconcileRows<'_> {
    pub(crate) fn result(
        &self,
        repo: &str,
        notices: &[NoticeRecord],
        tracked: &HashSet<String>,
    ) -> ReconcileResult {
        let mut actions = self.pull_actions(tracked);
        actions.extend(
            self.lanes
                .iter()
                .filter(|lane| {
                    self.in_scope(Some(lane.issue))
                        && is_coding_lane_state(lane.state)
                        && !tracked.contains(&lane.attempt_id)
                })
                .map(|lane| ReconcileAction::InspectStalledLane {
                    attempt_id: lane.attempt_id.clone(),
                    issue: lane.issue,
                    state: lane.state,
                }),
        );
        actions.extend(
            notices
                .iter()
                .filter(|notice| {
                    self.in_scope(notice.issue)
                        && !notice.issue.is_some_and(|n| {
                            self.excluded.contains(&n)
                                && !self.lanes.iter().any(|lane| lane.issue == n)
                        })
                })
                .map(|notice| ReconcileAction::ReviewNotice {
                    notice_id: notice.notice_id.clone(),
                    kind: notice.kind,
                    message: notice.message.clone(),
                }),
        );
        ReconcileResult {
            repo: repo.to_owned(),
            actions: actions
                .into_iter()
                .map(|action| reconcile_action_entry(repo, action))
                .collect(),
        }
    }

    fn in_scope(&self, issue: Option<u64>) -> bool {
        issue.is_none_or(|number| {
            self.issues
                .as_ref()
                .is_none_or(|scope| scope.contains(&number))
        })
    }

    fn pull_actions(&self, tracked: &HashSet<String>) -> Vec<ReconcileAction> {
        let tracked_active_issues: HashSet<_> = self
            .lanes
            .iter()
            .filter(|lane| is_coding_lane_state(lane.state) && tracked.contains(&lane.attempt_id))
            .map(|lane| lane.issue)
            .collect();
        let bound_prs: HashSet<_> = self
            .lanes
            .iter()
            .filter_map(|lane| lane.pr_number)
            .collect();
        let mut actions = Vec::new();
        for pr in self.pulls {
            if pr.state.eq_ignore_ascii_case("open") {
                let excluded_unowned = !bound_prs.contains(&pr.number)
                    && pr
                        .closing_issues
                        .iter()
                        .any(|issue| self.excluded.contains(issue));
                if !excluded_unowned
                    && self.issues.as_ref().is_none_or(|scope| {
                        pr.closing_issues.iter().any(|issue| scope.contains(issue))
                    })
                    && !pr
                        .closing_issues
                        .iter()
                        .any(|issue| tracked_active_issues.contains(issue))
                {
                    add_open_pull_actions(pr, self.reviewer_app_id, &mut actions);
                }
            } else if pr.state.eq_ignore_ascii_case("merged") {
                actions.extend(
                    self.lanes
                        .iter()
                        .filter(|lane| {
                            lane.pr_number == Some(pr.number)
                                && self.in_scope(Some(lane.issue))
                                && can_transition_lane_state(lane.state, LaneState::Merged)
                        })
                        .map(|lane| ReconcileAction::VerifyMergedPr {
                            pr_number: pr.number,
                            attempt_id: lane.attempt_id.clone(),
                            issue: lane.issue,
                        }),
                );
            }
        }
        actions
    }
}

fn add_open_pull_actions(
    pr: &PullRecord,
    reviewer_app_id: Option<u64>,
    actions: &mut Vec<ReconcileAction>,
) {
    let issue = pr.closing_issues.first().copied();
    if pr.mergeable_local == MergeableLocal::Conflicting {
        actions.push(ReconcileAction::WakeConflict {
            pr_number: pr.number,
            issue,
            conflicting_files: pr.conflicting_files.clone().unwrap_or_default(),
        });
    }
    let failed_checks = extract_failed_check_names(&pr.checks_json, reviewer_app_id);
    if !failed_checks.is_empty() {
        actions.push(ReconcileAction::WakeCheckFailed {
            pr_number: pr.number,
            issue,
            failed_checks,
        });
    }
    if summarize_reviews(&pr.reviews_json).has_active_changes_requested {
        actions.push(ReconcileAction::WakeReviewChangesRequested {
            pr_number: pr.number,
            issue,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockTrackerClient, RecordedCall, test_daemon_config};
    use crate::{Clock, InMemoryBrokerClient, SidecarEndpoints};
    use foreman_contract::goal::{Expression, Goal};
    use foreman_contract::schema::validate_command_result;
    use foreman_github::{Priority, RateLimitBucket, RateLimitReason};
    use foreman_store::{RepoRegistration, SchemaProfile, Store, StoreConfig};
    use foreman_test_support::AtomicClock;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn a_superseded_catalog_refresh_cannot_restore_stale_metadata_or_clear_newer_data() {
        let old = crate::test_support::complete_repo_catalog(
            "main",
            Some("contract: 2\nareas: [core]\n"),
        );
        let new =
            crate::test_support::complete_repo_catalog("main", Some("contract: 2\nareas: [app]\n"));
        let key = "acme/app";
        let mut cache = RepoCatalogCache::default();
        assert_eq!(cache.snapshot(key), (None, false));
        let initial = cache.begin(key.into());
        assert_eq!(cache.snapshot(key), (None, false));
        assert!(cache.publish(key, initial, Some(old.clone())));
        assert_eq!(cache.snapshot(key), (Some(old.clone()), true));

        let first = cache.begin(key.into());
        assert_eq!(cache.snapshot(key), (Some(old.clone()), false));
        let second = cache.begin(key.into());
        assert!(!cache.publish(key, first, Some(new.clone())));
        assert_eq!(cache.snapshot(key), (Some(old), false));
        assert!(cache.publish(key, second, Some(new.clone())));
        assert_eq!(cache.snapshot(key), (Some(new.clone()), true));

        let older_failure = cache.begin(key.into());
        let newer_success = cache.begin(key.into());
        assert!(cache.publish(key, newer_success, Some(new.clone())));
        assert!(!cache.publish(key, older_failure, None));
        assert_eq!(cache.snapshot(key), (Some(new.clone()), true));

        let latest_failure = cache.begin(key.into());
        assert!(cache.publish(key, latest_failure, None));
        assert_eq!(cache.snapshot(key).0, None);

        cache.set(key.into(), Some(new.clone()));
        assert_eq!(cache.snapshot(key), (Some(new), true));
        cache.set(key.into(), None);
        assert_eq!(cache.snapshot(key), (None, false));
    }

    #[test]
    fn a_wait_follows_lanes_then_quota_then_refinable_work() {
        const NOW: i64 = 1_776_000_000;
        for (active_lanes, reset_in, refinable, empty_expiries, expected) in [
            (1, Some(100), true, 0, 600),
            (0, Some(5), true, 0, 30),
            (0, Some(100), true, 3, 100),
            (0, Some(7_200), false, 0, 600),
            (0, Some(0), true, 0, 30),
            (0, Some(-5), true, 1, 60),
            (0, None, true, 3, 240),
            (0, None, true, 4, 300),
            (0, None, true, u32::MAX, 300),
            (0, None, false, 0, 600),
        ] {
            let inputs = WaitInputs {
                now_unix: NOW,
                active_lanes,
                quota_reset_unix: reset_in.map(|secs| NOW + secs),
                refinable,
                empty_expiries,
            };
            assert_eq!(
                recommended_wait_secs(&inputs),
                expected,
                "{active_lanes} {reset_in:?} {refinable} {empty_expiries}"
            );
        }
    }

    #[tokio::test]
    async fn a_late_wake_record_keeps_the_newer_planned_goal() {
        let dir = TempDir::new().unwrap();
        let config = test_daemon_config(dir.path(), None);
        let schema = StoreConfig::default().with_schema_profile(SchemaProfile::Foremand);
        let store = Store::open_with_config(&config.db_path, schema).unwrap();
        let repo = "acme/app";
        let record = RepoRecord {
            config_yaml: Some(
                "contract: 2\nareas: [app]\nmerge:\n  required_checks: [CI]\n".into(),
            ),
            ..foreman_store::test_support::make_repo(repo)
        };
        store.upsert_repo(record).await.unwrap();
        let core = DaemonCore::new(
            config,
            store,
            Arc::new(InMemoryBrokerClient::new()),
            AtomicClock::arc(1_776_000_000),
            SidecarEndpoints::in_dir(dir.path()),
        )
        .unwrap();
        let labelled = IssueRecord {
            labels: vec!["ship".into()],
            ..foreman_store::test_support::make_issue(repo, 2, "open")
        };
        core.store.upsert_issue(labelled).await.unwrap();
        core.set_relation_completeness(repo, RelationCompleteness::complete());
        let newer = GoalInput {
            goal: Goal {
                version: 1,
                select: Expression::Label("ship".into()),
            },
        };
        core.plan_repo(repo, None, None).await.unwrap();
        core.plan_repo(repo, Some(&newer), None).await.unwrap();
        core.plan_wake_admission(repo, None).await.unwrap();
        assert_eq!(core.admission_sessions().last_goal[repo], Some(newer));
    }

    fn closed_node(number: u64) -> Value {
        json!({
            "number":number, "state":"CLOSED", "stateReason":"COMPLETED", "title":"Closed issue",
            "body":"", "issueType":{"name":"Task"}, "milestone":null, "parent":null,
            "labels":{"nodes":[{"name":"ship"}], "totalCount":1, "pageInfo":{"hasNextPage":false}}
        })
    }

    #[tokio::test]
    async fn scoped_plan_isolates_bounded_goal_closure_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = "fixture/repo";
        let dir = TempDir::new()?;
        let config = test_daemon_config(dir.path(), None);
        let clock = AtomicClock::arc(1_776_000_000);
        let store = Store::open_with_config(
            &config.db_path,
            StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
        )?;
        store
            .register_repo(RepoRegistration {
                repo: repo.into(),
                checkout_path: None,
                default_branch: Some("main".into()),
                default_sha: None,
                config_yaml: Some("contract: 2\nareas: [app]\ncontrol_issue: 1\nmerge:\n  required_checks: [Pair review]\n".into()),
                config_sha: None,
            })
            .await?;
        store
            .upsert_issue(IssueRecord {
                repo: repo.into(),
                number: 2,
                state: "closed".into(),
                issue_type: Some("Task".into()),
                title: "Closed issue".into(),
                body: String::new(),
                labels: vec!["ship".into()],
                milestone: None,
                foreman_block_json: None,
                updated_at: clock.now_unix(),
            })
            .await?;
        let writer = Arc::new(MockTrackerClient::new(1));
        let core = DaemonCore::new(
            config,
            store,
            Arc::new(InMemoryBrokerClient::new()),
            clock.clone(),
            SidecarEndpoints::in_dir(dir.path()),
        )?
        .with_tracker_write(writer.clone());
        writer.override_response(Arc::new(|_, _, call| {
            let RecordedCall::GraphqlQuery(query, vars) = call else {
                return None;
            };
            if query.contains("filterBy:") && vars["filter"]["labels"] == json!(["ship"]) {
                let first = vars["after"].is_null();
                return Some(Ok(json!({"repository":{"issues":{
                    "totalCount":2, "nodes":[closed_node(if first { 2 } else { 3 })],
                    "pageInfo":{"hasNextPage":first,"endCursor":first.then_some("next")}
                }}})));
            }
            if query.contains("i2: issue(") {
                return Some(Ok(json!({"repository":{"i2":closed_node(2)}})));
            }
            None
        }));
        let select = |select| GoalInput {
            goal: Goal { version: 1, select },
        };
        let label = select(Expression::Label("ship".into()));
        for (goal, expected) in [
            (
                &label,
                json!({"status":"owed","issues":[2,3],"context":[],"reasons":[]}),
            ),
            (
                &select(Expression::Issue(2)),
                json!({"status":"not-needed","reason":"single-target"}),
            ),
        ] {
            let plan = serde_json::to_value(core.plan_repo(repo, Some(goal), None).await?.plan)?;
            assert_eq!(plan["goal"]["outcome"], "completed");
            assert_eq!(plan["goal"]["closure_review"], expected);
            validate_command_result("GoalProgress", &plan["goal"])?;
        }
        let retry_at = clock.now_utc();
        writer.override_response(Arc::new(move |_, _, _| {
            Some(Err(GitHubError::RateLimited {
                bucket: RateLimitBucket::Graphql,
                priority: Priority::Normal,
                retry_at,
                reason: RateLimitReason::PrimaryExhausted,
            }
            .into()))
        }));
        let plan = serde_json::to_value(core.plan_repo(repo, Some(&label), None).await?.plan)?;
        assert_eq!(plan["goal"]["outcome"], "completed");
        let review = &plan["goal"]["closure_review"];
        assert_eq!(review["status"], "unavailable");
        assert_eq!(review["reason"]["kind"], "transient");
        assert_eq!(
            review["reason"]["retry_at"],
            retry_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
        validate_command_result("GoalClosureReview", review)?;
        let unbounded = select(Expression::Not(Box::new(label.goal.select)));
        let plan = serde_json::to_value(core.plan_repo(repo, Some(&unbounded), None).await?.plan)?;
        assert_eq!(
            plan["goal"]["closure_review"],
            json!({
                "status":"unavailable","reason":{"kind":"permanent","detail":"unbounded-expression"}
            })
        );
        Ok(())
    }
}
