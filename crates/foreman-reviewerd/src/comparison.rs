//! Comparison validation and performance evidence anchored to the reviewed head.

use std::collections::HashMap;
use std::path::Path;

use foreman_git::{ConflictCandidate, ConflictOracle, GitError, validate_commit_sha};
use foreman_protocol::MergeableLocal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::{PerformanceVerdict, StoredPerformanceDecision};

pub const PERFORMANCE_DECISION_MARKER: &str = "Performance decision: ";
pub const PERFORMANCE_CHECK_NAME: &str = "Performance evidence";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrComparisonSnapshot {
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobComparisonAnchor {
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
    pub merge_base_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum StaleReason {
    HeadMoved {
        expected: String,
        actual: String,
    },
    BaseRefChanged {
        expected: String,
        actual: String,
    },
    MergeBaseChanged {
        expected: String,
        actual: Option<String>,
    },
    ConflictingMerge {
        conflicting_files: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ComparisonOutcome {
    Valid {
        current_base_sha: String,
        merge_base_sha: String,
        base_moved_disjoint: bool,
    },
    Stale(StaleReason),
}

impl ComparisonOutcome {
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid { .. })
    }
}

/// Accepts a fast-moving base when its merge base is unchanged and it merges cleanly.
pub fn confirm_comparison(
    oracle: &ConflictOracle,
    mirror_path: &Path,
    anchor: &JobComparisonAnchor,
    current: &PrComparisonSnapshot,
) -> Result<ComparisonOutcome, GitError> {
    let expected_head = validate_commit_sha(&anchor.head_sha)?;
    let actual_head = validate_commit_sha(&current.head_sha)?;
    if actual_head != expected_head {
        return Ok(ComparisonOutcome::Stale(StaleReason::HeadMoved {
            expected: expected_head,
            actual: actual_head,
        }));
    }
    if current.base_ref_name != anchor.base_ref_name {
        return Ok(ComparisonOutcome::Stale(StaleReason::BaseRefChanged {
            expected: anchor.base_ref_name.clone(),
            actual: current.base_ref_name.clone(),
        }));
    }

    let actual_base = validate_commit_sha(&current.base_sha)?;
    let expected_base = validate_commit_sha(&anchor.base_sha)?;
    let expected_merge_base = validate_commit_sha(&anchor.merge_base_sha)?;

    if oracle.is_clean_disjoint_merge(
        mirror_path,
        &actual_base,
        &expected_head,
        &expected_merge_base,
    )? {
        return Ok(ComparisonOutcome::Valid {
            current_base_sha: actual_base.clone(),
            merge_base_sha: expected_merge_base,
            base_moved_disjoint: actual_base != expected_base,
        });
    }

    let check = oracle.check_one(
        mirror_path,
        &actual_base,
        &ConflictCandidate::new(current.pr_number, &expected_head),
    )?;
    if check.merge_base_sha.as_deref() != Some(expected_merge_base.as_str()) {
        return Ok(ComparisonOutcome::Stale(StaleReason::MergeBaseChanged {
            expected: expected_merge_base,
            actual: check.merge_base_sha,
        }));
    }
    Ok(ComparisonOutcome::Stale(StaleReason::ConflictingMerge {
        conflicting_files: if check.mergeable == MergeableLocal::Conflicting {
            check.conflicting_files
        } else {
            Vec::new()
        },
    }))
}

pub fn unchanged_pr(
    oracle: &ConflictOracle,
    mirror_path: &Path,
    anchor: &JobComparisonAnchor,
    current: &PrComparisonSnapshot,
) -> Result<ComparisonOutcome, GitError> {
    confirm_comparison(oracle, mirror_path, anchor, current)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerformanceIssueDeclaration {
    pub number: u64,
    #[serde(default)]
    pub block_digest: Option<String>,
    #[serde(default)]
    pub has_bullet: bool,
    #[serde(default)]
    pub block_unreadable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerformanceObligationVerdict {
    pub verdict: PerformanceVerdict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerformanceDecisionIssue {
    pub number: u64,
    pub block_digest: String,
    pub obligations: Vec<PerformanceObligationVerdict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerformanceDecisionPayload {
    pub version: u32,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub decided_at: String,
    pub declaration_identity: String,
    pub verdict: PerformanceVerdict,
    pub issues: Vec<PerformanceDecisionIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceCheckRun {
    pub id: u64,
    pub name: String,
    pub head_sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub app_id: Option<u64>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceDecisionSource {
    NotRequired,
    CheckRun,
    LocalStore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum PerformanceBlockReason {
    BlockUnreadable,
    BulletWithoutBlock,
    BlockWithoutBullet,
    NoForemanApp,
    BaseNotDefault,
    NoDecision,
    DecisionNotSuccess,
    DecisionUnreadable,
    DecisionHeadMismatch,
    DecisionRepoOrPrMismatch,
    DecisionIssuesDiffer,
    DecisionDigestDiffers,
    DeclarationDiffers,
}

impl PerformanceBlockReason {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PerformanceGateOutcome {
    Allowed {
        verdict: PerformanceVerdict,
        source: PerformanceDecisionSource,
    },
    Blocked {
        reasons: Vec<PerformanceBlockReason>,
    },
}

#[derive(Debug, Clone)]
pub struct PerformanceGateInput<'a> {
    pub repo: &'a str,
    pub pr_number: u64,
    pub head_sha: &'a str,
    pub base_ref_name: &'a str,
    pub default_branch: &'a str,
    pub declaration_identity: &'a str,
    pub performance_app_id: Option<u64>,
    pub issues: &'a [PerformanceIssueDeclaration],
    pub head_check_runs: &'a [PerformanceCheckRun],
    pub stored_decision: Option<&'a StoredPerformanceDecision>,
}

pub fn combined_issues_block_digest(issues: &[PerformanceIssueDeclaration]) -> String {
    let mut pairs: Vec<(u64, &str)> = issues
        .iter()
        .filter_map(|i| i.block_digest.as_deref().map(|d| (i.number, d)))
        .collect();
    pairs.sort_unstable_by_key(|(num, _)| *num);
    let mut hasher = Sha256::new();
    for (num, digest) in pairs {
        hasher.update(format!("{num}:{digest}\n").as_bytes());
    }
    data_encoding::HEXLOWER.encode(&hasher.finalize())
}

pub fn parse_performance_decision(run: &PerformanceCheckRun) -> Option<PerformanceDecisionPayload> {
    let first_line = run.summary.as_deref()?.lines().next()?;
    let payload: PerformanceDecisionPayload =
        serde_json::from_str(first_line.strip_prefix(PERFORMANCE_DECISION_MARKER)?).ok()?;
    let valid = payload.version == 1
        && payload.pr > 0
        && foreman_protocol::is_hex_len(&payload.head, 40)
        && foreman_protocol::is_hex_len(&payload.declaration_identity, 64)
        && chrono::DateTime::parse_from_rfc3339(&payload.decided_at).is_ok()
        && payload.issues.iter().all(|i| {
            i.number > 0
                && foreman_protocol::is_hex_len(&i.block_digest, 64)
                && !i.obligations.is_empty()
        });
    valid.then_some(payload)
}

fn blocked(reason: PerformanceBlockReason) -> PerformanceGateOutcome {
    PerformanceGateOutcome::Blocked {
        reasons: vec![reason],
    }
}

/// Evaluates performance evidence strictly on `head_sha` (zero O(commits) scan, zero TTL).
pub fn evaluate_performance_gate(input: &PerformanceGateInput<'_>) -> PerformanceGateOutcome {
    evaluate_performance_gate_with_decision(input).0
}

/// Evaluates performance evidence strictly on `head_sha`, returning the matched check-run
/// [`PerformanceDecisionPayload`] alongside an allowed [`PerformanceDecisionSource::CheckRun`]
/// outcome so callers do not need to re-scan or re-parse check runs.
pub(crate) fn evaluate_performance_gate_with_decision(
    input: &PerformanceGateInput<'_>,
) -> (PerformanceGateOutcome, Option<PerformanceDecisionPayload>) {
    if let Some(reason) = input.issues.iter().find_map(incomplete_declaration) {
        return (blocked(reason), None);
    }

    let head_lower = input.head_sha.to_ascii_lowercase();
    let newest_run = input.performance_app_id.and_then(|app_id| {
        input
            .head_check_runs
            .iter()
            .filter(|r| {
                r.name == PERFORMANCE_CHECK_NAME
                    && r.app_id == Some(app_id)
                    && r.head_sha.eq_ignore_ascii_case(&head_lower)
            })
            .max_by_key(|r| r.id)
    });

    if input.issues.is_empty() && newest_run.is_none() && input.stored_decision.is_none() {
        return (
            PerformanceGateOutcome::Allowed {
                verdict: PerformanceVerdict::None,
                source: PerformanceDecisionSource::NotRequired,
            },
            None,
        );
    }
    if input.base_ref_name != input.default_branch {
        return (blocked(PerformanceBlockReason::BaseNotDefault), None);
    }

    if let Some(run) = newest_run {
        if run.status != "completed" || run.conclusion.as_deref() != Some("success") {
            return (blocked(PerformanceBlockReason::DecisionNotSuccess), None);
        }
        let Some(dec) = parse_performance_decision(run) else {
            return (blocked(PerformanceBlockReason::DecisionUnreadable), None);
        };
        let outcome = validate_decision_anchor(
            input,
            (&dec.repo, dec.pr, &dec.head, &dec.declaration_identity),
            (dec.verdict, &dec.issues),
            PerformanceDecisionSource::CheckRun,
        );
        let matched = matches!(outcome, PerformanceGateOutcome::Allowed { .. }).then_some(dec);
        return (outcome, matched);
    }

    if let Some(stored) = input.stored_decision {
        if stored.block_digest != combined_issues_block_digest(input.issues) {
            return (blocked(PerformanceBlockReason::DecisionDigestDiffers), None);
        }
        let Ok(issues) = serde_json::from_str::<Vec<PerformanceDecisionIssue>>(&stored.issues_json)
        else {
            return (blocked(PerformanceBlockReason::DecisionUnreadable), None);
        };
        return (
            validate_decision_anchor(
                input,
                (
                    &stored.repo,
                    stored.pr_number,
                    &stored.head_sha,
                    &stored.declaration_identity,
                ),
                (stored.verdict, &issues),
                PerformanceDecisionSource::LocalStore,
            ),
            None,
        );
    }

    (
        blocked(if input.performance_app_id.is_none() {
            PerformanceBlockReason::NoForemanApp
        } else {
            PerformanceBlockReason::NoDecision
        }),
        None,
    )
}

fn incomplete_declaration(issue: &PerformanceIssueDeclaration) -> Option<PerformanceBlockReason> {
    if issue.block_unreadable {
        return Some(PerformanceBlockReason::BlockUnreadable);
    }
    if issue.block_digest.is_none() {
        return Some(PerformanceBlockReason::BulletWithoutBlock);
    }
    if !issue.has_bullet {
        return Some(PerformanceBlockReason::BlockWithoutBullet);
    }
    None
}

fn validate_decision_anchor(
    input: &PerformanceGateInput<'_>,
    (repo, pr, head, declaration_identity): (&str, u64, &str, &str),
    (verdict, issues): (PerformanceVerdict, &[PerformanceDecisionIssue]),
    source: PerformanceDecisionSource,
) -> PerformanceGateOutcome {
    if !repo.eq_ignore_ascii_case(input.repo) || pr != input.pr_number {
        return blocked(PerformanceBlockReason::DecisionRepoOrPrMismatch);
    }
    if !head.eq_ignore_ascii_case(input.head_sha) {
        return blocked(PerformanceBlockReason::DecisionHeadMismatch);
    }
    if declaration_identity != input.declaration_identity {
        return blocked(PerformanceBlockReason::DeclarationDiffers);
    }

    let expected: HashMap<u64, &str> = input
        .issues
        .iter()
        .filter_map(|i| i.block_digest.as_deref().map(|d| (i.number, d)))
        .collect();
    if issues.len() != expected.len() {
        return blocked(PerformanceBlockReason::DecisionIssuesDiffer);
    }
    let mut seen = HashMap::with_capacity(issues.len());
    for i in issues {
        if seen.insert(i.number, ()).is_some() || !expected.contains_key(&i.number) {
            return blocked(PerformanceBlockReason::DecisionIssuesDiffer);
        }
        if expected.get(&i.number).copied() != Some(i.block_digest.as_str()) {
            return blocked(PerformanceBlockReason::DecisionDigestDiffers);
        }
    }

    let passed = verdict.is_passing()
        && (verdict == PerformanceVerdict::None) == issues.is_empty()
        && issues.iter().all(|i| {
            !i.obligations.is_empty()
                && i.obligations
                    .iter()
                    .all(|o| o.verdict.is_obligation_passing())
        });
    if !passed {
        return blocked(PerformanceBlockReason::DecisionNotSuccess);
    }
    PerformanceGateOutcome::Allowed { verdict, source }
}
