use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use serde::Deserialize;

use crate::config::RuntimeConfig;
use crate::request::{Container, LogUnit, SidecarKind};
use crate::strict_json;

const VERSION: u32 = 1;
const MAX_POLICY_BYTES: usize = 64 * 1024;

/// One transcript that needs an explicit grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transcript {
    Docker(Container),
    Unit(LogUnit),
    Lane,
    Sidecar(SidecarKind),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u32,
    docker_logs: Vec<Container>,
    unit_logs: Vec<LogUnit>,
    foreman_log_lane: bool,
    #[serde(default)]
    foreman_log_review: bool,
    #[serde(default)]
    foreman_log_qa: bool,
}

/// Reads the policy again on every call. A policy that is missing, unsafe or invalid in any part
/// grants nothing.
pub(crate) fn grants(config: &RuntimeConfig, transcript: Transcript) -> bool {
    load(config).is_some_and(|policy| match transcript {
        Transcript::Docker(container) => policy.docker_logs.contains(&container),
        Transcript::Unit(unit) => policy.unit_logs.contains(&unit),
        Transcript::Lane => policy.foreman_log_lane,
        Transcript::Sidecar(SidecarKind::Review) => policy.foreman_log_review,
        Transcript::Sidecar(SidecarKind::Qa) => policy.foreman_log_qa,
    })
}

fn load(config: &RuntimeConfig) -> Option<Policy> {
    let trust = TrustedFilePolicy::system(config.policy_uid).max_bytes(MAX_POLICY_BYTES);
    let bytes = read_trusted_bytes(&config.policy_path, &trust).ok()??;
    strict_json::from_object::<Policy>(&bytes).filter(|policy| policy.version == VERSION)
}
