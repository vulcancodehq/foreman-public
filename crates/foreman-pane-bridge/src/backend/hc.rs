use std::collections::BTreeSet;
use std::iter;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::{
    BackendError, BackendKind, Created, Found, Launch, PaneBackend, Target, call, follower, opaque,
};
use crate::model::{AgentId, AgentRole, AgentView};

const MIRROR_LABEL: &str = "foreman_mirror=1";
const SPACE_LABEL: &str = "herdr.space";
const COORDINATOR_LABEL: &str = "foreman_coordinator";
const MAX_NAME_BYTES: usize = 32;
/// Names to try for one terminal: the slug, then the slug with `-2` up to this number.
const MAX_NAMES: u32 = 16;
const EXIT_POLL: Duration = Duration::from_millis(100);
/// Looks at a terminal while its follower ends by itself, and again after `hc kill`.
const SHUTDOWN_LOOKS: u32 = 20;
const KILL_LOOKS: u32 = 100;

/// `hc` 0.1.23. The follower reports the state itself, on its output.
pub struct HcBackend {
    pub program: PathBuf,
    pub follower: PathBuf,
    pub parent: Option<String>,
    pub space: Option<String>,
    /// Start of every nonce of this bridge.
    pub owner: String,
    /// Waits between two looks at a terminal that should end.
    pub pause: fn(Duration),
}

/// Herdr Desktop shows a terminal below its parent, or as a tab of its space. It hides a terminal
/// that has neither.
enum Placement {
    Parent(String),
    TopLevel { space: Option<String> },
}

struct Terminal {
    address: String,
    parent: Option<String>,
    is_finished: bool,
    id: Option<AgentId>,
    nonce: String,
}

impl Terminal {
    fn is(&self, id: &AgentId, nonce: &str) -> bool {
        self.id.as_ref() == Some(id) && self.nonce == nonce
    }
}

fn label<'a>(terminal: &'a Value, key: &str) -> Option<&'a str> {
    terminal.get("labels")?.get(key)?.as_str()
}

fn is_live(terminal: &Value) -> bool {
    terminal.get("state").and_then(Value::as_str) == Some("live")
}

fn coordinator_rank(address: &str, terminal: &Value, repo: &str) -> Option<(Option<i64>, String)> {
    let of = label(terminal, COORDINATOR_LABEL)?;
    let created = terminal.get("created_ms").and_then(Value::as_i64);
    of.eq_ignore_ascii_case(repo)
        .then(|| (created, address.to_owned()))
}

/// Ranks how well a terminal shows that its space belongs to a repository. Lower is better.
fn space_rank(terminal: &Value, repo_name: &str) -> Option<u8> {
    let place = label(terminal, "where").unwrap_or_default();
    let place = place.to_ascii_lowercase();
    if let Some(rest) = place.strip_prefix(repo_name) {
        if rest.is_empty() {
            return Some(0);
        }
        if rest.starts_with([' ', '/']) {
            return Some(1);
        }
    }
    // A mirror runs where the bridge was started, whatever repository it shows.
    let is_mirror = label(terminal, "foreman_mirror").is_some();
    let cwd = terminal.get("cwd").and_then(Value::as_str);
    let dir = Path::new(cwd.filter(|_| !is_mirror)?).file_name()?;
    dir.eq_ignore_ascii_case(repo_name).then_some(2)
}

impl HcBackend {
    pub fn new(
        program: PathBuf,
        follower: PathBuf,
        parent: Option<String>,
        space: Option<String>,
        owner: String,
    ) -> Self {
        Self {
            program,
            follower,
            parent,
            space,
            owner,
            pause: thread::sleep,
        }
    }

    fn describe(&self, address: &str) -> Result<Option<Value>, BackendError> {
        match call(&self.program, &["get", address, "--json"]) {
            Err(error) if error.code() == Some("not_found") => Ok(None),
            answer => answer.map(Some),
        }
    }

    /// Reads a mirror terminal. `hc ls` leaves labels out of its answer, so only this proves
    /// who owns a terminal.
    fn get(&self, address: &str) -> Result<Option<Terminal>, BackendError> {
        let Some(answer) = self.describe(address)? else {
            return Ok(None);
        };
        let state = answer.get("state").and_then(Value::as_str);
        let state = state.ok_or(BackendError::Invalid("hc get"))?;
        if label(&answer, "foreman_mirror") != Some("1")
            || answer.get("address").and_then(Value::as_str) != Some(address)
        {
            return Ok(None);
        }
        Ok(Some(Terminal {
            address: address.to_owned(),
            parent: answer
                .get("parent")
                .and_then(Value::as_str)
                .and_then(opaque),
            is_finished: state == "finished",
            id: label(&answer, "foreman_id").and_then(|id| id.parse().ok()),
            nonce: label(&answer, "foreman_nonce")
                .unwrap_or_default()
                .to_owned(),
        }))
    }

    /// Lists terminals of this machine only. The address of one on another machine starts with the
    /// name of that machine, which may not answer, and no pane of this bridge is there.
    fn list(&self, args: &[&str]) -> Result<Vec<String>, BackendError> {
        let answer = call(&self.program, args)?;
        let rows = answer.get("terminals").and_then(Value::as_array);
        let rows = rows.ok_or(BackendError::Invalid("hc ls"))?.iter();
        let addresses = rows.filter_map(|row| row.get("address")?.as_str().and_then(opaque));
        Ok(addresses.filter(|at| !at.contains('/')).collect())
    }

    /// Describes the live terminals, whoever owns them. One that cannot be read is left out,
    /// because it may have ended since it was listed.
    fn live(&self, filter: &[&str]) -> Result<Vec<(String, Value)>, BackendError> {
        let addresses = self.list(&[&["ls"], filter, &["--json"]].concat())?;
        let terminals = addresses.into_iter().filter_map(|address| {
            let terminal = call(&self.program, &["get", &address, "--json"]).ok()?;
            is_live(&terminal).then_some((address, terminal))
        });
        Ok(terminals.collect())
    }

    /// Finds the newest terminal in which someone coordinates this repository.
    fn interactive_coordinator(&self, repo: &str) -> Result<Option<String>, BackendError> {
        let newest = self.newest_coordinator(repo)?;
        Ok(newest.map(|(_, address)| address))
    }

    fn newest_coordinator(
        &self,
        repo: &str,
    ) -> Result<Option<(Option<i64>, String)>, BackendError> {
        let wanted = format!("{COORDINATOR_LABEL}={}", repo.to_ascii_lowercase());
        let found = self.live(&["--label", &wanted])?.into_iter();
        let ranks =
            found.filter_map(|(address, terminal)| coordinator_rank(&address, &terminal, repo));
        Ok(ranks.max())
    }

    fn mirrored_coordinator(&self, repo: &str) -> Result<Option<String>, BackendError> {
        let Ok(id) = AgentId::coordinator(repo) else {
            return Ok(None);
        };
        let mut found = self.owned(Some(&id))?.into_iter();
        let live = found.find(|terminal| !terminal.is_finished);
        Ok(live.map(|terminal| terminal.address))
    }

    /// Finds the one space that matches a repository best. Without a match it settles for the
    /// only space there is. It never guesses between several.
    fn resolve_space(&self, repo: &str) -> Result<Option<String>, BackendError> {
        if self.space.is_some() {
            return Ok(self.space.clone());
        }
        let repo_name = repo.rsplit('/').next().unwrap_or(repo).to_ascii_lowercase();
        let mut spaces = BTreeSet::new();
        let mut matches = BTreeSet::new();
        for (_, terminal) in self.live(&[])? {
            let Some(space) = label(&terminal, SPACE_LABEL).and_then(opaque) else {
                continue;
            };
            matches.extend(space_rank(&terminal, &repo_name).map(|rank| (rank, space.clone())));
            spaces.insert(space);
        }
        if let Some(best) = matches.first().map(|(rank, _)| *rank) {
            matches.retain(|(rank, _)| *rank == best);
            spaces = matches.into_iter().map(|(_, space)| space).collect();
        }
        let only = spaces.pop_first();
        Ok(only.filter(|_| spaces.is_empty()))
    }

    /// Lists the terminals of this bridge, of one agent or of all.
    fn owned(&self, id: Option<&AgentId>) -> Result<Vec<Terminal>, BackendError> {
        let id_label = id.map(|id| format!("foreman_id={id}"));
        let mut args = vec!["ls", "--all", "--label", MIRROR_LABEL, "--json"];
        if let Some(label) = &id_label {
            args.extend(["--label", label]);
        }
        let mut owned = Vec::new();
        for address in self.list(&args)? {
            owned.extend(self.get(&address)?.filter(|terminal| {
                terminal.id.is_some()
                    && terminal.nonce.starts_with(&self.owner)
                    && id.is_none_or(|id| terminal.id.as_ref() == Some(id))
            }));
        }
        Ok(owned)
    }

    fn end(&self, verb: &str, address: &str) -> Result<(), BackendError> {
        match call(&self.program, &[verb, address]) {
            Err(error) if error.code() == Some("not_found") => Ok(()),
            answer => answer.map(drop),
        }
    }

    /// Waits for the program of a terminal to end and removes it. Checks the owner every time.
    fn retire(&self, address: &str, id: &AgentId, nonce: &str) -> Result<(), BackendError> {
        for looks in [SHUTDOWN_LOOKS, KILL_LOOKS] {
            for _ in 0..looks {
                match self.get(address)?.filter(|found| found.is(id, nonce)) {
                    None => return Ok(()),
                    Some(found) if found.is_finished => return self.end("rm", address),
                    Some(_) => (self.pause)(EXIT_POLL),
                }
            }
            if looks == SHUTDOWN_LOOKS {
                self.end("kill", address)?;
            }
        }
        Err(BackendError::StillRunning(address.to_owned()))
    }

    fn place(&self, launch: &Launch, placement: &Placement) -> Result<Target, BackendError> {
        let suffixed = (2..=MAX_NAMES).map(|n| format!("{}-{n}", launch.slug));
        let names = iter::once(launch.slug.clone()).chain(suffixed);
        for name in names.filter(|name| name.len() <= MAX_NAME_BYTES) {
            match self.run(launch, placement, Some(&name)) {
                Err(error) if error.code() == Some("name_taken") => {}
                target => return target,
            }
        }
        self.run(launch, placement, None)
    }

    fn run(
        &self,
        launch: &Launch,
        placement: &Placement,
        name: Option<&str>,
    ) -> Result<Target, BackendError> {
        let mut args = vec!["run", "--bg", "--no-notify", "--outlive-parent"];
        let space_label;
        match placement {
            Placement::Parent(parent) => args.extend(["--parent", parent]),
            Placement::TopLevel { space } => {
                args.push("--no-parent");
                if let Some(space) = space {
                    space_label = format!("{SPACE_LABEL}={space}");
                    args.extend(["--label", &space_label]);
                }
            }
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
    fn create(&self, launch: &Launch) -> Result<Created, BackendError> {
        let mut left = self.owned(Some(&launch.id))?;
        left.retain(|left| launch.replaces.as_ref() != Some(&left.nonce));
        for left in left {
            self.retire(&left.address, &launch.id, &left.nonce)?;
        }
        if let Some(parent) = &self.parent {
            return self
                .place(launch, &Placement::Parent(parent.clone()))
                .map(Created::Opened);
        }
        if launch.role != AgentRole::Coordinator {
            for find in [Self::interactive_coordinator, Self::mirrored_coordinator] {
                let Some(parent) = find(self, &launch.repo)? else {
                    continue;
                };
                match self.place(launch, &Placement::Parent(parent)) {
                    Err(error) if error.code() == Some("not_found") => {}
                    target => return target.map(Created::Opened),
                }
            }
            let Some(space) = self.space.clone() else {
                return Ok(Created::Deferred);
            };
            return self
                .place(launch, &Placement::TopLevel { space: Some(space) })
                .map(Created::Opened);
        }
        let space = self.resolve_space(&launch.repo)?;
        self.place(launch, &Placement::TopLevel { space })
            .map(Created::Opened)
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

    fn is_misplaced(
        &self,
        target: &Target,
        id: &AgentId,
        nonce: &str,
        repo: &str,
    ) -> Result<bool, BackendError> {
        let Target::Hc { address } = target else {
            return Ok(false);
        };
        if self.parent.is_some() {
            return Ok(false);
        }
        let own = self.get(address)?;
        let own = own.filter(|found| found.is(id, nonce) && !found.is_finished);
        let Some(parent) = own.and_then(|found| found.parent) else {
            return Ok(false);
        };
        let terminal = self.describe(&parent)?.filter(is_live);
        let newest = self.newest_coordinator(repo)?;
        match terminal {
            Some(terminal) => Ok(newest > coordinator_rank(&parent, &terminal, repo)),
            None => Ok(newest.is_some()
                || self.space.is_some()
                || self.mirrored_coordinator(repo)?.is_some()),
        }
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
