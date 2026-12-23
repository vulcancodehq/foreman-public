//! Unix domain socket paths and endpoint descriptors for Foreman daemons.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default runtime directory for system-level Foreman daemon sockets.
pub const RUN_DIR: &str = "/var/run/foreman";

/// Default path for the GitHub token/capability broker daemon socket.
pub const BROKER_SOCKET: &str = "/var/run/foreman/broker/broker.sock";

/// Default path for the GitHub API relay daemon socket.
pub const RELAY_SOCKET: &str = "/var/run/foreman/relay/relay.sock";

/// Default path for the Pair reviewer daemon socket.
pub const REVIEWER_SOCKET: &str = "/var/run/foreman/reviewer/reviewer.sock";

/// Default path for the lane-facing QA daemon socket.
pub const QA_LANE_SOCKET: &str = "/var/run/foreman/qa/qa-lane.sock";

/// Default path for the founder-facing QA daemon socket.
pub const QA_FOUNDER_SOCKET: &str = "/var/run/foreman/qa/qa-founder.sock";

/// Default path for the diagnostic daemon socket.
pub const DIAG_SOCKET: &str = "/var/run/foreman/diag/diag.sock";

/// Socket filename for the per-founder `foremand` control socket.
pub const FOREMAND_SOCKET_FILENAME: &str = "foremand.sock";

/// Default path for the capability-authenticated lane-facing `foremand` socket.
pub const FOREMAND_LANE_SOCKET_PATH: &str = "/var/run/foreman/foremand-lane.sock";

const BROKER_USER: &str = "foreman-broker";
const RELAY_USER: &str = "foreman-relay";
const REVIEWER_USER: &str = "foreman-reviewer";
const QA_USER: &str = "vulcan-qa";
const DIAG_USER: &str = "foreman-diagnostic";

/// Directory names reserved for one sidecar service account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidecarDirs {
    pub user: &'static str,
    /// Child of [`RUN_DIR`] that holds the sidecar's sockets.
    pub socket_dir: &'static str,
    /// Child of the system log directory that holds the sidecar's private logs.
    pub log_dir: &'static str,
}

/// Socket and log directories provisioned for each installed sidecar account.
pub const SIDECAR_DIRS: [SidecarDirs; 5] = [
    SidecarDirs {
        user: BROKER_USER,
        socket_dir: "broker",
        log_dir: "brokerd",
    },
    SidecarDirs {
        user: RELAY_USER,
        socket_dir: "relay",
        log_dir: "relayd",
    },
    SidecarDirs {
        user: REVIEWER_USER,
        socket_dir: "reviewer",
        log_dir: "reviewerd",
    },
    SidecarDirs {
        user: QA_USER,
        socket_dir: "qa",
        log_dir: "qad",
    },
    SidecarDirs {
        user: DIAG_USER,
        socket_dir: "diag",
        log_dir: "diagd",
    },
];

/// Canonical Unix socket endpoints exposed by Foreman daemons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketEndpoint {
    Broker,
    Relay,
    Reviewer,
    QaLane,
    QaFounder,
    Diag,
    Foremand,
}

impl SocketEndpoint {
    /// Endpoints served by the isolated sidecars.
    pub const SIDECARS: [Self; 6] = [
        Self::Broker,
        Self::Relay,
        Self::Reviewer,
        Self::QaLane,
        Self::QaFounder,
        Self::Diag,
    ];

    /// Returns the socket filename (without directory prefix).
    pub const fn filename(self) -> &'static str {
        match self {
            Self::Broker => "broker.sock",
            Self::Relay => "relay.sock",
            Self::Reviewer => "reviewer.sock",
            Self::QaLane => "qa-lane.sock",
            Self::QaFounder => "qa-founder.sock",
            Self::Diag => "diag.sock",
            Self::Foremand => FOREMAND_SOCKET_FILENAME,
        }
    }

    /// Returns the child of [`RUN_DIR`] that holds this sidecar's sockets, or `None` for the
    /// per-founder `foremand.sock` endpoint.
    pub const fn socket_subdir(self) -> Option<&'static str> {
        match self {
            Self::Broker => Some("broker"),
            Self::Relay => Some("relay"),
            Self::Reviewer => Some("reviewer"),
            Self::QaLane | Self::QaFounder => Some("qa"),
            Self::Diag => Some("diag"),
            Self::Foremand => None,
        }
    }

    /// Returns the fixed system path under `/var/run/foreman`, or `None` for the
    /// per-founder `foremand.sock` endpoint.
    pub const fn default_system_path(self) -> Option<&'static str> {
        match self {
            Self::Broker => Some(BROKER_SOCKET),
            Self::Relay => Some(RELAY_SOCKET),
            Self::Reviewer => Some(REVIEWER_SOCKET),
            Self::QaLane => Some(QA_LANE_SOCKET),
            Self::QaFounder => Some(QA_FOUNDER_SOCKET),
            Self::Diag => Some(DIAG_SOCKET),
            Self::Foremand => None,
        }
    }

    /// Returns the dedicated non-root OS service account owning this sidecar endpoint,
    /// or `None` for the per-founder `foremand.sock` endpoint.
    pub const fn service_user(self) -> Option<&'static str> {
        match self {
            Self::Broker => Some(BROKER_USER),
            Self::Relay => Some(RELAY_USER),
            Self::Reviewer => Some(REVIEWER_USER),
            Self::QaLane | Self::QaFounder => Some(QA_USER),
            Self::Diag => Some(DIAG_USER),
            Self::Foremand => None,
        }
    }

    /// Resolves this endpoint under `run_dir`, inside its per-sidecar subdirectory if it has one.
    pub fn sidecar_path_in(self, run_dir: &Path) -> PathBuf {
        match self.socket_subdir() {
            Some(subdir) => self.path_in(&run_dir.join(subdir)),
            None => self.path_in(run_dir),
        }
    }

    /// Resolves this endpoint directly inside `dir`, without a per-sidecar subdirectory.
    pub fn path_in(self, dir: &Path) -> PathBuf {
        dir.join(self.filename())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_defaults_live_in_the_directory_provisioned_for_their_account() {
        use SocketEndpoint::{Broker, Diag, Foremand, QaFounder, QaLane, Relay, Reviewer};

        for (endpoint, path) in [
            (Broker, "/var/run/foreman/broker/broker.sock"),
            (Relay, "/var/run/foreman/relay/relay.sock"),
            (Reviewer, "/var/run/foreman/reviewer/reviewer.sock"),
            (QaLane, "/var/run/foreman/qa/qa-lane.sock"),
            (QaFounder, "/var/run/foreman/qa/qa-founder.sock"),
            (Diag, "/var/run/foreman/diag/diag.sock"),
        ] {
            assert_eq!(endpoint.default_system_path(), Some(path));
            assert_eq!(
                endpoint.sidecar_path_in(Path::new(RUN_DIR)),
                Path::new(path)
            );
            let dirs = SIDECAR_DIRS
                .iter()
                .find(|dirs| Some(dirs.user) == endpoint.service_user())
                .unwrap();
            assert_eq!(endpoint.socket_subdir(), Some(dirs.socket_dir));
        }
        assert_eq!(Foremand.socket_subdir(), None);
        assert_eq!(
            Foremand.sidecar_path_in(Path::new("/state/control")),
            Path::new("/state/control/foremand.sock")
        );
    }
}
