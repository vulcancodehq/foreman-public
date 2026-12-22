mod details;
mod mockup;
mod schema;

use std::env;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use foreman_ipc::cli::{CliError, emit_result, write_stdout_line};
use foreman_ipc::{
    open_subdir_nofollow, read_regular_file_at_nofollow, read_regular_file_bounded_nofollow,
};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, canonical_json_digest, sha256_hex};
use serde::Serialize;
use serde_json::{Map, Value};

pub(crate) use mockup::{QaMockupArgs, run_qa_mockup};

const MAX_SCENARIO_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_REFERENCE_FILE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Args)]
pub struct QaScenarioArgs {
    #[command(subcommand)]
    pub action: QaScenarioAction,
}

#[derive(Debug, Subcommand)]
pub enum QaScenarioAction {
    /// Validate a version 1 visual QA scenario declaration locally.
    Validate {
        /// Path to the scenario declaration JSON file.
        #[arg(value_name = "SCENARIO_JSON")]
        file: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScenarioFinding {
    pub code: String,
    pub path: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
struct ScenarioValidationOutput {
    version: u32,
    ok: bool,
    findings: Vec<ScenarioFinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_id: Option<String>,
}

fn json_pointer(base: &str, key: &str) -> String {
    let escaped = key.replace('~', "~0").replace('/', "~1");
    format!("{base}/{escaped}")
}

fn push_finding(
    out: &mut Vec<ScenarioFinding>,
    code: &str,
    path: &str,
    message: impl Into<String>,
) {
    out.push(ScenarioFinding {
        code: code.to_owned(),
        path: path.to_owned(),
        message: message.into(),
    });
}

fn compute_review_id(declaration: &Value) -> Option<String> {
    let mut identity = declaration.as_object()?.clone();
    identity.remove("version");
    identity.remove("evaluator");
    if let Some(reference) = identity.get_mut("reference").and_then(Value::as_object_mut) {
        reference.remove("path");
    }
    Some(canonical_json_digest(&Value::Object(identity)))
}

fn collect_evaluator_findings(
    value: &Value,
    key_digest: Option<&str>,
    path: &str,
    out: &mut Vec<ScenarioFinding>,
) {
    if let Some(kd) = key_digest {
        let digest = match value.as_str() {
            Some(s) => sha256_hex(s.as_bytes()),
            None => canonical_json_digest(value),
        };
        if digest == kd {
            push_finding(
                out,
                "evaluator_content",
                path,
                "Remove evaluator answer-key content from QA-visible inputs.",
            );
        }
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if path.is_empty() && key == "evaluator" {
                    continue;
                }
                let at = json_pointer(path, key);
                if matches!(
                    key.as_str(),
                    "evaluator" | "key_digest" | "key_ref" | "answer_key"
                ) {
                    push_finding(
                        out,
                        "evaluator_field",
                        &at,
                        "Keep evaluator metadata only in the top-level evaluator object; never inline answer keys.",
                    );
                }
                collect_evaluator_findings(child, key_digest, &at, out);
            }
        }
        Value::Array(items) => {
            for (idx, child) in items.iter().enumerate() {
                collect_evaluator_findings(child, key_digest, &format!("{path}/{idx}"), out);
            }
        }
        _ => {}
    }
}

fn read_reference_file(declaration_dir: &Path, path: &str) -> Option<Vec<u8>> {
    if path.starts_with('/') {
        return None;
    }
    let mut parts = path.split('/');
    let leaf = parts.next_back()?;
    let parents: Vec<_> = parts.filter(|p| !matches!(*p, "" | ".")).collect();
    let parent = open_subdir_nofollow(declaration_dir, &parents).ok()?;
    read_regular_file_at_nofollow(
        &parent,
        leaf,
        &declaration_dir.join(path),
        MAX_REFERENCE_FILE_BYTES,
    )
    .ok()
}

fn check_reference_file(
    scenario_path: &Path,
    reference: &Map<String, Value>,
    out: &mut Vec<ScenarioFinding>,
) {
    let Some(path) = reference.get("path").and_then(Value::as_str) else {
        return;
    };
    let Some(bytes) = scenario_path
        .parent()
        .and_then(|dir| read_reference_file(dir, path))
    else {
        push_finding(
            out,
            "reference_path",
            "/reference/path",
            "Supply a readable regular reference file inside the declaration directory; absolute paths and symlink escapes are refused.",
        );
        return;
    };
    if let Some(expected_sha) = reference.get("sha256").and_then(Value::as_str)
        && sha256_hex(&bytes) != expected_sha
    {
        push_finding(
            out,
            "reference_digest_mismatch",
            "/reference/sha256",
            "Reference bytes differ from the pinned sha256; review and pin the correct reference.",
        );
    }
}

pub fn run_qa_scenario(json_mode: bool, args: &QaScenarioArgs) -> Result<i32, CliError> {
    let QaScenarioAction::Validate { ref file } = args.action;
    let abs_file = if file.is_absolute() {
        file.clone()
    } else {
        env::current_dir()
            .map_err(|e| CliError::runtime(format!("failed to read cwd: {e}")))?
            .join(file)
    };
    let raw =
        read_regular_file_bounded_nofollow(&abs_file, MAX_SCENARIO_JSON_BYTES).map_err(|e| {
            CliError::runtime(format!(
                "qa-scenario: cannot read {}: {e}",
                abs_file.display()
            ))
        })?;
    let text = String::from_utf8(raw)
        .map_err(|_| CliError::runtime("qa-scenario: scenario file is not valid UTF-8"))?;

    let declaration: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            let output = ScenarioValidationOutput {
                version: 1,
                ok: false,
                findings: vec![ScenarioFinding {
                    code: "invalid_json".to_owned(),
                    path: String::new(),
                    message: "Provide a valid JSON declaration.".to_owned(),
                }],
                review_id: None,
            };
            emit_scenario_output(json_mode, &output)?;
            return Ok(EXIT_FINDINGS);
        }
    };

    let mut findings = Vec::new();
    schema::validate(&declaration, &mut findings);
    let key_digest = declaration
        .pointer("/evaluator/key_digest")
        .and_then(Value::as_str);
    collect_evaluator_findings(&declaration, key_digest, "", &mut findings);
    if let Some(reference) = declaration.get("reference").and_then(Value::as_object) {
        if reference.get("unavailable").and_then(Value::as_bool) == Some(true) {
            push_finding(
                &mut findings,
                "reference_unavailable",
                "/reference",
                "Supply the pinned reference bytes before review; the reference is declared unavailable.",
            );
        }
        if findings.is_empty() {
            check_reference_file(&abs_file, reference, &mut findings);
        }
    }
    details::validate(&declaration, &mut findings);
    findings.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.code.cmp(&b.code)));

    let ok = findings.is_empty();
    let review_id = if ok {
        compute_review_id(&declaration)
    } else {
        None
    };
    let output = ScenarioValidationOutput {
        version: 1,
        ok,
        findings,
        review_id,
    };
    emit_scenario_output(json_mode, &output)?;
    Ok(if ok { EXIT_OK } else { EXIT_FINDINGS })
}

fn emit_scenario_output(
    json_mode: bool,
    output: &ScenarioValidationOutput,
) -> Result<(), CliError> {
    emit_result(json_mode, output, || {
        if output.ok {
            write_stdout_line(&format!(
                "Valid scenario; review_id: {}",
                output.review_id.as_deref().unwrap_or("")
            ))
        } else {
            for f in &output.findings {
                let p = if f.path.is_empty() { "/" } else { &f.path };
                write_stdout_line(&format!("{p} [{}] {}", f.code, f.message))?;
            }
            Ok(())
        }
    })
}
