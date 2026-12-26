use serde::Deserialize;
use strum::IntoStaticStr;
use uuid::{Uuid, Variant};

use crate::error::ObserveError;
use crate::strict_json;

const MAX_TAIL: u32 = 200;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "verb", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Request {
    DockerPs {},
    UnitStatus {},
    HostHealth {},
    CoordHealth {},
    ForemanStatus {},
    ForemanLanes {},
    ForemanSidecars {},
    ForemanEvents {
        #[serde(default)]
        since: Sequence,
    },
    DockerLogs {
        container: Container,
        #[serde(default)]
        tail: Tail,
    },
    UnitLogs {
        unit: LogUnit,
        #[serde(default)]
        tail: Tail,
    },
    ForemanLogLane {
        attempt_id: RecordId,
    },
    ForemanLogReview {
        job_id: RecordId,
    },
    ForemanLogQa {
        assessment_id: RecordId,
    },
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Request, ObserveError> {
    strict_json::from_object(bytes).ok_or(ObserveError::InvalidRequest)
}

/// Monitoring services whose containers are shown and whose transcripts a policy can grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, IntoStaticStr, strum::VariantArray)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub(crate) enum Container {
    ProspectorAlertBridge,
    Vmalert,
    Alertmanager,
    Grafana,
    Victoriametrics,
    Caddy,
}

/// Units whose transcripts a policy can grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, IntoStaticStr)]
pub(crate) enum LogUnit {
    #[serde(rename = "foreman-tier4-viewer.service")]
    #[strum(serialize = "foreman-tier4-viewer.service")]
    Viewer,
    #[serde(rename = "foreman-artifacts-tunnel.service")]
    #[strum(serialize = "foreman-artifacts-tunnel.service")]
    Tunnel,
}

/// Services beside `foremand` that keep a transcript of their own model calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidecarKind {
    Review,
    Qa,
}

/// Lines of history before a live tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u32")]
pub(crate) struct Tail(u32);

impl Tail {
    pub(crate) fn get(self) -> u32 {
        self.0
    }
}

impl Default for Tail {
    fn default() -> Self {
        Self(100)
    }
}

impl TryFrom<u32> for Tail {
    type Error = &'static str;

    fn try_from(lines: u32) -> Result<Self, Self::Error> {
        (lines <= MAX_TAIL)
            .then_some(Self(lines))
            .ok_or("tail is too long")
    }
}

/// Position in the event stream, which `foremand` stores as a signed integer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u64")]
pub(crate) struct Sequence(u64);

impl Sequence {
    pub(crate) fn get(self) -> u64 {
        self.0
    }
}

impl TryFrom<u64> for Sequence {
    type Error = &'static str;

    fn try_from(seq: u64) -> Result<Self, Self::Error> {
        i64::try_from(seq)
            .map(|_| Self(seq))
            .map_err(|_| "sequence is too large")
    }
}

/// Lane attempt, review job or assessment in its canonical form: a lowercase, hyphenated version 4 UUID.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct RecordId(String);

impl RecordId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RecordId {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Uuid::parse_str(&text)
            .ok()
            .filter(|id| id.get_version_num() == 4 && id.get_variant() == Variant::RFC4122)
            .filter(|id| id.hyphenated().to_string() == text)
            .map(|_| Self(text))
            .ok_or("not a canonical id")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";

    #[test]
    fn every_verb_is_accepted_with_its_parameters_only() {
        for verb in [
            "docker-ps",
            "unit-status",
            "host-health",
            "coord-health",
            "foreman-status",
            "foreman-lanes",
            "foreman-sidecars",
            "foreman-events",
        ] {
            let bare = format!(" {{\"verb\":\"{verb}\"}}\n");
            assert!(parse(bare.as_bytes()).is_ok(), "{verb}");
            let extra = format!(r#"{{"verb":"{verb}","path":"/etc/shadow"}}"#);
            assert!(parse(extra.as_bytes()).is_err(), "{verb}");
        }
        for request in [
            r#"{"verb":"foreman-events","since":9223372036854775807}"#.to_owned(),
            r#"{"verb":"docker-logs","container":"victoriametrics","tail":200}"#.to_owned(),
            r#"{"verb":"unit-logs","unit":"foreman-artifacts-tunnel.service"}"#.to_owned(),
            format!(r#"{{"verb":"foreman-log-lane","attempt_id":"{ID}"}}"#),
            format!(r#"{{"verb":"foreman-log-review","job_id":"{ID}"}}"#),
            format!(r#"{{"verb":"foreman-log-qa","assessment_id":"{ID}"}}"#),
        ] {
            assert!(parse(request.as_bytes()).is_ok(), "{request}");
        }
    }

    #[test]
    fn anything_but_one_canonical_request_is_refused() {
        let upper = ID.to_uppercase();
        let lane = |id: &str| format!(r#"{{"verb":"foreman-log-lane","attempt_id":"{id}"}}"#);
        let review = |id: &str| format!(r#"{{"verb":"foreman-log-review","job_id":"{id}"}}"#);
        let qa = |id: &str| format!(r#"{{"verb":"foreman-log-qa","assessment_id":"{id}"}}"#);
        let refused = [
            review(&upper),
            review("--help"),
            review("3f2504e0-4f89-11d3-9a0c-0305e82c3301"),
            qa(&ID.replace('-', "")),
            qa("3f2504e0-4f89-41d3-ca0c-0305e82c3301"),
            format!(r#"{{"verb":"foreman-log-qa","job_id":"{ID}"}}"#),
            format!(r#"{{"verb":"foreman-log-review","job_id":"{ID}","repo":"acme/app"}}"#),
            String::new(),
            "  \n".to_owned(),
            "null".to_owned(),
            r#"["docker-ps"]"#.to_owned(),
            r#"{"verb":"docker-ps"} {}"#.to_owned(),
            r#"{"verb":"docker-ps"}x"#.to_owned(),
            r#"{"verb":"docker-ps","verb":"docker-ps"}"#.to_owned(),
            r#"{"verb":"docker-ps","\u0076erb":"docker-ps"}"#.to_owned(),
            r#"{"verb":"docker-ps","x":{"a":1,"a":2}}"#.to_owned(),
            r#"{"verb":"docker-rm"}"#.to_owned(),
            r#"{"verb":"foreman-events","since":-1}"#.to_owned(),
            r#"{"verb":"foreman-events","since":9223372036854775808}"#.to_owned(),
            r#"{"verb":"foreman-lanes","repo":"acme/app"}"#.to_owned(),
            r#"{"verb":"docker-logs"}"#.to_owned(),
            r#"{"verb":"docker-logs","container":"ovh-ci-runner"}"#.to_owned(),
            r#"{"verb":"docker-logs","container":"--help"}"#.to_owned(),
            r#"{"verb":"docker-logs","container":"caddy","tail":201}"#.to_owned(),
            r#"{"verb":"unit-logs","unit":"ovh-ci-launcher.service"}"#.to_owned(),
            r#"{"verb":"unit-logs","unit":"foreman-tier4-runner.service"}"#.to_owned(),
            lane(&upper),
            lane(&ID.replace('-', "")),
            lane(&format!("{{{ID}}}")),
            lane("3f2504e0-4f89-11d3-9a0c-0305e82c3301"),
            lane("3f2504e0-4f89-41d3-ca0c-0305e82c3301"),
            format!(r#"{{"verb":"foreman-log-lane","attempt_id":"{ID}","gen":2}}"#),
        ];
        for request in refused {
            assert_eq!(
                parse(request.as_bytes()),
                Err(ObserveError::InvalidRequest),
                "{request}"
            );
        }
        assert!(parse(b"{\"verb\":\"docker-ps\xff\"}").is_err());
    }
}
