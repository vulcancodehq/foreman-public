use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::fs;
#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::time::Duration;

use foreman_contract::body::{ForemanBlockRead, read_foreman_block};
use foreman_contract::config::parse_config;
use foreman_contract::performance::workload_digest;
use foreman_contract::sha256::sha256_hex;
use foreman_git::RepoSlug;
#[cfg(target_os = "macos")]
use foreman_runtime::subprocess::{
    IsolatedSubprocessOptions, OutputDrainPolicy, SubprocessOutcome, run_isolated_subprocess,
};
#[cfg(target_os = "macos")]
use foreman_runtime::{SANDBOX_EXEC_BIN_PATH, SandboxPolicy, render_seatbelt_profile};
use secrecy::SecretString;
use serde::Serialize;
#[cfg(target_os = "macos")]
use tokio::process::Command;
use tokio::sync::watch;

use crate::store::{PerformanceObligationRecord, PerformanceRecord};
use crate::workspace::ReviewerWorkspaceManager;

pub(crate) const PROMPT_BLOCK_NAME: &str = "performance-workload-data";
pub(crate) const MAX_PROMPT_BLOCK_BYTES: usize = 32 * 1024;
#[cfg(target_os = "macos")]
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(target_os = "macos")]
const MAX_CAPTURE_OUTPUT_BYTES: usize = 1024 * 1024;
#[cfg(target_os = "macos")]
const MAX_CAPTURE_STDERR_BYTES: usize = 64 * 1024;
#[cfg(target_os = "macos")]
const CAPTURE_PATH: &str = "/usr/bin:/bin";

pub(crate) const fn prompt_block_overhead() -> usize {
    "\n\n[begin ".len()
        + PROMPT_BLOCK_NAME.len()
        + 1
        + 32
        + "]\n".len()
        + "\n[end ".len()
        + PROMPT_BLOCK_NAME.len()
        + 1
        + 32
        + "]".len()
}

pub(crate) const MAX_PROMPT_TEXT_BYTES: usize =
    MAX_PROMPT_BLOCK_BYTES.saturating_sub(prompt_block_overhead());

pub(crate) struct PerformanceCapture {
    pub record: PerformanceRecord,
    pub prompt: String,
}

impl PerformanceCapture {
    pub(crate) const fn record(&self) -> &PerformanceRecord {
        &self.record
    }

    pub(crate) fn prompt(&self) -> &str {
        &self.prompt
    }
}

pub(crate) struct CaptureJob {
    workload: String,
    argv: Vec<String>,
    obligations: Vec<usize>,
}

pub(crate) struct CaptureEnvironment<'a> {
    pub workspaces: &'a ReviewerWorkspaceManager,
    pub reviewer_home: &'a Path,
    pub slug: &'a RepoSlug,
    pub pr: u64,
    pub job_id: &'a str,
    pub head_sha: &'a str,
    pub base_sha: &'a str,
    pub token: Option<&'a SecretString>,
}

pub(crate) enum CaptureInterrupted {
    Cancelled(Option<String>),
}

pub(crate) fn extract(issue_bodies: &[(u64, String)]) -> PerformanceRecord {
    let mut obligations = Vec::new();
    for (issue, body) in issue_bodies {
        match read_foreman_block(body) {
            ForemanBlockRead::Valid { block, .. } => {
                if let Some(performance) = block.lane.and_then(|lane| lane.performance) {
                    obligations.extend(performance.into_iter().map(|obligation| {
                        PerformanceObligationRecord {
                            issue: *issue,
                            id: Some(obligation.id),
                            workload: Some(obligation.workload),
                            input_class: Some(obligation.input_class),
                            workload_digest: None,
                            reason: None,
                        }
                    }));
                }
            }
            ForemanBlockRead::Invalid { .. } => obligations.push(PerformanceObligationRecord {
                issue: *issue,
                id: None,
                workload: None,
                input_class: None,
                workload_digest: None,
                reason: Some("block-unreadable".to_owned()),
            }),
            ForemanBlockRead::Absent { .. } => {}
        }
    }
    PerformanceRecord {
        declaration_identity: None,
        obligations,
    }
}

pub(crate) fn mark_open(record: &mut PerformanceRecord, reason: &str) {
    for obligation in &mut record.obligations {
        if obligation.reason.is_none() {
            obligation.reason = Some(reason.to_owned());
        }
    }
}

pub(crate) fn has_open(record: &PerformanceRecord) -> bool {
    record
        .obligations
        .iter()
        .any(|obligation| obligation.reason.is_none())
}

pub(crate) fn declaration_identity(yaml: &str) -> String {
    sha256_hex(yaml.replace("\r\n", "\n").as_bytes())
}

pub(crate) fn plan_captures(
    record: &mut PerformanceRecord,
    declaration: Option<&str>,
) -> Vec<CaptureJob> {
    let Some(yaml) = declaration else {
        mark_open(record, "declaration-unreadable");
        return Vec::new();
    };
    let config = match parse_config(yaml) {
        Ok(config) => config,
        Err(_) => {
            mark_open(record, "declaration-unreadable");
            return Vec::new();
        }
    };
    record.declaration_identity = Some(declaration_identity(yaml));
    let workloads = config
        .performance
        .as_ref()
        .map(|performance| performance.workloads.as_slice())
        .unwrap_or_default();
    let mut jobs: Vec<CaptureJob> = Vec::new();
    for (index, obligation) in record.obligations.iter_mut().enumerate() {
        if obligation.reason.is_some() {
            continue;
        }
        let workload_id = obligation.workload.as_deref().unwrap_or_default();
        let input_class = obligation.input_class.as_deref().unwrap_or_default();
        let mut matching = workloads
            .iter()
            .filter(|workload| workload.id == workload_id);
        let workload = matching
            .next()
            .filter(|_| matching.next().is_none())
            .filter(|workload| {
                workload
                    .input_classes
                    .iter()
                    .any(|declared| declared == input_class)
            });
        let Some(workload) = workload else {
            obligation.reason = Some("workload-undeclared".to_owned());
            continue;
        };
        let Some(argv) = workload.capture.as_ref().filter(|argv| !argv.is_empty()) else {
            obligation.reason = Some("capture-undeclared".to_owned());
            continue;
        };
        if let Some(job) = jobs.iter_mut().find(|job| job.workload == workload_id) {
            job.obligations.push(index);
        } else {
            jobs.push(CaptureJob {
                workload: workload_id.to_owned(),
                argv: argv.clone(),
                obligations: vec![index],
            });
        }
    }
    jobs
}

pub(crate) async fn run_captures(
    record: &mut PerformanceRecord,
    jobs: Vec<CaptureJob>,
    env: &CaptureEnvironment<'_>,
    cancel: &mut watch::Receiver<Option<String>>,
) -> Result<BTreeMap<String, String>, CaptureInterrupted> {
    let mut captures = BTreeMap::new();
    let declaration = record.declaration_identity.clone().unwrap_or_default();
    for (index, job) in jobs.into_iter().enumerate() {
        let capture = match capture_workload(&job, index, env, cancel).await {
            Ok(capture) => capture,
            Err(interrupted) => return Err(interrupted),
        };
        match capture {
            Ok(stdout) => {
                for &index in &job.obligations {
                    let obligation = &record.obligations[index];
                    let workload = obligation.workload.as_deref().unwrap_or_default();
                    let input_class = obligation.input_class.as_deref().unwrap_or_default();
                    let digest = workload_digest(workload, input_class, &declaration, &stdout);
                    record.obligations[index].workload_digest = Some(digest);
                }
                captures.insert(job.workload, stdout);
            }
            Err(()) => {
                for &index in &job.obligations {
                    record.obligations[index].reason = Some("capture-failed".to_owned());
                }
            }
        }
    }
    Ok(captures)
}

fn capture_workspace_job_id(review_job_id: &str, index: usize) -> String {
    format!("{review_job_id}-capture-{index}")
}

async fn capture_workload(
    job: &CaptureJob,
    index: usize,
    env: &CaptureEnvironment<'_>,
    cancel: &mut watch::Receiver<Option<String>>,
) -> Result<Result<String, ()>, CaptureInterrupted> {
    if let Some(reason) = cancel.borrow().clone() {
        return Err(CaptureInterrupted::Cancelled(Some(reason)));
    }
    let job_id = capture_workspace_job_id(env.job_id, index);
    let workspace = tokio::select! {
        biased;
        _ = cancel.changed() => {
            return Err(CaptureInterrupted::Cancelled(cancel.borrow().clone()));
        }
        result = env.workspaces.prepare_job_workspace(
            (env.slug, env.pr),
            (env.head_sha, env.base_sha),
            env.token,
            &job_id,
        ) => match result {
            Ok(workspace) => workspace,
            Err(_) => return Ok(Err(())),
        }
    };
    run_capture(&job.argv, &workspace.path, env.reviewer_home, cancel).await
}

async fn run_capture(
    argv: &[String],
    clone_path: &Path,
    reviewer_home: &Path,
    cancel: &mut watch::Receiver<Option<String>>,
) -> Result<Result<String, ()>, CaptureInterrupted> {
    if let Some(reason) = cancel.borrow().clone() {
        return Err(CaptureInterrupted::Cancelled(Some(reason)));
    }
    if argv.first().map(String::as_str) != Some("node") {
        return Ok(Err(()));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (clone_path, reviewer_home, cancel);
        Ok(Err(()))
    }
    #[cfg(target_os = "macos")]
    {
        run_macos_capture(argv, clone_path, reviewer_home, cancel).await
    }
}

#[cfg(target_os = "macos")]
async fn run_macos_capture(
    argv: &[String],
    clone_path: &Path,
    reviewer_home: &Path,
    cancel: &mut watch::Receiver<Option<String>>,
) -> Result<Result<String, ()>, CaptureInterrupted> {
    let Some(node) = resolve_node() else {
        return Ok(Err(()));
    };
    let Ok(scratch) = tempfile::Builder::new()
        .prefix("foreman-capture-")
        .tempdir()
    else {
        return Ok(Err(()));
    };
    let home = scratch.path().join("home");
    if fs::create_dir(&home).is_err() {
        return Ok(Err(()));
    }
    let policy = SandboxPolicy::new(clone_path, scratch.path())
        .with_deny_read_path(reviewer_home)
        .with_deny_network(true);
    let Ok(profile) = render_seatbelt_profile(&policy) else {
        return Ok(Err(()));
    };
    let mut command = Command::new(SANDBOX_EXEC_BIN_PATH);
    command
        .arg("-p")
        .arg(profile)
        .arg("--")
        .arg(node)
        .args(&argv[1..])
        .current_dir(clone_path)
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", scratch.path())
        .env("PATH", CAPTURE_PATH)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("NO_COLOR", "1");
    let options = IsolatedSubprocessOptions {
        stdin_bytes: None,
        max_stdout_bytes: MAX_CAPTURE_OUTPUT_BYTES,
        max_stderr_bytes: MAX_CAPTURE_STDERR_BYTES,
        timeout: CAPTURE_TIMEOUT,
        cancel_grace: Duration::ZERO,
        drain_policy: OutputDrainPolicy::UntilDeadline,
    };
    match run_isolated_subprocess(command, options, Some(cancel)).await {
        Ok(SubprocessOutcome::Exited {
            status,
            stdout,
            stdout_truncated,
            stderr_truncated,
            ..
        }) if status.success() => Ok(accepted_capture_stdout(
            stdout,
            stdout_truncated,
            stderr_truncated,
        )),
        Ok(SubprocessOutcome::Cancelled(reason)) => {
            Err(CaptureInterrupted::Cancelled(Some(reason)))
        }
        _ => Ok(Err(())),
    }
}

#[cfg(any(target_os = "macos", test))]
fn accepted_capture_stdout(
    stdout: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
) -> Result<String, ()> {
    if stdout_truncated || stderr_truncated || stdout.is_empty() {
        return Err(());
    }
    String::from_utf8(stdout).map_err(|_| ())
}

#[cfg(target_os = "macos")]
fn resolve_node() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("node"))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

#[derive(Serialize)]
struct PromptData {
    declaration_identity: Option<String>,
    obligations: Vec<PromptObligation>,
    #[serde(skip_serializing_if = "not_true")]
    truncated: bool,
}

#[derive(Serialize)]
struct PromptObligation {
    issue: u64,
    id: Option<String>,
    workload: Option<String>,
    input_class: Option<String>,
    workload_digest: Option<String>,
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture: Option<String>,
}

const TRUNCATED_FLAG_BYTES: usize = ",\"truncated\":true".len();
const CAPTURE_FIELD_OVERHEAD: usize = ",\"capture\":\"\"".len();
pub(crate) const CHECK_MARKER_PREFIX: &str = "Performance workload digest";
pub(crate) const MARKER_OVERFLOW_PREFIX: &str = "Performance workload digest markers omitted: ";

fn not_true(value: &bool) -> bool {
    !*value
}

pub(crate) fn render_prompt(
    record: &PerformanceRecord,
    captures: &BTreeMap<String, String>,
) -> String {
    let mut data = PromptData {
        declaration_identity: record.declaration_identity.clone(),
        obligations: record
            .obligations
            .iter()
            .map(|obligation| PromptObligation {
                issue: obligation.issue,
                id: obligation.id.clone(),
                workload: obligation.workload.clone(),
                input_class: obligation.input_class.clone(),
                workload_digest: obligation.workload_digest.clone(),
                reason: obligation.reason.clone(),
                capture: None,
            })
            .collect(),
        truncated: false,
    };
    let base_len = render_prompt_data(&data).len();
    if base_len > MAX_PROMPT_TEXT_BYTES {
        return truncated_empty_prompt();
    }
    let eligible: Vec<(usize, &str)> = data
        .obligations
        .iter()
        .enumerate()
        .filter_map(|(index, obligation)| {
            obligation.workload_digest.as_ref()?;
            let workload = obligation.workload.as_deref()?;
            captures
                .get(workload)
                .map(|capture| (index, capture.as_str()))
        })
        .collect();
    if eligible.is_empty() {
        return render_prompt_data(&data);
    }
    let full_cost = eligible.iter().fold(0usize, |total, (_, capture)| {
        total.saturating_add(CAPTURE_FIELD_OVERHEAD.saturating_add(escaped_content_len(capture)))
    });
    if base_len.saturating_add(full_cost) <= MAX_PROMPT_TEXT_BYTES {
        for (index, capture) in &eligible {
            data.obligations[*index].capture = Some((*capture).to_owned());
        }
        return render_prompt_data(&data);
    }
    let Some(available) = MAX_PROMPT_TEXT_BYTES.checked_sub(base_len + TRUNCATED_FLAG_BYTES) else {
        return truncated_empty_prompt();
    };
    let Some(mut remaining) =
        available.checked_sub(eligible.len().saturating_mul(CAPTURE_FIELD_OVERHEAD))
    else {
        return truncated_empty_prompt();
    };
    let mut remaining_obligations = eligible.len();
    for (index, capture) in &eligible {
        let quota = remaining / remaining_obligations;
        let (prefix, used) = capture_prefix_within_budget(capture, quota);
        data.obligations[*index].capture = Some(prefix.to_owned());
        remaining -= used;
        remaining_obligations -= 1;
    }
    data.truncated = true;
    let rendered = render_prompt_data(&data);
    if rendered.len() <= MAX_PROMPT_TEXT_BYTES {
        rendered
    } else {
        truncated_empty_prompt()
    }
}

fn truncated_empty_prompt() -> String {
    r#"{"truncated":true,"obligations":[]}"#.to_owned()
}

fn escaped_content_len(text: &str) -> usize {
    text.chars()
        .map(escaped_char_len)
        .fold(0usize, usize::saturating_add)
}

fn escaped_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' => 2,
        '\u{0008}' | '\t' | '\n' | '\u{000c}' | '\r' => 2,
        '<' | '>' => 6,
        ch if (ch as u32) < 0x20 => 6,
        ch => ch.len_utf8(),
    }
}

fn capture_prefix_within_budget(capture: &str, budget: usize) -> (&str, usize) {
    let mut used = 0usize;
    for (index, ch) in capture.char_indices() {
        let cost = escaped_char_len(ch);
        if used.saturating_add(cost) > budget {
            return (&capture[..index], used);
        }
        used += cost;
    }
    (capture, used)
}

fn render_prompt_data(data: &PromptData) -> String {
    serde_json::to_string(data)
        .unwrap_or_else(|_| "{}".to_owned())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}

pub(crate) fn escape_check_note(note: &str) -> String {
    let normalized = note.replace("\r\n", "\n").replace('\r', "\n");
    let mut escaped = String::with_capacity(normalized.len() + 1);
    for (index, line) in normalized.split('\n').enumerate() {
        if index > 0 {
            escaped.push('\n');
        }
        if line.starts_with(CHECK_MARKER_PREFIX) {
            escaped.push('\\');
        }
        escaped.push_str(line);
    }
    escaped
}

pub(crate) fn format_check_markers(record: &PerformanceRecord) -> String {
    record
        .obligations
        .iter()
        .map(|obligation| {
            let issue = obligation.issue;
            let id = obligation.id.as_deref().unwrap_or("unknown");
            match obligation.workload_digest.as_deref() {
                Some(digest) => format!("{CHECK_MARKER_PREFIX}: #{issue} {id} {digest}"),
                None => {
                    let reason = obligation.reason.as_deref().unwrap_or("unknown");
                    format!("{CHECK_MARKER_PREFIX} unavailable: #{issue} {id} {reason}")
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue_body(obligations: &str) -> String {
        format!(
            "## Goal\nKeep search fast.\n\n## Foreman\n```yaml\nlane:\n  base: abc1234\n  refreshed_at: 2025-01-01T00:00:00Z\n  touches: []\n  reads: []\n  resources: []\n  run_surface: none\n  performance:\n{obligations}```\n"
        )
    }

    fn obligation(id: &str, workload: &str, input_class: &str) -> String {
        format!(
            "    - id: {id}\n      workload: {workload}\n      input_class: {input_class}\n      purpose: regression\n      baseline:\n        value: 200\n        bound: exact\n        environment: isolated\n        at: \"2025-01-01\"\n        source: bench\n      environment: isolated\n      pre_arm: measured\n"
        )
    }

    fn declaration(workloads: &str) -> String {
        format!(
            "contract: 2\nareas: [core]\nmerge:\n  method: squash\n  required_checks: [Pair review]\nperformance:\n  workloads:\n{workloads}"
        )
    }

    const SEARCH: &str = "    - id: search\n      boundary: statement\n      capture: [node, capture.cjs]\n      measure: [node, measure.cjs]\n      input_classes: [large, small]\n      budgets:\n        large:\n          metric: latency\n          unit: ms\n          statistic: p95\n          ceiling: 150\n          samples: 1\n          warmup: 0\n          load: quiet\n        small:\n          metric: latency\n          unit: ms\n          statistic: p95\n          ceiling: 50\n          samples: 1\n          warmup: 0\n          load: quiet\n";

    #[test]
    fn extracts_obligations_and_marks_invalid_blocks_without_partial_records() {
        let body = issue_body(&format!(
            "{}{}",
            obligation("search-p95", "search", "large"),
            obligation("search-small", "search", "small")
        ));
        let invalid = "## Goal\nx\n\n## Foreman\n```yaml\nlane:\n  performance: [bad\n```\n";
        let record = extract(&[
            (42, body),
            (43, invalid.to_owned()),
            (44, "## Goal\nNo foreman block.\n".to_owned()),
        ]);
        assert_eq!(record.declaration_identity, None);
        assert_eq!(record.obligations.len(), 3);
        assert_eq!(
            record.obligations[0],
            PerformanceObligationRecord {
                issue: 42,
                id: Some("search-p95".into()),
                workload: Some("search".into()),
                input_class: Some("large".into()),
                workload_digest: None,
                reason: None,
            }
        );
        assert_eq!(record.obligations[1].id.as_deref(), Some("search-small"));
        assert_eq!(record.obligations[2].issue, 43);
        assert_eq!(record.obligations[2].id, None);
        assert_eq!(
            record.obligations[2].reason.as_deref(),
            Some("block-unreadable")
        );
    }

    #[test]
    fn plans_one_capture_per_workload_and_reports_undeclared_inputs() {
        let body = issue_body(&format!(
            "{}{}{}{}",
            obligation("search-p95", "search", "large"),
            obligation("search-small", "search", "small"),
            obligation("search-huge", "search", "huge"),
            obligation("other-p95", "other", "large")
        ));
        let mut record = extract(&[(42, body)]);
        let yaml = declaration(SEARCH);
        let jobs = plan_captures(&mut record, Some(&yaml));
        assert_eq!(
            record.declaration_identity,
            Some(declaration_identity(&yaml))
        );
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].workload, "search");
        assert_eq!(jobs[0].argv, ["node", "capture.cjs"]);
        assert_eq!(jobs[0].obligations, [0, 1]);
        assert_eq!(
            record.obligations[2].reason.as_deref(),
            Some("workload-undeclared")
        );
        assert_eq!(
            record.obligations[3].reason.as_deref(),
            Some("workload-undeclared")
        );
    }

    #[test]
    fn invalid_or_missing_declarations_fail_open_obligations_closed() {
        for (declaration, reason) in [
            (None, "declaration-unreadable"),
            (Some("not: [yaml"), "declaration-unreadable"),
        ] {
            let mut record =
                extract(&[(42, issue_body(&obligation("search-p95", "search", "large")))]);
            assert!(plan_captures(&mut record, declaration).is_empty());
            assert_eq!(record.obligations[0].reason.as_deref(), Some(reason));
        }
        let mut record = extract(&[(42, issue_body(&obligation("search-p95", "search", "large")))]);
        let yaml = declaration(&SEARCH.replace("      capture: [node, capture.cjs]\n", ""));
        assert!(plan_captures(&mut record, Some(&yaml)).is_empty());
        assert_eq!(
            record.obligations[0].reason.as_deref(),
            Some("capture-undeclared")
        );
    }

    #[test]
    fn renders_escaped_prompt_data_and_truncates_only_the_prompt() {
        let digest = "a".repeat(64);
        let record = PerformanceRecord {
            declaration_identity: Some("decl".into()),
            obligations: vec![PerformanceObligationRecord {
                issue: 42,
                id: Some("search-p95".into()),
                workload: Some("search".into()),
                input_class: Some("large".into()),
                workload_digest: Some(digest.clone()),
                reason: None,
            }],
        };
        let capture = "<script>alert(1)</script>";
        let rendered = render_prompt(
            &record,
            &BTreeMap::from([("search".into(), capture.into())]),
        );
        assert!(rendered.len() + prompt_block_overhead() <= MAX_PROMPT_BLOCK_BYTES);
        assert!(rendered.contains("\\u003cscript\\u003e"));
        assert!(!rendered.contains("<script>"));
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["obligations"][0]["capture"], capture);
        assert!(parsed.get("truncated").is_none());

        let huge = "λ".repeat(MAX_PROMPT_TEXT_BYTES);
        let rendered = render_prompt(&record, &BTreeMap::from([("search".into(), huge)]));
        assert!(rendered.len() + prompt_block_overhead() <= MAX_PROMPT_BLOCK_BYTES);
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["truncated"], true);
        assert_eq!(parsed["obligations"][0]["workload_digest"], digest);
        assert!(
            parsed["obligations"][0]["capture"].as_str().unwrap().len() < MAX_PROMPT_TEXT_BYTES
        );
    }

    #[test]
    fn bounds_shared_capture_data_within_the_prompt_budget() {
        let capture = "x".repeat(1024 * 1024);
        let obligations: Vec<_> = (0..100)
            .map(|index| PerformanceObligationRecord {
                issue: 42,
                id: Some(format!("ob-{index}")),
                workload: Some("search".into()),
                input_class: Some("large".into()),
                workload_digest: Some("d".repeat(64)),
                reason: None,
            })
            .collect();
        let record = PerformanceRecord {
            declaration_identity: Some("decl".into()),
            obligations,
        };
        let rendered = render_prompt(
            &record,
            &BTreeMap::from([("search".into(), capture.clone())]),
        );
        assert!(rendered.len() <= MAX_PROMPT_TEXT_BYTES);
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed["truncated"], true);
        let prefixes: Vec<&str> = parsed["obligations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|obligation| obligation["capture"].as_str().unwrap())
            .collect();
        assert_eq!(prefixes.len(), 100);
        let mut total = 0;
        for prefix in prefixes {
            assert!(!prefix.is_empty());
            assert!(capture.starts_with(prefix));
            total += prefix.len();
        }
        assert!(total < capture.len());
    }

    #[test]
    fn excludes_capture_data_from_uncaptured_obligations() {
        let record = PerformanceRecord {
            declaration_identity: Some("decl".into()),
            obligations: vec![
                PerformanceObligationRecord {
                    issue: 42,
                    id: Some("search-p95".into()),
                    workload: Some("search".into()),
                    input_class: Some("large".into()),
                    workload_digest: Some("digest".into()),
                    reason: None,
                },
                PerformanceObligationRecord {
                    issue: 42,
                    id: Some("search-huge".into()),
                    workload: Some("search".into()),
                    input_class: Some("huge".into()),
                    workload_digest: None,
                    reason: Some("workload-undeclared".into()),
                },
            ],
        };
        let captures = BTreeMap::from([("search".into(), "SELECT 1\n".into())]);
        let parsed: serde_json::Value =
            serde_json::from_str(&render_prompt(&record, &captures)).unwrap();
        assert_eq!(parsed["obligations"][0]["capture"], "SELECT 1\n");
        assert!(parsed["obligations"][1].get("capture").is_none());
    }

    #[test]
    fn escaped_lengths_match_rendered_json_strings() {
        for text in [
            "plain",
            "<script>",
            "quote\"slash\\",
            "line\nbreak\r\t",
            "λ<λ>",
            "\u{0001}",
            "\u{000b}",
            "a>b<c",
        ] {
            let expected = serde_json::to_string(text)
                .unwrap()
                .replace('<', "\\u003c")
                .replace('>', "\\u003e");
            assert_eq!(expected.len(), 2 + escaped_content_len(text), "{text:?}");
        }
    }

    #[test]
    fn formats_digest_and_unavailability_markers() {
        let digest = "b".repeat(64);
        let record = PerformanceRecord {
            declaration_identity: Some("decl".into()),
            obligations: vec![
                PerformanceObligationRecord {
                    issue: 42,
                    id: Some("search-p95".into()),
                    workload: Some("search".into()),
                    input_class: Some("large".into()),
                    workload_digest: Some(digest.clone()),
                    reason: None,
                },
                PerformanceObligationRecord {
                    issue: 42,
                    id: Some("search-small".into()),
                    workload: Some("search".into()),
                    input_class: Some("small".into()),
                    workload_digest: None,
                    reason: Some("capture-failed".into()),
                },
                PerformanceObligationRecord {
                    issue: 43,
                    id: None,
                    workload: None,
                    input_class: None,
                    workload_digest: None,
                    reason: Some("block-unreadable".into()),
                },
            ],
        };
        assert_eq!(
            format_check_markers(&record),
            format!(
                "Performance workload digest: #42 search-p95 {digest}\nPerformance workload digest unavailable: #42 search-small capture-failed\nPerformance workload digest unavailable: #43 unknown block-unreadable"
            )
        );
    }

    #[tokio::test]
    async fn capture_cancellation_and_non_node_commands_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let (_tx, mut cancel) = watch::channel(None);
        let invalid = run_capture(
            &["sh".into(), "-c".into(), "exit 0".into()],
            tmp.path(),
            tmp.path(),
            &mut cancel,
        )
        .await;
        assert!(matches!(invalid, Ok(Err(()))));

        let (tx, mut cancel) = watch::channel(Some("cancelled".into()));
        let outcome = run_capture(
            &["node".into(), "capture.cjs".into()],
            tmp.path(),
            tmp.path(),
            &mut cancel,
        )
        .await;
        assert!(
            matches!(outcome, Err(CaptureInterrupted::Cancelled(Some(reason))) if reason == "cancelled")
        );
        tx.send(None).unwrap();
    }

    #[test]
    fn accepts_only_nonempty_complete_utf8_capture_stdout() {
        for (name, stdout, stdout_truncated, stderr_truncated, accepted) in [
            ("empty", Vec::new(), false, false, false),
            ("non-utf8", vec![0xff], false, false, false),
            ("stdout truncated", b"output".to_vec(), true, false, false),
            ("stderr truncated", b"output".to_vec(), false, true, false),
            ("output", b"SELECT 1\n".to_vec(), false, false, true),
        ] {
            assert_eq!(
                accepted_capture_stdout(stdout, stdout_truncated, stderr_truncated).is_ok(),
                accepted,
                "{name}"
            );
        }
        assert_eq!(
            accepted_capture_stdout(b"ok".to_vec(), false, false).unwrap(),
            "ok"
        );
    }

    #[test]
    fn long_workload_ids_get_bounded_distinct_capture_workspace_names() {
        let long = "w".repeat(220);
        let workload = format!(
            "    - id: {long}\n      boundary: statement\n      capture: [node, capture.cjs]\n      measure: [node, measure.cjs]\n      input_classes: [large]\n      budgets:\n        large:\n          metric: latency\n          unit: ms\n          statistic: p95\n          ceiling: 150\n          samples: 1\n          warmup: 0\n          load: quiet\n"
        );
        let body = issue_body(&obligation("long-p95", &long, "large"));
        let mut record = extract(&[(42, body)]);
        let jobs = plan_captures(&mut record, Some(&declaration(&workload)));
        assert_eq!(jobs.len(), 1);
        let review_job_id = "0".repeat(36);
        let first = capture_workspace_job_id(&review_job_id, 0);
        let second = capture_workspace_job_id(&review_job_id, 1);
        assert!(first.len() <= 64, "{}", first.len());
        assert_ne!(first, second);
        assert!(!first.contains(&long));
    }

    #[test]
    fn declaration_identity_normalizes_crlf() {
        assert_eq!(
            declaration_identity("a\r\nb\r\n"),
            declaration_identity("a\nb\n")
        );
        assert_ne!(declaration_identity("a\nb\n"), declaration_identity("a\nb"));
    }
}
