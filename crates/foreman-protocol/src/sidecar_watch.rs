use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarObservation {
    pub id: Uuid,
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub ts_unix: i64,
    #[serde(flatten)]
    pub change: SidecarChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SidecarChange {
    Started {
        pid: u32,
    },
    Held {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
    Result {
        status: String,
        reason: Option<String>,
    },
    Gate {
        conclusion: String,
        reasons: Vec<String>,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn diagnostic_and_qa_observations_round_trip_their_wire_fields() {
        let id = Uuid::from_u128(17);
        let head_sha = "a".repeat(40);
        for change in [
            json!({"state": "started", "pid": 701}),
            json!({"state": "held", "reason": "concurrency_limit"}),
            json!({"state": "held", "reason": "concurrency_limit", "status": "resource_waiting"}),
            json!({"state": "result", "status": "passed", "reason": null}),
            json!({"state": "result", "status": "failed", "reason": "internal"}),
            json!({"state": "gate", "conclusion": "failure", "reasons": ["evidence"]}),
        ] {
            let mut wire = json!({
                "id": id, "repo": "acme/app", "pr": 7, "head_sha": head_sha, "ts_unix": 31,
            });
            wire.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            let observation = serde_json::from_value::<SidecarObservation>(wire.clone()).unwrap();
            assert_eq!(observation.id, id);
            assert_eq!(observation.pr, 7);
            assert_eq!(serde_json::to_value(observation).unwrap(), wire);
        }
    }
}
