//! Unix domain socket paths and endpoint descriptors for Foreman daemons.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Default runtime directory for system-level Foreman daemon sockets.
pub const RUN_DIR: &str = "/var/run/foreman";

/// Default path for the GitHub token/capability broker daemon socket.
pub const BROKER_SOCKET: &str = "/var/run/foreman/broker.sock";

/// Default path for the GitHub API relay daemon socket.
pub const RELAY_SOCKET: &str = "/var/run/foreman/relay.sock";

/// Default path for the Pair reviewer daemon socket.
pub const REVIEWER_SOCKET: &str = "/var/run/foreman/reviewer.sock";

/// Default path for the lane-facing QA daemon socket.
pub const QA_LANE_SOCKET: &str = "/var/run/foreman/qa-lane.sock";

/// Default path for the founder-facing QA daemon socket.
pub const QA_FOUNDER_SOCKET: &str = "/var/run/foreman/qa-founder.sock";

/// Default path for the diagnostic daemon socket.
pub const DIAG_SOCKET: &str = "/var/run/foreman/diag.sock";

/// Socket filename for the per-founder `foremand` control socket.
pub const FOREMAND_SOCKET_FILENAME: &str = "foremand.sock";

/// Default path for the capability-authenticated lane-facing `foremand` socket.
pub const FOREMAND_LANE_SOCKET_PATH: &str = "/var/run/foreman/foremand-lane.sock";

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
            Self::Broker => Some("foreman-broker"),
            Self::Relay => Some("foreman-relay"),
            Self::Reviewer => Some("foreman-reviewer"),
            Self::QaLane | Self::QaFounder => Some("vulcan-qa"),
            Self::Diag => Some("foreman-diagnostic"),
            Self::Foremand => None,
        }
    }

    /// Resolves this endpoint inside an explicit runtime directory (useful for tests
    /// and per-founder state directories).
    pub fn path_in(self, dir: &Path) -> PathBuf {
        dir.join(self.filename())
    }
}
