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
fn implementer_environment_replaces_spoofed_temp_and_shell_startup_variables() {
    let env = build_implementer_env(
        BTreeMap::from([
            ("TMPDIR".into(), "/spoofed-tmpdir".into()),
            ("CLAUDE_CODE_TMPDIR".into(), "/spoofed-tmpdir".into()),
            ("claude_code_tmpdir".into(), "/spoofed-tmpdir".into()),
            ("BASH_ENV".into(), "/spoofed-startup".into()),
            ("ENV".into(), "/spoofed-startup".into()),
            ("PROMPT_COMMAND".into(), "/spoofed-startup".into()),
            ("ZDOTDIR".into(), "/spoofed-startup".into()),
            ("FOREMAN_SEATBELT_ACTIVE".into(), "/spoofed-startup".into()),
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
    assert!(!env.values().any(|value| value == "/spoofed-startup"));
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
fn claude_provider_failures_come_only_from_a_terminal_error_result() {
    use ClaudeProviderFailure::{Auth, InsufficientCredits as Credits, RateLimited};
    let limited = |retry_after_secs| Some(RateLimited { retry_after_secs });
    let result = |mut fields: Value| {
        fields["type"] = json!("result");
        if fields["is_error"].is_null() {
            fields["is_error"] = json!(true);
        }
        fields.to_string()
    };
    let status = |code: u16, text: &str| result(json!({"api_error_status": code, "result": text}));
    let text = |text: &str| result(json!({"result": text}));
    let kind = |kind: &str| result(json!({"api_error_type": kind, "result": "API Error: refused"}));
    let billing = |text: &str| result(json!({"api_error_type": "billing_error", "result": text}));
    let wrapped =
        |prefix: &str, error: Value| text(&format!("{prefix}{}", json!({"error": error})));
    let check = |stdout: &str, expected| {
        let failure = claude_provider_failure(stdout.as_bytes());
        assert_eq!(failure, expected, "{stdout}");
    };
    let quoted = "API Error: 429 rate limit, 402 insufficient credits, 401 unauthorized";
    let assistant = json!({
        "type": "assistant", "is_error": true, "api_error_status": 429,
        "message": {"content": [{"type": "text", "text": quoted}]},
    });
    let limit = status(429, "Quota exceeded");
    let api = "API Error: ";

    for (stdout, expected) in [
        (status(401, "Invalid API key · Fix external API key"), Auth),
        (status(401, "Not logged in · Please run /login"), Auth),
        (text("Invalid API key · Fix external API key"), Auth),
        (text("Not logged in · Please run /login"), Auth),
        (text("API Error: 401 rate limit"), Auth),
        (text("API Error: Unauthorized."), Auth),
        (kind("authentication_error"), Auth),
        (status(402, "API Error: 402 Insufficient credits"), Credits),
        (status(402, "Too many requests"), Credits),
        (text("API Error: 402 Payment required"), Credits),
        (text("Credit balance is too low"), Credits),
        (kind("billing_error"), Credits),
        (wrapped(api, json!({"type": "payment_required"})), Credits),
        (wrapped(api, json!({"message": "Out of credits"})), Credits),
    ] {
        check(&stdout, Some(expected));
    }
    for stdout in [
        status(429, "Insufficient credits"),
        text("API Error: Request rejected (429) · Quota exceeded"),
        text("API Error: Too many requests"),
        text("API Error: 429: slow down"),
        text("API Error: 429"),
        result(json!({"api_error_type": "rate_limit_error"})),
        wrapped("API Error: 429 ", json!({"code": 429, "message": "busy"})),
        format!("{assistant}\n{limit}\n\n"),
    ] {
        check(&stdout, limited(None));
    }
    let escaped = r#"{"error":{"type":"rate_limit_error","message":"Retry\tin 2 hours"}}"#;
    for prefix in [
        "API  Error: Request\trejected (429) · ",
        "\u{a0}API\nError : Request\u{a0} rejected ( 429 )\t·\n",
        "API\r\nError:\t429\t",
    ] {
        let stdout = text(&format!("{prefix}{escaped}"));
        check(&stdout, limited(Some(7_200)));
        check(&stdout.replace("429", "400"), None);
    }
    for (message, secs) in [
        ("Rate limited, retry in 120 seconds", Some(120)),
        ("Try again in 1h30m.", Some(5_400)),
        ("Try again in 1m12.5s", Some(73)),
        ("retry after 0", Some(60)),
        ("resets in 400 days", Some(604_800)),
        ("Retry in 2 hours", Some(7_200)),
        ("retry in 2\thours", Some(7_200)),
        ("retry in 2\u{a0}hours", Some(7_200)),
        ("Retry\u{a0}after\n2 hours.", Some(7_200)),
        ("retry in 2 hours or ask support", Some(7_200)),
        ("Retry-After: 120", Some(120)),
        ("retry-after:120", Some(120)),
        ("retry after 120. Please wait", Some(120)),
        ("retry after 120 · busy", Some(120)),
        ("try again in 1 hour and 5 minutes", None),
        ("try again in 1 hour, 5 minutes", None),
        ("retry in 2 hours 5 minutes", None),
        ("retry in 5 minutes - 10 minutes", None),
        ("retry in 5 - 10 minutes", None),
        ("retry in 5-10 minutes", None),
        ("retry in 5m-10m", None),
        ("retry in 1h30", None),
        ("retry in 1.2.3 hours", None),
        ("retry after 3,600 seconds", None),
        ("retry after 3 600 seconds", None),
        ("retry after 2,5 hours", None),
        ("retry after 12:30", None),
        ("retry after 2026-12-28", None),
        ("retry after 3 attempts", None),
        ("retry after -5", None),
        ("retry in several minutes", None),
    ] {
        let error = json!({"type": "rate_limit_error", "message": message});
        check(&status(429, message), limited(secs));
        check(&text(&format!("API Error: 429 {message}")), limited(secs));
        check(&wrapped("API Error: 429 ", error.clone()), limited(secs));
        check(&wrapped(api, error.clone()), limited(secs));
        check(&wrapped("API Error: 400 ", error), None);
    }
    for stdout in [
        status(400, "API Error: 400 Rate limit must be a positive integer"),
        status(400, "API Error: 400 Unauthorized"),
        status(400, "API Error: 400 Insufficient balance"),
        status(400, "Credit balance is too low"),
        status(403, "API Error: 403 forbidden"),
        status(500, "API Error: 500 upstream 429 rate limit"),
        result(json!({"api_error_status": 400, "api_error_type": "rate_limit_error"})),
        result(json!({"api_error_status": "429", "result": "API Error: 429"})),
        text("API Error: 400 Unauthorized"),
        text("API Error: 402.5"),
        text("API Error: 402-byte limit"),
        text("API Error: 402, 5"),
        text("API Error: 40\u{e9}"),
        text("APIError: 402 rows failed validation"),
        text("API Error: RequestRejected(402) failed validation"),
        text("API Error: 4290 rows"),
        text("API Error: Request rejected (402"),
        text("API Error: Request rejected (402.5) x"),
        text("API Error: Request rejected (402)x"),
        text("API Error: Payment required field is missing"),
        text("API Error: rate limiter configuration invalid"),
        text("API Error: Unauthorized: field is unknown"),
        text("API Error: Connection error after 429 attempts"),
        text("Invalid API key handling is fixed"),
        text("Unauthorized"),
        text("I handled 429 rate limit and 401 unauthorized errors"),
        text("Rate limit handling still fails"),
        kind("rate_limit_error_v2"),
        billing("API Error: Request  rejected (400) · bad request"),
        billing("API Error: Request\trejected (400) · bad request"),
        billing("API Error: Request rejected\u{a0}( 400 ) · bad request"),
        billing("API  Error: 400 invalid"),
        wrapped(
            "API Error: ",
            json!({"type": "invalid", "message": "Unauthorized"}),
        ),
        wrapped(
            "API Error: ",
            json!({"code": 500, "message": "Too many requests"}),
        ),
        format!("{limit}\n{assistant}\n"),
        format!("{limit}\n{}\n", status(500, "API Error: 500")),
        format!("{limit}\nnot json\n"),
        limit[..limit.len() - 1].to_owned(),
        limit[1..].to_owned(),
        result(json!({"is_error": false, "api_error_status": 429})),
        result(json!({"is_error": "true", "api_error_status": 429})),
        result(json!({"subtype": "error_max_turns"})),
        String::new(),
    ] {
        check(&stdout, None);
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
fn only_a_complete_codex_answer_is_reported_to_lack_a_thread() {
    const ANSWER: &str =
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"score\":1}"}}"#;
    const PROSE: &str =
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"score 1"}}"#;
    const COMPLETED: &str = r#"{"type":"turn.completed"}"#;
    for (lines, is_missing) in [
        (&[ANSWER, COMPLETED][..], true),
        (&[r#"{"type":"thread.started"}"#, ANSWER, COMPLETED], true),
        (&[ANSWER], false),
        (&[COMPLETED], false),
        (&[PROSE, COMPLETED], false),
        (&[ANSWER, r#"{"type":"turn.failed"}"#], false),
        (&["not an event", ANSWER, COMPLETED], false),
        (&[], false),
    ] {
        let stdout = lines.join("\n");
        let output = CapturedOutput {
            stdout: stdout.as_bytes(),
            result_file: None,
        };
        let error = driver_for(Codex)
            .parse_structured_output(output)
            .unwrap_err();
        let is_reported = error == StructuredOutput::MISSING_THREAD_ID;
        assert_eq!(is_reported, is_missing, "{lines:?}: {error}");
    }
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
