mod ci_profile;
mod context;
mod diagnostic;
mod repo_config;
mod repo_rpc;
mod reports;

pub(crate) use ci_profile::{CiProfileArgs, run_ci_profile};
pub(crate) use context::{ContextArgs, is_valid_skill_name, run_context};
pub(crate) use diagnostic::{RunDiagnosticArgs, run_diagnostic};
pub(crate) use repo_config::{ConfigArgs, StateArgs, run_config, run_state};
pub(crate) use repo_rpc::{InitArgs, ProjectSyncArgs, run_init, run_project_sync};
pub(crate) use reports::{
    ActivityArgs, HandoverArgs, LanesArgs, RecoveryPromptArgs, run_activity, run_handover,
    run_lanes, run_recovery_prompt,
};

use std::io;
use std::path::{Path, PathBuf};

use foreman_ipc::cli::CliError;
use foreman_ipc::{TrustedFileError, read_regular_file_bounded_nofollow};

pub(crate) const MAX_LOCAL_FILE_BYTES: usize = 1024 * 1024;

fn is_not_found_trusted_err(err: &TrustedFileError) -> bool {
    matches!(err, TrustedFileError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

fn decode_utf8_no_nul(bytes: Vec<u8>, path: &Path, label: &str) -> Result<String, CliError> {
    let text = String::from_utf8(bytes)
        .map_err(|_| CliError::usage(format!("{label} {} must be valid UTF-8", path.display())))?;
    if text.contains('\0') {
        return Err(CliError::usage(format!(
            "{label} {} must not contain NUL bytes",
            path.display()
        )));
    }
    Ok(text)
}

fn read_regular_utf8_nofollow(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<String, CliError> {
    let bytes = read_regular_file_bounded_nofollow(path, max_bytes)
        .map_err(|e| CliError::usage(format!("cannot read {label} {}: {e}", path.display())))?;
    decode_utf8_no_nul(bytes, path, label)
}

/// Names the GitHub repository that the current checkout's `origin` points at.
pub(crate) fn checkout_repo() -> Result<Option<String>, CliError> {
    context::detect_git_repo_info(&resolve_cwd(None)?).map(|info| info.repo)
}

pub(crate) fn resolve_cwd(cwd: Option<&Path>) -> Result<PathBuf, CliError> {
    let dir = match cwd {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()
            .map_err(|e| CliError::runtime(format!("failed to read current directory: {e}")))?,
    };
    if !dir.is_dir() {
        return Err(CliError::usage(format!(
            "--cwd {} is not an existing directory",
            dir.display()
        )));
    }
    Ok(dir)
}
