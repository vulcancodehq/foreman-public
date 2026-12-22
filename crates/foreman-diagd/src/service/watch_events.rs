use std::collections::VecDeque;
use std::sync::Mutex;

pub(super) use foreman_protocol::sidecar_watch::SidecarChange as DiagnosticChange;
use foreman_protocol::{RpcError, sidecar_watch::SidecarObservation};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::to_json;
use crate::rpc::PrCheckParams;

const MAX_OBSERVATIONS: usize = 128;

#[derive(Default)]
pub(super) struct DiagnosticWatch(Mutex<VecDeque<Observation>>);

#[derive(Serialize)]
struct Observation {
    #[serde(flatten)]
    event: SidecarObservation,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
}

impl DiagnosticWatch {
    pub(super) fn record(&self, params: &PrCheckParams, change: DiagnosticChange, ts_unix: i64) {
        let Some(pr) = params.pr.filter(|pr| *pr > 0) else {
            return;
        };
        let run_id = params.configured.as_ref().and(params.job_id.as_ref());
        let mut observations = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(change, DiagnosticChange::Held { .. })
            && observations
                .iter()
                .rev()
                .filter(|old| old.run_id.is_some() == run_id.is_some())
                .map(|old| &old.event)
                .find(|old| {
                    old.repo == params.repo && old.pr == pr && old.head_sha == params.commit_sha
                })
                .is_some_and(|old| old.change == change)
        {
            return;
        }
        if observations.len() == MAX_OBSERVATIONS {
            observations.pop_front();
        }
        observations.push_back(Observation {
            run_id: run_id.cloned(),
            event: SidecarObservation {
                id: Uuid::new_v4(),
                repo: params.repo.clone(),
                pr,
                head_sha: params.commit_sha.clone(),
                ts_unix,
                change,
            },
        });
    }

    pub(super) fn snapshot(&self) -> Result<Value, RpcError> {
        to_json(&*self.0.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn diagnostic_watch_deduplicates_holds_per_pr_head_and_keeps_the_latest_transitions() {
        let watch = DiagnosticWatch::default();
        let mut params: PrCheckParams = serde_json::from_value(json!({
            "repo": "acme/app", "pr": 9, "commit_sha": "a".repeat(40),
        }))
        .unwrap();
        let held = || DiagnosticChange::Held {
            reason: "concurrency_limit".to_owned(),
            status: None,
        };
        watch.record(&params, DiagnosticChange::Started { pid: 701 }, 10);
        watch.record(&params, held(), 11);
        watch.record(&params, held(), 12);
        params.commit_sha = "b".repeat(40);
        watch.record(&params, held(), 13);
        let snapshot = watch.snapshot().unwrap();
        let rows = snapshot.as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["state"], "started");
        assert_eq!(rows[0]["pid"], 701);
        assert_eq!(rows[1]["state"], "held");
        assert_eq!(rows[1]["reason"], "concurrency_limit");
        assert_eq!(rows[1]["ts_unix"], 11);
        assert_eq!(rows[2]["head_sha"], params.commit_sha);

        for pr in 20..148 {
            params.pr = Some(pr);
            watch.record(&params, held(), 14);
        }
        let snapshot = watch.snapshot().unwrap();
        let rows = snapshot.as_array().unwrap();
        assert_eq!(rows.len(), 128);
        assert_eq!(rows[0]["pr"], 20);
        assert_eq!(rows[127]["pr"], 147);
    }
}
