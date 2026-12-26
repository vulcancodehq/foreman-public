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
