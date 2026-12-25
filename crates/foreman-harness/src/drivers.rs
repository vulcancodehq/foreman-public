use std::collections::BTreeMap;
use std::path::PathBuf;

use foreman_host_config::hosts::OpenRouterFallback;
use foreman_host_config::models::validate_harness_model_effort;
use foreman_protocol::{HarnessKind, is_valid_session_id};
use secrecy::SecretString;
use serde_json::{Value, json};

use crate::agy::{build_agy_readonly_settings, workspace_scope};
use crate::stream::output_lines;
use crate::{
    AGY_SEATBELT_SETTINGS_JSON, CapturedOutput, HarnessDriver, ImplementerLaunch, ReadonlyRequest,
    ReadonlyTools, StructuredOutput, parse,
};

pub struct ClaudeDriver;
pub struct CodexDriver;
pub struct AgyDriver;

pub fn driver_for(kind: HarnessKind) -> &'static dyn HarnessDriver {
    match kind {
        HarnessKind::Claude => &ClaudeDriver,
        HarnessKind::Codex => &CodexDriver,
        HarnessKind::Agy => &AgyDriver,
    }
}

fn invocation(
    driver: &dyn HarnessDriver,
    req: &ReadonlyRequest<'_>,
    args: Vec<String>,
) -> Result<(PathBuf, Vec<String>), String> {
    if let Some(sid) = req.resume_session_id
        && !is_valid_session_id(sid)
    {
        return Err(format!("invalid backend session_id {sid:?}"));
    }
    Ok((
        req.command
            .map_or_else(|| driver.default_program().into(), PathBuf::from),
        args,
    ))
}

fn optional_flag(args: &mut Vec<String>, flag: &str, value: Option<&str>) {
    if let Some(value) = value {
        args.extend([flag.to_owned(), value.to_owned()]);
    }
}

fn args_with_options(flags: &[&str], options: &[(&str, &str)]) -> Vec<String> {
    flags
        .iter()
        .copied()
        .chain(options.iter().flat_map(|&(flag, value)| [flag, value]))
        .map(str::to_owned)
        .collect()
}

/// `codex-cli` 0.180.0 ignores `OPENAI_BASE_URL` for its built-in `openai` provider.
fn codex_openrouter_args(openrouter: &OpenRouterFallback) -> impl Iterator<Item = String> {
    [
        ("model_provider", "openrouter"),
        ("model_providers.openrouter.name", "OpenRouter"),
        ("model_providers.openrouter.base_url", openrouter.base_url.1),
        (
            "model_providers.openrouter.env_key",
            openrouter.credential_env.1,
        ),
    ]
    .into_iter()
    .flat_map(|(key, value)| ["-c".to_owned(), format!("{key}={}", json!(value))])
}

fn session_id(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| is_valid_session_id(s))
        .map(str::to_owned)
}

impl HarnessDriver for ClaudeDriver {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Claude
    }

    fn resolved_primary_model<'a>(&self, _model: &'a str) -> Option<&'a str> {
        None
    }

    fn build_implementer_argv(&self, req: &ImplementerLaunch<'_>) -> Vec<String> {
        let mut args = vec!["-p".into(), "--model".into(), req.model.into()];
        optional_flag(&mut args, "--effort", req.effort);
        optional_flag(&mut args, "--resume", req.resume_session_id);
        args.extend(
            [
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-mode",
                "bypassPermissions",
                "--",
                req.prompt,
            ]
            .map(str::to_owned),
        );
        args
    }

    fn extract_thread_id_from_event(&self, event: &Value) -> Option<String> {
        match (event["type"].as_str(), event["subtype"].as_str()) {
            (Some("system"), Some("init")) | (Some("result"), _) => {
                session_id(&event["session_id"])
            }
            _ => None,
        }
    }

    fn detect_login_failure(&self, line: &str) -> bool {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        event["type"] == "result"
            && event["is_error"] == true
            && event["result"]
                .as_str()
                .is_some_and(|text| text.starts_with("Not logged in"))
    }

    fn ended_not_logged_in(&self, stdout: &[u8], _stderr: &[u8]) -> bool {
        output_lines(stdout)
            .rfind(|line| !line.is_empty())
            .and_then(|line| std::str::from_utf8(line).ok())
            .is_some_and(|line| self.detect_login_failure(line))
    }

    fn build_readonly_invocation(
        &self,
        req: &ReadonlyRequest<'_>,
    ) -> Result<(PathBuf, Vec<String>), String> {
        let (_, workspace) = workspace_scope(req.workspace_dir)?;
        let prefix = workspace.trim_start_matches('/');
        let mut args = args_with_options(
            &["-p", "--strict-mcp-config"],
            &[
                ("--setting-sources", "user"),
                ("--mcp-config", r#"{"mcpServers":{}}"#),
                ("--settings", r#"{"disableAllHooks":true}"#),
                ("--permission-mode", "plan"),
                ("--output-format", "json"),
                ("--json-schema", req.schema_json),
                ("--model", req.model),
            ],
        );
        let mut deny = ["WebFetch", "WebSearch", "Write", "Edit", "Agent", "Task"]
            .map(str::to_owned)
            .to_vec();
        let mut allow = vec![format!("Read(//{prefix}/**)")];
        match req.tools {
            ReadonlyTools::Vision { .. } => {
                args.extend(["--tools".to_owned(), "Read".to_owned()]);
                deny.push("Bash".to_owned());
            }
            ReadonlyTools::Review { git_commands } => {
                allow.extend(["Grep", "Glob"].map(|tool| format!("{tool}(//{prefix}/**)")));
                allow.extend(git_commands.iter().map(|cmd| format!("Bash(git {cmd}:*)")));
                deny.extend(
                    git_commands
                        .iter()
                        .map(|cmd| format!("Bash(git {cmd} *--output*)")),
                );
            }
        }
        args.extend([
            "--allowedTools".into(),
            allow.join(","),
            "--disallowedTools".into(),
            deny.join(","),
        ]);
        optional_flag(&mut args, "--effort", req.effort);
        optional_flag(&mut args, "--resume", req.resume_session_id);
        invocation(self, req, args)
    }

    fn parse_structured_output(
        &self,
        output: CapturedOutput<'_>,
    ) -> Result<StructuredOutput, String> {
        parse::claude(output.stdout)
    }
}

impl HarnessDriver for CodexDriver {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Codex
    }

    fn supports_result_file(&self) -> bool {
        true
    }

    fn build_implementer_argv(&self, req: &ImplementerLaunch<'_>) -> Vec<String> {
        let mut args = vec!["exec".into()];
        if req.resume_session_id.is_some() {
            args.push("resume".into());
        }
        args.extend(["--model".into(), req.model.into()]);
        if let Some(effort) = req.effort {
            args.extend(["-c".into(), format!("model_reasoning_effort=\"{effort}\"")]);
        }
        args.extend(req.openrouter.into_iter().flat_map(codex_openrouter_args));
        args.extend(
            ["--json", "--dangerously-bypass-approvals-and-sandbox", "--"].map(str::to_owned),
        );
        args.extend(req.resume_session_id.map(str::to_owned));
        args.push(req.prompt.to_owned());
        args
    }

    fn extract_thread_id_from_event(&self, event: &Value) -> Option<String> {
        if event["type"] == "thread.started" {
            return session_id(&event["thread_id"]);
        }
        None
    }

    fn detect_login_failure(&self, line: &str) -> bool {
        line.starts_with("Error: Not logged in")
    }

    fn build_readonly_invocation(
        &self,
        req: &ReadonlyRequest<'_>,
    ) -> Result<(PathBuf, Vec<String>), String> {
        let (workspace, _) = workspace_scope(req.workspace_dir)?;
        let mut args = args_with_options(
            &["exec", "--skip-git-repo-check", "--ignore-user-config"],
            &[
                ("--sandbox", "read-only"),
                ("-c", "project_doc_max_bytes=0"),
                ("-c", r#"web_search="disabled""#),
                ("--model", req.model),
                ("--color", "never"),
                ("--output-schema", &req.schema_file.to_string_lossy()),
            ],
        );
        if let Some(effort) = req.effort {
            args.extend(["-c".into(), format!("model_reasoning_effort={effort:?}")]);
        }
        if let Some(result_file) = req.result_file {
            args.extend([
                "--output-last-message".into(),
                result_file.to_string_lossy().into_owned(),
            ]);
        }
        match req.tools {
            ReadonlyTools::Review { .. } => args.extend(["--cd", ".", "--json"].map(str::to_owned)),
            ReadonlyTools::Vision { images } => {
                if req.resume_session_id.is_some() {
                    return Err("Codex vision does not support resuming a session".into());
                }
                args.extend(
                    ["--disable", "shell_tool", "--disable", "view_image"].map(str::to_owned),
                );
                for image in images {
                    if image.is_empty()
                        || image.starts_with('.')
                        || image.contains(['/', '\\'])
                        || image.contains("..")
                        || image.chars().any(char::is_control)
                    {
                        return Err(format!("invalid Codex vision image name {image:?}"));
                    }
                    args.extend([
                        "--image".into(),
                        workspace.join(image).to_string_lossy().into_owned(),
                    ]);
                }
                args.push("--".into());
            }
        }
        optional_flag(&mut args, "resume", req.resume_session_id);
        args.push("-".into());
        invocation(self, req, args)
    }

    fn parse_structured_output(
        &self,
        output: CapturedOutput<'_>,
    ) -> Result<StructuredOutput, String> {
        parse::codex(output)
    }
}

impl HarnessDriver for AgyDriver {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Agy
    }

    fn build_implementer_argv(&self, req: &ImplementerLaunch<'_>) -> Vec<String> {
        let mut args = args_with_options(
            &[],
            &[
                ("--input-format", "stream-json"),
                ("--output-format", "stream-json"),
                ("--model", req.model),
            ],
        );
        optional_flag(&mut args, "--effort", req.effort);
        args.extend(
            [
                "--dangerously-skip-permissions",
                "--settings",
                AGY_SEATBELT_SETTINGS_JSON,
            ]
            .map(str::to_owned),
        );
        optional_flag(&mut args, "--conversation", req.resume_session_id);
        args
    }

    fn build_implementer_invocation(
        &self,
        req: &ImplementerLaunch<'_>,
    ) -> Result<(Vec<String>, Option<Vec<u8>>), String> {
        validate_harness_model_effort(self.kind(), req.model, req.effort)
            .map_err(|e| format!("invalid agy model/effort: {e}"))?;
        let stdin = self.encode_lane_prompt(req.prompt)?;
        Ok((self.build_implementer_argv(req), Some(stdin)))
    }

    fn extract_thread_id_from_event(&self, event: &Value) -> Option<String> {
        match event["event"].as_str() {
            Some("init") => session_id(&event["conversation_id"])
                .or_else(|| session_id(&event["init"]["conversation_id"])),
            Some("result") => session_id(&event["result"]["conversation_id"])
                .or_else(|| session_id(&event["conversation_id"])),
            _ => None,
        }
    }

    fn detect_login_failure(&self, line: &str) -> bool {
        line.starts_with("Error: authentication required")
    }

    fn scrub_headless_env(&self, env: &mut BTreeMap<String, SecretString>) {
        if !env.contains_key("GEMINI_API_KEY") {
            env.remove("GOOGLE_GEMINI_BASE_URL");
        }
    }

    fn build_readonly_invocation(
        &self,
        req: &ReadonlyRequest<'_>,
    ) -> Result<(PathBuf, Vec<String>), String> {
        if matches!(req.tools, ReadonlyTools::Vision { .. }) {
            return Err("Antigravity does not support read-only vision requests".into());
        }
        let settings =
            build_agy_readonly_settings(req.workspace_dir, req.home, req.credential_env)?;
        let mut args = args_with_options(
            &["--sandbox", "--disable-slash-commands"],
            &[
                ("--input-format", "stream-json"),
                ("--output-format", "stream-json"),
                ("--mode", "plan"),
                ("--json-schema", req.schema_json),
                ("--settings", &settings),
                ("--model", req.model),
            ],
        );
        optional_flag(&mut args, "--effort", req.effort);
        optional_flag(&mut args, "--conversation", req.resume_session_id);
        invocation(self, req, args)
    }

    fn encode_stdin(&self, prompt: &str) -> Vec<u8> {
        let mut bytes = json!({"event": "user", "message": {"content": prompt}})
            .to_string()
            .into_bytes();
        bytes.push(b'\n');
        bytes
    }

    fn parse_structured_output(
        &self,
        output: CapturedOutput<'_>,
    ) -> Result<StructuredOutput, String> {
        parse::agy(output.stdout, &[])
    }

    fn parse_structured_output_with_secrets(
        &self,
        output: CapturedOutput<'_>,
        known: &[&str],
    ) -> Result<StructuredOutput, String> {
        parse::agy(output.stdout, known)
    }
}

impl AgyDriver {
    pub(crate) fn encode_lane_prompt(&self, prompt: &str) -> Result<Vec<u8>, String> {
        if prompt.trim().is_empty() || prompt.contains('\0') {
            return Err("lane prompt must be non-empty and contain no NUL bytes".into());
        }
        Ok(self.encode_stdin(prompt))
    }
}
