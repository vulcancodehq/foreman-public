//! Pure deterministic Foreman contract v2 validation, linting, state derivation,
//! goal resolution, slot planning, health classification, and PR attention engine.
//!
//! Zero network or filesystem I/O inside domain logic; all time-sensitive functions
//! accept an explicit injected timestamp or date.

macro_rules! static_regex {
    ($pat:expr) => {{
        static RE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($pat).expect("valid regex"));
        &*RE
    }};
}

pub mod body;
pub mod check;
mod closing_issues;
mod closure;
pub mod config;
pub mod evidence;
pub mod glob;
pub mod goal;
pub mod health;
pub mod lint;
pub mod performance;
pub mod planner;
pub mod pr_attention;
pub mod refine;
pub mod report;
pub mod schema;
pub mod sha256;
pub mod snapshot;
pub mod vocab;
pub mod workflow_gate;

pub use closing_issues::extract_closing_issues;
pub use closure::{
    ClosureItemCounts, ClosureReviewInput, ClosureSubIssue, GOAL_CLOSURE_CANDIDATE_LIMIT,
    GoalClosureIssue, GoalClosureNotNeededReason, GoalClosureReview, GoalClosureUnavailableReason,
    ProductLinks, closure_remediations, closure_review_reasons, epic_review_counts,
    goal_closure_review, goal_review_counts,
};
pub use config::{ForemanConfig, parse_config};
pub use foreman_protocol;
pub use foreman_protocol::gates;
pub use gates::{
    GATE_CODE_REVIEW, GATE_VISUAL_QA, GateId, GateState, GateStatus, VerificationGate,
    all_gates_passed, blocking_gates,
};
pub use goal::{
    Goal, GoalInput, GoalSelectors, Scope, goal_from_selectors, goal_under, resolve_goal,
    resolve_goal_including_closed, validate_goal,
};
pub use health::{
    BoundIncident, CommitHealthStatus, HealthPolicy, Incident, MainHealth, build_incident,
    classify_commit, classify_release, health_policy, main_health, main_incidents,
};
pub use lint::{ConfigSource, Finding, ItemClass, LintReport, RuleId, Severity, lint_snapshot};
pub use planner::state::{DerivedIssueState, DerivedState, derive_states, next_date_gate};
pub use planner::{Plan, PlanInputs, plan_snapshot, plan_with_states};
pub use pr_attention::{
    AttentionInput, LaneView, LaneViewState, PrAttention, PrAttentionDetail, WatchPull,
    attention_fingerprint, evaluate_pr_attention, next_attention_change,
};
pub use snapshot::{
    ContractFixture, Snapshot, parse_fixture_snapshot_yaml, parse_fixture_yaml, parse_snapshot_json,
};
