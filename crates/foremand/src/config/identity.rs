use std::path::PathBuf;

use foreman_protocol::LaneAccount;
use foreman_runtime::{PrivilegeStrategy, SudoSignalAuthority, validate_posix_username};
use serde::{Deserialize, Serialize};

use super::{DEFAULT_PRIMARY_LANE_USER, DEFAULT_ROUTED_LANE_USER, cfg_err};
use crate::error::{ForemandError, ForemandResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UidGidIdentity {
    pub uid: u32,
    pub gid: u32,
    #[serde(default)]
    pub supplementary_gids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LaneIdentityPolicy {
    RestrictedUsers {
        primary_user: String,
        routed_user: String,
        #[serde(default)]
        signal_authority: SudoSignalAuthority,
        #[serde(default)]
        wrapper_path: Option<PathBuf>,
    },
    DropUidGid {
        primary: UidGidIdentity,
        routed: UidGidIdentity,
    },
    #[cfg_attr(not(any(test, feature = "test-support")), serde(skip_deserializing))]
    UnsafeCurrentUserForTests,
}

impl Default for LaneIdentityPolicy {
    fn default() -> Self {
        Self::RestrictedUsers {
            primary_user: DEFAULT_PRIMARY_LANE_USER.to_owned(),
            routed_user: DEFAULT_ROUTED_LANE_USER.to_owned(),
            signal_authority: SudoSignalAuthority::default(),
            wrapper_path: None,
        }
    }
}

impl LaneIdentityPolicy {
    pub const fn is_restricted(&self) -> bool {
        matches!(self, Self::RestrictedUsers { .. } | Self::DropUidGid { .. })
    }

    pub(crate) fn single_account(&self) -> bool {
        match self {
            Self::RestrictedUsers {
                primary_user,
                routed_user,
                ..
            } => primary_user.eq_ignore_ascii_case(routed_user),
            Self::DropUidGid { primary, routed } => primary.uid == routed.uid,
            Self::UnsafeCurrentUserForTests => false,
        }
    }

    /// Wire order for `status.lane_users` is required primary then optional routed.
    /// Other identity modes report an empty list.
    pub fn restricted_users(&self) -> Vec<&str> {
        match self {
            Self::RestrictedUsers {
                primary_user,
                routed_user,
                ..
            } => vec![primary_user, routed_user],
            Self::DropUidGid { .. } | Self::UnsafeCurrentUserForTests => Vec::new(),
        }
    }

    pub fn validate(&self) -> ForemandResult<()> {
        match self {
            Self::RestrictedUsers {
                primary_user,
                routed_user,
                signal_authority,
                wrapper_path,
            } => {
                for (label, user) in [("primary_user", primary_user), ("routed_user", routed_user)]
                {
                    validate_posix_username(user)
                        .map_err(|e| cfg_err(format!("lane_identity.{label}: {e}")))?;
                    if user.eq_ignore_ascii_case("root") {
                        return Err(cfg_err(format!("lane_identity.{label} must not be root")));
                    }
                }
                PrivilegeStrategy::SudoOnce {
                    target_user: primary_user.clone(),
                    wrapper_path: wrapper_path.clone(),
                    signal_authority: signal_authority.clone(),
                }
                .validate()
                .map_err(|e| cfg_err(format!("lane_identity: {e}")))
            }
            Self::DropUidGid { primary, routed } => {
                if primary.uid == 0 || routed.uid == 0 {
                    return Err(cfg_err("lane_identity uid must not be 0"));
                }
                Ok(())
            }
            Self::UnsafeCurrentUserForTests => Ok(()),
        }
    }

    pub fn resolve_privilege(&self, account: LaneAccount) -> ForemandResult<PrivilegeStrategy> {
        self.resolve_privilege_for_founder(account, nix::unistd::geteuid().as_raw())
    }

    pub fn signal_authority_for(&self, account: LaneAccount) -> foreman_runtime::SignalAuthority {
        match self {
            Self::RestrictedUsers {
                primary_user,
                routed_user,
                signal_authority,
                ..
            } => foreman_runtime::SignalAuthority::Sudo {
                target_user: match account {
                    LaneAccount::Primary => primary_user.clone(),
                    LaneAccount::Routed => routed_user.clone(),
                },
                authority: signal_authority.clone(),
            },
            Self::DropUidGid { .. } | Self::UnsafeCurrentUserForTests => {
                foreman_runtime::SignalAuthority::Direct
            }
        }
    }

    pub fn resolve_privilege_for_founder(
        &self,
        account: LaneAccount,
        founder_uid: u32,
    ) -> ForemandResult<PrivilegeStrategy> {
        let id_err = |reason: String| ForemandError::LaneIdentity { reason };
        let strategy = match self {
            Self::RestrictedUsers {
                primary_user,
                routed_user,
                signal_authority,
                wrapper_path,
            } => {
                let target = match account {
                    LaneAccount::Primary => primary_user,
                    LaneAccount::Routed => routed_user,
                };
                validate_posix_username(target)
                    .map_err(|e| id_err(format!("invalid lane username {target:?}: {e}")))?;
                let user = nix::unistd::User::from_name(target)
                    .map_err(|e| id_err(format!("lookup OS user {target:?}: {e}")))?
                    .ok_or_else(|| id_err(format!("lane OS user {target:?} does not exist")))?;
                let uid = user.uid.as_raw();
                if uid == 0 || uid == founder_uid {
                    return Err(id_err(format!(
                        "lane user {target:?} has forbidden uid {uid}"
                    )));
                }
                PrivilegeStrategy::SudoOnce {
                    target_user: target.clone(),
                    wrapper_path: wrapper_path.clone(),
                    signal_authority: signal_authority.clone(),
                }
            }
            Self::DropUidGid { primary, routed } => {
                let id = match account {
                    LaneAccount::Primary => primary,
                    LaneAccount::Routed => routed,
                };
                if id.uid == 0 || id.uid == founder_uid {
                    return Err(id_err(format!("forbidden lane uid {}", id.uid)));
                }
                PrivilegeStrategy::DropUidGid {
                    uid: id.uid,
                    gid: id.gid,
                    supplementary_gids: id.supplementary_gids.clone(),
                }
            }
            Self::UnsafeCurrentUserForTests => return Ok(PrivilegeStrategy::CurrentUser),
        };
        strategy.validate().map_err(|e| id_err(e.to_string()))?;
        Ok(strategy)
    }
}
