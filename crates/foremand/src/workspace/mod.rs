//! Privilege-aware workspace preparation, lane operations and background reclamation.

mod acl_grants;
mod checkout;
mod deleter;
mod lane_exec;
mod lane_ops;
mod ownership;
mod paths;
mod prepare;
mod private_files;
mod provisioner;
mod reclaim;
mod runner;
mod staging;

pub use checkout::RestrictedGitCheckout;
pub(crate) use checkout::init_git_checkout_with;
pub use deleter::{
    OsRestrictedWorkspaceDeleter, RestrictedWorkspaceDeleter, validate_direct_trash_entry,
};
pub use lane_exec::{CredentialMode, exec_lane_harness};
pub(crate) use lane_exec::{LaneCredentials, lane_exec_command};
pub use lane_ops::{WorkspaceOpStatus, run_workspace_op, run_workspace_op_with_output};
pub use paths::{account_dir, validate_restricted_target_user};
pub(crate) use paths::{is_lane_tmp_name, lane_tmp_prefix};
pub use prepare::{CheckoutTimings, LaneFilesRequest, LauncherRequest, PrepareStage};
pub use private_files::{LaneResultFile, LaneResultFileError};
pub use provisioner::{
    LaneFiles, OsWorkspaceAccessPreparer, PrepareFailure, ProvisionStages, RestrictedLaunch,
    RestrictedResume, WorkspaceAccessPreparer,
};
pub(crate) use provisioner::{refresh_launch_snapshot, repeat_error};
pub use reclaim::WorkspaceReclaimManager;
pub use runner::{CommandOutput, CommandRunner, OsCommandRunner};

#[doc(hidden)]
pub const WORKSPACE_OP_ALREADY_EXISTS: i32 = 3;
