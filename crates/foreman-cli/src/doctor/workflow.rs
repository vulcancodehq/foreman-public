use std::path::Path;
use std::time::Duration;

use foreman_ipc::peer::resolve_sidecar_expected_peer_uid_with;
use foreman_ipc::{IpcError, SyncUnixRpcClient, resolve_user_uid};
use foreman_protocol::relay::{RELAY_POLICY_OP, RELAY_POLICY_VERSION, RelayPolicy};
use foreman_protocol::{ERR_UNKNOWN_OP, SocketEndpoint};
use serde_json::{Map, Value, json};

use super::{CheckStatus, DoctorCheck, check, rpc_cfg};

const EXTERNAL_AUDIT: &str = "externally_unverified: audit the live GitHub App installation permissions, \
     the runner-group workflow restrictions and zero ruleset bypass on workflow_app";
const REQUIRED_SIDECARS: [(&str, &str); 5] = [
    ("sidecar_broker", "foreman-brokerd"),
    ("sidecar_relay", "foreman-relayd"),
    ("sidecar_reviewer", "foreman-reviewerd"),
    ("sidecar_qa_lane", "foreman-qad"),
    ("sidecar_qa_founder", "foreman-qad"),
];

struct Problem {
    detail: String,
    fix: String,
}

impl Problem {
    fn new(detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            fix: fix.into(),
        }
    }
}

/// Reads the relay's policy. A relay without the operation predates workflow publication, so its
/// policy enables none.
pub(super) fn read_relay_policy(
    path: &Path,
    euid: u32,
    timeout: Duration,
) -> Result<RelayPolicy, String> {
    let uid = resolve_sidecar_expected_peer_uid_with(
        path,
        SocketEndpoint::Relay,
        None,
        euid,
        &resolve_user_uid,
    )
    .map_err(|error| error.to_string())?;
    let reply = SyncUnixRpcClient::connect(path, rpc_cfg(timeout, uid))
        .and_then(|mut client| client.call(RELAY_POLICY_OP, Value::Null));
    match reply {
        Ok(policy) => serde_json::from_value(policy).map_err(|error| error.to_string()),
        Err(IpcError::Remote { code, .. }) if code == ERR_UNKNOWN_OP => Ok(RelayPolicy::new(false)),
        Err(error) => Err(error.to_string()),
    }
}

/// Reports whether this host can publish workflow files. Calls `relay_policy` only when the
/// `sidecar_relay` check passed.
pub(super) fn probe_workflow_publication(
    sidecars: &[(DoctorCheck, Option<Value>)],
    relay_policy: impl FnOnce() -> Result<RelayPolicy, String>,
) -> DoctorCheck {
    let sidecar = |name: &str| sidecars.iter().find(|(check, _)| check.name == name);
    let broker = sidecar("sidecar_broker").and_then(|(_, ping)| ping.as_ref());
    let lane = broker.and_then(|ping| ping["permissions"]["lane"].as_object());
    if lane.is_some_and(|lane| lane.contains_key("workflows")) {
        return incompatible(
            "host",
            [Problem::new(
                "permissions.lane in broker.ping includes workflows",
                "remove workflows from lanes_app.permissions in brokerd.json and restart foreman-brokerd",
            )],
        );
    }
    if sidecar("sidecar_relay").is_none_or(|(check, _)| check.status != CheckStatus::Pass) {
        return report(
            CheckStatus::Skip,
            "relay.policy is unavailable because sidecar_relay did not pass",
        );
    }
    let restart_relay = "upgrade and restart foreman-relayd, then inspect its logs";
    let policy = match relay_policy() {
        Ok(policy) if policy.policy_version == RELAY_POLICY_VERSION => policy,
        Ok(policy) => {
            let detail = format!(
                "relay.policy reports policy_version {} instead of {RELAY_POLICY_VERSION}",
                policy.policy_version
            );
            return incompatible("host", [Problem::new(detail, restart_relay)]);
        }
        Err(error) => {
            let detail = format!("relay.policy is unreadable: {error}");
            return incompatible("host", [Problem::new(detail, restart_relay)]);
        }
    };
    if policy.workflows.is_empty() {
        return if lane.is_some() {
            report(
                CheckStatus::Pass,
                "disabled: relay.policy enables no repository, and permissions.lane excludes workflows",
            )
        } else {
            report(
                CheckStatus::Skip,
                "disabled: relay.policy enables no repository, but broker.ping reports no permissions.lane to verify",
            )
        };
    }

    let mut problems = host_problems(sidecars, broker, lane);
    let host_ready = problems.is_empty();
    let mut ready = Vec::new();
    let mut unready = Vec::new();
    for (repo, repo_policy) in &policy.workflows {
        let tier2_unsafe = !repo_policy.allow_tier2.is_empty() && !policy.pr_only;
        let found = repo_problems(repo, tier2_unsafe, broker);
        if host_ready && found.is_empty() {
            ready.push(repo.as_str());
        } else {
            unready.push(repo.as_str());
        }
        problems.extend(found);
    }
    let ready = format!("locally_ready: {}; {EXTERNAL_AUDIT}", ready.join(", "));
    if unready.is_empty() {
        return report(CheckStatus::Pass, ready);
    }
    let mut finding = incompatible(&unready.join(", "), problems);
    if unready.len() < policy.workflows.len() {
        finding.detail.push_str(&format!("; {ready}"));
    }
    finding
}

fn host_problems(
    sidecars: &[(DoctorCheck, Option<Value>)],
    broker: Option<&Value>,
    lane: Option<&Map<String, Value>>,
) -> Vec<Problem> {
    let mut problems = Vec::new();
    for (name, daemon) in REQUIRED_SIDECARS {
        let detail = match sidecars.iter().find(|(check, _)| check.name == name) {
            Some((check, None)) if check.status == CheckStatus::Skip => continue,
            Some((_, Some(ping))) if ping["workflow_claims_supported"] == json!(true) => continue,
            Some((_, Some(_))) => format!("{name} does not report workflow_claims_supported"),
            _ => format!("{name} is unavailable"),
        };
        problems.push(Problem::new(
            detail,
            format!("upgrade and restart {daemon}"),
        ));
    }
    let Some(lane) = lane else {
        if broker.is_some() {
            problems.push(Problem::new(
                "broker.ping reports no readable permissions.lane",
                "upgrade and restart foreman-brokerd",
            ));
        }
        return problems;
    };
    if let Some(level) = lane.get("actions")
        && !matches!(level.as_str(), Some("none" | "read"))
    {
        problems.push(Problem::new(
            format!("permissions.lane in broker.ping sets actions to {level}"),
            "remove the actions permission from lanes_app.permissions in brokerd.json and from \
             the GitHub App, then restart foreman-brokerd",
        ));
    }
    problems
}

fn repo_problems(repo: &str, tier2_unsafe: bool, broker: Option<&Value>) -> Vec<Problem> {
    let mut problems = Vec::new();
    let app_ready = |ping: &Value| {
        ping["workflow_app_repos"].as_array().is_some_and(|repos| {
            repos
                .iter()
                .filter_map(Value::as_str)
                .any(|name| name.eq_ignore_ascii_case(repo))
        })
    };
    if broker.is_some_and(|ping| !app_ready(ping)) {
        problems.push(Problem::new(
            format!("workflow_app_repos in broker.ping omits {repo}"),
            format!(
                "configure workflow_app for {repo} in brokerd.json and restart foreman-brokerd"
            ),
        ));
    }
    if tier2_unsafe {
        problems.push(Problem::new(
            format!("{repo} sets allow_tier2 but relay.policy reports pr_only false"),
            format!("set pr_only or remove allow_tier2 for {repo} in relayd.json and restart foreman-relayd"),
        ));
    }
    problems
}

fn report(status: CheckStatus, detail: impl Into<String>) -> DoctorCheck {
    check("sidecars", "workflow_publication", status, detail, None)
}

fn incompatible(scope: &str, problems: impl IntoIterator<Item = Problem>) -> DoctorCheck {
    let (details, mut fixes): (Vec<_>, Vec<_>) = problems
        .into_iter()
        .map(|problem| (problem.detail, problem.fix))
        .unzip();
    fixes.dedup();
    DoctorCheck {
        remediation: Some(format!(
            "{}. See docs/setup.md#workflow-file-publication",
            fixes.join("; ")
        )),
        ..report(
            CheckStatus::Fail,
            format!("incompatible: {scope} ({})", details.join("; ")),
        )
    }
}
