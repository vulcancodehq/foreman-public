use std::path::PathBuf;

use clap::Args;
use foreman_host_config::models::{find_model, matches_model_prefix, reviewer_attribution};
use foreman_host_config::roles::Role;
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_protocol::{EXIT_OK, HarnessKind};
use serde::Serialize;
use serde_json::Value;

use super::config_cmd::{ResolvedPairConfig, read_pair_roles, resolve_pair_config};
use super::resolve_cwd;

#[derive(Debug, Args)]
pub struct AttributionArgs {
    /// Emit only implementer attribution metadata.
    #[arg(long, conflicts_with = "reviewer")]
    pub implementer: bool,
    /// Emit only reviewer attribution metadata.
    #[arg(long, conflicts_with = "implementer")]
    pub reviewer: bool,
    /// Working directory containing optional `.pair.json` (default: current directory).
    #[arg(long, value_name = "PATH")]
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct AttributionOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    implementer_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer_line: Option<String>,
    implementer_attribution: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    implementer_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    implementer_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewer_effort: Option<String>,
}

fn format_implementer_line(resolved: &ResolvedPairConfig) -> Option<String> {
    if resolved
        .config
        .get("implementer_attribution")
        .and_then(Value::as_str)
        == Some("off")
    {
        return None;
    }
    let imp = resolved.launcher_implementer.as_ref()?;
    let effort = imp.effort.as_deref().unwrap_or("default");
    if let Some(ref provider) = imp.provider {
        let model_name = imp.resolved_model.as_deref().unwrap_or(&imp.model);
        return Some(format!(
            "Implemented by {model_name} ({provider}), effort {effort}"
        ));
    }
    let entry = find_model(&imp.model)?;
    let resolved_id = match imp.resolved_model.as_deref() {
        Some(rep)
            if entry.harness == HarnessKind::Claude
                && rep != entry.id
                && matches_model_prefix(entry, rep) =>
        {
            rep
        }
        _ => entry.id,
    };
    Some(format!(
        "Implemented by {} ({resolved_id}), effort {effort}",
        entry.display
    ))
}

pub fn run_attribution(json_mode: bool, args: &AttributionArgs) -> Result<i32, CliError> {
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let resolved = resolve_pair_config(None, Some(&cwd))?;

    let imp_line = if args.reviewer {
        None
    } else {
        format_implementer_line(&resolved)
    };
    let reviewer = read_pair_roles()
        .1
        .ok()
        .and_then(|file| file.choice(Role::Reviewer).ok());
    let rev_line = reviewer
        .as_ref()
        .filter(|_| !args.implementer)
        .and_then(|choice| {
            choice
                .effort
                .as_deref()
                .map(|effort| reviewer_attribution(&choice.model, effort))
        });

    let imp_model = resolved
        .launcher_implementer
        .as_ref()
        .map(|i| i.model.clone());
    let imp_effort = resolved
        .launcher_implementer
        .as_ref()
        .and_then(|i| i.effort.clone());
    let attr_mode = resolved
        .config
        .get("implementer_attribution")
        .and_then(Value::as_str)
        .unwrap_or("on")
        .to_owned();

    let output = AttributionOutput {
        implementer_line: imp_line,
        reviewer_line: rev_line,
        implementer_attribution: attr_mode,
        implementer_model: imp_model,
        implementer_effort: imp_effort,
        reviewer_model: reviewer.as_ref().map(|choice| choice.model.clone()),
        reviewer_effort: reviewer.and_then(|choice| choice.effort),
    };

    emit_result(json_mode, &output, || {
        for line in [&output.implementer_line, &output.reviewer_line]
            .into_iter()
            .flatten()
        {
            write_stdout_line(line)?;
        }
        Ok(())
    })?;
    Ok(EXIT_OK)
}
