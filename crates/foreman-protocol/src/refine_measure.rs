//! Founder-only refinement (`refine.*`) and performance measurement (`measure.*`)
//! JSON-RPC wire contracts shared by `foreman-cli` and `foremand`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tracker::{AuthorityBasis, TrackerFounderNotice, TrackerIssueState};
use crate::wire_enum;

/// Removes `**`, `__` and backtick pairs that open the text, so `**Label:** x` reads `Label: x`.
#[must_use]
pub fn unwrap_label(text: &str) -> String {
    const MAX_NESTED_MARKS: usize = 4;
    let mut plain = text.to_owned();
    for _ in 0..MAX_NESTED_MARKS {
        let mut marks = ["**", "__", "`"].iter();
        match marks.find_map(|mark| plain.strip_prefix(mark)?.split_once(mark)) {
            Some((wrapped, rest)) => plain = format!("{wrapped}{rest}"),
            None => break,
        }
    }
    plain
}

/// Removes emphasis or code marks around a whole path, but keeps globs and names like `__tests__`.
/// An outer `__` pair is emphasis only if every name inside it keeps its own `__` marks paired.
#[must_use]
pub fn unwrap_path(text: &str) -> String {
    let path = text.replace('`', "");
    let inner = |mark| path.strip_prefix(mark)?.strip_suffix(mark);
    let is_whole_path = |inner: &&str| {
        let mut names = inner.split(['/', '#']);
        inner.contains(['/', '#', '.']) && names.all(|name| name.matches("__").count() % 2 == 0)
    };
    inner("**")
        .or_else(|| inner("__").filter(is_whole_path))
        .filter(|inner| !inner.is_empty() && !inner.starts_with('/') && !inner.ends_with('/'))
        .map_or_else(|| path.clone(), str::to_owned)
}

/// Splits a YAML value from its trailing comment and the space before it.
fn split_comment(text: &str) -> (&str, &str) {
    let (mut quote, mut before, mut end) = (None, ' ', text.len());
    for (at, c) in text.char_indices() {
        let is_quote = matches!(c, '"' | '\'' | '`');
        if quote == Some(c) && !(c == '"' && before == '\\') {
            quote = None;
        } else if quote.is_none() && is_quote && (before == c || " \t[,".contains(before)) {
            quote = Some(c);
        } else if quote.is_none() && c == '#' && before.is_whitespace() {
            end = at;
            break;
        }
        before = c;
    }
    text.split_at(text[..end].trim_end().len())
}

/// Rewrites wrapped `touches` and `reads` entries as quoted YAML paths; other lines stay as written.
#[must_use]
pub fn unwrap_lane_paths(yaml: &str) -> String {
    let token = |raw: &str| {
        let written = raw.trim().trim_matches(['"', '\'']);
        let path = unwrap_path(written);
        if path == written || path.contains(char::is_whitespace) {
            raw.to_owned()
        } else {
            Value::String(path).to_string()
        }
    };
    let mut in_paths = false;
    let lines = yaml.split('\n').map(|line| {
        let body = line.trim_start();
        let indent = &line[..line.len() - body.len()];
        if let Some(item) = body.strip_prefix("- ") {
            if in_paths {
                let (item, comment) = split_comment(item);
                return format!("{indent}- {}{comment}", token(item));
            }
        } else if let Some((key, value)) = body.split_once(':').filter(|_| !body.starts_with('#')) {
            in_paths = matches!(key, "touches" | "reads");
            let (value, comment) = split_comment(value);
            let list = value.trim().strip_prefix('[');
            let list = list.and_then(|list| list.strip_suffix(']'));
            if let Some(list) = list.filter(|_| in_paths) {
                let paths: Vec<_> = list.split(',').map(token).collect();
                return format!("{indent}{key}: [{}]{comment}", paths.join(","));
            }
        }
        line.to_owned()
    });
    lines.collect::<Vec<_>>().join("\n")
}

wire_enum!(
    /// Refinement candidate disposition selected by `refine.next`.
    "kebab-case",
    pub enum RefineDisposition {
        Redraft,
        Refresh,
        Adopt,
        Skip,
    }
);

/// Request parameters for `refine.next`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineNextParams {
    pub repo: String,
    #[serde(default)]
    pub tried: Vec<u64>,
    #[serde(default)]
    pub written: Vec<u64>,
    #[serde(default)]
    pub in_progress: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
}

/// Single candidate entry returned by `refine.next`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineNextEntry {
    pub issue: u64,
    pub disposition: RefineDisposition,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Structured response for `refine.next`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineNextResult {
    pub repo: String,
    pub count: i64,
    #[serde(default)]
    pub candidates: Vec<u64>,
    #[serde(default)]
    pub next: Vec<RefineNextEntry>,
    pub complete: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_labels: Vec<String>,
}

/// The one open, unarmed closing PR that an in-flight issue may be refined against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenPrRefinement {
    pub pr_number: u64,
    pub head_sha: String,
}

/// Request parameters for `refine.brief`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineBriefParams {
    pub repo: String,
    pub issue: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
    #[serde(default)]
    pub force: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_pr: Option<OpenPrRefinement>,
}

wire_enum!(
    /// Outcome action for `refine.brief`.
    "kebab-case",
    pub enum RefineBriefAction {
        Brief,
        Refused,
    }
);

/// Summary of an epic or sibling issue in a refinement brief.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineIssueSummary {
    pub number: u64,
    pub title: String,
    pub state: TrackerIssueState,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub done_when: Option<String>,
}

/// Local or external blocker summary included in a refinement brief.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RefineBlockerSummary {
    Local {
        issue: u64,
        title: String,
        state: TrackerIssueState,
        #[serde(default)]
        goal: Option<String>,
        #[serde(default)]
        done_when: Option<String>,
    },
    External {
        issue: u64,
        repo: String,
        state: TrackerIssueState,
    },
}

/// Footprint of a currently running lane in a refinement brief.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineRunningRow {
    pub issue: u64,
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub touches: Vec<String>,
    #[serde(default)]
    pub reads: Vec<String>,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default)]
    pub files: Vec<String>,
}

/// Footprint of an open PR not linked to an open tracked issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineUnlinkedPr {
    pub pr: u64,
    #[serde(default)]
    pub files: Vec<String>,
}

/// Target issue metadata in a refinement brief.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineBriefIssue {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub labels: Vec<String>,
    pub state: String,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// Bullets that a draft must keep or drop with a reason, each on one line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub existing_choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_when_count: Option<usize>,
}

/// Read-only drafting brief payload returned by `refine.brief`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineBriefPayload {
    pub version: u32,
    pub repo: String,
    pub draft_path: String,
    pub issue: RefineBriefIssue,
    #[serde(default)]
    pub epic: Option<RefineIssueSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub siblings: Vec<RefineIssueSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub siblings_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<RefineBlockerSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production_gates: Option<String>,
    /// RFCs cited by the issue or its parent that exist at `main`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rfc_paths: Vec<String>,
    /// Cited RFCs that are absent at `main` or could not be looked up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rfc_warnings: Vec<String>,
    pub main: String,
    #[serde(default)]
    pub lane: Option<Value>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub truncated: bool,
    #[serde(default)]
    pub stale: Vec<String>,
    #[serde(default)]
    pub running: Vec<RefineRunningRow>,
    #[serde(default)]
    pub unlinked_prs: Vec<RefineUnlinkedPr>,
    #[serde(default)]
    pub hotspots: Vec<String>,
    #[serde(default)]
    pub serial_resources: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_repeat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performance: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_qa: Option<Value>,
    pub instructions: String,
    pub template: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_note: Option<String>,
}

/// Subagent assignments with daemon paths and revision filled in for local rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineAssignmentTemplates {
    pub drafter: String,
    pub verifier: String,
    pub correction: String,
}

/// Structured response for `refine.brief`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineBriefResult {
    pub issue: u64,
    pub action: RefineBriefAction,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<RefineBriefPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignments: Option<RefineAssignmentTemplates>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<RefineBriefContext>,
}

/// Private facts of one drafting attempt, kept beside its draft for offline checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineBriefContext {
    pub repo: String,
    pub issue: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub issue_type: Option<String>,
    pub body: String,
    pub body_revision: String,
    /// Full SHA of the default-branch commit that the brief pins.
    pub main: String,
    pub design: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub visual_qa: Option<Value>,
    pub unsupported_commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub production_effect_paths: Vec<String>,
    /// SHA-256 of the draft that an earlier attempt left. Only the CLI sets it.
    #[serde(deserialize_with = "Option::deserialize")]
    pub initial_draft_sha256: Option<String>,
}

/// Result of `foreman refine validate-draft`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineDraftValidation {
    pub issue: u64,
    pub valid: bool,
    pub findings: Vec<String>,
    pub gaps: Vec<RefineDraftGap>,
    pub warnings: Vec<String>,
    /// Checks that only the daemon's preview and apply can decide.
    pub deferred_checks: Vec<String>,
}

/// Request parameters for `refine.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineApplyParams {
    pub repo: String,
    pub issue: u64,
    pub draft_body: String,
    /// SHA-256 of the draft bytes that passed verification. Live applies require it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_sha256: Option<String>,
    #[serde(default)]
    pub validate_visual: bool,
    /// SHA-256 of the issue body that the draft revises. Live applies require it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<AuthorityBasis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_pr: Option<OpenPrRefinement>,
}

/// Request parameters for `refine.refresh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineRefreshParams {
    pub repo: String,
    pub issue: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_revision: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<String>,
}

wire_enum!(
    /// Terminal outcome of `refine.apply` and `refine.refresh`.
    "kebab-case",
    pub enum RefineAction {
        Applied,
        Refreshed,
        DesignDeclared,
        Current,
        Refused,
        Partial,
        Failed,
    }
);

/// Section name targeted by a structural refinement gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefineGapSection {
    #[serde(rename = "Choices made")]
    ChoicesMade,
    #[serde(rename = "Foreman")]
    Foreman,
    #[serde(rename = "Done when")]
    DoneWhen,
}

impl RefineGapSection {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChoicesMade => "Choices made",
            Self::Foreman => "Foreman",
            Self::DoneWhen => "Done when",
        }
    }
}

/// Structural or policy gap reported by `refine.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineDraftGap {
    pub section: RefineGapSection,
    pub rule: String,
    pub message: String,
}

/// Section diff entry recorded by `refine.apply` or `refine.refresh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineSectionChange {
    pub section: String,
    pub before: String,
    pub after: String,
}

/// Declared dropped choice bullet with its reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineDroppedChoice {
    pub text: String,
    pub reason: String,
}

/// Kept, dropped, and added choices computed during `refine.apply`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineChoiceChanges {
    #[serde(default)]
    pub kept: Vec<String>,
    #[serde(default)]
    pub dropped: Vec<RefineDroppedChoice>,
    #[serde(default)]
    pub added: Vec<String>,
}

/// Decision subsections retained from the live issue and appended by `refine.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineDecisionCounts {
    pub kept: usize,
    pub added: usize,
}

/// Label additions and removals performed by `refine.apply`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineLabelChanges {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

/// Structured response for `refine.apply` and `refine.refresh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefineResult {
    pub dry_run: bool,
    pub issue: u64,
    pub action: RefineAction,
    #[serde(default)]
    pub reasons: Vec<String>,
    pub base: String,
    #[serde(default)]
    pub refreshed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_after: Option<String>,
    #[serde(default)]
    pub cleared: Vec<String>,
    #[serde(default)]
    pub dropped: Vec<String>,
    #[serde(default)]
    pub labels: RefineLabelChanges,
    #[serde(default)]
    pub changes: Vec<RefineSectionChange>,
    #[serde(default)]
    pub choices: RefineChoiceChanges,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decisions: Option<RefineDecisionCounts>,
    #[serde(default)]
    pub findings: Vec<String>,
    #[serde(default)]
    pub gaps: Vec<RefineDraftGap>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub founder_notices: Vec<TrackerFounderNotice>,
}

wire_enum!(
    /// Lifecycle stage of a performance measurement ticket.
    "kebab-case",
    pub enum MeasureStage {
        Baseline,
        Candidate,
        Confirm,
    }
);

wire_enum!(
    /// Digest check outcome reported by `measure.ticket`.
    "kebab-case",
    pub enum MeasureDigestCheck {
        Matched,
        NotEvaluated,
        NotRequired,
    }
);

wire_enum!(
    /// Terminal action of `measure.ticket`, `measure.claim`, and `measure.import`.
    "kebab-case",
    pub enum MeasureAction {
        Issued,
        Claimed,
        Imported,
        Unchanged,
        Refused,
        Partial,
        Failed,
    }
);

wire_enum!(
    /// Terminal action of `measure.open_verification`.
    "kebab-case",
    pub enum MeasureOpenVerificationAction {
        Previewed,
        Filed,
        AlreadyFiled,
        Refused,
        Partial,
        Failed,
    }
);

wire_enum!(
    /// Terminal action of `measure.refresh`.
    "kebab-case",
    pub enum MeasureRefreshAction {
        Previewed,
        Published,
        Refused,
        Failed,
    }
);

wire_enum!(
    /// Performance verdict over an obligation or PR decision.
    "kebab-case",
    pub enum MeasureVerdictKind {
        Passed,
        Failed,
        Inconclusive,
        Blocked,
        Staged,
        None,
    }
);

wire_enum!(
    /// GitHub check conclusion mapped from a performance verdict.
    "snake_case",
    pub enum MeasureConclusionKind {
        Success,
        Failure,
        ActionRequired,
    }
);

wire_enum!(
    /// Next step recommended after publishing a confirmation receipt.
    "kebab-case",
    pub enum MeasureConfirmationNext {
        Done,
        Rerun,
        Wait,
    }
);

/// Request parameters for `measure.ticket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureTicketParams {
    pub repo: String,
    pub issue: u64,
    pub obligation: String,
    pub stage: MeasureStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_output: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Request parameters for `measure.claim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureClaimParams {
    pub repo: String,
    pub ticket_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Request parameters for `measure.import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureImportParams {
    pub repo: String,
    pub ticket_id: String,
    pub observation_json: String,
    #[serde(default)]
    pub publish: bool,
    #[serde(default)]
    pub dry_run: bool,
}

/// Request parameters for `measure.open_verification`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureOpenVerificationParams {
    pub repo: String,
    pub pr: u64,
    #[serde(default)]
    pub publish: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<AuthorityBasis>,
}

/// Request parameters for `measure.refresh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureRefreshParams {
    pub repo: String,
    pub pr: u64,
    #[serde(default)]
    pub publish: bool,
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameter set identity and version attached to a ticket or obligation decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureParameterSetRef {
    pub id: String,
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// Staging grant identity and revision attached to a staged obligation decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureGrantRevisionRef {
    pub id: String,
    pub revision: u64,
}

/// Accepted performance budget snapshot recorded in a decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureDecisionBudget {
    pub statistic: String,
    pub ceiling: f64,
    pub unit: String,
    pub samples: u64,
    pub warmup: u64,
    pub load: String,
}

/// Observed sample interval and counts computed by the performance judge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureObservedStats {
    pub low: f64,
    #[serde(default)]
    pub high: Option<f64>,
    pub ok: u64,
    pub censored: u64,
    pub invalid: u64,
}

/// Judged outcome for one performance obligation on a PR head.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureObligationDecision {
    pub id: String,
    pub workload: String,
    pub input_class: String,
    pub verdict: MeasureVerdictKind,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub ticket: Option<String>,
    #[serde(default)]
    pub workload_digest: Option<String>,
    #[serde(default)]
    pub budget: Option<MeasureDecisionBudget>,
    #[serde(default)]
    pub parameter_set: Option<MeasureParameterSetRef>,
    #[serde(default)]
    pub staging_grant: Option<MeasureGrantRevisionRef>,
    #[serde(default)]
    pub observed: Option<MeasureObservedStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub improvement: Option<f64>,
}

/// Judged performance obligations for one closing issue on a PR head.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureIssueDecision {
    pub number: u64,
    pub block_digest: String,
    #[serde(default)]
    pub obligations: Vec<MeasureObligationDecision>,
}

/// Versioned performance decision anchored strictly to `(repo, pr, head, declaration_identity)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasurePerformanceDecision {
    pub version: u32,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub decided_at: String,
    pub declaration_identity: String,
    pub verdict: MeasureVerdictKind,
    #[serde(default)]
    pub issues: Vec<MeasureIssueDecision>,
}

/// GitHub check-run publication metadata returned by `measure.import --publish` and `measure.refresh --publish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasurePublicationView {
    pub check_run_id: u64,
    pub external_id: String,
    pub conclusion: MeasureConclusionKind,
}

/// Confirmation receipt publication summary returned by confirm-stage `measure.import --publish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureConfirmationView {
    pub verdict: MeasureVerdictKind,
    pub receipt: u64,
    pub closed: bool,
    #[serde(default)]
    pub bug: Option<u64>,
    pub next: MeasureConfirmationNext,
}

/// Structured response for `measure.ticket`, `measure.claim`, and `measure.import`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureTicketResult {
    pub repo: String,
    pub action: MeasureAction,
    pub dry_run: bool,
    #[serde(default)]
    pub ticket: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<MeasurePerformanceDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<MeasurePublicationView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<MeasureConfirmationView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_check: Option<MeasureDigestCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<BTreeMap<String, String>>,
}

/// Per-source-issue outcome row returned by `measure.open_verification`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureOpenVerificationIssueRow {
    pub source: u64,
    #[serde(default)]
    pub verification_issue: Option<u64>,
    pub action: MeasureOpenVerificationAction,
    #[serde(default)]
    pub gates: Vec<u64>,
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// Structured response for `measure.open_verification`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureOpenVerificationResult {
    pub repo: String,
    pub action: MeasureOpenVerificationAction,
    pub dry_run: bool,
    pub pr: u64,
    #[serde(default)]
    pub issues: Vec<MeasureOpenVerificationIssueRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

/// Structured response for `measure.refresh`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasureRefreshResult {
    pub repo: String,
    pub action: MeasureRefreshAction,
    pub dry_run: bool,
    pub pr: u64,
    #[serde(default)]
    pub decision: Option<MeasurePerformanceDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<MeasurePublicationView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn measure_verdicts_and_conclusions_preserve_wire_strings() {
        for (verdict, expected) in [
            (MeasureVerdictKind::Passed, "passed"),
            (MeasureVerdictKind::Failed, "failed"),
            (MeasureVerdictKind::Inconclusive, "inconclusive"),
            (MeasureVerdictKind::Blocked, "blocked"),
            (MeasureVerdictKind::Staged, "staged"),
            (MeasureVerdictKind::None, "none"),
        ] {
            assert_eq!(verdict.as_str(), expected);
            assert_eq!(verdict.to_string(), expected);
            assert_eq!(expected.parse(), Ok(verdict));
            assert_eq!(serde_json::to_value(verdict).unwrap(), json!(expected));
        }
        for (conclusion, expected) in [
            (MeasureConclusionKind::Success, "success"),
            (MeasureConclusionKind::Failure, "failure"),
            (MeasureConclusionKind::ActionRequired, "action_required"),
        ] {
            assert_eq!(conclusion.as_str(), expected);
            assert_eq!(conclusion.to_string(), expected);
            assert_eq!(expected.parse(), Ok(conclusion));
            assert_eq!(serde_json::to_value(conclusion).unwrap(), json!(expected));
        }
    }

    #[test]
    fn refine_and_measure_params_reject_unknown_fields() {
        let bad_cases = [
            serde_json::from_value::<RefineNextParams>(json!({ "repo": "a/b", "extra": 1 }))
                .is_err(),
            serde_json::from_value::<RefineBriefParams>(
                json!({ "repo": "a/b", "issue": 1, "extra": true }),
            )
            .is_err(),
            serde_json::from_value::<RefineApplyParams>(
                json!({ "repo": "a/b", "issue": 1, "draft_body": "x", "unknown": 2 }),
            )
            .is_err(),
            serde_json::from_value::<RefineRefreshParams>(
                json!({ "repo": "a/b", "issue": 1, "bogus": 1 }),
            )
            .is_err(),
            serde_json::from_value::<MeasureTicketParams>(json!({
                "repo": "a/b", "issue": 1, "obligation": "o", "stage": "baseline", "extra": 1
            }))
            .is_err(),
            serde_json::from_value::<MeasureClaimParams>(
                json!({ "repo": "a/b", "ticket_id": "t1", "extra": 1 }),
            )
            .is_err(),
            serde_json::from_value::<MeasureImportParams>(
                json!({ "repo": "a/b", "ticket_id": "t1", "observation_json": "{}", "extra": 1 }),
            )
            .is_err(),
            serde_json::from_value::<MeasureOpenVerificationParams>(
                json!({ "repo": "a/b", "pr": 1, "extra": 1 }),
            )
            .is_err(),
            serde_json::from_value::<MeasureRefreshParams>(
                json!({ "repo": "a/b", "pr": 1, "extra": 1 }),
            )
            .is_err(),
        ];
        assert!(bad_cases.into_iter().all(|rejected| rejected));
    }

    #[test]
    fn open_pr_is_optional_on_the_wire_and_closed_to_refresh() {
        let open_pr = json!({ "pr_number": 7, "head_sha": "a".repeat(40) });
        let round_trip = |mut request: serde_json::Value| {
            let brief = request.get("draft_body").is_none();
            let encode = |request: &serde_json::Value| {
                if brief {
                    json!(serde_json::from_value::<RefineBriefParams>(request.clone()).unwrap())
                } else {
                    json!(serde_json::from_value::<RefineApplyParams>(request.clone()).unwrap())
                }
            };
            assert_eq!(encode(&request).get("open_pr"), None);
            request["open_pr"] = open_pr.clone();
            assert_eq!(encode(&request)["open_pr"], open_pr);
        };
        round_trip(json!({ "repo": "a/b", "issue": 1 }));
        round_trip(json!({ "repo": "a/b", "issue": 1, "draft_body": "x" }));
        let refresh = json!({ "repo": "a/b", "issue": 1, "open_pr": open_pr });
        assert!(serde_json::from_value::<RefineRefreshParams>(refresh).is_err());
    }

    #[test]
    fn wrapped_paths_are_unwrapped_and_globs_and_names_are_kept() {
        for (written, path) in [
            ("__src/__init__.py__", "src/__init__.py"),
            ("`src/a.rs`", "src/a.rs"),
            ("`src/a.rs`#run", "src/a.rs#run"),
            ("**src/a.rs**", "src/a.rs"),
            ("__src/a.rs__", "src/a.rs"),
            ("__tests__", "__tests__"),
            ("src/__init__.py", "src/__init__.py"),
            ("**/ui/**", "**/ui/**"),
            ("**", "**"),
            ("**/*.rs", "**/*.rs"),
            ("src/**", "src/**"),
            ("**README**", "README"),
            ("__README__", "__README__"),
            ("__src/__tests____", "src/__tests__"),
            ("__src/a.py#__init____", "src/a.py#__init__"),
            ("#__init__", "#__init__"),
            ("__tests__/__fixtures__", "__tests__/__fixtures__"),
            ("__tests__/__init__.py", "__tests__/__init__.py"),
            ("__main__.py#__init__", "__main__.py#__init__"),
            ("__src/a.py#__init__", "__src/a.py#__init__"),
            ("____tests__/a.ts__", "__tests__/a.ts"),
        ] {
            assert_eq!(unwrap_path(written), path);
        }
        for (written, plain) in [
            (
                "reads: []\nresources:\n  - `d`",
                "reads: []\nresources:\n  - `d`",
            ),
            ("reads:\n# b: c\n- `a` # d", "reads:\n# b: c\n- \"a\" # d"),
            ("reads:\n- `a#b`", "reads:\n- \"a#b\""),
            ("reads:\n- `a # b`", "reads:\n- `a # b`"),
            (
                "reads: ['`a`', \"b #c\"] # d",
                "reads: [\"a\", \"b #c\"] # d",
            ),
            ("reads: ['**README**']", "reads: [\"README\"]"),
            ("reads: ['**/x/**']", "reads: ['**/x/**']"),
        ] {
            assert_eq!(unwrap_lane_paths(written), plain);
        }
    }
}
