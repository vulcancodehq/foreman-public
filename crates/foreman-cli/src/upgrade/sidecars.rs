use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_protocol::SocketEndpoint;
use serde_json::Value;

use super::services::ServiceTarget;
use super::{UpgradeRun, UpgradeStep, manifests, progress};

const RPC_TIMEOUT: Duration = Duration::from_secs(3);
const RESPAWN_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Outlasts the 55-second drain limit of `foreman-diagd` and the `launchd` respawn throttle.
const RESPAWN_TIMEOUT: Duration = Duration::from_secs(75);

#[derive(Debug, Clone)]
pub(super) struct SidecarReply {
    pub(super) peer_pid: Option<u32>,
    pub(super) result: Value,
}

#[derive(Debug, Clone)]
pub(super) enum SidecarCallError {
    Unreachable(String),
    UnknownOp,
    Failed(String),
}

impl SidecarCallError {
    fn detail(self) -> String {
        match self {
            Self::Unreachable(err) | Self::Failed(err) => err,
            Self::UnknownOp => "it does not know the operation".to_owned(),
        }
    }
}

pub(super) struct Instance {
    pids: Vec<u32>,
    generation: Option<String>,
}

impl Instance {
    fn replaces(&self, previous: &Self) -> bool {
        let same_generation = self.generation.is_some() && self.generation == previous.generation;
        !same_generation && !self.pids.iter().any(|pid| previous.pids.contains(pid))
    }
}

pub(super) enum RestartRoute {
    Rpc,
    Launchctl(String),
    Refused(String),
}

struct Probe {
    route: RestartRoute,
    running: Option<Instance>,
}

pub(super) struct Sidecar<'a> {
    service: &'a ServiceTarget,
    endpoint: SocketEndpoint,
    socket: PathBuf,
    serves_default_socket: bool,
    ping: &'static str,
    restart: &'static str,
}

impl<'a> Sidecar<'a> {
    pub(super) fn of(run: &UpgradeRun<'_>, service: &'a ServiceTarget) -> Option<Self> {
        if service.program != "launchctl" {
            return None;
        }
        let (endpoint, ping, restart) = match service.sidecar()?.log_dir {
            "brokerd" => (SocketEndpoint::Broker, "broker.ping", "broker.restart"),
            "relayd" => (SocketEndpoint::Relay, "relay.ping", "relay.restart"),
            "reviewerd" => (
                SocketEndpoint::Reviewer,
                "reviewer.ping",
                "reviewer.restart",
            ),
            "qad" => (SocketEndpoint::QaFounder, "qa.ping", "qa.restart"),
            "diagd" => (SocketEndpoint::Diag, "diag.ping", "diag.restart"),
            _ => return None,
        };
        let run_dir = &run.env.rundir_roots.run_dir;
        let served = manifests::default_socket(run, service, endpoint);
        let default = endpoint.sidecar_path_in(Path::new(""));
        Some(Self {
            service,
            endpoint,
            socket: run_dir.join(served.as_ref().unwrap_or(&default)),
            serves_default_socket: served.is_some(),
            ping,
            restart,
        })
    }

    fn is_broker(&self) -> bool {
        self.endpoint == SocketEndpoint::Broker
    }

    fn call(
        &self,
        run: &UpgradeRun<'_>,
        op: &str,
        timeout: Duration,
    ) -> Result<SidecarReply, SidecarCallError> {
        run.ops
            .call_sidecar(self.endpoint, &self.socket, op, timeout)
    }

    fn instance(&self, reply: &SidecarReply) -> Result<Instance, String> {
        let label = &self.service.label;
        let reported = reply.result["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok());
        let pids: Vec<_> = reply.peer_pid.into_iter().chain(reported).collect();
        if pids.is_empty() {
            return Err(format!("{label} did not report its process ID"));
        }
        let generation = reply.result["generation"].as_str().map(str::to_owned);
        if self.is_broker() && generation.is_none() {
            return Err(format!("{label} did not report its generation"));
        }
        Ok(Instance {
            pids,
            generation: generation.filter(|_| self.is_broker()),
        })
    }

    fn probe(&self, run: &UpgradeRun<'_>) -> Probe {
        let reply = self.call(run, self.ping, RPC_TIMEOUT);
        let running = reply.as_ref().ok().and_then(|r| self.instance(r).ok());
        let route = if !manifests::runs_as_service_user(self.service) {
            RestartRoute::Launchctl("its installed plist does not set a UserName".to_owned())
        } else {
            match reply {
                Ok(reply) if reply.result["restart_supported"] == true => RestartRoute::Rpc,
                Ok(_) | Err(SidecarCallError::UnknownOp) => RestartRoute::Launchctl(
                    "the running release cannot restart over its socket".to_owned(),
                ),
                Err(SidecarCallError::Unreachable(err)) => RestartRoute::Launchctl(err),
                Err(SidecarCallError::Failed(err)) => RestartRoute::Refused(err),
            }
        };
        Probe { route, running }
    }

    pub(super) fn route(&self, run: &UpgradeRun<'_>) -> RestartRoute {
        self.probe(run).route
    }

    pub(super) fn running(&self, run: &UpgradeRun<'_>) -> Option<Instance> {
        let reply = self.call(run, self.ping, RPC_TIMEOUT).ok()?;
        self.instance(&reply).ok()
    }

    pub(super) fn confirm_reload(
        run: &UpgradeRun<'_>,
        service: &'a ServiceTarget,
        previous: Option<&Instance>,
    ) -> UpgradeStep {
        let confirmed = Self::of(run, service)
            .map_or(Ok(()), |sidecar| sidecar.confirm_successor(run, previous));
        match confirmed {
            Ok(()) => UpgradeStep::new(
                &service.step_name,
                "ok",
                format!("reloaded {}", service.label),
            ),
            Err(err) => UpgradeStep::new(&service.step_name, "failed", err),
        }
    }

    pub(super) fn restart(&self, run: &UpgradeRun<'_>) -> UpgradeStep {
        let label = &self.service.label;
        let result = match self.probe(run) {
            Probe {
                route: RestartRoute::Rpc,
                running,
            } => self.restart_over_rpc(run, running),
            Probe {
                route: RestartRoute::Launchctl(reason),
                running,
            } => self.restart_with_sudo(run, &reason, running),
            Probe {
                route: RestartRoute::Refused(err),
                ..
            } => Err(format!("cannot restart {label}: {err}")),
        };
        match result {
            Ok(detail) => UpgradeStep::new(&self.service.step_name, "ok", detail),
            Err(err) => UpgradeStep::new(&self.service.step_name, "failed", err),
        }
    }

    fn restart_over_rpc(
        &self,
        run: &UpgradeRun<'_>,
        running: Option<Instance>,
    ) -> Result<String, String> {
        let label = &self.service.label;
        progress(run.rpc.json, &format!("Restarting {label}..."));
        match self.call(run, self.restart, RPC_TIMEOUT) {
            Ok(reply) => {
                self.wait_for_successor(run, Some(&self.instance(&reply)?))?;
                Ok(format!("restarted {label} over {}", self.socket.display()))
            }
            Err(SidecarCallError::Failed(err)) => Err(format!("{} failed: {err}", self.restart)),
            Err(err) => self.restart_with_sudo(run, &err.detail(), running),
        }
    }

    fn restart_with_sudo(
        &self,
        run: &UpgradeRun<'_>,
        reason: &str,
        running: Option<Instance>,
    ) -> Result<String, String> {
        let label = &self.service.label;
        progress(
            run.rpc.json,
            &format!("Restarting {label} (sudo) because {reason}..."),
        );
        self.service.reload_launchd(run)?;
        self.confirm_successor(run, running.as_ref())?;
        Ok(format!("restarted {label} with sudo because {reason}"))
    }

    fn confirm_successor(
        &self,
        run: &UpgradeRun<'_>,
        previous: Option<&Instance>,
    ) -> Result<(), String> {
        if previous.is_none() && !self.serves_default_socket {
            return Ok(());
        }
        self.wait_for_successor(run, previous)
    }

    /// Waits until another process than `previous`, or any process without one, answers.
    fn wait_for_successor(
        &self,
        run: &UpgradeRun<'_>,
        previous: Option<&Instance>,
    ) -> Result<(), String> {
        let deadline = run.ops.now() + RESPAWN_TIMEOUT;
        let remaining = || deadline.saturating_duration_since(run.ops.now());
        loop {
            let answering = self
                .call(run, self.ping, remaining().min(RPC_TIMEOUT))
                .map_err(SidecarCallError::detail)
                .and_then(|reply| self.instance(&reply));
            let last = match answering {
                Ok(current) if previous.is_none_or(|previous| current.replaces(previous)) => {
                    return Ok(());
                }
                Ok(_) => "the previous process or generation still answers".to_owned(),
                Err(err) => err,
            };
            run.ops.sleep(remaining().min(RESPAWN_POLL_INTERVAL));
            if remaining().is_zero() {
                return Err(format!(
                    "{} did not come back as a new process within {} seconds ({last}). Check its logs, then run `foreman upgrade --force`.",
                    self.service.label,
                    RESPAWN_TIMEOUT.as_secs(),
                ));
            }
        }
    }
}
