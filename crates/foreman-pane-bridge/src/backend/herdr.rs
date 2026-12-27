use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::{
    BackendError, BackendKind, Created, Found, Launch, PaneBackend, Target, call, follower, opaque,
};
use crate::model::{AgentId, AgentRole, AgentState, AgentView};

const SOURCE: &str = "foreman-pane-bridge";
/// The metadata outlives two renewals.
const METADATA_TTL_MS: &str = "3600000";

/// `herdr` 0.9.5. A new pane has a shell, which the follower replaces in a second step. `herdr`
/// removes a pane when its first process ends, so a pane never returns to a shell that a human
/// could use, and nothing here closes a pane.
pub struct HerdrBackend {
    pub program: PathBuf,
    pub follower: PathBuf,
    pub pane: Option<String>,
    pub workspace: Option<String>,
    sequence: Cell<u64>,
}

impl HerdrBackend {
    pub fn new(
        program: PathBuf,
        follower: PathBuf,
        pane: Option<String>,
        workspace: Option<String>,
    ) -> Self {
        Self {
            program,
            follower,
            pane,
            workspace,
            sequence: Cell::new(0),
        }
    }

    /// Grows across restarts, because `herdr` ignores a report that is older than the last one.
    fn next_sequence(&self) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX));
        let next = now.max(self.sequence.get().saturating_add(1));
        self.sequence.set(next);
        next.to_string()
    }

    /// Returns the pane if it still has the terminal that this bridge created.
    fn owned<'a>(&self, target: &'a Target) -> Result<Option<&'a str>, BackendError> {
        let Target::Herdr {
            pane_id,
            terminal_id,
        } = target
        else {
            return Ok(None);
        };
        let answer = match call(&self.program, &["pane", "get", pane_id]) {
            Err(error) if error.code().is_some_and(|code| code.ends_with("not_found")) => {
                return Ok(None);
            }
            answer => answer?,
        };
        let found = pane(&answer, "pane").ok_or(BackendError::Invalid("herdr pane get"))?;
        Ok((found == *target && !terminal_id.is_empty()).then_some(pane_id))
    }

    fn check_paths(&self, launch: &Launch) -> Result<(), BackendError> {
        let mut paths = [&self.follower, &launch.socket].into_iter();
        match paths.find(|path| !is_shell_safe(path)) {
            Some(path) => Err(BackendError::UnsafePath(path.clone())),
            None => Ok(()),
        }
    }

    fn release_pane(&self, pane_id: &str, role: AgentRole) -> Result<(), BackendError> {
        let sequence = self.next_sequence();
        call(
            &self.program,
            &[
                "pane",
                "release-agent",
                pane_id,
                "--source",
                SOURCE,
                "--agent",
                role.as_str(),
                "--seq",
                &sequence,
            ],
        )?;
        Ok(())
    }

    fn report_metadata(&self, pane_id: &str, view: &AgentView) -> Result<(), BackendError> {
        let label = format!("foreman {}", view.role.as_str());
        let sequence = self.next_sequence();
        call(
            &self.program,
            &[
                "pane",
                "report-metadata",
                pane_id,
                "--source",
                SOURCE,
                "--agent",
                view.role.as_str(),
                "--title",
                &view.title,
                "--display-agent",
                &label,
                "--ttl-ms",
                METADATA_TTL_MS,
                "--seq",
                &sequence,
            ],
        )?;
        Ok(())
    }
}

fn pane(answer: &Value, key: &str) -> Option<Target> {
    let pane = answer.get("result")?.get(key)?;
    let field = |key: &str| pane.get(key)?.as_str().and_then(opaque);
    Some(Target::Herdr {
        pane_id: field("pane_id")?,
        terminal_id: field("terminal_id")?,
    })
}

/// `herdr` has no `done` or `error` state, so the message carries them.
fn reported(view: &AgentView) -> (&'static str, String) {
    let message = &view.message;
    match view.state {
        AgentState::Working => ("working", message.clone()),
        AgentState::Idle => ("idle", message.clone()),
        AgentState::Blocked => ("blocked", message.clone()),
        AgentState::Error => ("blocked", format!("ERROR: {message}")),
        AgentState::Done => ("idle", format!("done: {message}")),
    }
}

/// `herdr pane run` types its arguments into a shell.
fn is_shell_safe(path: &Path) -> bool {
    path.to_str().is_some_and(|path| {
        path.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+'))
    })
}

impl PaneBackend for HerdrBackend {
    fn create(&self, launch: &Launch) -> Result<Created, BackendError> {
        self.check_paths(launch)?;
        let (mut args, key) = match self.workspace {
            Some(_) => (vec!["tab", "create", "--no-focus"], "root_pane"),
            None => (
                vec!["pane", "split", "--direction", "down", "--no-focus"],
                "pane",
            ),
        };
        if let Some(workspace) = &self.workspace {
            args.extend(["--workspace", workspace]);
        } else if let Some(pane) = &self.pane {
            args.extend(["--pane", pane]);
        }
        let answer = call(&self.program, &args)?;
        pane(&answer, key)
            .or_else(|| pane(&answer, "pane"))
            .map(Created::Opened)
            .ok_or(BackendError::Invalid("herdr"))
    }

    fn start(&self, target: &Target, launch: &Launch) -> Result<(), BackendError> {
        self.check_paths(launch)?;
        let Some(pane_id) = self.owned(target)? else {
            return Err(BackendError::Invalid("herdr pane get"));
        };
        let follower = follower(&self.follower, BackendKind::Herdr, launch);
        let mut args = vec!["pane", "run", pane_id, "exec"];
        args.extend(follower.iter().map(String::as_str));
        call(&self.program, &args)?;
        Ok(())
    }

    /// The follower ended with its bridge, so whatever has this identifier now is not ours.
    fn check(&self, _: &Target, _: &AgentId, _: &str) -> Result<Found, BackendError> {
        Ok(Found::Gone)
    }

    fn report(
        &self,
        target: &Target,
        view: &AgentView,
        with_metadata: bool,
    ) -> Result<(), BackendError> {
        let Some(pane_id) = self.owned(target)? else {
            return Err(BackendError::Invalid("herdr pane get"));
        };
        let (state, message) = reported(view);
        let sequence = self.next_sequence();
        call(
            &self.program,
            &[
                "pane",
                "report-agent",
                pane_id,
                "--source",
                SOURCE,
                "--agent",
                view.role.as_str(),
                "--state",
                state,
                "--message",
                &message,
                "--seq",
                &sequence,
            ],
        )?;
        if with_metadata {
            self.report_metadata(pane_id, view)?;
        }
        Ok(())
    }

    fn release(&self, target: &Target, role: AgentRole) -> Result<(), BackendError> {
        match self.owned(target)? {
            Some(pane_id) => self.release_pane(pane_id, role),
            None => Ok(()),
        }
    }

    fn remove(
        &self,
        target: &Target,
        _: &AgentId,
        _: &str,
        role: AgentRole,
    ) -> Result<(), BackendError> {
        // The pane can go away at any moment, and one without a reported agent refuses.
        let _ = self.release(target, role);
        Ok(())
    }

    /// A pane has no labels, so only panes in the private state are known to be ours.
    fn sweep(&self, _: &[(AgentId, String)]) -> Result<(), BackendError> {
        Ok(())
    }
}
