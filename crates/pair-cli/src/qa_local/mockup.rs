use std::env;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use clap::{Args, Subcommand};
use foreman_ipc::cli::CliError;
use foreman_protocol::EXIT_USAGE_OR_ERROR;

const QA_MOCKUP_SHIM_REL: &str = "scripts/qa/qa-mockup-shim.mjs";
const HOMEBREW_SHIM_PATH: &str = "/opt/homebrew/share/foreman/scripts/qa/qa-mockup-shim.mjs";
const USR_LOCAL_SHIM_PATH: &str = "/usr/local/share/foreman/scripts/qa/qa-mockup-shim.mjs";

#[derive(Debug, Args)]
pub struct QaMockupArgs {
    #[command(subcommand)]
    pub action: QaMockupAction,
}

#[derive(Debug, Subcommand)]
pub enum QaMockupAction {
    /// Render a self-contained HTML mockup under a pinned recipe profile via Playwright.
    Render(QaMockupRenderArgs),
}

#[derive(Debug, Args)]
pub struct QaMockupRenderArgs {
    /// Path to the self-contained HTML mockup page.
    #[arg(value_name = "PAGE_HTML")]
    pub page: PathBuf,
    /// Recipe directory and check identifier (`<dir>#<check-id>`).
    #[arg(long, value_name = "DIR#CHECK_ID")]
    pub recipe: String,
    /// Viewport width in CSS pixels.
    #[arg(long, value_name = "PX")]
    pub width: u64,
    /// Viewport height in CSS pixels.
    #[arg(long, value_name = "PX")]
    pub height: u64,
    /// Device scale factor (default: 1).
    #[arg(long, value_name = "N")]
    pub scale: Option<f64>,
    /// Output PNG path.
    #[arg(long, value_name = "PNG")]
    pub out: PathBuf,
    /// Absolute directory containing pinned Playwright module.
    #[arg(long, value_name = "DIR")]
    pub playwright: PathBuf,
    /// Optional URL query string selecting the mockup state (e.g. `?state=empty`).
    #[arg(long, value_name = "QUERY")]
    pub state_query: Option<String>,
    /// Optional trusted seed-export JSON file.
    #[arg(long, value_name = "FILE")]
    pub seed_export: Option<PathBuf>,
    /// Optional seed-check YAML record output path (requires `--seed-export` and `--seed-state`).
    #[arg(long, value_name = "PATH")]
    pub seed_record: Option<PathBuf>,
    /// Optional state identifier recorded in `--seed-record`.
    #[arg(long, value_name = "STATE")]
    pub seed_state: Option<String>,
}

fn resolve_mockup_shim() -> Result<PathBuf, CliError> {
    if let Some(override_path) = env::var_os("FOREMAN_QA_MOCKUP_SHIM")
        && !override_path.is_empty()
    {
        let p = PathBuf::from(override_path);
        if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(CliError::runtime(format!(
                "FOREMAN_QA_MOCKUP_SHIM must be an absolute path without '..': {}",
                p.display()
            )));
        }
        if p.is_file() {
            return Ok(p);
        }
        return Err(CliError::runtime(format!(
            "FOREMAN_QA_MOCKUP_SHIM does not point to an existing file: {}",
            p.display()
        )));
    }
    for fixed in [HOMEBREW_SHIM_PATH, USR_LOCAL_SHIM_PATH] {
        let p = Path::new(fixed);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
    }
    if let Ok(exe) = env::current_exe() {
        let mut cursor = exe.parent().map(Path::to_path_buf).unwrap_or(exe);
        for _ in 0..8 {
            for rel in [
                Path::new("share/foreman").join(QA_MOCKUP_SHIM_REL),
                PathBuf::from(QA_MOCKUP_SHIM_REL),
            ] {
                let candidate = cursor.join(rel);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
            if !cursor.pop() {
                break;
            }
        }
    }
    Err(CliError::runtime(
        "qa-mockup shim not found; install Foreman share assets or set FOREMAN_QA_MOCKUP_SHIM",
    ))
}

pub fn run_qa_mockup(json_mode: bool, args: &QaMockupArgs) -> Result<i32, CliError> {
    let QaMockupAction::Render(ref r) = args.action;
    if r.width == 0 || r.height == 0 {
        return Err(CliError::usage(
            "--width and --height must be positive integers",
        ));
    }
    if let Some(scale) = r.scale
        && (!scale.is_finite() || scale <= 0.0)
    {
        return Err(CliError::usage("--scale must be a positive number"));
    }
    if !r.playwright.is_absolute() {
        return Err(CliError::usage(
            "--playwright must be an absolute module directory",
        ));
    }
    let shim = resolve_mockup_shim()?;
    let mut cmd = Command::new("node");
    cmd.arg(&shim)
        .arg("render")
        .arg(&r.page)
        .arg("--recipe")
        .arg(&r.recipe)
        .arg("--width")
        .arg(r.width.to_string())
        .arg("--height")
        .arg(r.height.to_string())
        .arg("--out")
        .arg(&r.out)
        .arg("--playwright")
        .arg(&r.playwright);
    if let Some(scale) = r.scale {
        cmd.arg("--scale").arg(scale.to_string());
    }
    if let Some(ref sq) = r.state_query {
        cmd.arg("--state-query").arg(sq);
    }
    if let Some(ref se) = r.seed_export {
        cmd.arg("--seed-export").arg(se);
    }
    if let Some(ref sr) = r.seed_record {
        cmd.arg("--seed-record").arg(sr);
    }
    if let Some(ref ss) = r.seed_state {
        cmd.arg("--seed-state").arg(ss);
    }
    if json_mode {
        cmd.arg("--json");
    }
    let status = cmd
        .status()
        .map_err(|e| CliError::runtime(format!("failed to spawn node qa-mockup shim: {e}")))?;
    Ok(status.code().unwrap_or(EXIT_USAGE_OR_ERROR))
}
