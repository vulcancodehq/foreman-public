//! Core `LaneRuntime` trait, spawn specification, privilege strategies, and process identity.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use foreman_protocol::{LaneAccount, LaneExitOutcome};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use crate::error::RuntimeError;
use crate::ports::{PortAllocator, PortLease};
use crate::seatbelt::SandboxPolicy;
use crate::streams::{OutputChunk, OutputLimits, OutputTailBuffer, PipeCapture};
use crate::supervisor::ProcessSupervisor;
pub use crate::username::{MAX_POSIX_USERNAME_LEN, validate_posix_username};

/// Object-safe boxed future returned by [`LaneRuntime`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default absolute path to POSIX `kill(1)` used by [`SudoSignalAuthority::SudoKill`].
pub const DEFAULT_KILL_BIN_PATH: &str = "/bin/kill";

/// Signaling mechanism authorized for stopping a [`PrivilegeStrategy::SudoOnce`] lane
/// owned by another OS account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SudoSignalAuthority {
    /// Invoke `sudo -n -u <target_user> -- /usr/bin/env -- <kill_path> -<SIG> -- <target>`.
    SudoKill { kill_path: PathBuf },
    /// Invoke a dedicated absolute-path signal helper under `sudo -n -u <target_user> -- /usr/bin/env --`.
    SignalHelper { helper_path: PathBuf },
}

impl Default for SudoSignalAuthority {
    fn default() -> Self {
        Self::SudoKill {
            kill_path: PathBuf::from(DEFAULT_KILL_BIN_PATH),
        }
    }
}

impl SudoSignalAuthority {
    /// Validates that the configured binary path is absolute with no traversal, NUL, or `=`.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        let (label, path) = match self {
            Self::SudoKill { kill_path } => ("sudo kill_path", kill_path.as_path()),
            Self::SignalHelper { helper_path } => {
                ("sudo signal helper_path", helper_path.as_path())
            }
        };
        validate_absolute_path(label, path)?;
        let bytes = path.as_os_str().as_bytes();
        if bytes.contains(&b'\0') || bytes.contains(&b'=') {
            return Err(RuntimeError::InvalidConfig {
                reason: format!("{label} must not contain NUL bytes or '='"),
            });
        }
        Ok(())
    }

    /// Returns the absolute binary path invoked under `sudo` to deliver signals.
    pub fn binary_path(&self) -> &Path {
        match self {
            Self::SudoKill { kill_path } => kill_path.as_path(),
            Self::SignalHelper { helper_path } => helper_path.as_path(),
        }
    }
}

/// Signaling authority associated with a supervised lane process group.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SignalAuthority {
    /// Signal directly via `kill(2)` as the current OS user.
    #[default]
    Direct,
    /// Signal via non-interactive `sudo -n -u <target_user>` using `authority`.
    Sudo {
        target_user: String,
        authority: SudoSignalAuthority,
    },
}

impl SignalAuthority {
    /// Derives the runtime signaling authority corresponding to `privilege`.
    pub fn from_privilege(privilege: &PrivilegeStrategy) -> Self {
        match privilege {
            PrivilegeStrategy::CurrentUser | PrivilegeStrategy::DropUidGid { .. } => Self::Direct,
            PrivilegeStrategy::SudoOnce {
                target_user,
                signal_authority,
                ..
            } => Self::Sudo {
                target_user: target_user.clone(),
                authority: signal_authority.clone(),
            },
        }
    }

    /// Validates that a `Sudo` authority names a valid non-root POSIX user and valid helper config.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        match self {
            Self::Direct => Ok(()),
            Self::Sudo {
                target_user,
                authority,
            } => {
                validate_non_root_user(
                    target_user,
                    "refusing to register root sudo signal authority",
                )?;
                authority.validate()
            }
        }
    }
}

/// Privilege and process-isolation strategy applied when spawning a lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum PrivilegeStrategy {
    /// Direct spawn in an isolated session/process group as the current OS user.
    CurrentUser,
    /// One-time `pre_exec` privilege drop (`setgroups` -> `setgid` -> `setuid`).
    ///
    /// Fails closed if `uid == 0` or if any privilege-dropping syscall fails.
    DropUidGid {
        uid: u32,
        gid: u32,
        supplementary_gids: Vec<u32>,
    },
    /// One-time non-interactive `sudo -n -H -u <target_user>` invocation at lane launch only.
    SudoOnce {
        target_user: String,
        wrapper_path: Option<PathBuf>,
        #[serde(default)]
        signal_authority: SudoSignalAuthority,
    },
}

impl PrivilegeStrategy {
    /// Validates strategy invariants before any port allocation or child fork occurs.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        match self {
            Self::CurrentUser => Ok(()),
            Self::DropUidGid {
                uid,
                supplementary_gids,
                ..
            } => {
                if *uid == 0 {
                    return Err(RuntimeError::PrivilegeDropFailed {
                        reason: "refusing to drop privileges to root (uid 0)".to_owned(),
                    });
                }
                if i32::try_from(supplementary_gids.len().saturating_add(1)).is_err() {
                    return Err(RuntimeError::PrivilegeDropFailed {
                        reason: "supplementary_gids count exceeds platform limit".to_owned(),
                    });
                }
                Ok(())
            }
            Self::SudoOnce {
                target_user,
                wrapper_path,
                signal_authority,
            } => {
                validate_non_root_user(target_user, "refusing to launch lane as root via sudo")?;
                if let Some(wrapper) = wrapper_path {
                    validate_absolute_path("sudo wrapper_path", wrapper)?;
                }
                signal_authority.validate()?;
                Ok(())
            }
        }
    }
}

/// Validates a POSIX username and refuses `"root"` (case-insensitive).
pub(crate) fn validate_non_root_user(
    username: &str,
    reject_reason: &str,
) -> Result<(), RuntimeError> {
    validate_posix_username(username)?;
    if username.eq_ignore_ascii_case("root") {
        return Err(RuntimeError::PrivilegeDropFailed {
            reason: reject_reason.to_owned(),
        });
    }
    Ok(())
}

fn validate_absolute_path(label: &str, path: &Path) -> Result<(), RuntimeError> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{label} must be a non-empty absolute path"),
        });
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("{label} must not contain '..' traversal segments"),
        });
    }
    Ok(())
}

/// Kernel-verifiable process identity defeating PID reuse across daemon restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub pgid: u32,
    pub start_time_ns: u64,
}

/// Signal escalation policy for stopping a running lane process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAction {
    /// Send `SIGTERM` and wait for process exit.
    Term,
    /// Send `SIGKILL` immediately and wait for process exit.
    Kill,
    /// Send `SIGTERM`, wait up to `grace`, then re-verify identity and escalate to `SIGKILL`.
    TermThenKill { grace: Duration },
}

/// Maximum accepted initial stdin payload size passed via [`SpawnSpec::stdin_bytes`] (4 MiB).
pub const MAX_SPAWN_STDIN_BYTES: usize = 4 * 1024 * 1024;

/// Specification for launching an isolated implementer lane process.
#[derive(Clone)]
pub struct SpawnSpec {
    pub attempt_id: Uuid,
    pub repo: String,
    pub issue: u64,
    pub account: LaneAccount,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub workspace_path: PathBuf,
    pub capability_token: Option<String>,
    pub env_allowlist: BTreeMap<String, String>,
    pub privilege: PrivilegeStrategy,
    pub output_limits: OutputLimits,
    /// Optional per-lane macOS Seatbelt write-fence policy (`None` by default).
    pub sandbox: Option<SandboxPolicy>,
    /// Optional initial bytes written asynchronously to child `stdin` before closing it
    /// (used for `agy --input-format stream-json` NDJSON prompts).
    pub stdin_bytes: Option<Vec<u8>>,
}

impl SpawnSpec {
    /// Validates spawn configuration invariants before acquiring resources or spawning.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.program.as_os_str().is_empty() {
            return Err(RuntimeError::InvalidConfig {
                reason: "spawn program path must not be empty".to_owned(),
            });
        }
        if self.workspace_path.as_os_str().is_empty() {
            return Err(RuntimeError::InvalidConfig {
                reason: "spawn workspace_path must not be empty".to_owned(),
            });
        }
        if let Some(ref token) = self.capability_token
            && (token.is_empty() || token.contains('\0'))
        {
            return Err(RuntimeError::InvalidConfig {
                reason: "capability_token must be non-empty and contain no NUL bytes".to_owned(),
            });
        }
        for (key, value) in &self.env_allowlist {
            if key.is_empty() || key.contains('=') || key.contains('\0') {
                return Err(RuntimeError::InvalidConfig {
                    reason: format!("invalid environment variable key {key:?}"),
                });
            }
            if value.contains('\0') {
                return Err(RuntimeError::InvalidConfig {
                    reason: format!("environment variable {key:?} contains a NUL byte"),
                });
            }
        }
        self.privilege.validate()?;
        self.output_limits.validate()?;
        if let Some(ref sandbox) = self.sandbox {
            sandbox.validate()?;
        }
        if let Some(ref stdin) = self.stdin_bytes
            && stdin.len() > MAX_SPAWN_STDIN_BYTES
        {
            return Err(RuntimeError::InvalidConfig {
                reason: format!(
                    "spawn stdin_bytes length ({}) exceeds maximum ({MAX_SPAWN_STDIN_BYTES})",
                    stdin.len()
                ),
            });
        }
        Ok(())
    }
}

impl fmt::Debug for SpawnSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_token = self.capability_token.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("SpawnSpec")
            .field("attempt_id", &self.attempt_id)
            .field("repo", &self.repo)
            .field("issue", &self.issue)
            .field("account", &self.account)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("workspace_path", &self.workspace_path)
            .field("capability_token", &redacted_token)
            .field("env_allowlist_keys", &self.env_allowlist.keys())
            .field("privilege", &self.privilege)
            .field("output_limits", &self.output_limits)
            .field("sandbox", &self.sandbox)
            .field("stdin_bytes_len", &self.stdin_bytes.as_ref().map(Vec::len))
            .finish()
    }
}

/// Live handle to a spawned lane, its leased port block, exit watcher, and streaming output.
///
/// Retains an `Arc<ProcessSupervisor>` internally so dropping the runtime while a lane handle
/// is still alive never tears down supervision or child reaping.
pub struct SpawnedLane {
    pub identity: ProcessIdentity,
    pub port_lease: PortLease,
    pub exit_rx: oneshot::Receiver<LaneExitOutcome>,
    pub output_rx: mpsc::Receiver<OutputChunk>,
    pub output_tail: OutputTailBuffer,
    pub output_drained: watch::Receiver<bool>,
    _supervisor: Arc<ProcessSupervisor>,
}

impl SpawnedLane {
    pub(crate) fn new(
        identity: ProcessIdentity,
        port_lease: PortLease,
        exit_rx: oneshot::Receiver<LaneExitOutcome>,
        capture: PipeCapture,
        supervisor: Arc<ProcessSupervisor>,
    ) -> Self {
        Self {
            identity,
            port_lease,
            exit_rx,
            output_rx: capture.output_rx,
            output_tail: capture.output_tail,
            output_drained: capture.output_drained,
            _supervisor: supervisor,
        }
    }

    /// Waits until both stdout and stderr pipe readers have reached EOF and flushed into
    /// [`Self::output_tail`].
    pub async fn wait_output_drained(&mut self) {
        if *self.output_drained.borrow() {
            return;
        }
        let _ = self.output_drained.wait_for(|done| *done).await;
    }
}

impl fmt::Debug for SpawnedLane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnedLane")
            .field("identity", &self.identity)
            .field("port_lease", &self.port_lease)
            .field("output_stats", &self.output_tail.stats())
            .finish()
    }
}

/// Object-safe runtime abstraction implemented by macOS multi-user, local POSIX, and
/// future Linux container backends.
pub trait LaneRuntime: Send + Sync {
    /// Spawns a new isolated lane process with an allocated ephemeral port block and
    /// live stdout/stderr capture.
    fn spawn(&self, spec: SpawnSpec) -> BoxFuture<'_, Result<SpawnedLane, RuntimeError>>;

    /// Verifies `identity` against kernel process metadata and stops the process group
    /// according to `action`.
    fn stop(
        &self,
        identity: ProcessIdentity,
        action: StopAction,
    ) -> BoxFuture<'_, Result<LaneExitOutcome, RuntimeError>>;

    /// Reattaches exit supervision to an already-running process after verifying its
    /// `start_time_ns` to defeat PID reuse.
    fn watch_existing(
        &self,
        identity: ProcessIdentity,
    ) -> BoxFuture<'_, Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError>>;

    /// Validates and registers the [`SignalAuthority`] required to signal `identity` (e.g.
    /// restoring cross-user `Sudo` authority before `watch_existing` or `stop` after restart).
    fn register_signal_authority(
        &self,
        identity: ProcessIdentity,
        authority: SignalAuthority,
    ) -> Result<(), RuntimeError>;

    /// Returns the runtime's non-overlapping ephemeral port allocator.
    fn port_allocator(&self) -> &PortAllocator;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> SpawnSpec {
        SpawnSpec {
            attempt_id: Uuid::new_v4(),
            repo: "vulcancodehq/foreman".to_owned(),
            issue: 42,
            account: LaneAccount::Primary,
            program: PathBuf::from("/bin/echo"),
            args: vec!["hi".to_owned()],
            workspace_path: PathBuf::from("/tmp"),
            capability_token: Some("v1.supersecretpayload.signaturetoken".to_owned()),
            env_allowlist: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            privilege: PrivilegeStrategy::CurrentUser,
            output_limits: OutputLimits::default(),
            sandbox: None,
            stdin_bytes: None,
        }
    }

    #[test]
    fn spawn_spec_debug_redacts_capability_token() {
        let spec = sample_spec();
        let formatted = format!("{spec:?}");
        assert!(!formatted.contains("supersecretpayload"));
        assert!(!formatted.contains("signaturetoken"));
        assert!(formatted.contains("[REDACTED]"));

        let mut without_token = spec;
        without_token.capability_token = None;
        let formatted_none = format!("{without_token:?}");
        assert!(formatted_none.contains("capability_token: None"));
    }

    #[test]
    fn privilege_strategy_validation_enforces_security_boundaries() {
        assert!(PrivilegeStrategy::CurrentUser.validate().is_ok());
        assert!(
            PrivilegeStrategy::DropUidGid {
                uid: 501,
                gid: 20,
                supplementary_gids: vec![80],
            }
            .validate()
            .is_ok()
        );
        assert!(matches!(
            PrivilegeStrategy::DropUidGid {
                uid: 0,
                gid: 20,
                supplementary_gids: vec![],
            }
            .validate(),
            Err(RuntimeError::PrivilegeDropFailed { .. })
        ));

        for valid_user in ["foreman-lane", "_foreman_1", "lane.worker", "Alice_01"] {
            assert!(
                PrivilegeStrategy::SudoOnce {
                    target_user: valid_user.to_owned(),
                    wrapper_path: Some(PathBuf::from("/usr/local/libexec/foreman-lane-wrap")),
                    signal_authority: SudoSignalAuthority::default(),
                }
                .validate()
                .is_ok(),
                "expected {valid_user:?} to be valid"
            );
        }

        assert!(
            PrivilegeStrategy::SudoOnce {
                target_user: "foreman-lane".to_owned(),
                wrapper_path: None,
                signal_authority: SudoSignalAuthority::SignalHelper {
                    helper_path: PathBuf::from("/usr/local/libexec/foreman-kill"),
                },
            }
            .validate()
            .is_ok()
        );

        for bad_authority in [
            SudoSignalAuthority::SudoKill {
                kill_path: PathBuf::from(""),
            },
            SudoSignalAuthority::SudoKill {
                kill_path: PathBuf::from("bin/kill"),
            },
            SudoSignalAuthority::SudoKill {
                kill_path: PathBuf::from("/usr/../bin/kill"),
            },
            SudoSignalAuthority::SignalHelper {
                helper_path: PathBuf::from("relative/helper"),
            },
            SudoSignalAuthority::SignalHelper {
                helper_path: PathBuf::from("/usr/local/../libexec/helper"),
            },
        ] {
            assert!(matches!(
                PrivilegeStrategy::SudoOnce {
                    target_user: "foreman-lane".to_owned(),
                    wrapper_path: None,
                    signal_authority: bad_authority,
                }
                .validate(),
                Err(RuntimeError::InvalidConfig { .. })
            ));
        }

        for root_name in ["root", "ROOT", "Root"] {
            assert!(matches!(
                PrivilegeStrategy::SudoOnce {
                    target_user: root_name.to_owned(),
                    wrapper_path: None,
                    signal_authority: SudoSignalAuthority::default(),
                }
                .validate(),
                Err(RuntimeError::PrivilegeDropFailed { .. })
            ));
        }

        for bad_wrapper in ["", "relative/wrap", "/usr/local/../bin/wrap"] {
            assert!(matches!(
                PrivilegeStrategy::SudoOnce {
                    target_user: "foreman-lane".to_owned(),
                    wrapper_path: Some(PathBuf::from(bad_wrapper)),
                    signal_authority: SudoSignalAuthority::default(),
                }
                .validate(),
                Err(RuntimeError::InvalidConfig { .. })
            ));
        }

        assert_eq!(
            SignalAuthority::from_privilege(&PrivilegeStrategy::CurrentUser),
            SignalAuthority::Direct
        );
        let sudo_priv = PrivilegeStrategy::SudoOnce {
            target_user: "foreman-lane".to_owned(),
            wrapper_path: None,
            signal_authority: SudoSignalAuthority::SignalHelper {
                helper_path: PathBuf::from("/usr/local/libexec/foreman-kill"),
            },
        };
        assert_eq!(
            SignalAuthority::from_privilege(&sudo_priv),
            SignalAuthority::Sudo {
                target_user: "foreman-lane".to_owned(),
                authority: SudoSignalAuthority::SignalHelper {
                    helper_path: PathBuf::from("/usr/local/libexec/foreman-kill"),
                },
            }
        );
    }

    #[test]
    fn spawn_spec_validation_rejects_malformed_fields() {
        let base = sample_spec();
        base.validate().unwrap();

        type SpecMutation = (&'static str, fn(&mut SpawnSpec));
        let mutations: [SpecMutation; 4] = [
            ("empty_program", |s| s.program = PathBuf::new()),
            ("empty_workspace", |s| s.workspace_path = PathBuf::new()),
            ("bad_env_key", |s| {
                s.env_allowlist
                    .insert("BAD=KEY".to_owned(), "val".to_owned());
            }),
            ("empty_token", |s| s.capability_token = Some(String::new())),
        ];
        for (name, mutate) in mutations {
            let mut spec = base.clone();
            mutate(&mut spec);
            assert!(
                matches!(spec.validate(), Err(RuntimeError::InvalidConfig { .. })),
                "case {name} must fail validation"
            );
        }
    }
}
