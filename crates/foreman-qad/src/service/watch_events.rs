use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::Mutex;

use foreman_protocol::events::VisualDefaultScenario;
use foreman_protocol::sidecar_watch::{SidecarChange, SidecarObservation};
use foreman_protocol::{ERR_CONCURRENCY_LIMIT, ERR_RATE_LIMITED, RpcError};
use foreman_qa::{DefaultOutcome, GateEvaluation, QaVerdict, SanitizedDetail};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::{AssessmentOutcome, rpc_err};
use crate::rpc::{
    AssessmentTarget, ERR_BROKER_ERROR, ERR_CANCELLED, ERR_INTERNAL, ERR_INVALID_PARAMS,
};

const MAX_OBSERVATIONS: usize = 128;
const MAX_OBSERVATION_BYTES: usize = 192 * 1024;

pub(super) struct QaSubject {
    pub(super) repo: String,
    pub(super) pr: u64,
    pub(super) head_sha: String,
    pub(super) target: AssessmentTarget,
    pub(super) run_id: Option<String>,
}

impl QaSubject {
    pub(super) fn pull(repo: String, pr: u64, head_sha: String) -> Self {
        Self {
            repo,
            pr,
            head_sha,
            target: AssessmentTarget::Pull,
            run_id: None,
        }
    }
}

pub(super) fn assessment_change(
    result: &Result<(Value, AssessmentOutcome), RpcError>,
) -> Option<SidecarChange> {
    Some(match result {
        Ok((_, outcome)) => match outcome.verdict()? {
            QaVerdict::Blocked => SidecarChange::Held {
                reason: "qa_verdict_blocked".to_owned(),
                status: Some("blocked".to_owned()),
            },
            verdict => SidecarChange::Result {
                status: verdict.as_str().to_owned(),
                reason: None,
            },
        },
        Err(error)
            if matches!(
                error.code.as_str(),
                ERR_CONCURRENCY_LIMIT | ERR_RATE_LIMITED
            ) =>
        {
            SidecarChange::Held {
                reason: error.code.clone(),
                status: Some("resource_waiting".to_owned()),
            }
        }
        Err(error) if matches!(error.code.as_str(), ERR_BROKER_ERROR | ERR_INVALID_PARAMS) => {
            SidecarChange::Held {
                reason: error.code.clone(),
                status: Some("refused".to_owned()),
            }
        }
        Err(error) => SidecarChange::Result {
            status: if error.code == ERR_CANCELLED {
                "interrupted"
            } else {
                "failed"
            }
            .to_owned(),
            reason: Some(error.code.clone()),
        },
    })
}

pub(super) fn gate_change(evaluation: &GateEvaluation) -> SidecarChange {
    let conclusion = evaluation.conclusion.as_str().to_owned();
    SidecarChange::Gate {
        conclusion,
        reasons: evaluation
            .reasons
            .iter()
            .map(|reason| {
                reason
                    .split_once(':')
                    .map_or(reason.as_str(), |(code, _)| code)
                    .to_owned()
            })
            .collect(),
    }
}

#[derive(Serialize)]
struct QaObservation {
    #[serde(flatten)]
    observation: SidecarObservation,
    target: AssessmentTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scenarios: Option<Vec<VisualDefaultScenario>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scenario: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<SanitizedDetail>,
    #[serde(skip)]
    encoded_bytes: usize,
}

#[derive(Default)]
struct QaJournal {
    observations: VecDeque<QaObservation>,
    encoded_bytes: usize,
}

#[derive(Default)]
struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl QaObservation {
    fn encoded_len(&self) -> usize {
        let mut bytes = ByteCount::default();
        serde_json::to_writer(&mut bytes, self).map_or(usize::MAX, |()| bytes.0)
    }
}

#[derive(Default)]
pub(super) struct QaWatch(Mutex<QaJournal>);

impl QaWatch {
    pub(super) fn record(
        &self,
        subject: &QaSubject,
        change: SidecarChange,
        ts_unix: i64,
        outcome: Option<DefaultOutcome>,
    ) {
        let (scenarios, scenario, detail) = match outcome {
            Some(DefaultOutcome::Assessed(assessment)) => (Some(assessment.scenarios), None, None),
            Some(DefaultOutcome::Blocked { scenario, detail }) => {
                (Some(Vec::new()), scenario, Some(detail))
            }
            None => (None, None, None),
        };
        let is_gate = matches!(change, SidecarChange::Gate { .. });
        let deduplicate = matches!(change, SidecarChange::Held { .. }) || is_gate;
        let mut entry = QaObservation {
            observation: SidecarObservation {
                id: Uuid::new_v4(),
                ts_unix,
                repo: subject.repo.clone(),
                pr: subject.pr,
                head_sha: subject.head_sha.clone(),
                change,
            },
            target: subject.target,
            run_id: subject.run_id.clone(),
            scenarios,
            scenario,
            detail,
            encoded_bytes: 0,
        };
        entry.encoded_bytes = entry.encoded_len();
        if entry.encoded_bytes > MAX_OBSERVATION_BYTES {
            entry.scenarios = None;
            entry.encoded_bytes = entry.encoded_len();
            if entry.encoded_bytes > MAX_OBSERVATION_BYTES {
                return;
            }
        }
        let mut journal = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if deduplicate
            && journal
                .observations
                .iter()
                .rev()
                .find(|old| {
                    old.observation.repo == subject.repo
                        && old.observation.pr == subject.pr
                        && old.observation.head_sha == subject.head_sha
                        && old.target == subject.target
                        && matches!(old.observation.change, SidecarChange::Gate { .. }) == is_gate
                })
                .is_some_and(|old| old.observation.change == entry.observation.change)
        {
            return;
        }
        journal.encoded_bytes += entry.encoded_bytes;
        journal.observations.push_back(entry);
        while (journal.observations.len() > MAX_OBSERVATIONS
            || journal.encoded_bytes > MAX_OBSERVATION_BYTES)
            && let Some(oldest) = journal.observations.pop_front()
        {
            journal.encoded_bytes -= oldest.encoded_bytes;
        }
    }

    pub(super) fn snapshot(&self) -> Result<Value, RpcError> {
        let journal = self.0.lock().unwrap_or_else(|error| error.into_inner());
        serde_json::to_value(&journal.observations)
            .map_err(|error| rpc_err(ERR_INTERNAL, error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use foreman_qa::GateConclusion;
    use serde_json::json;

    use super::*;

    fn subject(pr: u64) -> QaSubject {
        QaSubject::pull("acme/app".to_owned(), pr, "a".repeat(40))
    }

    #[test]
    fn assessment_observations_distinguish_resource_waits_from_terminal_results() {
        let watch = QaWatch::default();
        let cases = [
            (ERR_CONCURRENCY_LIMIT, "held", "resource_waiting"),
            (ERR_RATE_LIMITED, "held", "resource_waiting"),
            (ERR_BROKER_ERROR, "held", "refused"),
            (ERR_INVALID_PARAMS, "held", "refused"),
            (ERR_CANCELLED, "result", "interrupted"),
            (ERR_INTERNAL, "result", "failed"),
        ];
        for (code, _, _) in cases {
            watch.record(
                &subject(7),
                assessment_change(&Err(RpcError::new(code, "test"))).unwrap(),
                30,
                None,
            );
        }
        let snapshot = watch.snapshot().unwrap();
        let rows = snapshot.as_array().unwrap();
        assert_eq!(rows.len(), cases.len());
        for (row, (code, state, status)) in rows.iter().zip(cases) {
            assert_eq!(row["reason"], code);
            assert_eq!(row["state"], state);
            assert_eq!(row["status"], status);
        }
    }

    #[test]
    fn qa_watch_deduplicates_gate_observations_per_pr_head_and_bounds_the_journal() {
        let watch = QaWatch::default();
        let mut pull = subject(7);
        let gate = GateEvaluation {
            head_sha: pull.head_sha.clone(),
            conclusion: GateConclusion::Failure,
            reasons: vec!["evidence_readback_unverified:details".to_owned()],
            external_id: "synthetic".to_owned(),
        };
        watch.record(&pull, gate_change(&gate), 10, None);
        watch.record(&pull, gate_change(&gate), 11, None);
        pull.head_sha = "b".repeat(40);
        watch.record(&pull, gate_change(&gate), 12, None);
        let snapshot = watch.snapshot().unwrap();
        let rows = snapshot.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["state"], "gate");
        assert_eq!(rows[0]["conclusion"], "failure");
        assert_eq!(rows[0]["reasons"], json!(["evidence_readback_unverified"]));
        assert_eq!(rows[0]["ts_unix"], 10);
        assert_eq!(rows[1]["head_sha"], pull.head_sha);

        for pr in 20..148 {
            watch.record(&subject(pr), SidecarChange::Started { pid: 42 }, 13, None);
        }
        let snapshot = watch.snapshot().unwrap();
        let rows = snapshot.as_array().unwrap();
        assert_eq!(rows.len(), 128);
        assert_eq!(rows[0]["pr"], 20);
        assert_eq!(rows[127]["pr"], 147);
    }

    #[test]
    fn qa_watch_keeps_the_latest_results_within_its_wire_budget() {
        use foreman_protocol::events::{VisualDefaultFinding, VisualScenarioVerdict};
        use foreman_qa::DefaultAssessment;

        let watch = QaWatch::default();
        let mut subject = subject(7);
        subject.target = AssessmentTarget::DefaultBranch;
        for (pr, len) in [(7, 100_000), (8, 100_000), (9, 200_000)] {
            subject.pr = pr;
            watch.record(
                &subject,
                SidecarChange::Result {
                    status: "failed".to_owned(),
                    reason: None,
                },
                30,
                Some(DefaultOutcome::Assessed(DefaultAssessment {
                    verdict: QaVerdict::Failed,
                    scenarios: vec![VisualDefaultScenario {
                        scenario: "header".to_owned(),
                        review_id: "a".repeat(64),
                        run: "r".repeat(len),
                        verdict: VisualScenarioVerdict::Failed,
                        findings: vec![VisualDefaultFinding {
                            severity: "high".to_owned(),
                            body: "header is missing".to_owned(),
                        }],
                        findings_omitted: 0,
                    }],
                })),
            );
        }
        let snapshot = watch.snapshot().unwrap();
        let rows = snapshot.as_array().unwrap();
        assert!(serde_json::to_vec(rows).unwrap().len() < 256 * 1024);
        let [retained, oversized] = rows.as_slice() else {
            panic!("expected the last two results");
        };
        assert_eq!(retained["pr"], 8);
        assert_eq!(
            retained["scenarios"][0]["run"].as_str().unwrap().len(),
            100_000
        );
        assert_eq!(
            retained["scenarios"][0]["findings"],
            json!([{"severity": "high", "body": "header is missing"}])
        );
        assert_eq!(oversized["pr"], 9);
        assert_eq!(oversized["status"], "failed");
        assert!(oversized.get("scenarios").is_none());
    }
}
