use std::collections::BTreeMap;

use foreman_ipc::{TrustedFilePolicy, read_trusted_bytes};
use serde::Deserialize;

use crate::config::RuntimeConfig;
use crate::host_config::{HostConfig, Object, TargetName};
use crate::request::SidecarKind;
use crate::strict_json;

const VERSION: u32 = 1;
const MAX_POLICY_BYTES: usize = 64 * 1024;

/// One transcript that needs an explicit grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transcript<'a> {
    Docker(&'a str),
    Unit(&'a str),
    Lane(&'a TargetName),
    Sidecar(&'a TargetName, SidecarKind),
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TargetPolicy {
    foreman_log_lane: bool,
    foreman_log_review: bool,
    foreman_log_qa: bool,
}

/// The transcripts of a guest at the top level belong to the default target only.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u32,
    docker_logs: Vec<String>,
    unit_logs: Vec<String>,
    foreman_log_lane: bool,
    #[serde(default)]
    foreman_log_review: bool,
    #[serde(default)]
    foreman_log_qa: bool,
    #[serde(default)]
    targets: BTreeMap<TargetName, Object<TargetPolicy>>,
}

impl Policy {
    fn names_only_known(&self, host: &HostConfig) -> bool {
        self.docker_logs.iter().all(|c| host.container(c).is_ok())
            && self.unit_logs.iter().all(|u| host.log_unit(u).is_ok())
            && self.targets.keys().all(|target| host.has_target(target))
    }

    fn target(&self, host: &HostConfig, target: &TargetName) -> TargetPolicy {
        match self.targets.get(target) {
            Some(Object(policy)) => *policy,
            None if *target == host.default_target => TargetPolicy {
                foreman_log_lane: self.foreman_log_lane,
                foreman_log_review: self.foreman_log_review,
                foreman_log_qa: self.foreman_log_qa,
            },
            None => TargetPolicy::default(),
        }
    }
}

/// Reads the policy again on every call. A policy that is missing, unsafe or invalid in any part
/// grants nothing.
pub(crate) fn grants(config: &RuntimeConfig, host: &HostConfig, wanted: Transcript<'_>) -> bool {
    load(config, host).is_some_and(|policy| match wanted {
        Transcript::Docker(container) => policy.docker_logs.iter().any(|name| name == container),
        Transcript::Unit(unit) => policy.unit_logs.iter().any(|name| name == unit),
        Transcript::Lane(target) => policy.target(host, target).foreman_log_lane,
        Transcript::Sidecar(target, SidecarKind::Review) => {
            policy.target(host, target).foreman_log_review
        }
        Transcript::Sidecar(target, SidecarKind::Qa) => policy.target(host, target).foreman_log_qa,
    })
}

fn load(config: &RuntimeConfig, host: &HostConfig) -> Option<Policy> {
    let trust = TrustedFilePolicy::system(config.policy_uid).max_bytes(MAX_POLICY_BYTES);
    let bytes = read_trusted_bytes(&config.policy_path, &trust).ok()??;
    strict_json::from_object::<Policy>(&bytes)
        .filter(|policy| policy.version == VERSION && policy.names_only_known(host))
}
