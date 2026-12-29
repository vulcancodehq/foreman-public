mod attribution;
mod comment_check;
mod config_cmd;

use std::path::{Path, PathBuf};

use foreman_ipc::cli::CliError;

pub(crate) use attribution::{AttributionArgs, run_attribution};
pub(crate) use comment_check::{CommentCheckArgs, run_comment_check};
pub(crate) use config_cmd::{
    PairConfigArgs, launcher_declaration_identity, launcher_limits, run_pair_config,
};

pub(crate) fn effective_evidence_repeat() -> Result<Option<String>, CliError> {
    let resolved = config_cmd::resolve_pair_config(None, None)?;
    Ok(resolved
        .config
        .get("evidence_repeat")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned))
}

fn resolve_cwd(cwd: Option<&Path>) -> Result<PathBuf, CliError> {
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
