use serde::{Deserialize, Serialize};

pub type GateId = String;

pub const GATE_CODE_REVIEW: &str = "code_review";
pub const GATE_VISUAL_QA: &str = "visual_qa";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationGate {
    pub gate_id: GateId,
    pub check_name: String,
}

impl VerificationGate {
    /// Maps the two built-in review contexts to stable IDs and prefixes other check names with
    /// `check:`.
    pub fn from_check_name(check_name: &str) -> Self {
        let gate_id = if check_name.eq_ignore_ascii_case("Pair review") {
            GATE_CODE_REVIEW.to_owned()
        } else if check_name.eq_ignore_ascii_case("Visual QA") {
            GATE_VISUAL_QA.to_owned()
        } else {
            format!("check:{check_name}")
        };
        Self {
            gate_id,
            check_name: check_name.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    Pending,
    Passed,
    Failed,
    ChangesRequested,
    Waived,
    Blocked,
}

impl GateState {
    fn satisfies_gate(self) -> bool {
        matches!(self, Self::Passed | Self::Waived)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateStatus {
    #[serde(flatten)]
    pub gate: VerificationGate,
    pub head_sha: Option<String>,
    pub state: GateState,
    #[serde(default)]
    pub lacks: Vec<String>,
    pub artifacts_url: Option<String>,
}

/// A set is satisfied when every supplied gate is passed or waived, including an empty set.
pub fn all_gates_passed(gates: &[GateStatus]) -> bool {
    gates.iter().all(|gate| gate.state.satisfies_gate())
}

/// Returns unsatisfied gates in input order.
pub fn blocking_gates(gates: &[GateStatus]) -> Vec<&GateStatus> {
    gates
        .iter()
        .filter(|gate| !gate.state.satisfies_gate())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_passed_waived_and_blocking_gates() {
        let gates = [
            (GATE_CODE_REVIEW, GateState::Passed),
            (GATE_VISUAL_QA, GateState::Waived),
            ("accessibility", GateState::Pending),
            ("load_test", GateState::Failed),
            ("compliance", GateState::ChangesRequested),
            ("release", GateState::Blocked),
        ]
        .map(|(id, state)| GateStatus {
            gate: VerificationGate {
                gate_id: id.to_owned(),
                check_name: id.to_owned(),
            },
            head_sha: None,
            state,
            lacks: Vec::new(),
            artifacts_url: None,
        });
        assert!(all_gates_passed(&[]));
        assert!(all_gates_passed(&gates[..2]));
        assert!(!all_gates_passed(&gates));
        assert_eq!(
            blocking_gates(&gates),
            gates[2..].iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn gate_status_defaults_missing_lacks_to_empty() {
        let gate: GateStatus = serde_json::from_value(serde_json::json!({
            "gate_id": "visual_qa",
            "check_name": "Visual QA",
            "head_sha": "abc",
            "state": "failed",
        }))
        .unwrap();
        assert_eq!(gate.gate.gate_id, GATE_VISUAL_QA);
        assert_eq!(gate.state, GateState::Failed);
        assert!(gate.lacks.is_empty());
    }
}
