use std::error::Error;

use foreman_host_config::hosts::host_descriptor;
use foreman_host_config::providers::{
    OPENROUTER_PROVIDER_ID, ProviderAuthMode, ProviderConfig, ProviderRegistry,
};
use secrecy::ExposeSecret;
use serde_json::{Value, json};

use super::*;
use HarnessKind::{Agy, Claude, Codex};

#[test]
fn environments_use_only_the_selected_provider_and_pinned_runtime() {
    let mut ambient = HashMap::from([
        ("HOME".into(), "/wrong-home".into()),
        ("PATH".into(), "/bin".into()),
        ("ANTHROPIC_API_KEY".into(), "ambient".into()),
        ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".into(), "0".into()),
        ("CLAUDE_CODE_TMPDIR".into(), "/spoofed-tmpdir".into()),
    ]);
    let mut credentials: HashMap<_, SecretString> = [
        ("ANTHROPIC_API_KEY", "claude"),
        ("OPENAI_API_KEY", "codex"),
        ("GEMINI_API_KEY", "gemini"),
        ("GOOGLE_GEMINI_BASE_URL", "https://example.test"),
        ("CODEX_API_KEY", "  "),
        ("github_token", "forbidden"),
        ("LD_PRELOAD", "forbidden"),
        ("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "0"),
    ]
    .map(|(key, value)| (key.to_owned(), value.into()))
    .into();
    let home = Path::new("/private-home");
    for (kind, allowed) in [
        (Claude, &["ANTHROPIC_API_KEY"][..]),
        (Codex, &["OPENAI_API_KEY"]),
        (Agy, &["GEMINI_API_KEY", "GOOGLE_GEMINI_BASE_URL"]),
    ] {
        let env = driver_for(kind).build_scrubbed_env(&ambient, home, &credentials);
        assert_eq!(env["HOME"].expose_secret(), "/private-home");
        assert_eq!(env["PATH"].expose_secret(), "/bin");
        assert_eq!(env["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"].expose_secret(), "1");
        for &key in allowed {
            assert_eq!(env[key].expose_secret(), credentials[key].expose_secret());
        }
        let runtime = host_descriptor(kind).headless_runtime_env;
        for &(key, value) in runtime {
            assert_eq!(env[key].expose_secret(), value);
        }
        assert_eq!(env.len(), 3 + allowed.len() + runtime.len());
    }
    ambient.insert("TMPDIR".into(), "/private-tmpdir".into());
    let env = driver_for(Claude).build_scrubbed_env(&ambient, home, &credentials);
    assert_eq!(env["CLAUDE_CODE_TMPDIR"].expose_secret(), "/private-tmpdir");

    credentials.insert("GEMINI_API_KEY".into(), " ".into());
    let env = driver_for(Agy).build_scrubbed_env(&ambient, home, &credentials);
    assert!(!env.contains_key("GOOGLE_GEMINI_BASE_URL"));
    for &kind in HarnessKind::ALL {
        let mut env = BTreeMap::from([(
            "GOOGLE_GEMINI_BASE_URL".into(),
            "https://example.test".into(),
        )]);
        driver_for(kind).scrub_headless_env(&mut env);
        assert_eq!(env.contains_key("GOOGLE_GEMINI_BASE_URL"), kind != Agy);
    }
}

#[test]
fn implementer_environment_sets_both_temp_variables_to_the_lane_tmpdir() {
    let env = build_implementer_env(
        BTreeMap::from([
            ("TMPDIR".into(), "/spoofed-tmpdir".into()),
            ("CLAUDE_CODE_TMPDIR".into(), "/spoofed-tmpdir".into()),
            ("claude_code_tmpdir".into(), "/spoofed-tmpdir".into()),
        ]),
        "claude",
        BTreeMap::new(),
        NativeLaneEnvPaths {
            launcher_file: Path::new("/lane-tmp/launcher.json"),
            result_file: Path::new("/lane-tmp/result.json"),
            tmpdir: Path::new("/lane-tmp"),
            lane_home: None,
        },
    );
    assert_eq!(env["TMPDIR"], "/lane-tmp");
    assert_eq!(env["CLAUDE_CODE_TMPDIR"], env["TMPDIR"]);
    assert!(!env.contains_key("claude_code_tmpdir"));
}

#[test]
fn claude_provider_routes_replace_ambient_credentials_with_provider_wiring() {
    use ProviderAuthMode::{ApiKey, Bearer};
    for (auth_mode, disable_tool_search, target, unused) in [
        (Bearer, true, "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"),
        (ApiKey, false, "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"),
    ] {
        let provider = ProviderConfig {
            base_url: "https://gateway.test/api".into(),
            credential_key: "OPENCODE_API_KEY".into(),
            auth_mode,
            disable_tool_search,
        };
        let route = ClaudeProviderRoute {
            provider: &provider,
            model: "@preset/deepseek-only",
            context_window_tokens: Some(1_000_000),
            auto_compact_window_tokens: None,
            max_output_tokens: Some(64_000),
        };
        assert_eq!(route.credential_env(), ("OPENCODE_API_KEY", target));

        let ambient = BTreeMap::from(
            [
                "OPENCODE_API_KEY",
                "opencode_api_key",
                "OpenCode_Api_Key",
                "COMMANDCODE_TOKEN",
                "commandcode_token",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "ENABLE_TOOL_SEARCH",
                "OPENCODE_API_KEY_HINT",
            ]
            .map(|key| (key.to_owned(), "ambient".to_owned())),
        );
        let mut route_env = route.env();
        route_env.insert("COMMANDCODE_TOKEN".into(), "trusted".into());
        let env = build_implementer_env(
            AmbientLaneEnv {
                vars: ambient,
                provider_credential_keys: &["OPENCODE_API_KEY", "COMMANDCODE_TOKEN"],
            },
            "gateway",
            route_env,
            NativeLaneEnvPaths {
                launcher_file: Path::new("/lane-tmp/launcher.json"),
                result_file: Path::new("/lane-tmp/result.json"),
                tmpdir: Path::new("/lane-tmp"),
                lane_home: None,
            },
        );
        let mut expected = BTreeMap::from([
            ("ANTHROPIC_BASE_URL", "https://gateway.test/api"),
            (unused, ""),
            ("ANTHROPIC_DEFAULT_OPUS_MODEL", route.model),
            ("ANTHROPIC_DEFAULT_FABLE_MODEL", route.model),
            ("ANTHROPIC_DEFAULT_SONNET_MODEL", route.model),
            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", route.model),
            ("CLAUDE_CODE_SUBAGENT_MODEL", route.model),
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "1000000"),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "64000"),
            ("OPENCODE_API_KEY_HINT", "ambient"),
            ("COMMANDCODE_TOKEN", "trusted"),
            ("FOREMAN_ROUTE", "gateway"),
            ("PAIR_LAUNCHER_FILE", "/lane-tmp/launcher.json"),
            ("FOREMAN_RESULT", "/lane-tmp/result.json"),
            ("TMPDIR", "/lane-tmp"),
            ("CLAUDE_CODE_TMPDIR", "/lane-tmp"),
        ]);
        if disable_tool_search {
            expected.insert("ENABLE_TOOL_SEARCH", "false");
        }
        let actual: BTreeMap<_, _> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(actual, expected);
    }
}

#[test]
fn builtin_openrouter_provider_matches_the_claude_descriptor() {
    let registry = ProviderRegistry::default();
    let route = ClaudeProviderRoute {
        provider: registry.get(OPENROUTER_PROVIDER_ID).unwrap(),
        model: "vendor/model",
        context_window_tokens: None,
        auto_compact_window_tokens: None,
        max_output_tokens: None,
    };
    let descriptor = host_descriptor(Claude).openrouter.unwrap();
    assert_eq!(route.credential_env(), descriptor.credential_env);
    let expected: BTreeMap<_, _> = std::iter::once(descriptor.base_url)
        .chain(descriptor.fixed_env.iter().copied())
        .chain(
            descriptor
                .model_env_keys
                .iter()
                .map(|&key| (key, route.model)),
        )
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    assert_eq!(route.env(), expected);
}

fn option<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

#[test]
fn implementer_drivers_resume_with_their_own_argv() {
    for (kind, model) in [
        (Claude, "sonnet"),
        (Codex, "gpt-6.1-sol"),
        (Agy, "gemini-4-carbon"),
    ] {
        let request = ImplementerLaunch {
            model,
            effort: Some("high"),
            resume_session_id: Some("session-1"),
            prompt: "Implement the issue",
            openrouter: None,
        };
        let driver = driver_for(kind);
        assert_eq!(driver.kind(), kind);
        assert_eq!(
            driver.resolved_primary_model("model-id"),
            (kind != Claude).then_some("model-id"),
        );
        let args = driver.build_implementer_argv(&request);
        assert_eq!(option(&args, "--model"), Some(model));
        match kind {
            Claude => {
                assert_eq!(args[0], "-p");
                assert_eq!(option(&args, "--resume"), request.resume_session_id);
                assert!(args.ends_with(&["--".into(), request.prompt.into()]));
            }
            Codex => {
                assert_eq!(args[..2], ["exec", "resume"]);
                assert_eq!(
                    option(&args, "-c"),
                    Some(r#"model_reasoning_effort="high""#)
                );
                assert!(args.ends_with(&["--".into(), "session-1".into(), request.prompt.into()]));
            }
            Agy => {
                assert_eq!(option(&args, "--input-format"), Some("stream-json"));
                assert_eq!(option(&args, "--conversation"), request.resume_session_id);
                assert!(!args.iter().any(|arg| arg == request.prompt));
            }
        }
    }
}

#[test]
fn drivers_recognize_their_own_thread_and_login_events() {
    let cases = [
        (
            Claude,
            r#"{"type":"system","subtype":"init","session_id":"s-1"}"#,
            "s-1",
            r#"{"type":"result","is_error":true,"result":"Not logged in"}"#,
        ),
        (
            Codex,
            r#"{"type":"thread.started","thread_id":"t-1"}"#,
            "t-1",
            "Error: Not logged in. Run codex login.",
        ),
        (
            Agy,
            r#"{"event":"result","result":{"conversation_id":"c-1"}}"#,
            "c-1",
            "Error: authentication required",
        ),
    ];
    for &kind in HarnessKind::ALL {
        let driver = driver_for(kind);
        for (provider, event, thread_id, login_failure) in cases {
            assert_eq!(
                driver.extract_thread_id(event).as_deref(),
                (kind == provider).then_some(thread_id),
            );
            assert_eq!(driver.detect_login_failure(login_failure), kind == provider);
        }
    }
    for (event, expected) in [
        (
            r#"{"event":"init","conversation_id":"c-1","type":"thread.started","thread_id":"t-1"}"#,
            "c-1",
        ),
        (
            r#"{"event":"init","conversation_id":"--flag","type":"thread.started","thread_id":"t-1"}"#,
            "t-1",
        ),
    ] {
        assert_eq!(
            parse_stream_thread_id_line(event, None).as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn claude_and_codex_pin_readonly_tools_and_schema_channels() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let workspace = dir.path().canonicalize()?;
    let mut request = ReadonlyRequest {
        workspace_dir: &workspace,
        home: dir.path(),
        credential_env: &HashMap::new(),
        model: "test-model",
        effort: Some("high"),
        command: None,
        resume_session_id: Some("session-1"),
        tools: ReadonlyTools::Review {
            git_commands: &["diff"],
        },
        schema_json: r#"{"type":"object"}"#,
        schema_file: Path::new("/work/schema.json"),
        result_file: Some(Path::new("/work/answer.json")),
    };
    let (program, args) = driver_for(Claude).build_readonly_invocation(&request)?;
    assert_eq!(program, Path::new("claude"));
    assert_eq!(option(&args, "--mcp-config"), Some(r#"{"mcpServers":{}}"#));
    assert_eq!(
        option(&args, "--settings"),
        Some(r#"{"disableAllHooks":true}"#)
    );
    assert_eq!(option(&args, "--json-schema"), Some(request.schema_json));
    let allowed = option(&args, "--allowedTools").ok_or("missing Claude tools")?;
    for tool in ["Read", "Grep", "Glob"] {
        assert!(allowed.contains(&format!("{tool}(/{}/**)", workspace.display())));
    }
    let denies = option(&args, "--disallowedTools").ok_or("missing Claude denials")?;
    for tool in [
        "WebFetch",
        "WebSearch",
        "Write",
        "Edit",
        "Agent",
        "Task",
        "Bash(git diff *--output*)",
    ] {
        assert!(denies.split(',').any(|entry| entry == tool));
    }
    request.tools = ReadonlyTools::Vision {
        images: &["image.png"],
    };
    request.resume_session_id = None;
    let (program, args) = driver_for(Codex).build_readonly_invocation(&request)?;
    assert_eq!(program, Path::new("codex"));
    for tool in ["shell_tool", "view_image"] {
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--disable" && pair[1] == tool),
            "Codex vision must disable {tool}"
        );
    }
    assert_eq!(
        option(&args, "--output-schema"),
        request.schema_file.to_str()
    );
    assert_eq!(
        option(&args, "--output-last-message"),
        Some("/work/answer.json")
    );
    assert_eq!(
        option(&args, "--image"),
        workspace.join("image.png").to_str()
    );
    Ok(())
}

#[test]
fn readonly_invocations_reject_invalid_vision_requests() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let workspace = dir.path();
    let missing = workspace.join("missing");
    let file = workspace.join("file");
    std::fs::write(&file, b"")?;
    let cases = [
        (Codex, workspace, "image.png", Some("session-1")),
        (Agy, workspace, "image.png", None),
        (Codex, missing.as_path(), "image.png", None),
        (Codex, file.as_path(), "image.png", None),
    ];
    let invalid_names = [
        "",
        "/image.png",
        "sub/image.png",
        r"sub\image.png",
        "a..b.png",
        ".hidden",
        "a\nb.png",
    ];
    let mut accepted = Vec::new();
    for (kind, workspace_dir, image, resume_session_id) in cases
        .into_iter()
        .chain(invalid_names.map(|name| (Codex, workspace, name, None)))
    {
        let result = driver_for(kind).build_readonly_invocation(&ReadonlyRequest {
            workspace_dir,
            home: workspace,
            credential_env: &HashMap::new(),
            model: "test-model",
            effort: None,
            command: None,
            resume_session_id,
            tools: ReadonlyTools::Vision { images: &[image] },
            schema_json: r#"{"type":"object"}"#,
            schema_file: Path::new("/work/schema.json"),
            result_file: Some(Path::new("/work/answer.json")),
        });
        if result.is_ok() {
            accepted.push((kind, workspace_dir, image, resume_session_id));
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted invalid vision requests: {accepted:?}"
    );
    Ok(())
}

#[test]
fn agy_validates_settings_and_frames_stdin() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    let mut credentials = HashMap::from([
        ("GEMINI_API_KEY".into(), "key".into()),
        (
            "GOOGLE_GEMINI_BASE_URL".into(),
            "http://localhost:9000".into(),
        ),
    ]);
    let (_, args) = driver_for(Agy).build_readonly_invocation(&ReadonlyRequest {
        workspace_dir: &workspace,
        home: root.path(),
        credential_env: &credentials,
        model: "test-model",
        effort: None,
        command: None,
        resume_session_id: None,
        tools: ReadonlyTools::Review {
            git_commands: &["diff"],
        },
        schema_json: "{}",
        schema_file: Path::new("/work/schema.json"),
        result_file: None,
    })?;
    assert!(args.iter().any(|arg| arg == "--sandbox"));
    assert_eq!(option(&args, "--mode"), Some("plan"));
    let settings: Value =
        serde_json::from_str(option(&args, "--settings").ok_or("missing settings")?)?;
    let workspace_rule = format!("read_file({})", workspace.canonicalize()?.display());
    let home = root.path().canonicalize()?;
    let deny = settings["permissions"]["deny"]
        .as_array()
        .ok_or("missing deny rules")?;
    assert_eq!(
        deny.get(..8),
        json!([
            "command(*)",
            "write_file(*)",
            "mcp(*)",
            "read_url(*)",
            "execute_url(*)",
            "download_url(*)",
            "unsandboxed(*)",
            "read_file(/etc/pair)",
        ])
        .as_array()
        .map(Vec::as_slice)
    );
    if Path::new("/private/etc").is_dir() {
        assert!(deny.contains(&json!("read_file(/private/etc/pair)")));
    }
    for home in [root.path(), home.as_path()] {
        for path in [
            ".config",
            ".gemini",
            ".ssh",
            ".aws",
            ".local/state/foreman-reviewerd/reviewerd.db",
        ] {
            let rule = json!(format!("read_file({})", home.join(path).display()));
            assert!(deny.contains(&rule), "missing {rule}");
        }
    }
    assert_eq!(
        settings,
        json!({
            "agentMode": "plan",
            "toolPermission": "request-review",
            "enableTerminalSandbox": true,
            "allowNonWorkspaceAccess": false,
            "trustedWorkspaces": [],
            "modelProvider": "gemini",
            "permissions": {"allow": [workspace_rule], "ask": [], "deny": deny},
        })
    );
    credentials.insert("AGY_ADC_AUTH".into(), "1".into());
    assert!(build_agy_readonly_settings(&workspace, root.path(), &credentials).is_err());
    credentials.remove("AGY_ADC_AUTH");
    credentials.insert(
        "GOOGLE_GEMINI_BASE_URL".into(),
        "http://example.test".into(),
    );
    assert!(build_agy_readonly_settings(&workspace, root.path(), &credentials).is_err());
    assert!(build_agy_readonly_settings(Path::new("/"), root.path(), &HashMap::new()).is_err());
    assert!(
        build_agy_readonly_settings(&workspace.join(".."), root.path(), &HashMap::new()).is_err()
    );
    let stdin = driver_for(Agy).encode_stdin("a\nb");
    assert_eq!(stdin.split(|&byte| byte == b'\n').count(), 2);
    assert_eq!(
        serde_json::from_slice::<Value>(&stdin)?,
        json!({"event":"user","message":{"content":"a\nb"}})
    );
    Ok(())
}

const CODEX_EVENTS: &[u8] = br#"{"type":"thread.started","thread_id":"c-1"}
{"type":"item.completed","item":{"type":"agent_message","text":"{\"score\":0.5}"}}
{"type":"turn.completed"}"#;

#[test]
fn provider_envelopes_select_only_structured_answers() -> Result<(), Box<dyn Error>> {
    for &kind in HarnessKind::ALL {
        assert_eq!(driver_for(kind).supports_result_file(), kind == Codex);
    }
    for (kind, stdout, session) in [
        (Claude, br#"{"subtype":"success","is_error":false,"session_id":"a-1","structured_output":{"score":0.5}}"#.as_slice(), "a-1"),
        (Codex, CODEX_EVENTS, "c-1"),
        (Agy, br#"{"event":"init","init":{"conversation_id":"g-1"}}
{"event":"result","result":{"status":"SUCCESS","response":"{\"score\":0.5}"}}"#.as_slice(), "g-1"),
    ] {
        let output = driver_for(kind).parse_structured_output(CapturedOutput { stdout, result_file: None })?;
        assert_eq!(output.value["score"], json!(0.5));
        assert_eq!(output.session_id.as_deref(), Some(session));
    }
    for (kind, stdout) in [
        (Claude, br#"{"subtype":"success","is_error":false,"result":"example: { \"score\":1 }"}"#.as_slice()),
        (Claude, br#"{"subtype":"success","is_error":false,"structured_output":{"score":1,"score":2}}"#.as_slice()),
        (Claude, br#"{"subtype":"success","is_error":false,"structured_output":[1]}"#.as_slice()),
        (Codex, br#"{"type":"thread.started","thread_id":"c-1"}
{"type":"item.completed","item":{"type":"agent_message","text":"example: {\"score\":1}"}}
{"type":"turn.completed"}"#.as_slice()),
        (Codex, br#"{"type":"thread.started","thread_id":"c-1"}
{"type":"item.completed","item":{"type":"agent_message","text":"{\"score\":1}"}}
{"type":"turn.completed","usage":{"tokens":1,"tokens":2}}"#.as_slice()),
        (Agy, br#"{"event":"result","result":{"status":"SUCCESS","response":"example: {\"score\":1}"}}"#.as_slice()),
        (Agy, br#"example:
{"event":"result","result":{"status":"SUCCESS","structured_output":{"score":1}}}"#.as_slice()),
    ] {
        assert!(driver_for(kind).parse_structured_output(CapturedOutput { stdout, result_file: None }).is_err());
    }
    Ok(())
}

#[test]
fn agy_errors_preserve_sanitized_event_details() {
    let driver = driver_for(Agy);
    let cases: &[(Value, &[&str])] = &[
        (
            json!({"event": "error", "error": {"message": "provider quota exhausted\ncredential ghs_fixture"}}),
            &["provider quota exhausted"],
        ),
        (
            json!({"event": "error", "error": null, "message": "retry window closed"}),
            &["retry window closed"],
        ),
        (
            json!({"event": "error", "reason": "upstream unavailable"}),
            &["upstream unavailable"],
        ),
        (
            json!({"event": "result", "result": {"status": "FAILED", "error": "invalid model ya29.fixture"}}),
            &["FAILED", "invalid model"],
        ),
        (
            json!({"event": "result", "result": {"error": "  "}, "error": "request rejected"}),
            &["missing", "request rejected"],
        ),
        (
            json!({"event": "error", "error": {
                "messages": [
                    "provider refused\nBearer opaque-bearer-fixture",
                    "proxy refused\tBasic Zml4dHVyZQ==",
                    "auth failed\rsk-fixture-1234567890"
                ],
                "header\nBearer opaque-key-fixture": "response metadata"
            }}),
            &[
                "provider refused",
                "proxy refused",
                "auth failed",
                "response metadata",
            ],
        ),
        (
            json!({"event": "error", "error": format!("overloaded\tghs_fixture {}", "é".repeat(600))}),
            &["overloaded"],
        ),
    ];
    let errors: Vec<_> = cases
        .iter()
        .map(|(event, _)| {
            driver
                .parse_structured_output(CapturedOutput {
                    stdout: event.to_string().as_bytes(),
                    ..CapturedOutput::default()
                })
                .unwrap_err()
        })
        .collect();
    assert!(
        cases
            .iter()
            .zip(&errors)
            .all(|((_, expected), error)| expected.iter().all(|text| error.contains(text))),
        "missing event diagnostics: {errors:?}"
    );
    for error in errors {
        assert!(error.len() <= 1_070);
        assert!(!error.chars().any(char::is_control));
        for secret in [
            "ghs_fixture",
            "ya29.fixture",
            "opaque-bearer-fixture",
            "Zml4dHVyZQ",
            "sk-fixture-1234567890",
            "opaque-key-fixture",
        ] {
            assert!(
                !error.contains(secret),
                "an Antigravity error exposed a fixture credential"
            );
        }
    }
}

#[test]
fn agy_redacts_known_credentials_before_clipping_error_details() {
    let credential = r#"opaque-fixture\credential"#;
    let message = format!("request rejected {} {credential}", "x".repeat(973));
    let stdout = json!({"event": "error", "error": {"message": message}}).to_string();
    let error = driver_for(Agy)
        .parse_structured_output_with_secrets(
            CapturedOutput {
                stdout: stdout.as_bytes(),
                ..CapturedOutput::default()
            },
            &[credential],
        )
        .unwrap_err();
    assert!(error.contains("request rejected") && error.contains("[REDACTED]"));
    assert!(!error.contains("opaque-fixture") && error.len() <= 1_070);
}

#[test]
fn codex_uses_private_result_bytes_even_when_stdout_is_noisy() -> Result<(), Box<dyn Error>> {
    let driver = driver_for(Codex);
    let file = br#"{"score":1}"#;
    let output = driver.parse_structured_output(CapturedOutput {
        stdout: b"{\"type\":\"turn.failed\"}\n\x1b[32mdiagnostic\x1b[0m\r\n",
        result_file: Some(file),
    })?;
    assert_eq!(output.value["score"], 1);
    assert!(
        driver
            .parse_structured_output(CapturedOutput {
                stdout: br#"{"type":"thread.started","thread_id":"c-1"}
{"type":"turn.started"}
{"type":"turn.failed"}"#,
                result_file: Some(file),
            })
            .is_err()
    );
    for invalid in [
        b"".as_slice(),
        b"[1]",
        br#"{"ignored":[{"same":1,"same":2}]}"#,
    ] {
        assert!(
            driver
                .parse_structured_output(CapturedOutput {
                    stdout: CODEX_EVENTS,
                    result_file: Some(invalid),
                })
                .is_err()
        );
    }
    Ok(())
}
