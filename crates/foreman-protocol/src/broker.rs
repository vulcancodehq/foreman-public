use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerPingStatus<G = Uuid, R = String> {
    pub status: String,
    pub generation: G,
    pub role: R,
    /// `false` when the broker predates `CapClaims::workflow_grants`.
    #[serde(default)]
    pub workflow_claims_supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BrokerPingGeneration {
    Identifier(String),
    Number(Number),
}

/// Broker status with the role-specific telemetry forwarded by `bootstrap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerPingResult {
    #[serde(flatten)]
    pub ping: BrokerPingStatus<BrokerPingGeneration>,
    #[serde(flatten)]
    pub telemetry: Map<String, Value>,
}

impl BrokerPingResult {
    /// Repositories for which the broker can issue workflow tokens. Empty when the broker
    /// predates `workflow_app` or reports a malformed list.
    pub fn workflow_app_repos(&self) -> Vec<&str> {
        self.telemetry
            .get("workflow_app_repos")
            .and_then(Value::as_array)
            .and_then(|repos| repos.iter().map(Value::as_str).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use serde::de::IgnoredAny;
    use serde_json::json;

    use super::*;

    #[test]
    fn broker_ping_preserves_generation_and_telemetry() {
        let id = Uuid::from_u128(42);
        for generation in [json!(1), json!(id)] {
            let wire = json!({
                "status": "ok",
                "generation": generation,
                "role": "founder",
                "workflow_claims_supported": true,
                "control_plane_app_configured": false,
                "secrets_loaded": {"capability_secret_mlocked": true},
            });
            let result: BrokerPingResult = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(result).unwrap(), wire);
            let sidecar = serde_json::from_value::<BrokerPingStatus>(wire);
            if generation.is_string() {
                assert_eq!(sidecar.unwrap().generation, id);
            } else {
                assert!(sidecar.is_err());
            }
        }

        let relay: BrokerPingStatus<Uuid, Option<IgnoredAny>> =
            serde_json::from_value(json!({"status": "ok", "generation": id})).unwrap();
        assert_eq!(relay.generation, id);
        assert!(relay.role.is_none());
    }

    #[test]
    fn a_broker_ping_reports_workflow_claims_only_when_the_broker_does() {
        for (reported, expected) in [(None, false), (Some(false), false), (Some(true), true)] {
            let mut wire = json!({"status": "ok", "generation": 1, "role": "founder"});
            if let Some(reported) = reported {
                wire["workflow_claims_supported"] = json!(reported);
            }
            let result: BrokerPingResult = serde_json::from_value(wire).unwrap();
            assert_eq!(result.ping.workflow_claims_supported, expected);
            assert!(result.telemetry.is_empty());
        }
    }

    #[test]
    fn a_broker_ping_lists_workflow_repos_only_when_well_formed() {
        for (reported, expected) in [
            (None, vec![]),
            (Some(json!([])), vec![]),
            (
                Some(json!(["acme/api", "acme/app"])),
                vec!["acme/api", "acme/app"],
            ),
            (Some(json!(["acme/api", 7])), vec![]),
            (Some(json!("acme/api")), vec![]),
        ] {
            let mut wire = json!({"status": "ok", "generation": 1, "role": "founder"});
            if let Some(reported) = reported {
                wire["workflow_app_repos"] = reported;
            }
            let result: BrokerPingResult = serde_json::from_value(wire).unwrap();
            assert_eq!(result.workflow_app_repos(), expected);
        }
    }
}
