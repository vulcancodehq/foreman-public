use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, Parser, Subcommand, ValueEnum};
use foreman_ipc::{non_empty_abs_dir, set_private_umask};

use crate::backend::{BackendKind, HcBackend, HerdrBackend, PaneBackend, opaque};
use crate::bridge::{self, BridgeConfig, BridgeError};
use crate::follower::{self, FollowerError};
use crate::model::{AgentId, is_repo};
use crate::observer::{DEFAULT_DONE_RETENTION_SECS, ObserverConfig};
use crate::signals;
use crate::source::{ForemanSource, LocalForemanSource, SidecarSockets, VpsObserveSource};
use crate::store::Scope;

/// Mirrors Foreman lanes, reviews and Visual QA into read-only panes of `hc` and `herdr`.
#[derive(Debug, Parser)]
#[command(name = "foreman-pane-bridge", version)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the bridge in the foreground.
    Run(Box<RunArgs>),
    /// Show one agent inside its pane. The bridge starts this.
    Follower(FollowerArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SourceKind {
    /// The `foreman` command of this machine.
    Local,
    /// The root helper `vps-observe`, through `sudo`.
    VpsObserve,
}

#[derive(Debug, Args)]
struct RunArgs {
    #[arg(long, value_enum, default_value = "local")]
    source: SourceKind,
    /// Show only this repository. Required with --source vps-observe.
    #[arg(
        long,
        value_name = "OWNER/REPO",
        value_parser = repo,
        required_if_eq("source", "vps-observe")
    )]
    repo: Option<String>,
    /// Guest that `vps-observe` reads [default: the default target of the host]. Needs --source
    /// vps-observe and a --state-dir that no other target uses.
    #[arg(long, value_name = "NAME", value_parser = target_name, requires = "state_dir")]
    target: Option<String>,
    /// Repeat to show the panes in both multiplexers.
    #[arg(long, value_enum, default_value = "hc")]
    backend: Vec<BackendKind>,
    /// Private directory of the state and the sockets [default: foreman-pane-bridge in the XDG
    /// state directory].
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
    /// Terminal that the `hc` terminals are nested under [default: the coordinator of the
    /// repository].
    #[arg(long, value_name = "HC_TERMINAL_ID", value_parser = identifier)]
    parent: Option<String>,
    /// Herdr Desktop space for top-level `hc` terminals without a parent [default: auto-detected
    /// for coordinator panes only].
    #[arg(long, value_name = "SPACE_ID", value_parser = identifier)]
    hc_space: Option<String>,
    /// Pane that `herdr` splits.
    #[arg(long, value_name = "PANE_ID", value_parser = identifier, conflicts_with = "herdr_workspace")]
    herdr_pane: Option<String>,
    /// Workspace in which `herdr` creates tabs.
    #[arg(long, value_name = "WORKSPACE_ID", value_parser = identifier)]
    herdr_workspace: Option<String>,
    #[command(flatten)]
    programs: Programs,
    /// Read the health of `foreman-coordinatord` from this file. Needs --repo.
    #[arg(long, value_name = "PATH", value_parser = absolute, requires = "repo")]
    coord_health_file: Option<PathBuf>,
    #[arg(long, value_name = "N", default_value_t = 12, value_parser = seconds())]
    coord_health_interval_secs: i64,
    #[arg(long, value_name = "N", default_value_t = 60, value_parser = seconds())]
    reconcile_interval_secs: i64,
    /// Seconds between reads of the review jobs and the Visual QA assessments.
    #[arg(long, value_name = "N", default_value_t = 12, value_parser = seconds())]
    sidecar_interval_secs: i64,
    /// Seconds to keep finished (`done`) lane and sidecar panes open before closing them.
    #[arg(
        long,
        value_name = "N",
        default_value_t = DEFAULT_DONE_RETENTION_SECS,
        value_parser = done_retention_seconds()
    )]
    done_retention_secs: i64,
}

/// Programs are never looked up in `PATH`.
#[derive(Debug, Args)]
struct Programs {
    #[arg(long, value_name = "PATH", value_parser = absolute)]
    foreman_bin: Option<PathBuf>,
    #[arg(long, value_name = "PATH", value_parser = absolute)]
    hc_bin: Option<PathBuf>,
    #[arg(long, value_name = "PATH", value_parser = absolute)]
    herdr_bin: Option<PathBuf>,
    #[arg(long, value_name = "PATH", value_parser = absolute, default_value = "/usr/bin/sudo")]
    sudo_bin: PathBuf,
    #[arg(
        long,
        value_name = "PATH",
        value_parser = absolute,
        default_value = "/usr/local/libexec/vps-observe"
    )]
    vps_observe_bin: PathBuf,
    /// [default: this program]
    #[arg(long, value_name = "PATH", value_parser = absolute)]
    follower_bin: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct FollowerArgs {
    #[arg(long, value_enum)]
    backend: BackendKind,
    #[arg(long, value_name = "PATH", value_parser = absolute)]
    socket: PathBuf,
    #[arg(long, value_name = "OPAQUE_ID")]
    id: AgentId,
    #[arg(long, value_name = "NONCE", value_parser = identifier)]
    nonce: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("{0}")]
    Bridge(#[from] BridgeError),
    #[error("{0}")]
    Follower(#[from] FollowerError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("set --state-dir, XDG_STATE_HOME or HOME to an absolute path")]
    NoStateDir,
    #[error("--target needs --source vps-observe")]
    TargetWithoutHelper,
    #[error("{0} is not installed in a known place; pass --{0}-bin")]
    NoProgram(&'static str),
}

fn seconds() -> clap::builder::RangedI64ValueParser<i64> {
    clap::value_parser!(i64).range(1..=3600)
}

fn done_retention_seconds() -> clap::builder::RangedI64ValueParser<i64> {
    clap::value_parser!(i64).range(0..=86_400)
}

fn repo(text: &str) -> Result<String, &'static str> {
    is_repo(text)
        .then(|| text.to_owned())
        .ok_or("expected <owner>/<repo>")
}

/// Accepts the names that `vps-observe` allows for a target.
fn target_name(text: &str) -> Result<String, &'static str> {
    let is_alphanumeric = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let is_name = text.len() <= 64
        && text.bytes().next().is_some_and(is_alphanumeric)
        && text
            .bytes()
            .all(|b| is_alphanumeric(b) || matches!(b, b'_' | b'-'));
    is_name
        .then(|| text.to_owned())
        .ok_or("expected 1 to 64 of a-z, 0-9, _ and -, with a letter or digit first")
}

fn identifier(text: &str) -> Result<String, &'static str> {
    opaque(text).ok_or("not an identifier")
}

fn absolute(text: &str) -> Result<PathBuf, &'static str> {
    let path = PathBuf::from(text);
    path.is_absolute()
        .then_some(path)
        .ok_or("expected an absolute path")
}

/// Finds a program beside this one or in the places where its installer puts it.
fn installed(name: &'static str, given: Option<PathBuf>) -> Result<PathBuf, CliError> {
    if let Some(path) = given {
        return Ok(path);
    }
    let beside = env::current_exe().ok();
    let beside = beside.as_deref().and_then(Path::parent);
    let local = non_empty_abs_dir(env::var_os("HOME").as_deref()).map(|h| h.join(".local/bin"));
    let fixed = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from);
    beside
        .map(Path::to_path_buf)
        .into_iter()
        .chain(local)
        .chain(fixed)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .ok_or(CliError::NoProgram(name))
}

fn default_state_dir() -> Option<PathBuf> {
    let dir = |name| non_empty_abs_dir(env::var_os(name).as_deref());
    let state = dir("XDG_STATE_HOME").or_else(|| Some(dir("HOME")?.join(".local/state")))?;
    Some(state.join("foreman-pane-bridge"))
}

impl Cli {
    pub fn run(self) -> Result<(), CliError> {
        let stop = signals::watch()?;
        match self.command {
            Command::Run(args) => args.run(stop),
            Command::Follower(args) => Ok(follower::run(
                args.backend,
                &args.socket,
                args.id,
                args.nonce.unwrap_or_default(),
                stop,
            )?),
        }
    }
}

impl RunArgs {
    fn run(mut self, stop: std::io::PipeReader) -> Result<(), CliError> {
        set_private_umask();
        let is_vps = self.source == SourceKind::VpsObserve;
        let config = self.config(is_vps)?;
        let source: Arc<dyn ForemanSource> = if is_vps {
            Arc::new(VpsObserveSource {
                sudo: self.programs.sudo_bin.clone(),
                helper: self.programs.vps_observe_bin.clone(),
                target: self.target.clone(),
            })
        } else {
            let foreman = installed("foreman", self.programs.foreman_bin.take())?;
            Arc::new(LocalForemanSource {
                foreman,
                sidecars: SidecarSockets::from_env(),
            })
        };
        let programs = self.backends()?;
        let follower = match self.programs.follower_bin.take() {
            Some(path) => path,
            None => env::current_exe()?,
        };
        let backends = |owner: &str| {
            let created = programs.into_iter().map(|(kind, program)| {
                let follower = follower.clone();
                let backend: Box<dyn PaneBackend> = match kind {
                    BackendKind::Hc => {
                        let (parent, space) = (self.parent.clone(), self.hc_space.clone());
                        let owner = owner.to_owned();
                        Box::new(HcBackend::new(program, follower, parent, space, owner))
                    }
                    BackendKind::Herdr => {
                        let (pane, space) = (self.herdr_pane.clone(), self.herdr_workspace.clone());
                        Box::new(HerdrBackend::new(program, follower, pane, space))
                    }
                };
                (kind, backend)
            });
            created.collect()
        };
        Ok(bridge::run(config, source, backends, stop)?)
    }

    fn config(&mut self, is_vps: bool) -> Result<BridgeConfig, CliError> {
        if self.target.is_some() && !is_vps {
            return Err(CliError::TargetWithoutHelper);
        }
        let has_health = is_vps || self.coord_health_file.is_some();
        let coordinator = self.repo.as_deref().filter(|_| has_health);
        let coordinator = coordinator.and_then(|repo| AgentId::coordinator(repo).ok());
        let given = self.state_dir.take();
        let source = if is_vps { "vps-observe" } else { "local" };
        let machine = match &self.target {
            Some(target) => format!("{source}:{target}"),
            None => source.to_owned(),
        };
        Ok(BridgeConfig {
            state_dir: given
                .or_else(default_state_dir)
                .ok_or(CliError::NoStateDir)?,
            scope: Scope {
                machine,
                session: self.herdr_session(),
                source: source.to_owned(),
                repo: self.repo.as_deref().map(str::to_ascii_lowercase),
            },
            observer: ObserverConfig {
                repo: self.repo.clone(),
                coordinator: coordinator.map(|id| (id, self.coord_health_interval_secs * 1000)),
                reconcile_ms: self.reconcile_interval_secs * 1000,
                sidecar_ms: Some(self.sidecar_interval_secs * 1000),
                done_retention_ms: self.done_retention_secs * 1000,
            },
            health_file: self.coord_health_file.take(),
        })
    }

    /// Pane identifiers mean nothing to another `herdr` server.
    fn herdr_session(&self) -> String {
        let socket = env::var_os("HERDR_SOCKET_PATH");
        let socket = socket.filter(|_| self.backend.contains(&BackendKind::Herdr));
        socket.map_or("default".to_owned(), |s| s.to_string_lossy().into_owned())
    }

    fn backends(&mut self) -> Result<Vec<(BackendKind, PathBuf)>, CliError> {
        let mut kinds = self.backend.clone();
        kinds.sort_unstable();
        kinds.dedup();
        kinds
            .into_iter()
            .map(|kind| {
                let given = match kind {
                    BackendKind::Hc => self.programs.hc_bin.take(),
                    BackendKind::Herdr => self.programs.herdr_bin.take(),
                };
                Ok((kind, installed(kind.as_str(), given)?))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RunArgs, clap::Error> {
        Cli::try_parse_from(args).map(|cli| match cli.command {
            Command::Run(run) => *run,
            Command::Follower(_) => unreachable!(),
        })
    }

    #[test]
    fn a_target_needs_the_helper_a_repository_and_its_own_state() {
        let long = "a".repeat(64);
        let vps = "--source vps-observe --repo a/b --state-dir /s";
        for (args, is_accepted) in [
            ("--source local".to_owned(), true),
            (
                "--source local --target foo --state-dir /s".to_owned(),
                false,
            ),
            ("--target foo --state-dir /s".to_owned(), false),
            ("--source vps-observe".to_owned(), false),
            ("--source vps-observe --repo a/b".to_owned(), true),
            (
                "--source vps-observe --target foo --state-dir /s".to_owned(),
                false,
            ),
            (
                "--source vps-observe --repo a/b --target foo".to_owned(),
                false,
            ),
            (format!("{vps} --target foreman-e2e"), true),
            (format!("{vps} --target 0_a-"), true),
            (format!("{vps} --target {long}"), true),
            (format!("{vps} --target {long}a"), false),
            (format!("{vps} --target="), false),
            (format!("{vps} --target=--help"), false),
            (format!("{vps} --target=-a"), false),
            (format!("{vps} --target _a"), false),
            (format!("{vps} --target A"), false),
            (format!("{vps} --target a.b"), false),
            (format!("{vps} --target a/b"), false),
            (format!("{vps} --target a\tb"), false),
            (format!("{vps} --target é"), false),
        ] {
            let args = ["foreman-pane-bridge", "run"]
                .into_iter()
                .chain(args.split(' '));
            let args: Vec<_> = args.collect();
            let config = parse(&args).ok().and_then(|mut run| {
                let is_vps = run.source == SourceKind::VpsObserve;
                run.config(is_vps).ok()
            });
            assert_eq!(config.is_some(), is_accepted, "{args:?}");
        }
    }

    #[test]
    fn targets_share_neither_scope_nor_owner() {
        let scope = |target: &[&str]| {
            let vps = "foreman-pane-bridge run --source vps-observe --repo a/b --state-dir /s";
            let args: Vec<_> = vps.split(' ').chain(target.iter().copied()).collect();
            parse(&args).unwrap().config(true).unwrap().scope
        };
        let scopes = [
            scope(&[]),
            scope(&["--target", "a"]),
            scope(&["--target", "b"]),
        ];
        assert_eq!(scopes[0].machine, "vps-observe");
        let owners = scopes
            .each_ref()
            .map(|s| bridge::owner_tag(Path::new("/s"), s));
        for (one, other) in [(0, 1), (0, 2), (1, 2)] {
            assert!(scopes[one] != scopes[other] && owners[one] != owners[other]);
        }
    }

    #[test]
    fn done_retention_flag_defaults_to_five_minutes_and_bounds_values() {
        assert_eq!(
            parse(&["foreman-pane-bridge", "run"])
                .unwrap()
                .done_retention_secs,
            300
        );
        assert_eq!(
            parse(&["foreman-pane-bridge", "run", "--done-retention-secs", "0"])
                .unwrap()
                .done_retention_secs,
            0
        );
        assert_eq!(
            parse(&[
                "foreman-pane-bridge",
                "run",
                "--done-retention-secs",
                "86400"
            ])
            .unwrap()
            .done_retention_secs,
            86_400
        );
        assert!(parse(&["foreman-pane-bridge", "run", "--done-retention-secs", "-1"]).is_err());
        assert!(
            parse(&[
                "foreman-pane-bridge",
                "run",
                "--done-retention-secs",
                "86401"
            ])
            .is_err()
        );
    }
}
