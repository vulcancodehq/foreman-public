use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::{
    BackendError, BackendKind, Found, Launch, PaneBackend, Target, call, follower, opaque,
};
use crate::model::{AgentId, AgentRole, AgentView};

const MIRROR_LABEL: &str = "foreman_mirror=1";
const EXIT_POLL: Duration = Duration::from_millis(100);
/// Looks at a terminal while its follower ends by itself, and again after `hc kill`.
const SHUTDOWN_LOOKS: u32 = 20;
const KILL_LOOKS: u32 = 100;

/// `hc` 0.1.23. The follower reports the state itself, on its output.
pub struct HcBackend {
    pub program: PathBuf,
    pub follower: PathBuf,
    pub parent: Option<String>,
    /// Start of every nonce of this bridge.
    pub owner: String,
    /// Waits between two looks at a terminal that should end.
    pub pause: fn(Duration),
}

struct Terminal {
    address: String,
    is_finished: bool,
    id: Option<AgentId>,
    nonce: String,
}

impl Terminal {
    fn is(&self, id: &AgentId, nonce: &str) -> bool {
        self.id.as_ref() == Some(id) && self.nonce == nonce
    }
}

impl HcBackend {
    pub fn new(program: PathBuf, follower: PathBuf, parent: Option<String>, owner: String) -> Self {
        Self {
            program,
            follower,
            parent,
            owner,
            pause: thread::sleep,
        }
    }

    /// Reads a mirror terminal. `hc ls` leaves labels out of its answer, so only this proves
    /// who owns a terminal.
    fn get(&self, address: &str) -> Result<Option<Terminal>, BackendError> {
        let answer = match call(&self.program, &["get", address, "--json"]) {
            Err(error) if error.code() == Some("not_found") => return Ok(None),
            answer => answer?,
        };
        let state = answer.get("state").and_then(Value::as_str);
        let state = state.ok_or(BackendError::Invalid("hc get"))?;
        let label = |key: &str| answer.get("labels")?.get(key)?.as_str();
        if label("foreman_mirror") != Some("1")
            || answer.get("address").and_then(Value::as_str) != Some(address)
        {
            return Ok(None);
        }
        Ok(Some(Terminal {
            address: address.to_owned(),
            is_finished: state == "finished",
            id: label("foreman_id").and_then(|id| id.parse().ok()),
            nonce: label("foreman_nonce").unwrap_or_default().to_owned(),
        }))
    }

    /// Lists the terminals of this bridge, of one agent or of all.
    fn owned(&self, id: Option<&AgentId>) -> Result<Vec<Terminal>, BackendError> {
        let id_label = id.map(|id| format!("foreman_id={id}"));
        let mut args = vec!["ls", "--all", "--label", MIRROR_LABEL, "--json"];
        if let Some(label) = &id_label {
            args.extend(["--label", label]);
        }
        let answer = call(&self.program, &args)?;
        let rows = answer.get("terminals").and_then(Value::as_array);
        let rows = rows.ok_or(BackendError::Invalid("hc ls"))?;
        let mut owned = Vec::new();
        for row in rows {
            let address = row.get("address").and_then(Value::as_str).and_then(opaque);
            let Some(address) = address else { continue };
            owned.extend(self.get(&address)?.filter(|terminal| {
                terminal.id.is_some()
                    && terminal.nonce.starts_with(&self.owner)
                    && id.is_none_or(|id| terminal.id.as_ref() == Some(id))
            }));
        }
        Ok(owned)
    }

    /// Waits for the program of a terminal to end and removes it. Checks the owner every time.
    fn retire(&self, address: &str, id: &AgentId, nonce: &str) -> Result<(), BackendError> {
        for looks in [SHUTDOWN_LOOKS, KILL_LOOKS] {
            for _ in 0..looks {
                match self.get(address)?.filter(|found| found.is(id, nonce)) {
                    None => return Ok(()),
                    Some(found) if found.is_finished => {
                        call(&self.program, &["rm", address])?;
                        return Ok(());
                    }
                    Some(_) => (self.pause)(EXIT_POLL),
                }
            }
            if looks == SHUTDOWN_LOOKS {
                call(&self.program, &["kill", address])?;
            }
        }
        Err(BackendError::StillRunning(address.to_owned()))
    }

    fn run(&self, launch: &Launch, name: Option<&str>) -> Result<Target, BackendError> {
        let mut args = vec!["run", "--bg", "--no-notify", "--outlive-parent"];
        match &self.parent {
            Some(parent) => args.extend(["--parent", parent]),
            None => args.push("--no-parent"),
        }
        if let Some(name) = name {
            args.extend(["--name", name]);
        }
        let labels = [
            format!("foreman_id={}", launch.id),
            format!("foreman_nonce={}", launch.nonce),
        ];
        args.extend(["--label", MIRROR_LABEL]);
        args.extend(labels.iter().flat_map(|label| ["--label", label]));
        args.extend(["--json", "--"]);
        let follower = follower(&self.follower, BackendKind::Hc, launch);
        args.extend(follower.iter().map(String::as_str));
        let answer = call(&self.program, &args)?;
        let address = answer.get("address").and_then(Value::as_str);
        address
            .and_then(opaque)
            .map(|address| Target::Hc { address })
            .ok_or(BackendError::Invalid("hc run"))
    }
}

impl PaneBackend for HcBackend {
    fn create(&self, launch: &Launch) -> Result<Target, BackendError> {
        for left in self.owned(Some(&launch.id))? {
            self.retire(&left.address, &launch.id, &left.nonce)?;
        }
        match self.run(launch, Some(&launch.slug)) {
            Err(error) if error.code() == Some("name_taken") => self.run(launch, None),
            target => target,
        }
    }

    fn start(&self, _: &Target, _: &Launch) -> Result<(), BackendError> {
        Ok(())
    }

    fn check(&self, target: &Target, id: &AgentId, nonce: &str) -> Result<Found, BackendError> {
        let Target::Hc { address } = target else {
            return Ok(Found::Gone);
        };
        let found = self.get(address)?.filter(|found| found.is(id, nonce));
        Ok(match found {
            Some(terminal) if !terminal.is_finished => Found::Running,
            _ => Found::Gone,
        })
    }

    fn report(&self, _: &Target, _: &AgentView, _: bool) -> Result<(), BackendError> {
        Ok(())
    }

    fn release(&self, _: &Target, _: AgentRole) -> Result<(), BackendError> {
        Ok(())
    }

    fn remove(
        &self,
        target: &Target,
        id: &AgentId,
        nonce: &str,
        _: AgentRole,
    ) -> Result<(), BackendError> {
        match target {
            Target::Hc { address } => self.retire(address, id, nonce),
            Target::Herdr { .. } => Ok(()),
        }
    }

    fn sweep(&self, keep: &[(AgentId, String)]) -> Result<(), BackendError> {
        for terminal in self.owned(None)? {
            let Some(id) = &terminal.id else { continue };
            if !keep.iter().any(|(id, nonce)| terminal.is(id, nonce)) {
                self.retire(&terminal.address, id, &terminal.nonce)?;
            }
        }
        Ok(())
    }
}
