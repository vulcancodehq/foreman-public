//! Receipts and judge instructions of `perf_cycles`, as earlier releases read and stored them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CanonicalReceipt, CycleOutcome, is_token, sole_receipt};
use crate::judge::{JudgeRequest, JudgeRole};

pub(super) const CONTEXT_KEY: &str = "perf_cycle";
const RECEIPT_OPENING: &str = "<!-- prospector-m4-perf-proof:v";

const DRAFTER_RUBRIC: &str = r"If the context has `perf_cycle`, an open pull request already implements this issue and a benchmark found its improvement missing or too small. `perf_cycle` holds the newest `proof`, the `measurements` of every cycle so far and a bounded part of the pull request's diff in `files`, which `main` does not contain.

- Compare the base and head numbers of all measurements: `nonDbP50Ms`, `zodP50Ms`, `dbWallP50Ms`, `dbQueriesP50` and the callsites under `statements`. Find where the remaining time is spent, and do not repeat a target that a measurement already ruled out.
- State in `## Choices made` whether the scope is retained or revised, with the numbers that decide it. The lane continues on the same pull request, so `touches` covers its present changes and the new ones.
- Give each new target a deterministic local bound on work, such as queries, rows or calls per request, that a test can check without timing. Do not promise a latency.
- If the measurements point to a migration, an index, a schema change or a limit that only production shows, add a `Founder call:` with that evidence under `## Open questions`.";

const VERIFIER_RUBRIC: &str = r"If the context has `perf_cycle`, an open pull request already implements the issue, and a benchmark found its improvement missing or too small. Its `files` are a bounded part of the diff, which `main` does not contain. Check also:

1. `## Choices made` says whether the scope is retained or revised, and the `measurements` support that choice.
2. Each new target has a deterministic local bound on work that a test can check without timing, and no latency is promised.
3. `touches` covers the present changes of the pull request and the new ones.
4. If the measurements point to a migration, an index, a schema change or a limit that only production shows, the draft asks the founder. Otherwise set `founder_questions` and put the `Founder call:` in `questions`.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatementMetric {
    callsite: String,
    verb: String,
    calls_p50: f64,
    wall_p50_ms: f64,
    rows_p50: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArmMetrics {
    p50_ms: f64,
    p95_ms: f64,
    server_total_p50_ms: Option<f64>,
    db_wall_p50_ms: Option<f64>,
    db_queries_p50: Option<f64>,
    non_db_p50_ms: Option<f64>,
    zod_p50_ms: Option<f64>,
    response_bytes: u64,
    #[serde(default)]
    statements: Vec<StatementMetric>,
}

/// The numbers of a receipt. Both arms are absent if nothing was measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Telemetry {
    #[serde(default)]
    pairs: u32,
    #[serde(default)]
    improved_pairs: u32,
    paired_delta_p50_ms: Option<f64>,
    baseline_p50_ms: Option<f64>,
    base: Option<ArmMetrics>,
    head: Option<ArmMetrics>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    schema_version: u32,
    repo: String,
    pr: u64,
    issue: u64,
    case_id: String,
    base_sha: String,
    head_sha: String,
    run_id: String,
    conclusion: String,
    reason_code: String,
    #[serde(flatten)]
    telemetry: Telemetry,
}

fn outcome(conclusion: &str, reason_code: &str) -> CycleOutcome {
    match (conclusion, reason_code) {
        ("success", "verified_improvement") => CycleOutcome::Pass,
        ("failure", "no_improvement") | ("neutral", "partial_improvement") => CycleOutcome::Rescope,
        ("failure", "regression" | "response_mismatch" | "arm_http_error" | "envelope_invalid") => {
            CycleOutcome::Resume
        }
        ("neutral", "stale_base") => CycleOutcome::StaleBase,
        ("neutral", "superseded") => CycleOutcome::Superseded,
        _ => CycleOutcome::Hold,
    }
}

pub(super) fn parse(summary: &str) -> Option<CanonicalReceipt> {
    let (version, encoded) = sole_receipt(summary, RECEIPT_OPENING)?;
    let receipt: Receipt = serde_json::from_str(encoded).ok()?;
    let is_versioned =
        matches!(version, "1" | "2") && receipt.schema_version.to_string() == version;
    let is_run = receipt.run_id.len() == 26
        && is_token(&receipt.run_id, |b| matches!(b, b'A'..=b'Z' | b'2'..=b'7'));
    (is_versioned && is_run).then(|| CanonicalReceipt {
        schema_version: receipt.schema_version,
        outcome: outcome(&receipt.conclusion, &receipt.reason_code),
        repo: receipt.repo,
        pr: receipt.pr,
        issue: receipt.issue,
        case_id: receipt.case_id,
        base_sha: receipt.base_sha,
        head_sha: receipt.head_sha,
        run_id: receipt.run_id,
        conclusion: receipt.conclusion,
        reason_code: receipt.reason_code,
        evidence: Value::Null,
        telemetry: Some(Box::new(receipt.telemetry)),
    })
}

impl JudgeRequest {
    /// The benchmark instructions, if the context has a cycle of this format.
    pub(crate) fn legacy_perf_rubric(&self) -> Option<&'static str> {
        self.context.get(CONTEXT_KEY)?;
        match (self.role, &self.resume_session_id) {
            (JudgeRole::Drafter, _) => Some(DRAFTER_RUBRIC),
            (JudgeRole::Verifier, None) => Some(VERIFIER_RUBRIC),
            _ => None,
        }
    }
}
