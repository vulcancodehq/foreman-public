//! `foreman check`: signs scheduled observation checks with the founder's key and publishes or
//! reads them through `foremand`.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use foreman_contract::ForemanConfig;
use foreman_contract::check::{CheckRecord, CheckSigningKey, sign_check_marker};
use foreman_contract::parse_config;
use foreman_contract::schema::validate_check_target_issue;
use foreman_ipc::cli::{CliError, emit_json_or};
use foreman_ipc::{TrustedFilePolicy, current_euid, read_trusted_bytes};
use foreman_protocol::{
    CheckAnomaly, CheckDelivery, CheckDetail, CheckListParams, CheckListResult, CheckPublishParams,
    CheckPublishResult, CheckShowParams, CheckShowResult, CheckSummary, EXIT_FINDINGS, EXIT_OK,
    RepoSlug,
};
use serde_json::{Value, json};

use crate::RpcOptions;
use crate::tracker::{call_tracker, read_body_file};

const KEY_PATH: &str = ".config/foreman/check-signing.key";
const MAX_KEY_BYTES: usize = 4096;

#[derive(Debug, Subcommand)]
pub(crate) enum CheckAction {
    /// Create the founder's private signing key, or keep the existing one, and print its public key.
    Keygen(KeyFlag),
    /// Validate a check draft offline.
    Validate(DraftArgs),
    /// Sign a check draft; posts it to the observations issue only with --publish.
    Schedule(ScheduleArgs),
    /// Sign a cancellation; posts it to the observations issue only with --publish.
    Cancel(CancelArgs),
    /// List the checks on the observations issue via `foremand`.
    List(ListArgs),
    /// Show one check with its signed schedule and recorded result via `foremand`.
    Show(ShowArgs),
}

#[derive(Debug, Args)]
pub(crate) struct KeyFlag {
    /// Private key file (default: ~/.config/foreman/check-signing.key).
    #[arg(long, value_name = "PATH")]
    key: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct ConfigFlag {
    /// Repository configuration that names the observations issue.
    #[arg(long, value_name = "PATH", default_value = ".github/foreman.yml")]
    config: String,
}

#[derive(Debug, Args)]
pub(crate) struct DraftArgs {
    #[arg(value_name = "REPO")]
    repo: RepoSlug,
    /// YAML or JSON draft with `check_id`, `not_before`, `deadline`, `spec` and an optional
    /// `target_issue`, or `-` for stdin.
    #[arg(long, value_name = "PATH_OR_DASH")]
    file: String,
    #[command(flatten)]
    config: ConfigFlag,
}

#[derive(Debug, Args)]
struct WriteFlags {
    #[command(flatten)]
    key: KeyFlag,
    /// Print the signed comment without publishing it (default).
    #[arg(long, conflicts_with = "publish")]
    dry_run: bool,
    /// Post the signed comment to the observations issue through `foremand`.
    #[arg(long)]
    publish: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ScheduleArgs {
    #[command(flatten)]
    draft: DraftArgs,
    #[command(flatten)]
    write: WriteFlags,
}

#[derive(Debug, Args)]
pub(crate) struct CancelArgs {
    #[arg(value_name = "REPO")]
    repo: RepoSlug,
    #[arg(value_name = "CHECK_ID")]
    check_id: String,
    #[command(flatten)]
    config: ConfigFlag,
    #[command(flatten)]
    write: WriteFlags,
}

#[derive(Debug, Args)]
pub(crate) struct ListArgs {
    #[arg(value_name = "REPO")]
    repo: RepoSlug,
}

#[derive(Debug, Args)]
pub(crate) struct ShowArgs {
    #[arg(value_name = "REPO")]
    repo: RepoSlug,
    #[arg(value_name = "CHECK_ID")]
    check_id: String,
}

fn key_path(flag: &KeyFlag) -> Result<PathBuf, CliError> {
    match &flag.key {
        Some(path) => Ok(path.clone()),
        None => std::env::home_dir()
            .map(|home| home.join(KEY_PATH))
            .ok_or_else(|| CliError::runtime("cannot find the home directory; pass --key")),
    }
}

fn read_key(path: &Path) -> Result<Option<CheckSigningKey>, CliError> {
    let policy = TrustedFilePolicy::private_secret(current_euid())
        .optional(true)
        .max_bytes(MAX_KEY_BYTES);
    read_trusted_bytes(path, &policy)
        .map_err(|error| CliError::runtime(format!("check signing key: {error}")))?
        .map(|document| CheckSigningKey::from_pkcs8(&document))
        .transpose()
        .map_err(|error| CliError::runtime(format!("{}: {error}", path.display())))
}

fn write_new_key(path: &Path, document: &[u8]) -> io::Result<()> {
    let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    let parent = parent.unwrap_or(Path::new("."));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let mut staged = tempfile::Builder::new().make_in(parent, |staged| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(staged)
    })?;
    staged.write_all(document)?;
    staged.as_file().sync_all()?;
    staged.persist_noclobber(path)?;
    File::open(parent)?.sync_all()
}

fn run_keygen(json_mode: bool, flag: &KeyFlag) -> Result<i32, CliError> {
    let path = key_path(flag)?;
    let existing = read_key(&path)?;
    let created = existing.is_none();
    let key = match existing {
        Some(key) => key,
        None => {
            let invalid = |error| CliError::runtime(format!("check signing key: {error}"));
            let document = CheckSigningKey::generate_pkcs8().map_err(invalid)?;
            write_new_key(&path, &document).map_err(|error| {
                CliError::runtime(format!("cannot write {}: {error}", path.display()))
            })?;
            CheckSigningKey::from_pkcs8(&document).map_err(invalid)?
        }
    };
    let public_key = key.public_key();
    let report = json!({"path": path, "public_key": public_key, "created": created});
    emit_json_or(json_mode, &report, || {
        let verb = if created { "created" } else { "kept" };
        format!(
            "foreman check keygen: {verb} {}\ncheck_founder_public_key: {public_key}",
            path.display()
        )
    })
}

fn load_config(flag: &ConfigFlag) -> Result<ForemanConfig, CliError> {
    parse_config(&read_body_file(&flag.config, "--config")?)
        .map_err(|error| CliError::usage(format!("{}: {error}", flag.config)))
}

/// Completes `fields` into a `foreman-check:v1` record. The outer error is a usage error, the
/// inner one a finding about the record.
fn build_record(
    repo: &RepoSlug,
    config: &ForemanConfig,
    op: &str,
    fields: Value,
) -> Result<Result<Value, String>, CliError> {
    let anchor = config
        .observations_issue
        .ok_or_else(|| CliError::usage("observations_issue is not set in the configuration"))?;
    let Value::Object(mut record) = fields else {
        return Ok(Err("the draft is not an object".to_owned()));
    };
    for (key, value) in [
        ("version", json!(1)),
        ("op", json!(op)),
        ("repo", json!(repo.canonical())),
        ("issue", json!(anchor)),
    ] {
        match record.get(key) {
            Some(named) if *named != value => {
                return Ok(Err(format!("{key} is {named}, expected {value}")));
            }
            _ => record.insert(key.to_owned(), value),
        };
    }
    let record = Value::Object(record);
    Ok(CheckRecord::parse(&record)
        .map_err(|error| error.to_string())
        .and_then(|_| validate_check_target_issue(&record, config))
        .map(|()| record))
}

fn draft_record(args: &DraftArgs) -> Result<Result<Value, String>, CliError> {
    let config = load_config(&args.config)?;
    let draft = serde_yaml_ng::from_str(&read_body_file(&args.file, "--file")?)
        .map_err(|error| CliError::usage(format!("--file {}: {error}", args.file)))?;
    build_record(&args.repo, &config, "schedule", draft)
}

fn report_invalid(json_mode: bool, reason: &str) -> Result<i32, CliError> {
    emit_json_or(json_mode, &json!({"valid": false, "error": reason}), || {
        format!("foreman check: invalid: {reason}")
    })?;
    Ok(EXIT_FINDINGS)
}

fn run_validate(json_mode: bool, args: &DraftArgs) -> Result<i32, CliError> {
    match draft_record(args)? {
        Err(reason) => report_invalid(json_mode, &reason),
        Ok(record) => emit_json_or(json_mode, &json!({"valid": true, "record": record}), || {
            "foreman check: valid".to_owned()
        }),
    }
}

fn describe(delivery: &CheckDelivery) -> String {
    match delivery {
        CheckDelivery::Delivered { comment_id } => format!("delivered as comment {comment_id}"),
        CheckDelivery::Failed { reason, .. } => format!("failed: {reason}"),
        CheckDelivery::Uncertain { reason } => {
            format!("uncertain, run `foreman check list` before publishing again: {reason}")
        }
        CheckDelivery::Skipped { reason } => format!("skipped: {reason}"),
    }
}

fn sign_and_deliver(
    rpc: RpcOptions<'_>,
    repo: &RepoSlug,
    record: Result<Value, String>,
    flags: &WriteFlags,
) -> Result<i32, CliError> {
    let record = match record {
        Ok(record) => record,
        Err(reason) => return report_invalid(rpc.json, &reason),
    };
    let path = key_path(&flags.key)?;
    let key = read_key(&path)?.ok_or_else(|| {
        CliError::runtime(format!(
            "no signing key at {}; run `foreman check keygen`",
            path.display()
        ))
    })?;
    let marker = sign_check_marker(&key, &record)
        .map_err(|error| CliError::runtime(format!("cannot sign the check: {error}")))?;
    if !flags.publish {
        let report = json!({"dry_run": true, "record": record, "marker": marker});
        return emit_json_or(rpc.json, &report, || {
            format!("foreman check dry-run, pass --publish to post:\n{marker}")
        });
    }
    let params = CheckPublishParams {
        repo: repo.to_string(),
        signed_marker: marker,
        dry_run: false,
    };
    let result: CheckPublishResult = call_tracker(rpc, "check.publish", &params)?;
    emit_json_or(rpc.json, &result, || {
        format!(
            "foreman check {} on {}#{}: {}",
            result.check_id,
            result.repo,
            result.issue,
            describe(&result.delivery)
        )
    })?;
    Ok(match result.delivery {
        CheckDelivery::Delivered { .. } => EXIT_OK,
        _ => EXIT_FINDINGS,
    })
}

fn summary_line(check: &CheckSummary) -> String {
    let verdict = check.verdict.map(|v| format!(" ({v})")).unwrap_or_default();
    let target = check.target_issue.map(|n| format!(", target #{n}"));
    format!(
        "{} {}{verdict}: {} to {}{}",
        check.check_id,
        check.state,
        check.not_before,
        check.deadline,
        target.unwrap_or_default()
    )
}

fn anomaly_line(anomaly: &CheckAnomaly) -> String {
    format!(
        "ignored comment {} ({}): {}",
        anomaly.comment_id,
        anomaly.check_id.as_deref().unwrap_or("untrusted"),
        anomaly.reason
    )
}

fn run_list(rpc: RpcOptions<'_>, args: &ListArgs) -> Result<i32, CliError> {
    let params = CheckListParams {
        repo: args.repo.to_string(),
    };
    let result: CheckListResult = call_tracker(rpc, "check.list", &params)?;
    emit_json_or(rpc.json, &result, || {
        let count = result.checks.len();
        let heading = format!("{}#{}: {count} check(s)", result.repo, result.issue);
        let checks = result.checks.iter().map(summary_line);
        let anomalies = result.anomalies.iter().map(anomaly_line);
        let lines: Vec<_> = [heading]
            .into_iter()
            .chain(checks)
            .chain(anomalies)
            .collect();
        lines.join("\n  ")
    })
}

fn escape_controls(line: &str) -> String {
    let mut escaped = String::with_capacity(line.len());
    for c in line.chars() {
        if c.is_control() {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// Renders a field without the quotes of a JSON string.
fn field(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn fields(object: &Value) -> String {
    let entries = object.as_object().into_iter().flatten();
    let entries: Vec<_> = entries
        .map(|(name, value)| format!("{name} {}", field(value)))
        .collect();
    if entries.is_empty() {
        return "none".to_owned();
    }
    entries.join(", ")
}

fn detail_lines(check: &CheckDetail) -> Vec<String> {
    let spec = &check.schedule["spec"];
    let probe = match (&spec["view"], &spec["target"]) {
        (Value::Null, Value::Null) => String::new(),
        (Value::Null, target) => format!(", {}", fields(target)),
        (view, _) => format!(", view {}", field(view)),
    };
    let mut lines = vec![summary_line(&check.summary)];
    if let Some(summary) = check.schedule["summary"].as_str() {
        lines.push(format!("summary: {summary}"));
    }
    if let Some(refs) = check.schedule.get("refs") {
        lines.push(format!("refs: {}", fields(refs)));
    }
    lines.extend([
        format!("probe: {}{probe}", field(&spec["probe"])),
        format!("ready_when: {}", fields(&spec["ready_when"])),
    ]);
    for name in ["on_pass", "on_fail", "judge_mode", "failure_key"] {
        if let Some(value) = spec[name].as_str() {
            lines.push(format!("{name}: {value}"));
        }
    }
    let assertions = spec["assertions"].as_array().into_iter().flatten();
    lines.extend(assertions.map(|assertion| {
        let (metric, op) = (field(&assertion["metric"]), field(&assertion["op"]));
        format!("assertion: {metric} {op} {}", assertion["value"])
    }));
    if let Some(result) = &check.result {
        lines.push(format!("evaluated_at: {}", field(&result["evaluated_at"])));
        if let Some(sample) = result.get("sample") {
            lines.push(format!("sample: {}", fields(sample)));
        }
        lines.push(format!("observed: {}", fields(&result["observed"])));
    }
    lines
}

fn run_show(rpc: RpcOptions<'_>, args: ShowArgs) -> Result<i32, CliError> {
    let params = CheckShowParams {
        repo: args.repo.to_string(),
        check_id: args.check_id,
    };
    let result: CheckShowResult = call_tracker(rpc, "check.show", &params)?;
    emit_json_or(rpc.json, &result, || {
        let anomalies = result.anomalies.iter().map(anomaly_line);
        let lines = detail_lines(&result.check).into_iter().chain(anomalies);
        let lines: Vec<_> = lines.map(|line| escape_controls(&line)).collect();
        lines.join("\n  ")
    })
}

pub(crate) fn run(rpc: RpcOptions<'_>, action: CheckAction) -> Result<i32, CliError> {
    match action {
        CheckAction::Keygen(flag) => run_keygen(rpc.json, &flag),
        CheckAction::Validate(args) => run_validate(rpc.json, &args),
        CheckAction::Schedule(args) => {
            let record = draft_record(&args.draft)?;
            sign_and_deliver(rpc, &args.draft.repo, record, &args.write)
        }
        CheckAction::Cancel(args) => {
            let config = load_config(&args.config)?;
            let fields = json!({"check_id": args.check_id});
            let record = build_record(&args.repo, &config, "cancel", fields)?;
            sign_and_deliver(rpc, &args.repo, record, &args.write)
        }
        CheckAction::List(args) => run_list(rpc, &args),
        CheckAction::Show(args) => run_show(rpc, args),
    }
}
