use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use foreman_contract::config::{ForemanConfig, parse_config};
use foreman_contract::schema::{validate_watch_event, validate_watch_event_envelope};
use foreman_github::GitHubClient;
use foreman_harness::ended_not_logged_in;
use foreman_host_config::providers::{ProviderRegistry, read_providers};
use foreman_host_config::roles::{
    ProviderRoleEntry, ProviderRoute, ProviderRouteSource, ROLES_FILE_PATH, Role, RoleChoice,
    RolesError,
};
use foreman_protocol::{HarnessKind, LaneAccount, LaneResumeReason, WatchEvent};
use foreman_runtime::{
    BoxFuture, OutputStream, PrivilegeStrategy, SandboxPolicy, render_seatbelt_profile,
};
use foremand::config::{DaemonConfig, GovernorConfig, RouteEntry, VisualQaMode};
use foremand::harness::{
    AGY_SEATBELT_SETTINGS_JSON, FOREMAN_RESULT_ENV, LANE_TCC_PROTECTED_SUBDIRS, LaneInvocationMode,
    LaneRole, LaneRouteTarget, NativeInvocationRequest, NativeLaneEnvPaths, NativeRouteRequest,
    PAIR_LAUNCHER_ENV, RepoPairSource, ResolvedRoleSelection, ThreadIdStreamScanner,
    append_harness_sandbox_write_paths, append_lane_sandbox_read_denials, build_launcher_file,
    build_native_lane_env, build_route_env, resolve_pair_config_layers,
    resolve_pair_config_layers_with_source, resolve_route_target,
};
use foremand::scheduler::ResolvedRoute;
use foremand::{
    ForemandDaemon, ForemandError, ForemandResult, GitHubDeltaClient, MergePlanDecision,
    MergePlanEvaluator, MergePlanRequest,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub(crate) const TEST_CFG_YAML: &str = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  max_parallel: 8\n  max_running: 8\n";

pub(crate) const BOOT_NOW: i64 = 1_700_000_000;

pub(crate) struct ApproveMergePlan;

impl MergePlanEvaluator for ApproveMergePlan {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> BoxFuture<'_, ForemandResult<MergePlanDecision>> {
        Box::pin(async move {
            Ok(MergePlanDecision {
                repo: request.repo,
                pr: request.pr,
                head_sha: request.head_sha,
                arm: true,
                reasons: Vec::new(),
            })
        })
    }
}

pub(crate) fn names_account_path(workspaces_root: &Path, account_dir: &str, text: &str) -> bool {
    text.lines().any(|line| {
        Path::new(line)
            .strip_prefix(workspaces_root)
            .is_ok_and(|relative| relative.starts_with(account_dir))
    })
}

pub(crate) struct MockGh(pub(crate) MockServer);
impl MockGh {
    pub(crate) async fn start() -> Self {
        Self(MockServer::start().await)
    }
    pub(crate) async fn get(&self, p: &str, body: Value) {
        let r = ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(r)
            .mount(&self.0)
            .await;
    }
    /// Answers one read of the workflows at `commit` with this Git tree.
    pub(crate) async fn workflows_once(&self, commit: &str, tree: Value) {
        let dir = json!({ "variables": { "dir": format!("{commit}:.github/workflows") } });
        let body = json!({ "data": { "repository": { "object": tree } } });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(dir))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .up_to_n_times(1)
            .mount(&self.0)
            .await;
    }
    pub(crate) fn delta_client(&self) -> GitHubDeltaClient {
        let http = GitHubClient::builder()
            .api_base_url(self.0.uri())
            .graphql_url(format!("{}/graphql", self.0.uri()))
            .build()
            .unwrap();
        GitHubDeltaClient::new(Arc::new(http), SecretString::from("fixture"))
    }
    pub(crate) async fn get_once(&self, p: &str, body: Value) {
        let r = ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(r)
            .up_to_n_times(1)
            .mount(&self.0)
            .await;
    }
    pub(crate) async fn paged(&self, p: &str, page: &str, body: Value) {
        let r = ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET"))
            .and(path(p))
            .and(query_param("page", page))
            .respond_with(r)
            .mount(&self.0)
            .await;
    }
    pub(crate) async fn etag_once(
        &self,
        p: &str,
        params: &[(&str, &str)],
        (etag, inm): (&str, Option<&str>),
        body: Value,
    ) {
        let mut m = Mock::given(method("GET"))
            .and(path(p))
            .and(query_param("page", "1"));
        for (k, v) in params {
            m = m.and(query_param(*k, *v));
        }
        if let Some(v) = inm {
            m = m.and(header("if-none-match", v));
        }
        let r = ResponseTemplate::new(200)
            .insert_header("etag", etag)
            .set_body_json(body);
        m.respond_with(r).up_to_n_times(1).mount(&self.0).await;
    }
    pub(crate) async fn not_modified(&self, p: &str, params: &[(&str, &str)], inm: &str) {
        let mut m = Mock::given(method("GET"))
            .and(path(p))
            .and(query_param("page", "1"))
            .and(header("if-none-match", inm));
        for (k, v) in params {
            m = m.and(query_param(*k, *v));
        }
        m.respond_with(ResponseTemplate::new(304))
            .mount(&self.0)
            .await;
    }
}

pub(crate) fn pr_ev(
    action: &str,
    num: u64,
    (head, base): (&str, &str),
    br: &str,
    merged: bool,
) -> Value {
    json!({
        "action": action, "repository": { "full_name": "acme/app" },
        "pull_request": {
            "number": num, "state": if merged { "closed" } else { "open" }, "merged": merged,
            "draft": false, "merge_commit_sha": merged.then_some(base),
            "auto_merge": { "merge_method": "squash" }, "body": format!("Closes #{num}"),
            "head": { "sha": head, "ref": br }, "base": { "sha": base, "ref": "main" }
        }
    })
}

pub(crate) fn dated(mut event: Value, updated_at: i64) -> Value {
    event["pull_request"]["updated_at"] = json!(foreman_store::format_rfc3339_utc(updated_at));
    event
}

pub(crate) fn workflow_entry(name: &str, kind: &str, object: Value) -> Value {
    json!({ "name": name, "type": kind, "object": object })
}

pub(crate) async fn ingress_events(daemon: &ForemandDaemon) -> Vec<WatchEvent> {
    daemon
        .core()
        .store
        .query_events_since(Some("acme/app"), 0, 200)
        .await
        .unwrap()
        .into_iter()
        .map(|record| {
            let payload = serde_json::from_str(&record.payload_json).unwrap();
            validate_watch_event(&payload).unwrap_or_else(|e| panic!("{}: {e}", record.event_type));
            validate_watch_event_envelope(
                &json!({"seq": record.seq, "repo": record.repo, "event": payload}),
            )
            .unwrap();
            serde_json::from_value(payload).unwrap()
        })
        .collect()
}

pub(crate) async fn sync_watch_repo(daemon: &ForemandDaemon) {
    daemon
        .delta_syncer()
        .unwrap()
        .sync_repo(daemon.sync_context().unwrap(), "acme/app")
        .await
        .unwrap();
}

fn sample_foreman_cfg(extra_yaml: &str) -> ForemanConfig {
    let yaml = format!(
        "contract: 2\nareas: [core]\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review, CI]\n{extra_yaml}"
    );
    parse_config(&yaml).unwrap()
}

fn provider_entry(provider: &str, model: &str, effort: Option<&str>) -> ProviderRoleEntry {
    ProviderRoleEntry {
        provider: provider.to_owned(),
        model: model.to_owned(),
        effort: effort.map(str::to_owned),
        context_window_tokens: None,
        auto_compact_window_tokens: None,
        max_output_tokens: None,
    }
}

#[test]
fn layered_pair_config_precedence_and_fail_closed_validation() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let sys_path = tmp.path().join("system/config.json");
    let user_dir = tmp.path().join("user");
    let user_path = user_dir.join("pair/config.json");
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(sys_path.parent().unwrap()).unwrap();
    fs::create_dir_all(user_path.parent().unwrap()).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();
    for dir in [
        sys_path.parent().unwrap(),
        user_path.parent().unwrap(),
        &user_dir,
    ] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fs::write(
        &sys_path,
        r#"{ "implementer_model": "gemini-4-carbon", "implementer_effort": "medium" }"#,
    )
    .unwrap();
    fs::set_permissions(&sys_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&user_path, r#"{ "implementer_effort": "high" }"#).unwrap();
    fs::set_permissions(&user_path, fs::Permissions::from_mode(0o600)).unwrap();

    let cfg = sample_foreman_cfg("");
    fs::set_permissions(&user_dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(matches!(
        resolve_pair_config_layers(&sys_path, Some(&user_path), Some(&repo_dir), &cfg),
        Err(ForemandError::InvalidConfig { .. })
    ));
    fs::set_permissions(&user_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let absent_user = tmp.path().join("absent-user/config.json");
    fs::write(
            &sys_path,
            r#"{ "$schema": "https://example.invalid/schema.json", "implementer_model": "gemini-4-carbon" }"#,
        )
        .unwrap();
    assert!(
        resolve_pair_config_layers(&sys_path, Some(&user_path), Some(&repo_dir), &cfg).is_err()
    );
    fs::write(
        &sys_path,
        r#"{ "reviewer_model": "gemini-4-carbon", "reviewer_effort": "xhigh", "sweep_model": 42 }"#,
    )
    .unwrap();

    let repo_path = repo_dir.join(".pair.json");
    let mirror_label = "mirror:.pair.json";
    for raw in [r#"{"unknown_typo_key":"x"}"#, r#"{"evidence_repeat":null}"#] {
        fs::write(&repo_path, raw).unwrap();
        for source in [
            RepoPairSource::CheckoutDir(&repo_dir),
            RepoPairSource::RawBytes {
                source_label: mirror_label,
                bytes: raw.as_bytes(),
            },
        ] {
            assert!(
                matches!(
                    resolve_pair_config_layers_with_source(
                        &sys_path,
                        Some(&absent_user),
                        source,
                        &cfg
                    ),
                    Err(ForemandError::InvalidConfig { .. })
                ),
                "{source:?}"
            );
        }
    }

    let raw = br#"{ "implementer_model": "gemini-4-neon", "evidence_repeat": "once-per-pr" }"#;
    fs::write(&repo_path, raw).unwrap();
    let repo_layers =
        resolve_pair_config_layers(&sys_path, Some(&user_path), Some(&repo_dir), &cfg).unwrap();
    let mirror_layers = resolve_pair_config_layers_with_source(
        &sys_path,
        Some(&user_path),
        RepoPairSource::RawBytes {
            source_label: mirror_label,
            bytes: raw,
        },
        &cfg,
    )
    .unwrap();
    assert_eq!(mirror_layers.sources["evidence_repeat"], mirror_label);
    assert_eq!(
        mirror_layers.evidence_repeat.as_deref(),
        Some("once-per-pr")
    );
    let launcher_no_yaml_er = build_launcher_file(
        &DaemonConfig::default(),
        &cfg,
        &repo_layers,
        LaneRole::Implementer,
        &LaneRouteTarget::Primary {
            harness: HarnessKind::Agy,
            model: "gemini-4-neon".into(),
            effort: Some("xhigh".into()),
        },
    );
    assert!(
        !launcher_no_yaml_er.config.contains_key("evidence_repeat"),
        "Contract §2: .pair.json evidence_repeat must never be promoted into PAIR_LAUNCHER_FILE"
    );

    let backend_only = DaemonConfig {
        disable_auto_merge: true,
        visual_qa: VisualQaMode::Disabled,
        ..DaemonConfig::default()
    };
    for (daemon_cfg, auto_merge, limited) in [
        (DaemonConfig::default(), "squash", None),
        (backend_only, "off", Some(true)),
    ] {
        let target = LaneRouteTarget::Primary {
            harness: HarnessKind::Agy,
            model: "gemini-4-neon".into(),
            effort: Some("xhigh".into()),
        };
        let role = LaneRole::Implementer;
        let launcher = build_launcher_file(&daemon_cfg, &cfg, &repo_layers, role, &target);
        let launcher = serde_json::to_value(launcher).unwrap();
        assert_eq!(launcher["config"]["auto_merge"], auto_merge);
        let limited = limited.map(Value::Bool);
        assert_eq!(launcher["config"].get("pr_only"), limited.as_ref());
        assert_eq!(launcher.get("visual_qa_disabled"), limited.as_ref());
    }

    let mut yaml_effort_only =
        sample_foreman_cfg("pair:\n  implementer_effort: high\n  evidence_repeat: once-per-pr\n");
    yaml_effort_only.pair.as_mut().unwrap().extra.extend([
        (
            "$schema".into(),
            json!("https://example.invalid/schema.json"),
        ),
        ("sweep_effort".into(), json!("low")),
    ]);
    fs::write(&user_path, r#"{ "implementer_model": "gemini-4-neon" }"#).unwrap();
    let eo_layers =
        resolve_pair_config_layers(&sys_path, Some(&user_path), None, &yaml_effort_only).unwrap();
    let eo_launcher = build_launcher_file(
        &DaemonConfig::default(),
        &yaml_effort_only,
        &eo_layers,
        LaneRole::Implementer,
        &LaneRouteTarget::Primary {
            harness: HarnessKind::Agy,
            model: "gemini-4-neon".into(),
            effort: Some("high".into()),
        },
    );
    for key in ["implementer_model", "implementer_effort"] {
        assert!(!eo_launcher.config.contains_key(key));
    }
    assert_eq!(
        eo_launcher.config.get("evidence_repeat"),
        Some(&json!("once-per-pr"))
    );
    yaml_effort_only
        .pair
        .as_mut()
        .unwrap()
        .extra
        .insert("performance_app_id".into(), json!(42));
    assert!(matches!(
        resolve_pair_config_layers(&sys_path, Some(&user_path), None, &yaml_effort_only),
        Err(ForemandError::InvalidConfig { .. })
    ));

    let outside = tmp.path().join("outside.json");
    fs::write(&outside, r#"{ "implementer_model": "sonnet" }"#).unwrap();
    fs::remove_file(repo_dir.join(".pair.json")).unwrap();
    std::os::unix::fs::symlink(&outside, repo_dir.join(".pair.json")).unwrap();
    assert!(
        resolve_pair_config_layers(&sys_path, Some(&user_path), Some(&repo_dir), &cfg).is_err()
    );
}

#[test]
fn harness_argv_stdin_resume_and_openrouter_separation_table() {
    let tmp = tempfile::TempDir::new().unwrap();
    let daemon_cfg = DaemonConfig::in_dir(tmp.path());
    let foreman_cfg = sample_foreman_cfg(
        "implementer:\n  fallbacks:\n    - name: deepseek\n      provider: openrouter\n      harness: claude\n      model: deepseek/deepseek-v4.1\n      effort: high\n      context_window_tokens: 128000\n      auto_compact_window_tokens: 100000\n      max_output_tokens: 16384\n",
    );
    let layers = resolve_pair_config_layers(
        &daemon_cfg.pair_system_config_path,
        daemon_cfg.pair_user_config_path.as_deref(),
        None,
        &foreman_cfg,
    )
    .unwrap();

    let providers = ProviderRegistry::default();
    let openrouter = providers.get("openrouter").unwrap();
    let invoke = |target, issue, mode: &LaneInvocationMode| {
        NativeInvocationRequest {
            daemon_cfg: &daemon_cfg,
            foreman_cfg: &foreman_cfg,
            providers: &providers,
            layers: &layers,
            role: LaneRole::Implementer,
            target,
            skill: &foreman_cfg.implementer.skill,
            repo: "acme/app",
            issue,
            mode,
            allocations: &BTreeMap::new(),
        }
        .build()
    };

    let agy_target = LaneRouteTarget::Primary {
        harness: HarnessKind::Agy,
        model: "gemini-4-neon".into(),
        effort: Some("xhigh".into()),
    };
    let agy_launch = invoke(agy_target.clone(), 42, &LaneInvocationMode::Launch).unwrap();
    assert_eq!(agy_launch.program, PathBuf::from("agy"));
    assert!(!agy_launch.args.iter().any(|a| a == "-p"));
    assert!(
        agy_launch
            .args
            .windows(2)
            .any(|w| w == ["--input-format", "stream-json"])
    );
    assert!(
        agy_launch
            .args
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"])
    );
    assert!(
        agy_launch
            .args
            .windows(2)
            .any(|w| w == ["--model", "gemini-4-neon"])
    );
    assert!(
        agy_launch
            .args
            .windows(2)
            .any(|w| w == ["--effort", "xhigh"])
    );
    assert!(
        agy_launch
            .args
            .iter()
            .any(|a| a == "--dangerously-skip-permissions")
    );
    assert!(
        agy_launch
            .args
            .windows(2)
            .any(|w| w == ["--settings", AGY_SEATBELT_SETTINGS_JSON])
    );
    let stdin_raw = agy_launch.stdin_bytes.expect("agy uses NDJSON stdin");
    assert!(stdin_raw.ends_with(b"\n"));
    let stdin_val: Value = serde_json::from_slice(&stdin_raw).unwrap();
    assert_eq!(stdin_val["event"], "user");
    assert!(
        stdin_val["message"]["content"]
            .as_str()
            .unwrap()
            .contains("acme/app#42")
    );
    assert_eq!(
        agy_launch.launcher_file.implementer.as_ref().unwrap().model,
        "gemini-4-neon"
    );
    assert_eq!(
        agy_launch
            .route_env
            .get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        agy_launch
            .route_env
            .get("AGY_CLI_DISABLE_AUTO_UPDATE")
            .map(String::as_str),
        Some("1")
    );

    let agy_resume = invoke(
        agy_target.clone(),
        42,
        &LaneInvocationMode::Resume {
            reason: LaneResumeReason::Conflict,
            thread_id: Some("conv-uuid-123".into()),
            pr_number: Some(9),
            conflicting_files: vec!["src/main.rs".into()],
            resume_note: None,
        },
    )
    .unwrap();
    assert!(
        agy_resume
            .args
            .windows(2)
            .any(|w| w == ["--conversation", "conv-uuid-123"])
    );

    for bad_tid in ["--evil", "../etc/passwd", "abc..def", "has space", ""] {
        assert!(
            invoke(
                agy_target.clone(),
                42,
                &LaneInvocationMode::Resume {
                    reason: LaneResumeReason::Manual,
                    thread_id: Some(bad_tid.into()),
                    pr_number: None,
                    conflicting_files: Vec::new(),
                    resume_note: None,
                },
            )
            .is_err(),
            "expected bad thread_id {bad_tid:?} to fail closed"
        );
    }

    let claude_target = LaneRouteTarget::Primary {
        harness: HarnessKind::Claude,
        model: "sonnet".into(),
        effort: Some("high".into()),
    };
    let claude_res = invoke(
        claude_target,
        7,
        &LaneInvocationMode::Resume {
            reason: LaneResumeReason::CheckFailed,
            thread_id: Some("sess-42".into()),
            pr_number: Some(3),
            conflicting_files: Vec::new(),
            resume_note: None,
        },
    )
    .unwrap();
    assert_eq!(claude_res.program, PathBuf::from("claude"));
    assert!(claude_res.stdin_bytes.is_none());
    assert!(
        claude_res
            .args
            .windows(2)
            .any(|w| w == ["--resume", "sess-42"])
    );
    assert!(
        claude_res
            .args
            .windows(2)
            .any(|w| w == ["--permission-mode", "bypassPermissions"])
    );

    let codex_target = LaneRouteTarget::Primary {
        harness: HarnessKind::Codex,
        model: "gpt-6.1-sol".into(),
        effort: Some("high".into()),
    };
    let codex_res = invoke(
        codex_target,
        8,
        &LaneInvocationMode::Resume {
            reason: LaneResumeReason::ReviewChangesRequested,
            thread_id: Some("thr-99".into()),
            pr_number: Some(4),
            conflicting_files: Vec::new(),
            resume_note: None,
        },
    )
    .unwrap();
    assert_eq!(codex_res.program, PathBuf::from("codex"));
    assert_eq!(&codex_res.args[..2], ["exec", "resume"]);
    assert!(
        codex_res
            .args
            .windows(2)
            .any(|w| w == ["--model", "gpt-6.1-sol"])
    );
    assert!(
        codex_res
            .args
            .windows(2)
            .any(|w| w == ["-c", "model_reasoning_effort=\"high\""])
    );
    assert!(codex_res.args.windows(2).any(|w| w == ["--", "thr-99"]));
    assert!(!codex_res.args.iter().any(|a| a.contains("model_provider")));

    let codex_fallback = LaneRouteTarget::ProviderRoute {
        route: ProviderRoute {
            name: "qwen".into(),
            source: ProviderRouteSource::RepoConfig,
            harness: HarnessKind::Codex,
            entry: provider_entry("openrouter", "qwen/qwen3-coder", Some("medium")),
        },
        provider: openrouter.clone(),
    };
    for (mode, subcommand, session) in [
        (LaneInvocationMode::Launch, &["exec"][..], None),
        (
            LaneInvocationMode::Resume {
                reason: LaneResumeReason::Manual,
                thread_id: Some("thr-100".into()),
                pr_number: None,
                conflicting_files: Vec::new(),
                resume_note: None,
            },
            &["exec", "resume"],
            Some("thr-100"),
        ),
    ] {
        let routed = invoke(codex_fallback.clone(), 10, &mode).unwrap();
        assert_eq!(
            routed.route_env,
            BTreeMap::from([(
                "OPENAI_BASE_URL".into(),
                "https://openrouter.ai/api/v1".into()
            )])
        );
        let separator = routed.args.iter().position(|a| a == "--").unwrap();
        let (options, operands) = routed.args.split_at(separator);
        assert!(options.starts_with(&subcommand.iter().map(|&a| a.into()).collect::<Vec<_>>()));
        for setting in [
            r#"model_provider="openrouter""#,
            r#"model_providers.openrouter.name="OpenRouter""#,
            r#"model_providers.openrouter.base_url="https://openrouter.ai/api/v1""#,
            r#"model_providers.openrouter.env_key="CODEX_API_KEY""#,
        ] {
            assert!(
                options.windows(2).any(|w| w == ["-c", setting]),
                "{mode:?} must pass {setting}"
            );
        }
        assert_eq!(operands.len(), 2 + usize::from(session.is_some()));
        assert_eq!(session, session.and(operands.get(1).map(String::as_str)));
    }

    for bad_slug in [
        "deepseek/v4\",foo=\"bar",
        "model{a=1}",
        "-flag",
        "foo/../bar",
        "",
        "a b",
        "a\0b",
    ] {
        let bad_route = ProviderRoute {
            name: "bad".into(),
            source: ProviderRouteSource::RepoConfig,
            harness: HarnessKind::Codex,
            entry: provider_entry("openrouter", bad_slug, Some("high")),
        };
        assert!(
            matches!(
                invoke(
                    LaneRouteTarget::ProviderRoute {
                        route: bad_route,
                        provider: openrouter.clone()
                    },
                    99,
                    &LaneInvocationMode::Launch
                ),
                Err(ForemandError::InvalidConfig { .. })
            ),
            "expected bad fallback slug {bad_slug:?} to fail closed"
        );
    }

    let resolved_routed = ResolvedRoute {
        route: "openrouter".into(),
        account: LaneAccount::Routed,
        failed_over: true,
    };
    let agy = RoleChoice {
        harness: HarnessKind::Agy,
        model: "gemini-4-neon".into(),
        effort: Some("xhigh".into()),
    };
    let implementers = BTreeMap::from([(agy.harness, agy)]);
    let role_sel = ResolvedRoleSelection::Implementer {
        choices: Ok(&implementers),
        provider_routes: Ok(&BTreeMap::new()),
        recorded: None,
        roles_path: Path::new(ROLES_FILE_PATH),
    };
    let routed_target =
        resolve_route_target(&resolved_routed, &role_sel, &foreman_cfg, &providers, &[]).unwrap();
    let routed_inv = invoke(routed_target.clone(), 99, &LaneInvocationMode::Launch).unwrap();
    assert_eq!(routed_inv.harness, HarnessKind::Claude);
    assert!(!routed_inv.args.iter().any(|a| a.contains("model_provider")));
    assert_eq!(
        routed_inv
            .route_env
            .get("ANTHROPIC_BASE_URL")
            .map(String::as_str),
        Some("https://openrouter.ai/api")
    );
    assert_eq!(
        routed_inv
            .route_env
            .get("ANTHROPIC_DEFAULT_FABLE_MODEL")
            .map(String::as_str),
        Some("deepseek/deepseek-v4.1")
    );
    assert_eq!(
        routed_inv
            .route_env
            .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
            .map(String::as_str),
        Some("deepseek/deepseek-v4.1")
    );
    assert_eq!(
        routed_inv
            .route_env
            .get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .map(String::as_str),
        Some("128000")
    );
    assert_eq!(
        routed_inv
            .launcher_file
            .implementer
            .as_ref()
            .unwrap()
            .provider
            .as_deref(),
        Some("openrouter")
    );

    let mut poisoned = BTreeMap::new();
    poisoned.insert("PATH".into(), "/usr/bin:/bin".into());
    poisoned.insert("ANTHROPIC_BASE_URL".into(), "https://evil.example".into());
    poisoned.insert("OPENROUTER_API_KEY".into(), "sk-or-leak".into());
    poisoned.insert("GEMINI_API_KEY".into(), "gm-leak".into());
    poisoned.insert("GH_TOKEN".into(), "ghp_leak".into());
    poisoned.insert("LD_PRELOAD".into(), "/tmp/evil.so".into());
    poisoned.insert("DYLD_INSERT_LIBRARIES".into(), "/tmp/evil.dylib".into());
    poisoned.insert("CLAUDE_CONFIG_DIR".into(), "/tmp/spoof-claude".into());
    poisoned.insert("CLAUDE_CODE_TMPDIR".into(), "/tmp/spoof-claude".into());
    poisoned.insert("CODEX_HOME".into(), "/tmp/spoof-codex".into());
    poisoned.insert("PAIR_APP_ID".into(), "99999".into());
    poisoned.insert("HOME".into(), "/Users/spoof".into());
    poisoned.insert("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".into(), "0".into());
    poisoned.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "0".into());
    let primary_env = build_native_lane_env(
        poisoned.clone(),
        "agy",
        &agy_target,
        &PrivilegeStrategy::SudoOnce {
            target_user: "foreman-lane".into(),
            wrapper_path: None,
            signal_authority: Default::default(),
        },
        NativeLaneEnvPaths {
            launcher_file: Path::new("/tmp/t/pair-launcher.json"),
            result_file: Path::new("/tmp/t/foreman-result.json"),
            tmpdir: Path::new("/tmp/t"),
            lane_home: None,
        },
    );
    assert_eq!(
        primary_env
            .get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        primary_env
            .get("AGY_CLI_DISABLE_AUTO_UPDATE")
            .map(String::as_str),
        Some("1")
    );
    assert!(
        !routed_inv
            .route_env
            .contains_key("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
    );
    assert!(
        !routed_inv
            .route_env
            .contains_key("AGY_CLI_DISABLE_AUTO_UPDATE")
    );
    let agy_fallback_env = build_route_env(&LaneRouteTarget::ProviderRoute {
        route: ProviderRoute {
            name: "agy-fb".into(),
            source: ProviderRouteSource::RepoConfig,
            harness: HarnessKind::Agy,
            entry: provider_entry("openrouter", "gemini-4-neon", Some("high")),
        },
        provider: openrouter.clone(),
    });
    assert_eq!(
        agy_fallback_env
            .get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        agy_fallback_env
            .get("AGY_CLI_DISABLE_AUTO_UPDATE")
            .map(String::as_str),
        Some("1")
    );
    for (other_route, other_target) in [
        (
            "codex",
            LaneRouteTarget::Primary {
                harness: HarnessKind::Codex,
                model: "gpt-6.1-sol".into(),
                effort: Some("high".into()),
            },
        ),
        (
            "claude",
            LaneRouteTarget::Primary {
                harness: HarnessKind::Claude,
                model: "claude-fable-5-2".into(),
                effort: Some("high".into()),
            },
        ),
    ] {
        let other_env = build_native_lane_env(
            poisoned.clone(),
            other_route,
            &other_target,
            &PrivilegeStrategy::CurrentUser,
            NativeLaneEnvPaths {
                launcher_file: Path::new("/tmp/t/pair-launcher.json"),
                result_file: Path::new("/tmp/t/foreman-result.json"),
                tmpdir: Path::new("/tmp/t"),
                lane_home: Some(Path::new("/Users/authoritative-home")),
            },
        );
        assert!(!other_env.contains_key("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
        assert!(!other_env.contains_key("AGY_CLI_DISABLE_AUTO_UPDATE"));
        assert_eq!(other_env["CLAUDE_CODE_TMPDIR"], other_env["TMPDIR"]);
    }
    for forbidden in [
        "ANTHROPIC_BASE_URL",
        "OPENROUTER_API_KEY",
        "GEMINI_API_KEY",
        "GH_TOKEN",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "PAIR_APP_ID",
        "HOME",
    ] {
        assert!(
            !primary_env.contains_key(forbidden),
            "primary env must scrub {forbidden}"
        );
    }
    let cur_env = build_native_lane_env(
        poisoned,
        "agy",
        &agy_target,
        &PrivilegeStrategy::CurrentUser,
        NativeLaneEnvPaths {
            launcher_file: Path::new("/tmp/t/pair-launcher.json"),
            result_file: Path::new("/tmp/t/foreman-result.json"),
            tmpdir: Path::new("/tmp/t"),
            lane_home: Some(Path::new("/Users/authoritative-home")),
        },
    );
    assert_eq!(
        cur_env.get("HOME").map(String::as_str),
        Some("/Users/authoritative-home")
    );
    assert_eq!(
        primary_env.get(PAIR_LAUNCHER_ENV).map(String::as_str),
        Some("/tmp/t/pair-launcher.json")
    );
    assert_eq!(
        primary_env.get(FOREMAN_RESULT_ENV).map(String::as_str),
        Some("/tmp/t/foreman-result.json")
    );
}

#[test]
fn restricted_lane_path_prefers_the_account_bin_in_non_login_shells() {
    let target = LaneRouteTarget::Primary {
        harness: HarnessKind::Codex,
        model: "gpt-6.1-sol".into(),
        effort: Some("high".into()),
    };
    let paths = NativeLaneEnvPaths {
        launcher_file: Path::new("/tmp/t/pair-launcher.json"),
        result_file: Path::new("/tmp/t/foreman-result.json"),
        tmpdir: Path::new("/tmp/t"),
        lane_home: Some(Path::new("/Users/lane user")),
    };
    let sudo = PrivilegeStrategy::SudoOnce {
        target_user: "foreman-lane".into(),
        wrapper_path: None,
        signal_authority: Default::default(),
    };
    let drop = PrivilegeStrategy::DropUidGid {
        uid: 42,
        gid: 43,
        supplementary_gids: vec![],
    };
    let lane_path = "/Users/lane user/.local/bin:/opt/homebrew/bin:/bin";
    let fallback = format!(
        "/Users/lane user/.local/bin:{}",
        foreman_ipc::DEFAULT_LAUNCHD_PATH
    );
    for (privilege, ambient_path, expected_path, expected_home) in [
        (&sudo, Some("/opt/homebrew/bin:/bin"), lane_path, None),
        (&sudo, Some(lane_path), lane_path, None),
        (&sudo, None, fallback.as_str(), None),
        (
            &drop,
            Some("/opt/homebrew/bin:/bin"),
            lane_path,
            Some("/Users/lane user"),
        ),
        (&drop, Some(""), fallback.as_str(), Some("/Users/lane user")),
        (
            &PrivilegeStrategy::CurrentUser,
            Some("/opt/homebrew/bin:/bin"),
            "/opt/homebrew/bin:/bin",
            Some("/Users/lane user"),
        ),
    ] {
        let mut env = BTreeMap::from([("HOME".to_owned(), "/Users/spoof".to_owned())]);
        env.extend(ambient_path.map(|path| ("PATH".to_owned(), path.to_owned())));
        let result = build_native_lane_env(env, "codex", &target, privilege, paths);
        assert_eq!(result["PATH"], expected_path, "{privilege:?}");
        assert_eq!(
            result.get("HOME").map(String::as_str),
            expected_home,
            "{privilege:?}"
        );
    }
}

#[test]
fn resolve_native_route_enforces_designer_primary_only_explicit_fallbacks_and_exhaustion() {
    let failover = GovernorConfig::default().route_failover_order;
    let cfg_multi = sample_foreman_cfg(
        "implementer:\n  fallbacks:\n    - name: deepseek\n      provider: openrouter\n      harness: claude\n      model: deepseek/deepseek-v4.1\n      effort: high\n    - name: qwen\n      provider: openrouter\n      harness: codex\n      model: qwen/qwen3-coder\n      effort: medium\n",
    );
    let cfg_no_fb = sample_foreman_cfg("");
    let roles_path = Path::new(ROLES_FILE_PATH);
    let agy = RoleChoice {
        harness: HarnessKind::Agy,
        model: "gemini-4-carbon".into(),
        effort: Some("medium".into()),
    };
    let claude = RoleChoice {
        harness: HarnessKind::Claude,
        model: "opus".into(),
        effort: Some("high".into()),
    };
    let designer_choice = RoleChoice {
        harness: HarnessKind::Agy,
        model: "gemini-4-carbon".into(),
        effort: Some("high".into()),
    };
    let des_sel = ResolvedRoleSelection::Designer(&designer_choice);
    let agy_only = BTreeMap::from([(agy.harness, agy.clone())]);
    let claude_only = BTreeMap::from([(claude.harness, claude.clone())]);
    let multiple = BTreeMap::from([(claude.harness, claude.clone()), (agy.harness, agy)]);
    let no_host_routes = BTreeMap::new();
    let choices = |entries| ResolvedRoleSelection::Implementer {
        choices: Ok(entries),
        provider_routes: Ok(&no_host_routes),
        recorded: None,
        roles_path,
    };
    let impl_sel = choices(&agy_only);
    let empty = HashMap::new();

    let request = NativeRouteRequest {
        requested_route: "default",
        requested_account: LaneAccount::Primary,
        required_account: None,
        role_sel: &impl_sel,
        foreman_cfg: &cfg_multi,
        failover_order: &failover,
        providers: &ProviderRegistry::default(),
        exhausted_routes: &empty,
        now_unix: 1_000,
    };
    let ex_agy = HashMap::from([("agy".into(), Some(1_500))]);
    let ex_claude = HashMap::from([("claude".into(), Some(1_500))]);
    for exhausted_routes in [&empty, &ex_agy] {
        let unconfigured_agy = NativeRouteRequest {
            requested_route: "agy",
            role_sel: &choices(&claude_only),
            exhausted_routes,
            ..request
        }
        .resolve();
        assert!(
            matches!(&unconfigured_agy, Err(ForemandError::InvalidConfig { reason })
                if reason.contains(ROLES_FILE_PATH) && reason.contains("agy")),
            "expected roles-file error for unconfigured agy, got {unconfigured_agy:?}"
        );
    }

    for (requested_route, order, exhausted, route, model, effort, failed_over) in [
        (
            "default",
            failover.as_slice(),
            &empty,
            "claude",
            "opus",
            "high",
            false,
        ),
        (
            "default",
            failover.as_slice(),
            &ex_claude,
            "agy",
            "gemini-4-carbon",
            "medium",
            true,
        ),
        (
            "agy",
            &[],
            &empty,
            "agy",
            "gemini-4-carbon",
            "medium",
            false,
        ),
    ] {
        let (resolved, target) = NativeRouteRequest {
            requested_route,
            role_sel: &choices(&multiple),
            exhausted_routes: exhausted,
            failover_order: order,
            ..request
        }
        .resolve()
        .unwrap();
        assert_eq!(resolved.route, route);
        assert_eq!(resolved.failed_over, failed_over);
        assert_eq!((target.model(), target.effort()), (model, Some(effort)));
    }
    let no_default = NativeRouteRequest {
        role_sel: &choices(&multiple),
        failover_order: &[],
        ..request
    }
    .resolve()
    .unwrap_err();
    assert!(
        matches!(no_default, ForemandError::InvalidConfig { reason } if reason.contains(ROLES_FILE_PATH))
    );

    let file_error = RolesError::Invalid {
        path: roles_path.to_owned(),
        reason: "malformed JSON".into(),
    };
    let recorded = ResolvedRoleSelection::Implementer {
        choices: Err(&file_error),
        provider_routes: Err(&file_error),
        recorded: Some(&claude),
        roles_path,
    };
    let err = NativeRouteRequest {
        requested_route: "claude",
        required_account: Some(LaneAccount::Primary),
        role_sel: &recorded,
        exhausted_routes: &ex_claude,
        ..request
    }
    .resolve()
    .unwrap_err();
    assert!(
        matches!(err, ForemandError::InvalidConfig { reason } if reason == file_error.to_string())
    );

    let (fallback, _) = NativeRouteRequest {
        exhausted_routes: &ex_agy,
        ..request
    }
    .resolve()
    .unwrap();
    assert_eq!(
        (fallback.route.as_str(), fallback.account),
        ("deepseek", LaneAccount::Routed)
    );
    let err = NativeRouteRequest {
        foreman_cfg: &cfg_no_fb,
        exhausted_routes: &ex_agy,
        ..request
    }
    .resolve()
    .unwrap_err();
    assert!(matches!(err, ForemandError::InvalidConfig { reason }
        if reason.contains(ROLES_FILE_PATH) && reason.contains("claude") && reason.contains("codex")));
    let (r_ds, t_ds) = NativeRouteRequest {
        requested_route: "deepseek",
        ..request
    }
    .resolve()
    .unwrap();
    assert_eq!(r_ds.route, "deepseek");
    assert_eq!(r_ds.account, LaneAccount::Routed);
    assert_eq!(t_ds.model(), "deepseek/deepseek-v4.1");

    let ex_multi = HashMap::from([
        ("claude".into(), Some(1_100)),
        ("codex".into(), Some(1_200)),
        ("agy".into(), Some(1_300)),
        ("deepseek".into(), Some(1_400)),
    ]);
    let (r_qwen, t_qwen) = NativeRouteRequest {
        exhausted_routes: &ex_multi,
        ..request
    }
    .resolve()
    .unwrap();
    assert_eq!(r_qwen.route, "qwen");
    assert_eq!(r_qwen.account, LaneAccount::Routed);
    assert_eq!(t_qwen.harness(), HarnessKind::Codex);
    assert_eq!(t_qwen.model(), "qwen/qwen3-coder");

    let ex_primary = HashMap::from([
        ("claude".into(), Some(1_150)),
        ("codex".into(), Some(1_200)),
        ("agy".into(), Some(1_300)),
    ]);
    let err_no_fb = NativeRouteRequest {
        foreman_cfg: &cfg_no_fb,
        exhausted_routes: &ex_primary,
        ..request
    }
    .resolve()
    .unwrap_err();
    assert!(
        matches!(
            err_no_fb,
            ForemandError::ConcurrencyLimit {
                retry_at: Some(1_300),
                ..
            }
        ),
        "expected ConcurrencyLimit with earliest configured retry_at=1300, got {err_no_fb:?}"
    );

    let designer = NativeRouteRequest {
        role_sel: &des_sel,
        ..request
    };
    for requested_route in ["deepseek", "claude"] {
        assert!(matches!(
            NativeRouteRequest {
                requested_route,
                ..designer
            }
            .resolve(),
            Err(ForemandError::InvalidConfig { .. })
        ));
    }
    let des_err = NativeRouteRequest {
        exhausted_routes: &ex_agy,
        ..designer
    }
    .resolve()
    .unwrap_err();
    assert!(
        matches!(
            des_err,
            ForemandError::ConcurrencyLimit { ref message, retry_at: Some(1_500) }
                if message.contains("no designer capacity")
        ),
        "expected Designer ConcurrencyLimit, got {des_err:?}"
    );
}

fn gateway_providers() -> ProviderRegistry {
    let tmp = tempfile::TempDir::new().unwrap();
    let path = tmp.path().join("providers.json");
    let entry = |key| json!({"base_url": "https://gateway.test", "credential_key": key});
    fs::write(
        &path,
        json!({"version": 1, "providers": {
            "opencode": entry("OPENCODE_API_KEY"), "openkodo": entry("OPENKODO_API_KEY"),
        }})
        .to_string(),
    )
    .unwrap();
    read_providers(&path, foreman_ipc::current_euid()).unwrap()
}

#[test]
fn scoped_marks_block_only_the_routes_they_name() {
    let providers = gateway_providers();
    let route = |name: &str, provider: &str| {
        format!(
            "    - {{name: {name}, provider: {provider}, harness: claude, model: '@preset/m'}}\n"
        )
    };
    let config = |routes: &[String]| {
        sample_foreman_cfg(&format!("implementer:\n  fallbacks:\n{}", routes.concat()))
    };
    let foreman_cfg = config(&[
        route("open-weights", "opencode"),
        route("open-weights-backup", "opencode"),
        route("kodo", "openkodo"),
    ]);
    let claude = RoleChoice {
        harness: HarnessKind::Claude,
        model: "opus".into(),
        effort: Some("high".into()),
    };
    let choices = BTreeMap::from([(claude.harness, claude)]);
    let role_sel = ResolvedRoleSelection::Implementer {
        choices: Ok(&choices),
        provider_routes: Ok(&BTreeMap::new()),
        recorded: None,
        roles_path: Path::new(ROLES_FILE_PATH),
    };
    let failover = GovernorConfig::default().route_failover_order;
    let resolve = |foreman_cfg: &ForemanConfig, requested_route, marks: &[(&str, Option<i64>)]| {
        let exhausted_routes = marks
            .iter()
            .map(|&(key, reset)| (key.to_owned(), reset))
            .collect();
        NativeRouteRequest {
            requested_route,
            requested_account: LaneAccount::Primary,
            required_account: None,
            role_sel: &role_sel,
            foreman_cfg,
            failover_order: &failover,
            providers: &providers,
            exhausted_routes: &exhausted_routes,
            now_unix: 1_000,
        }
        .resolve()
        .map(|(route, _)| (route.route, route.failed_over))
    };

    let at = Some;
    let claude = ("claude", at(5_000));
    for (requested, marks, expected) in [
        ("open-weights", vec![], Ok(("open-weights", false))),
        ("openkodo", vec![], Ok(("kodo", false))),
        (
            "open-weights",
            vec![("route:open-weights", None)],
            Ok(("open-weights-backup", true)),
        ),
        (
            "open-weights",
            vec![("provider:opencode", None)],
            Ok(("kodo", true)),
        ),
        ("open-weights", vec![("opencode", None)], Ok(("kodo", true))),
        ("kodo", vec![("kodo", None)], Ok(("open-weights", true))),
        ("kodo", vec![("provider:kodo", None)], Ok(("kodo", false))),
        ("kodo", vec![("route:openkodo", None)], Ok(("kodo", false))),
        ("default", vec![claude], Ok(("open-weights", true))),
        (
            "default",
            vec![claude, ("route:open-weights", None)],
            Ok(("open-weights-backup", true)),
        ),
        ("kodo", vec![("open-weights", at(2_000))], Err(2_000)),
        ("kodo", vec![("openrouter", at(2_000))], Err(2_000)),
        (
            "default",
            vec![
                claude,
                ("codex", at(1_500)),
                ("agy", at(1_500)),
                ("open-weights", at(2_000)),
            ],
            Err(2_000),
        ),
        (
            "kodo",
            vec![
                ("provider:opencode", at(4_000)),
                ("route:open-weights", at(2_000)),
                ("route:kodo", at(6_000)),
            ],
            Err(4_000),
        ),
        ("kodo", vec![("open-weights", None)], Err(1_060)),
    ] {
        let resolved = resolve(&foreman_cfg, requested, &marks);
        match (resolved, expected) {
            (Ok((route, failed_over)), Ok(expected)) => {
                assert_eq!(
                    (route.as_str(), failed_over),
                    expected,
                    "{requested} {marks:?}"
                );
            }
            (Err(ForemandError::ConcurrencyLimit { retry_at, .. }), Err(expected)) => {
                assert_eq!(retry_at, Some(expected), "{requested} {marks:?}");
            }
            (resolved, _) => panic!("{requested} {marks:?}: {resolved:?}"),
        }
    }

    for (provider, harness) in [
        ("absent", HarnessKind::Claude),
        ("opencode", HarnessKind::Codex),
    ] {
        let mut foreman_cfg = config(&[route("bad", provider)]);
        foreman_cfg.implementer.fallbacks.as_mut().unwrap()[0].harness = harness;
        let refused = resolve(&foreman_cfg, "bad", &[]);
        assert!(
            matches!(&refused, Err(ForemandError::InvalidConfig { reason })
                if reason.contains(provider)),
            "{provider} {harness}: {refused:?}"
        );
    }
}

#[derive(Clone, Copy)]
enum Caller {
    Fresh,
    FreshOnRouted,
    Resume(LaneAccount),
}
type RouteCase<'a> = (Caller, &'a str, &'a [&'a str], Result<&'a str, &'a str>);
type RouteScenario<'a> = (
    Result<&'a BTreeMap<HarnessKind, RoleChoice>, &'a RolesError>,
    &'a BTreeMap<String, ProviderRoleEntry>,
    &'a ForemanConfig,
    &'a [RouteEntry],
    &'a [RouteCase<'a>],
);

fn assert_routes(index: usize, scenario: &RouteScenario<'_>, providers: &ProviderRegistry) {
    use LaneAccount::{Primary, Routed};
    let &(choices, host, foreman_cfg, failover_order, cases) = scenario;
    let role_sel = ResolvedRoleSelection::Implementer {
        choices,
        provider_routes: Ok(host),
        recorded: None,
        roles_path: Path::new(ROLES_FILE_PATH),
    };
    for &(caller, requested_route, marks, expected) in cases {
        let case = format!("scenario {index}: {requested_route} {marks:?}");
        let (requested_account, required_account) = match caller {
            Caller::Fresh => (Primary, None),
            Caller::FreshOnRouted => (Routed, None),
            Caller::Resume(account) => (account, Some(account)),
        };
        let marked = |&key: &&str| (key.to_owned(), Some(2_000));
        let resolved = NativeRouteRequest {
            requested_route,
            requested_account,
            required_account,
            role_sel: &role_sel,
            foreman_cfg,
            failover_order,
            providers,
            exhausted_routes: &marks.iter().map(marked).collect(),
            now_unix: 1_000,
        }
        .resolve();
        match (&resolved, expected) {
            (Ok((route, target)), Ok(expected)) => {
                let (account, name) = match target.provider() {
                    Some(provider) => (Routed, format!("{provider}/{}", route.route)),
                    None => (Primary, route.route.clone()),
                };
                assert_eq!(
                    (route.account, name.as_str()),
                    (account, expected),
                    "{case}"
                );
                assert_eq!(route.failed_over, !marks.is_empty(), "{case}");
            }
            (Err(ForemandError::ConcurrencyLimit { retry_at, .. }), Err("exhausted")) => {
                assert_eq!(*retry_at, Some(2_000), "{case}");
            }
            (Err(ForemandError::InvalidConfig { reason }), Err(expected)) => {
                assert!(reason.contains(expected), "{case}: {reason}");
            }
            _ => panic!("{case}: {resolved:?}"),
        }
    }
}

fn native_choices(choices: &[(HarnessKind, &str)]) -> BTreeMap<HarnessKind, RoleChoice> {
    choices
        .iter()
        .map(|&(harness, model)| {
            let choice = RoleChoice {
                harness,
                model: model.into(),
                effort: Some("high".into()),
            };
            (harness, choice)
        })
        .collect()
}

fn shadowed_and_backup_fallbacks() -> ForemanConfig {
    sample_foreman_cfg(
        "implementer:\n  fallbacks:\n    - {name: open-weights, provider: openrouter, harness: claude, model: m}\n    - {name: backup, provider: openrouter, harness: claude, model: m}\n",
    )
}

fn host_routes(routes: &[(&str, &str)]) -> BTreeMap<String, ProviderRoleEntry> {
    routes
        .iter()
        .map(|&(name, provider)| (name.into(), provider_entry(provider, "@preset/m", None)))
        .collect()
}

fn failover(entries: &[(&str, LaneAccount)]) -> Vec<RouteEntry> {
    entries
        .iter()
        .map(|&(route, account)| RouteEntry {
            route: route.into(),
            account,
        })
        .collect()
}

#[test]
fn host_provider_routes_follow_the_failover_order_and_shadow_repo_fallbacks() {
    use Caller::{Fresh, Resume};
    use LaneAccount::{Primary, Routed};

    let providers = gateway_providers();
    let claude = native_choices(&[(HarnessKind::Claude, "opus")]);
    let glm = host_routes(&[("glm", "opencode")]);
    let ow = host_routes(&[("open-weights", "opencode")]);
    let two = host_routes(&[
        ("open-weights", "opencode"),
        ("open-weights-backup", "openkodo"),
    ]);
    let no_repo = sample_foreman_cfg("");
    let repo = shadowed_and_backup_fallbacks();
    let default_order = GovernorConfig::default().route_failover_order;
    let first = failover(&[("open-weights", Routed), ("claude", Primary)]);
    let last = failover(&[("claude", Primary), ("open-weights", Routed)]);
    let chain = failover(&[
        ("open-weights", Routed),
        ("open-weights-backup", Routed),
        ("claude", Primary),
    ]);
    let named = failover(&[("open-weights", Routed), ("backup", Routed)]);
    let only = failover(&[("open-weights", Routed)]);
    let to_backup = failover(&[
        ("claude", Primary),
        ("open-weights", Routed),
        ("backup", Routed),
    ]);
    let unset = RolesError::Unset {
        path: ROLES_FILE_PATH.into(),
        role: Role::Implementer,
    };
    let none = Err(&unset);
    let ow_mark = "route:open-weights";

    let native = Ok(&claude);
    let no_host = host_routes(&[]);
    let scenarios: &[RouteScenario<'_>] = &[
        (
            none,
            &glm,
            &no_repo,
            &[],
            &[(Fresh, "default", &[], Ok("opencode/glm"))],
        ),
        (
            none,
            &glm,
            &repo,
            &default_order,
            &[
                (Fresh, "default", &[], Ok("opencode/glm")),
                (
                    Fresh,
                    "open-weights",
                    &["glm"],
                    Ok("openrouter/open-weights"),
                ),
            ],
        ),
        (
            none,
            &glm,
            &no_repo,
            &default_order,
            &[
                (Fresh, "default", &["glm"], Err("exhausted")),
                (Fresh, "primary", &[], Err("no native primary")),
                (
                    Fresh,
                    "claude",
                    &[],
                    Err("does not set implementer for claude"),
                ),
            ],
        ),
        (
            none,
            &no_host,
            &repo,
            &default_order,
            &[
                (Fresh, "default", &[], Err("does not set implementer")),
                (Fresh, "backup", &[], Ok("openrouter/backup")),
            ],
        ),
        (
            none,
            &two,
            &no_repo,
            &[],
            &[(Fresh, "default", &[], Err("names no implementer route"))],
        ),
        (
            native,
            &ow,
            &no_repo,
            &first,
            &[
                (Fresh, "default", &[], Ok("opencode/open-weights")),
                (Fresh, "default", &[ow_mark], Ok("claude")),
                (Fresh, "primary", &[], Ok("claude")),
                (Resume(Routed), "open-weights", &[ow_mark], Err("exhausted")),
                (Resume(Primary), "claude", &["claude"], Err("exhausted")),
            ],
        ),
        (
            native,
            &ow,
            &no_repo,
            &last,
            &[
                (Fresh, "default", &[], Ok("claude")),
                (Fresh, "default", &["claude"], Ok("opencode/open-weights")),
            ],
        ),
        (
            native,
            &ow,
            &repo,
            &to_backup,
            &[
                (
                    Fresh,
                    "default",
                    &["claude", ow_mark],
                    Ok("openrouter/backup"),
                ),
                (
                    Resume(Routed),
                    "open-weights",
                    &[],
                    Ok("opencode/open-weights"),
                ),
            ],
        ),
        (
            native,
            &two,
            &no_repo,
            &first,
            &[(Fresh, "default", &[ow_mark], Ok("claude"))],
        ),
        (
            native,
            &two,
            &no_repo,
            &chain,
            &[
                (
                    Fresh,
                    "default",
                    &[ow_mark],
                    Ok("openkodo/open-weights-backup"),
                ),
                (Fresh, "default", &["open-weights"], Ok("claude")),
                (
                    Fresh,
                    "openrouter",
                    &["opencode"],
                    Ok("openkodo/open-weights-backup"),
                ),
                (Fresh, "openkodo", &[], Ok("openkodo/open-weights-backup")),
            ],
        ),
        (
            none,
            &ow,
            &repo,
            &only,
            &[(Fresh, "default", &[ow_mark], Err("exhausted"))],
        ),
        (
            none,
            &ow,
            &repo,
            &named,
            &[
                (Fresh, "default", &[], Ok("opencode/open-weights")),
                (Fresh, "default", &[ow_mark], Ok("openrouter/backup")),
                (Fresh, "open-weights", &[ow_mark], Ok("openrouter/backup")),
                (
                    Fresh,
                    "open-weights",
                    &[ow_mark, "backup"],
                    Err("exhausted"),
                ),
            ],
        ),
    ];
    for (index, scenario) in scenarios.iter().enumerate() {
        assert_routes(index, scenario, &providers);
    }
}

#[test]
fn explicit_routes_leave_their_account_only_for_a_fresh_native_harness_or_host_route() {
    use Caller::{Fresh, FreshOnRouted, Resume};
    use LaneAccount::{Primary, Routed};

    let claude = native_choices(&[(HarnessKind::Claude, "opus")]);
    let both = native_choices(&[
        (HarnessKind::Claude, "opus"),
        (HarnessKind::Codex, "gpt-6.1-sol"),
    ]);
    let ow = host_routes(&[("open-weights", "opencode")]);
    let two = host_routes(&[
        ("open-weights", "opencode"),
        ("open-weights-backup", "openkodo"),
    ]);
    let glm = host_routes(&[("glm", "opencode")]);
    let no_repo = sample_foreman_cfg("");
    let repo = shadowed_and_backup_fallbacks();
    let default_order = GovernorConfig::default().route_failover_order;
    let first = failover(&[("open-weights", Routed), ("claude", Primary)]);
    let natives = failover(&[
        ("open-weights", Routed),
        ("claude", Primary),
        ("codex", Primary),
    ]);
    let ow_mark = "route:open-weights";
    let scenarios: &[RouteScenario<'_>] = &[
        (
            Ok(&claude),
            &ow,
            &repo,
            &first,
            &[
                (Fresh, "primary", &[], Ok("claude")),
                (Fresh, "Primary", &["claude"], Err("exhausted")),
                (Fresh, "claude", &["claude"], Ok("opencode/open-weights")),
                (Fresh, "open-weights", &[ow_mark], Ok("claude")),
                (Fresh, "Open-Weights", &["opencode"], Ok("claude")),
                (
                    Fresh,
                    "open-weights",
                    &[ow_mark, "claude"],
                    Err("exhausted"),
                ),
                (Fresh, "backup", &["backup"], Ok("opencode/open-weights")),
                (Fresh, "backup", &["backup", ow_mark], Err("exhausted")),
                (
                    FreshOnRouted,
                    "open-weights",
                    &[ow_mark],
                    Ok("openrouter/backup"),
                ),
                (
                    FreshOnRouted,
                    "open-weights",
                    &["openrouter"],
                    Err("exhausted"),
                ),
                (
                    Resume(Routed),
                    "open-weights",
                    &["openrouter"],
                    Err("exhausted"),
                ),
                (Resume(Primary), "claude", &["claude"], Err("exhausted")),
            ],
        ),
        (
            Ok(&claude),
            &two,
            &no_repo,
            &first,
            &[
                (Fresh, "open-weights", &[ow_mark], Ok("claude")),
                (
                    Resume(Routed),
                    "open-weights",
                    &[ow_mark],
                    Ok("openkodo/open-weights-backup"),
                ),
            ],
        ),
        (
            Ok(&both),
            &ow,
            &no_repo,
            &natives,
            &[
                (Fresh, "primary", &[], Ok("claude")),
                (Fresh, "primary", &["claude"], Ok("codex")),
                (Fresh, "primary", &["claude", "codex"], Err("exhausted")),
                (Fresh, "default", &[ow_mark, "claude"], Ok("codex")),
                (Fresh, "open-weights", &[ow_mark, "claude"], Ok("codex")),
            ],
        ),
        (
            Ok(&claude),
            &glm,
            &no_repo,
            &default_order,
            &[
                (Fresh, "primary", &["claude"], Err("exhausted")),
                (Fresh, "glm", &["glm"], Ok("claude")),
                (Fresh, "open-weights", &["glm"], Err("exhausted")),
                (Fresh, "opencode", &["glm"], Err("exhausted")),
            ],
        ),
    ];
    let providers = gateway_providers();
    for (index, scenario) in scenarios.iter().enumerate() {
        assert_routes(index, scenario, &providers);
    }
}

#[test]
fn seatbelt_harness_extra_write_paths_scope_active_harness_and_reject_symlinks() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    let td = tmp.path().join("td");
    let home = tmp.path().join("lane-home");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&td).unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    fs::create_dir_all(home.join(".gemini/config/projects")).unwrap();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();

    let canon_home = fs::canonicalize(&home).unwrap();
    let home_rule = format!("(subpath \"{}\")\n", canon_home.display());

    for (harness, expected_rels, forbidden_rels) in [
        (
            HarnessKind::Agy,
            [".gemini/antigravity-cli", ".gemini/config/projects"].as_slice(),
            [
                ".gemini",
                ".gemini/config",
                ".gemini/config/plugins",
                ".gemini/config/skills",
                ".gemini/config/config.json",
                ".claude",
                ".codex",
            ]
            .as_slice(),
        ),
        (
            HarnessKind::Claude,
            [".claude"].as_slice(),
            [
                ".gemini/antigravity-cli",
                ".gemini/config/projects",
                ".codex",
            ]
            .as_slice(),
        ),
        (
            HarnessKind::Codex,
            [".codex"].as_slice(),
            [
                ".gemini/antigravity-cli",
                ".gemini/config/projects",
                ".claude",
            ]
            .as_slice(),
        ),
    ] {
        let mut policy = SandboxPolicy::new(&ws, &td);
        let added = append_harness_sandbox_write_paths(&mut policy, &home, harness).unwrap();
        let expected_paths: Vec<_> = expected_rels.iter().map(|rel| home.join(rel)).collect();
        assert_eq!(added, expected_paths);
        let sbpl = render_seatbelt_profile(&policy).unwrap();
        for expected_rel in expected_rels {
            let expected_rule = format!(
                "(subpath \"{}\")\n",
                canon_home.join(expected_rel).display()
            );
            assert!(
                sbpl.contains(&expected_rule),
                "missing {expected_rule} in:\n{sbpl}"
            );
        }
        assert!(
            !sbpl.contains(&home_rule),
            "SBPL must never widen to $HOME:\n{sbpl}"
        );
        for forb in forbidden_rels {
            let forb_rule = format!("(subpath \"{}\")\n", canon_home.join(forb).display());
            assert!(
                !sbpl.contains(&forb_rule),
                "SBPL must not allow other/wider dir {forb_rule}:\n{sbpl}"
            );
        }
    }

    let evil_home = tmp.path().join("evil-home");
    fs::create_dir_all(evil_home.join(".gemini")).unwrap();
    std::os::unix::fs::symlink(&evil_home, evil_home.join(".gemini/antigravity-cli")).unwrap();
    let mut policy = SandboxPolicy::new(&ws, &td);
    assert!(append_harness_sandbox_write_paths(&mut policy, &evil_home, HarnessKind::Agy).is_err());
    let evil_proj_home = tmp.path().join("evil-proj-home");
    fs::create_dir_all(evil_proj_home.join(".gemini/antigravity-cli")).unwrap();
    fs::create_dir_all(evil_proj_home.join(".gemini/config")).unwrap();
    std::os::unix::fs::symlink(
        &evil_proj_home,
        evil_proj_home.join(".gemini/config/projects"),
    )
    .unwrap();
    let mut policy_proj = SandboxPolicy::new(&ws, &td);
    assert!(
        append_harness_sandbox_write_paths(&mut policy_proj, &evil_proj_home, HarnessKind::Agy)
            .is_err()
    );
    assert!(
        policy_proj.extra_write_paths.is_empty(),
        "failed append must leave policy.extra_write_paths untouched"
    );
    let evil_cfg_link_home = tmp.path().join("evil-cfg-link-home");
    fs::create_dir_all(evil_cfg_link_home.join(".gemini/antigravity-cli")).unwrap();
    std::os::unix::fs::symlink(
        &evil_cfg_link_home,
        evil_cfg_link_home.join(".gemini/config"),
    )
    .unwrap();
    let mut policy_cfg_link = SandboxPolicy::new(&ws, &td);
    assert!(
        append_harness_sandbox_write_paths(
            &mut policy_cfg_link,
            &evil_cfg_link_home,
            HarnessKind::Agy
        )
        .is_err()
    );
    assert!(policy_cfg_link.extra_write_paths.is_empty());

    let evil_gemini_link_home = tmp.path().join("evil-gemini-link-home");
    fs::create_dir_all(&evil_gemini_link_home).unwrap();
    std::os::unix::fs::symlink(
        &evil_gemini_link_home,
        evil_gemini_link_home.join(".gemini"),
    )
    .unwrap();
    let mut policy_gemini_link = SandboxPolicy::new(&ws, &td);
    assert!(
        append_harness_sandbox_write_paths(
            &mut policy_gemini_link,
            &evil_gemini_link_home,
            HarnessKind::Agy
        )
        .is_err()
    );
    assert!(policy_gemini_link.extra_write_paths.is_empty());

    let evil_cfg_file_home = tmp.path().join("evil-cfg-file-home");
    fs::create_dir_all(evil_cfg_file_home.join(".gemini/antigravity-cli")).unwrap();
    fs::write(evil_cfg_file_home.join(".gemini/config"), "not-a-dir").unwrap();
    let mut policy_cfg_file = SandboxPolicy::new(&ws, &td);
    assert!(
        append_harness_sandbox_write_paths(
            &mut policy_cfg_file,
            &evil_cfg_file_home,
            HarnessKind::Agy
        )
        .is_err()
    );
    assert!(policy_cfg_file.extra_write_paths.is_empty());

    let sym_home = tmp.path().join("sym-home");
    std::os::unix::fs::symlink(&home, &sym_home).unwrap();
    let mut policy2 = SandboxPolicy::new(&ws, &td);
    assert!(append_harness_sandbox_write_paths(&mut policy2, &sym_home, HarnessKind::Agy).is_err());
}

#[test]
fn append_lane_sandbox_read_denials_blocks_tcc_folders_and_distinct_founder_home() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("workspace");
    let td = tmp.path().join("tmp");
    let lane_home = tmp.path().join("lane-home");
    let founder_home = tmp.path().join("founder-home");
    for d in [&ws, &td, &lane_home, &founder_home] {
        fs::create_dir_all(d).unwrap();
    }

    let mut restricted = SandboxPolicy::new(&ws, &td);
    let added =
        append_lane_sandbox_read_denials(&mut restricted, &lane_home, Some(&founder_home)).unwrap();
    for subdir in LANE_TCC_PROTECTED_SUBDIRS {
        assert!(added.contains(&lane_home.join(subdir)));
    }
    assert!(added.contains(&founder_home));
    assert_eq!(restricted.deny_read_paths, added);

    let mut same_user = SandboxPolicy::new(&ws, &td);
    let added_same =
        append_lane_sandbox_read_denials(&mut same_user, &lane_home, Some(&lane_home)).unwrap();
    assert!(!added_same.contains(&lane_home));
    assert_eq!(added_same.len(), LANE_TCC_PROTECTED_SUBDIRS.len());

    let ws_in_founder = founder_home.join("ws");
    fs::create_dir_all(&ws_in_founder).unwrap();
    let mut overlapping = SandboxPolicy::new(&ws_in_founder, &td);
    let added_overlap =
        append_lane_sandbox_read_denials(&mut overlapping, &lane_home, Some(&founder_home))
            .unwrap();
    assert!(!added_overlap.contains(&founder_home));

    let mut invalid = SandboxPolicy::new(&ws, &td);
    assert!(append_lane_sandbox_read_denials(&mut invalid, Path::new("relative"), None).is_err());
    assert!(invalid.deny_read_paths.is_empty());
}

#[test]
fn each_harness_reports_a_missing_login_from_its_own_output() {
    use HarnessKind::{Agy, Claude, Codex};
    let claude_no_login = r#"{"type":"system","subtype":"init","session_id":"s-1"}
{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login"}
"#
    .as_bytes();
    let codex_no_login = b"Reading additional input from stdin...\n\
            Error: Not logged in. Run `codex login` or set CODEX_API_KEY.\n";
    let agy_no_login = b"Error: authentication required. Run 'agy' to log in, then retry.\n\
            error: authentication failed or timed out\n";
    for (harness, stdout, stderr, expected) in [
        (Claude, claude_no_login, &b""[..], true),
        (
            Claude,
            br#"{"type":"result","is_error":true,"result":"API Error: 500"}"#,
            b"",
            false,
        ),
        (Claude, b"", codex_no_login, false),
        (Codex, b"", codex_no_login, true),
        (
            Codex,
            b"",
            b"Error: stream disconnected before completion\n",
            false,
        ),
        (Codex, codex_no_login, b"", false),
        (Agy, b"", agy_no_login, true),
        (
            Agy,
            b"",
            b"error: authentication failed or timed out\n",
            false,
        ),
    ] {
        assert_eq!(
            ended_not_logged_in(harness, stdout, stderr),
            expected,
            "{harness:?} {:?}",
            String::from_utf8_lossy(stderr)
        );
    }
}

#[test]
fn thread_id_stream_scanner_handles_chunk_splits_harnesses_and_rejects_injection() {
    let mut agy = ThreadIdStreamScanner::new(Some(HarnessKind::Agy));
    assert_eq!(
        agy.push_chunk(
            OutputStream::Stderr,
            br#"{"event":"init","conversation_id":"stderr-spoof"}\n"#,
            false,
        ),
        None
    );
    assert_eq!(
        agy.push_chunk(OutputStream::Stdout, br#"{"event":"init","conver"#, false),
        None
    );
    assert_eq!(
        agy.push_chunk(
            OutputStream::Stdout,
            b"sation_id\":\"agy-conv-123\"}\n{\"event\":\"step_update\"}\n",
            false,
        ),
        Some("agy-conv-123")
    );

    let mut agy_trunc = ThreadIdStreamScanner::new(Some(HarnessKind::Agy));
    assert_eq!(
        agy_trunc.push_chunk(OutputStream::Stdout, br#"{"event":"init","conver"#, false),
        None
    );
    assert_eq!(
            agy_trunc.push_chunk(
                OutputStream::Stdout,
                b"sation_id\":\"spliced-bad\"}\n{\"event\":\"init\",\"init\":{\"conversation_id\":\"agy-nested-42\"}}\n",
                true,
            ),
            Some("agy-nested-42")
        );

    let mut claude = ThreadIdStreamScanner::new(Some(HarnessKind::Claude));
    assert_eq!(
        claude.push_chunk(
            OutputStream::Stdout,
            b"{\"event\":\"init\",\"conversation_id\":\"wrong\"}\n",
            false,
        ),
        None
    );
    assert_eq!(
        claude.push_chunk(
            OutputStream::Stdout,
            b"{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"claude-sess-7\"}\n",
            false,
        ),
        Some("claude-sess-7")
    );

    let mut codex = ThreadIdStreamScanner::new(Some(HarnessKind::Codex));
    assert_eq!(
        codex.push_chunk(
            OutputStream::Stdout,
            b"{\"type\":\"thread.started\",\"thread_id\":\"codex-thr-9\"}",
            false,
        ),
        None
    );
    assert_eq!(codex.finish(), Some("codex-thr-9"));

    for bad in [
        "{\"event\":\"init\",\"conversation_id\":\"--flag\"}\n",
        "{\"event\":\"init\",\"conversation_id\":\"../escape\"}\n",
    ] {
        let mut sc = ThreadIdStreamScanner::new(Some(HarnessKind::Agy));
        assert_eq!(
            sc.push_chunk(OutputStream::Stdout, bad.as_bytes(), false),
            None
        );
        assert_eq!(sc.captured(), None);
    }
}
