use super::*;
use foreman_runtime::subprocess::SubprocessOutcome;
use foreman_runtime::{
    DirectPipeTransport, RuntimeResult, SessionDescriptor, SessionExecution, SessionHandle,
    SessionProcess, SessionRequest, SessionTransport,
};
use foreman_test_support::{HANG_GUARD, wait_for_condition};

#[tokio::test]
async fn founder_imports_a_commit_from_a_separate_bare_mirror_before_running_checks() {
    let uid = foreman_ipc::current_euid();
    let wrong_owner = uid.wrapping_add(1);
    let mut roles = UidRoleMap::new();
    roles.insert(uid, PeerRole::Founder).unwrap();
    roles.insert(wrong_owner, PeerRole::Founder).unwrap();
    let env = TestEnv::start_with_roles(Arc::new(MockBrowser::default()), uid, 1, 1, roles);
    let source = TempDir::new().unwrap();
    let source_root = source.path().canonicalize().unwrap();
    let mirrors = MirrorManager::new(&source_root);
    let repo = RepoFixture::new("acme/imported");
    let head = repo.commit(&[("README.md", "local mirror fixture\n")], "fixture");
    repo.sync(&mirrors).await;
    let sync = |root: &Path| json!({"repo": "acme/imported", "commit_sha": head, "source_mirror_root": root});
    let params = sync(&source_root);
    env.auth.set_uid(wrong_owner);
    assert_eq!(
        err_code(rpc(&env.sock, "diag.sync_mirror", params.clone()).await).as_deref(),
        Some(ERR_INVALID_PARAMS)
    );
    env.auth.set_uid(uid);
    let alias = source_root.join("alias");
    std::os::unix::fs::symlink(&source_root, &alias).unwrap();
    let src = mirrors.mirror_path(&repo.slug);
    std::os::unix::fs::symlink(&src, src.with_file_name("linked.git")).unwrap();
    let mut linked = params.clone();
    linked["repo"] = json!("acme/linked");
    let mut bad_sha = params.clone();
    bad_sha["commit_sha"] = json!("0".repeat(40));
    let mut unknown = params.clone();
    unknown["founder_uid"] = json!(uid);
    for invalid in [
        sync(&alias),
        sync(Path::new("relative")),
        linked,
        bad_sha,
        unknown,
    ] {
        assert_eq!(
            err_code(rpc(&env.sock, "diag.sync_mirror", invalid).await).as_deref(),
            Some(ERR_INVALID_PARAMS)
        );
    }
    let set_bare = |value| {
        let mut git = TokioCommand::new("git");
        git.arg("--git-dir")
            .arg(&src)
            .args(["config", "core.bare", value]);
        git
    };
    assert!(set_bare("false").status().await.unwrap().success());
    assert_eq!(
        err_code(rpc(&env.sock, "diag.sync_mirror", params.clone()).await).as_deref(),
        Some(ERR_WORKSPACE_ERROR)
    );
    assert!(set_bare("true").status().await.unwrap().success());
    let (a, b) = tokio::join!(
        rpc_ok::<SyncMirrorResponse>(&env.sock, "diag.sync_mirror", params.clone()),
        rpc_ok::<SyncMirrorResponse>(&env.sock, "diag.sync_mirror", params),
    );
    assert_ne!(a.synced, b.synced);
    assert_eq!(
        (a.already_present, b.already_present),
        (!a.synced, !b.synced)
    );
    let response: PrCheckResponse = rpc_ok(&env.sock, "diag.pr_check", json!({
        "repo": "acme/imported", "pr": 7, "commit_sha": head, "job_id": "foremand-pr-check-import",
        "configured": {"config_commit": head, "setup": "none", "budget_minutes": 1, "commands": [["true"]]},
    })).await;
    let facts = response.verification.unwrap();
    assert!(facts.verified && facts.cleanup_ok);
    assert_eq!(
        (facts.conclusion, facts.clean_before, facts.clean_after),
        (Some(PrCheckConclusion::Success), Some(true), Some(true))
    );
    assert_eq!(facts.finished_at.as_deref(), Some("2023-11-14T22:13:20Z"));
    let workspaces = env.ws.workspaces_root().join("acme/imported");
    assert_eq!(fs::read_dir(workspaces).unwrap().count(), 0);
    env.stop().await;
}

#[tokio::test]
async fn configured_pr_checks_install_in_a_clean_checkout_when_a_read_only_seed_exists() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 4, 1);
        let repo = RepoFixture::new("acme/seeded-checks");
        let head = repo.commit(&[
            ("package.json", r#"{"name":"fixture","version":"1.0.0","scripts":{"preinstall":"node setup.cjs"}}"#),
            ("package-lock.json", r#"{"name":"fixture","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fixture","version":"1.0.0"}}}"#),
            (".npmrc", "offline=true\naudit=false\nfund=false\n"),
            (".gitignore", "setup-ran\n"),
            ("setup.cjs", "require('node:fs').writeFileSync('setup-ran', 'yes')"),
        ], "fixture");
        repo.sync(env.ws.mirrors()).await;
        let salt = ManifestEnvSalt::current_platform(&env.svc.config().node_version_salt);
        let hash = compute_dependency_manifest_hash(&repo.repo.work_dir, &salt).unwrap().sha256;
        let seed = env.ws.seed_cache_root().join(hash);
        let modules = seed.join("node_modules");
        fs::create_dir_all(&modules).unwrap();
        let marker = modules.join("seed-proof");
        fs::write(&marker, "offline seed\n").unwrap();
        for (path, mode) in [(&marker, 0o444), (&modules, 0o555), (&seed, 0o555)] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        let command = "const { existsSync } = require('node:fs'); if (existsSync('node_modules/seed-proof') || existsSync('setup-ran') !== (process.argv[1] === 'auto')) process.exit(1);";
        let mut replies = Vec::new();
        for setup in ["auto", "none"] {
            replies.push(rpc(&env.sock, "diag.pr_check", json!({
                "repo": repo.slug.as_str(), "pr": 2, "commit_sha": head,
                "job_id": format!("foremand-pr-check-seed-{setup}"),
                "configured": {"config_commit": head, "setup": setup, "budget_minutes": 1,
                    "commands": [["node", "-e", command, setup]]},
            })).await);
        }
        for path in [&seed, &modules] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for reply in replies {
            let RpcPayload::Ok { result } = reply.payload else { panic!("{reply:?}"); };
            let result: PrCheckResponse = serde_json::from_value(result).unwrap();
            assert_eq!((result.exit_code, result.timed_out, result.seed_reused), (0, false, false), "{result:?}");
        }
        env.stop().await;
    }).await.unwrap();
}

#[tokio::test]
async fn configured_pr_checks_share_a_clean_checkout_and_fence_pre_cancelled_jobs() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 4, 1);
        let repo = RepoFixture::new("acme/configured-checks");
        let head = repo.commit(&[(".gitignore", "scratch\n"), ("tracked", "clean\n")], "fixture");
        repo.sync(env.ws.mirrors()).await;

        let request = |job: &str, commands: Value| json!({
            "repo": "acme/configured-checks", "pr": 3, "commit_sha": head,
            "job_id": format!("foremand-pr-check-{job}"),
            "configured": { "config_commit": "b".repeat(40), "setup": "auto", "commands": commands, "budget_minutes": 60 },
        });
        let cancelled = request("pre-cancelled", json!([["true"]]));
        let response: CancelResponse = rpc_ok(&env.sock, "diag.cancel", json!({"job_id": cancelled["job_id"]})).await;
        assert_eq!((response.cancelled, response.state), (true, DiagJobState::Cancelled));
        assert_eq!(err_code(rpc(&env.sock, "diag.pr_check", cancelled).await).as_deref(), Some(ERR_CANCELLED));
        let invalid = request("invalid-command", json!([["true"], ["/bin/sh", "-c", "true"]]));
        assert_eq!(err_code(rpc(&env.sock, "diag.pr_check", invalid).await).as_deref(), Some(ERR_INVALID_PARAMS));
        let observed: Vec<Value> = rpc_ok(&env.sock, "diag.watch_events", json!({})).await;
        assert!(observed.is_empty());

        for (job, commands, status, expected_output) in [
            ("shared", json!([
                ["node", "-e", "require('node:fs').writeFileSync('scratch', 'same checkout')"],
                ["node", "-e", "console.log(require('node:fs').readFileSync('scratch', 'utf8'))"],
            ]), 0, "same checkout"),
            ("dirty", json!([
                ["node", "-e", "require('node:fs').writeFileSync('tracked', 'modified'); console.log('modified')"],
            ]), 0, "modified"),
            ("stops", json!([
                ["node", "-e", "console.log('failed'); process.exit(17)"],
                ["node", "-e", "console.log('unexpected second command')"],
            ]), 17, "failed"),
            ("signalled", json!([
                ["node", "-e", "process.kill(process.pid, 'SIGKILL')"],
                ["node", "-e", "console.log('unexpected second command')"],
            ]), -1, ""),
        ] {
            let params = request(job, commands);
            let response: PrCheckResponse = rpc_ok(&env.sock, "diag.pr_check", params).await;
            assert_eq!((response.exit_code, response.timed_out), (status, false), "{job}: {response:?}");
            assert!(response.stdout_summary.contains(expected_output), "{response:?}");
            assert!(!response.stdout_summary.contains("unexpected second command"));
            let facts = response.verification.unwrap();
            assert!(facts.verified && facts.cleanup_ok, "{facts:?}");
            assert_eq!(facts.clean_before, Some(true));
            assert_eq!(facts.clean_after, Some(job != "dirty"));
            assert_eq!(facts.conclusion, Some(if job == "shared" { PrCheckConclusion::Success } else { PrCheckConclusion::Failure }));
            assert!(facts.error_code.is_none());
            if job == "signalled" {
                let signal = nix::sys::signal::Signal::SIGKILL as i32;
                assert_eq!(facts.signal, Some(signal));
                assert!(facts.reasons.contains(&format!("validation command terminated by signal {signal}")));
            }
        }
        let observed: Vec<Value> = rpc_ok(&env.sock, "diag.watch_events", json!({})).await;
        assert_eq!(observed.len(), 4);
        for (event, job) in observed.iter().zip(["shared", "dirty", "stops", "signalled"]) {
            assert_eq!(event["run_id"], format!("foremand-pr-check-{job}"));
            assert_eq!(event["state"], "started");
        }
        let moved = env.tmp.path().join("moved-checkout");
        let params = request("unavailable-checkout", json!([
            ["node", "-e", "require('node:fs').renameSync(process.cwd(), process.argv[1])", moved],
        ]));
        let response: PrCheckResponse = rpc_ok(&env.sock, "diag.pr_check", params).await;
        let facts = response.verification.unwrap();
        assert_eq!((facts.verified, facts.cleanup_ok, facts.clean_before, facts.clean_after, facts.conclusion), (false, false, Some(true), None, None));
        env.stop().await;
    }).await.unwrap();
}

struct TimeoutTransport;

impl SessionTransport for TimeoutTransport {
    fn start<'a>(
        &'a self,
        descriptor: SessionDescriptor,
        request: SessionRequest<'a>,
    ) -> BoxFuture<'a, RuntimeResult<SessionExecution<'a>>> {
        if let SessionRequest::Subprocess { command, .. } = &request {
            let program = command.as_std().get_program().to_str();
            let phase = descriptor.target_id.rsplit('-').next();
            if matches!(
                (phase, program),
                (Some("validation"), Some("validate"))
                    | (Some("setup"), Some("npm"))
                    | (Some("audit"), Some("git"))
            ) {
                return Box::pin(async move {
                    let process = SessionProcess::Subprocess(Box::pin(async {
                        Ok(SubprocessOutcome::TimedOut {
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                        })
                    }));
                    Ok((SessionHandle::new(descriptor), process))
                });
            }
        }
        DirectPipeTransport.start(descriptor, request)
    }
}

#[tokio::test]
async fn configured_pr_checks_distinguish_validation_timeouts_from_setup_and_audit() {
    let env = TestEnv::start_with_service(
        Arc::new(MockBrowser::default()),
        UID_FOUNDER,
        (4, 1),
        test_uid_role_map(),
        |service| service.with_session_transport(Arc::new(TimeoutTransport)),
    );
    let repo = RepoFixture::new("acme/timeout");
    let head = repo.commit(
        &[("package.json", "{}\n"), ("package-lock.json", "{}\n")],
        "timeout fixture",
    );
    repo.sync(env.ws.mirrors()).await;
    for (phase, setup, expected, clean_before) in [
        (
            "validation",
            "none",
            Some(PrCheckConclusion::TimedOut),
            Some(true),
        ),
        ("setup", "auto", None, Some(true)),
        ("audit", "none", None, None),
    ] {
        let result: PrCheckResponse = rpc_ok(&env.sock, "diag.pr_check", json!({
            "repo": "acme/timeout", "pr": 3, "commit_sha": head,
            "job_id": format!("foremand-pr-check-timeout-{phase}"),
            "configured": {"config_commit": head, "setup": setup, "commands": [["validate"]], "budget_minutes": 1},
        })).await;
        let facts = result.verification.unwrap();
        assert!(facts.cleanup_ok);
        assert_eq!(facts.verified, expected.is_some(), "{phase}: {facts:?}");
        assert_eq!(facts.conclusion, expected);
        assert_eq!(facts.clean_before, clean_before);
        assert_eq!(facts.clean_after, expected.map(|_| true));
        assert_eq!(
            facts.error_code.as_deref(),
            expected.is_none().then_some(ERR_WORKSPACE_ERROR)
        );
    }
    env.stop().await;
}

#[tokio::test]
async fn checks_json_validation_from_bare_mirror_enforces_isolation_argv_env_and_profile() {
    let tmp = TempDir::new().unwrap();
    let mirrors = MirrorManager::new(tmp.path());
    let repo = RepoFixture::new("vulcancodehq/recipe-app");

    let base = checks_json(&["node", "c.mjs"], r#"{"SAFE_FLAG":"1"}"#);
    let ok_sha = repo.commit(&[("checks.json", &base)], "ok");
    let host_sha = repo.commit(
        &[("checks.json", &base.replace(r#""isolated""#, r#""host""#))],
        "h",
    );
    let v2_sha = repo.commit(
        &[(
            "checks.json",
            &base.replace(r#""version":1"#, r#""version":2"#),
        )],
        "v2",
    );
    repo.sync(&mirrors).await;

    let loaded = load_pinned_recipe(&mirrors, &repo.slug, &ok_sha, "checks.json")
        .await
        .unwrap();
    assert_eq!(loaded.environment, "isolated");
    assert_eq!(loaded.browser_profile.theme, BrowserTheme::Dark);
    let r_host = load_pinned_recipe(&mirrors, &repo.slug, &host_sha, "checks.json").await;
    assert!(matches!(r_host, Err(RE::NonIsolatedEnvironment(_))));
    let r_v2 = load_pinned_recipe(&mirrors, &repo.slug, &v2_sha, "checks.json").await;
    assert!(matches!(r_v2, Err(RE::UnsupportedVersion(2))));

    let huge = vec![b' '; (MAX_RECIPE_BYTES + 1) as usize];
    assert!(matches!(
        parse_and_validate_recipe(&huge),
        Err(RE::InvalidEntry(_))
    ));
    let with_creds = base.replace(r#""credentials":[]"#, r#""credentials":["SAFE_CRED"]"#);
    assert!(matches!(
        parse_and_validate_recipe(with_creds.as_bytes()),
        Err(RE::InvalidEntry(_))
    ));

    let secrets = "GH_TOKEN GITHUB_TOKEN ANTHROPIC_API_KEY OPENAI_API_KEY CLAUDE_CODE_OAUTH_TOKEN GEMINI_API_KEY GOOGLE_GEMINI_BASE_URL AGY_ADC_AUTH GOOGLE_APPLICATION_CREDENTIALS GOOGLE_CLOUD_PROJECT AWS_SECRET_ACCESS_KEY FOREMAN_LANE_CAP PAIR_APP_ID LD_PRELOAD DYLD_INSERT_LIBRARIES NODE_OPTIONS PATH HOME TMPDIR CI NO_COLOR NODE_EXTRA_CA_CERTS PLAYWRIGHT_BROWSERS_PATH ELECTRON_RUN_AS_NODE GIT_CONFIG RUSTFLAGS";
    for k in secrets
        .split_whitespace()
        .chain(foreman_protocol::ALLOWED_AI_CREDENTIAL_ENV.iter().copied())
    {
        assert!(is_forbidden_env_key(k), "{k} must be forbidden");
        let raw = checks_json(&["node", "c.mjs"], &format!(r#"{{"{k}":"x"}}"#));
        assert!(matches!(
            parse_and_validate_recipe(raw.as_bytes()),
            Err(RE::ForbiddenEnvKey { .. })
        ));
    }

    let bad_argvs: [&[&str]; 11] = [
        &[],
        &["sh", "-c", "id"],
        &["/bin/bash", "-c", "id"],
        &["env", "node", "c.mjs"],
        &["nohup", "node", "c.mjs"],
        &["timeout", "5", "node"],
        &["xargs", "node"],
        &["sudo", "node"],
        &["node;id"],
        &["../node"],
        &["node", "a\0b"],
    ];
    for a in bad_argvs {
        let v: Vec<String> = a.iter().map(|s| (*s).to_owned()).collect();
        assert!(matches!(
            validate_command_argv("t", &v),
            Err(RE::InvalidArgv { .. })
        ));
    }

    let good_prof = loaded.browser_profile;
    assert!(good_prof.validate().is_ok());
    for bad_ver in ["latest", "canary", "1.x", "1..2", "1"] {
        let mut p = good_prof.clone();
        p.playwright_version = bad_ver.into();
        assert!(matches!(p.validate(), Err(RE::InvalidBrowserProfile(_))));
    }
    for bad_tz in ["../Etc/UTC", "/UTC", "UTC/", ""] {
        let mut p = good_prof.clone();
        p.timezone = bad_tz.into();
        assert!(matches!(p.validate(), Err(RE::InvalidBrowserProfile(_))));
    }

    let mut dirty = HashMap::from([("PATH".into(), "/bin".into())]);
    for k in secrets.split_whitespace() {
        dirty.insert(k.into(), "leak".into());
    }
    let (h, j_dir, p_dir) = (
        Path::new("/tmp/h"),
        Path::new("/tmp/j"),
        Path::new("/tmp/p"),
    );
    let ce = build_scrubbed_command_env(&dirty, h, j_dir, &BTreeMap::new()).unwrap();
    let pe = build_scrubbed_browser_env(&dirty, h, p_dir, Some(Path::new("/opt/pw")));
    for k in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "AGY_ADC_AUTH",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "NODE_OPTIONS",
        "LD_PRELOAD",
    ] {
        assert!(!ce.contains_key(k) && !pe.contains_key(k));
    }
    assert_eq!(ce.get("HOME").map(String::as_str), Some("/tmp/h"));
    assert_eq!(ce.get("CI").map(String::as_str), Some("1"));
    assert_eq!(
        pe.get("PLAYWRIGHT_BROWSERS_PATH").map(String::as_str),
        Some("/opt/pw")
    );
}

#[test]
fn command_environment_defaults_blank_lc_all_and_preserves_overrides() {
    let default_locale = if cfg!(target_os = "macos") {
        "en_US.UTF-8"
    } else {
        "C.UTF-8"
    };
    for (inherited, extra, expected) in [
        (None, None, default_locale),
        (Some(""), None, default_locale),
        (Some(" \t "), None, default_locale),
        (Some("C"), Some(""), default_locale),
        (Some("C"), None, "C"),
        (Some("C"), Some("en_US.UTF-8"), "en_US.UTF-8"),
    ] {
        let base = inherited
            .into_iter()
            .map(|locale| ("LC_ALL".into(), locale.into()))
            .collect();
        let overrides = extra
            .into_iter()
            .map(|locale| ("LC_ALL".into(), locale.into()))
            .collect();
        let env =
            build_scrubbed_command_env(&base, Path::new("/tmp/h"), Path::new("/tmp/j"), &overrides)
                .unwrap();
        assert_eq!(
            env.get("LC_ALL").map(String::as_str),
            Some(expected),
            "inherited={inherited:?}, extra={extra:?}"
        );
    }
}

#[tokio::test]
async fn pr_check_runs_single_pass_with_scrubbed_env_seed_reuse_and_reaps_workspace() {
    let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_QA, 4, 2);
    let repo = RepoFixture::new("vulcancodehq/prcheck-app");
    let script = r#"import { existsSync, readFileSync, writeFileSync } from "node:fs";
writeFileSync(".once", "1", { flag: "wx" });
const leaked = ["GH_TOKEN","GITHUB_TOKEN","ANTHROPIC_API_KEY","OPENAI_API_KEY","CLAUDE_CODE_OAUTH_TOKEN","FOREMAN_LANE_CAP","NODE_OPTIONS"].filter((k) => k in process.env);
const seeded = existsSync("node_modules/pkg/m.txt") ? readFileSync("node_modules/pkg/m.txt", "utf8").trim() : "NO";
console.log(JSON.stringify({ leaked, seeded, safe: process.env.SAFE_FLAG, ci: process.env.CI }));
if (leaked.length > 0 || seeded !== "seed-ok") process.exit(2);"#;
    let cj = checks_json(&["node", "check.mjs"], r#"{"SAFE_FLAG":"yes"}"#);
    let files = [
        (
            "package.json",
            r#"{"name":"p","dependencies":{"pkg":"1.0.0"}}"#,
        ),
        ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ("check.mjs", script),
        ("checks.json", cj.as_str()),
    ];
    let sha = repo.commit(&files, "fixture");
    repo.sync(env.ws.mirrors()).await;

    let salt = ManifestEnvSalt::current_platform(&env.svc.config().node_version_salt);
    let hash = compute_dependency_manifest_hash(&repo.repo.work_dir, &salt)
        .unwrap()
        .sha256;
    let seed_entry = env.ws.seed_cache_root().join(&hash);
    let seed_pkg = seed_entry.join("node_modules/pkg");
    fs::create_dir_all(&seed_pkg).unwrap();
    let marker = seed_pkg.join("m.txt");
    fs::write(&marker, "seed-ok\n").unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&seed_pkg, fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(
        seed_entry.join("node_modules"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    fs::set_permissions(&seed_entry, fs::Permissions::from_mode(0o555)).unwrap();

    for bad_req in [
        format!(
            r#"{{"repo":"vulcancodehq/prcheck-app","commit_sha":"{sha}","recipe_path":"checks.json","command":["node","check.mjs"]}}"#
        ),
        format!(
            r#"{{"repo":"vulcancodehq/prcheck-app","commit_sha":"{sha}","recipe_path":"checks.json","check_id":"unit-check","command":["node","check.mjs"]}}"#
        ),
        format!(
            r#"{{"repo":"vulcancodehq/prcheck-app","commit_sha":"{sha}","recipe_path":"checks.json","check_id":"unit-check","env":{{"A":"1"}}}}"#
        ),
    ] {
        assert!(err_code(rpc(&env.sock, "diag.pr_check", j(&bad_req)).await).is_some());
    }

    let req = j(&format!(
        r#"{{"job_id":"pr-1","repo":"vulcancodehq/prcheck-app","pr":42,"commit_sha":"{sha}","recipe_path":"checks.json","check_id":"unit-check","timeout_secs":30}}"#
    ));
    let out: PrCheckResponse = rpc_ok(&env.sock, "diag.pr_check", req).await;
    assert_eq!(
        (out.exit_code, out.timed_out, out.seed_reused),
        (0, false, true)
    );
    assert_eq!(out.dep_manifest_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(
        j(&out.stdout_summary),
        j(r#"{"leaked":[],"seeded":"seed-ok","safe":"yes","ci":"1"}"#)
    );
    let response: CancelResponse =
        rpc_ok(&env.sock, "diag.cancel", json!({"job_id": "pr-1"})).await;
    assert_eq!(
        (response.cancelled, response.state),
        (false, DiagJobState::Completed)
    );

    let qad_req = j(&format!(
        r#"{{"repo":"vulcancodehq/prcheck-app","pr":42,"commit_sha":"{sha}","command":["node","-e","console.log('qad-ok')"],"timeout_secs":30}}"#
    ));
    let qad_out: PrCheckResponse = rpc_ok(&env.sock, "diag.pr_check", qad_req).await;
    assert_eq!(
        (qad_out.exit_code, qad_out.stdout_summary.as_str()),
        (0, "qad-ok")
    );

    env.ws.reaper().drain().await.unwrap();
    let ws_dir = env.tmp.path().join("workspaces/vulcancodehq/prcheck-app");
    assert!(fs::read_dir(ws_dir).unwrap().next().is_none());
    assert_eq!(fs::read_to_string(&marker).unwrap(), "seed-ok\n");
    fs::set_permissions(&seed_entry, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(
        seed_entry.join("node_modules"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::set_permissions(&seed_pkg, fs::Permissions::from_mode(0o755)).unwrap();
    env.stop().await;
}

#[tokio::test]
async fn pr_check_enforces_pgid_cancel_normal_exit_reap_and_timeout() {
    let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 4, 1);
    let repo = RepoFixture::new("vulcancodehq/cancel-app");
    let hang = r#"import { spawn } from "node:child_process"; import { writeFileSync } from "node:fs";
const g = spawn(process.execPath, ["-e", "setInterval(() => {}, 60000)"], { stdio: "ignore" });
writeFileSync(process.argv[2], `${g.pid}\n`);
if (process.argv[3] === "exit") process.exit(0);
setInterval(() => {}, 60000);"#;
    let sha = repo.commit(&[("hang.mjs", hang)], "hang");
    repo.sync(env.ws.mirrors()).await;

    let fifo = env.tmp.path().join("ready.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    // Open both FIFO ends non-blocking before spawning the job so waiting never blocks in
    // `open(2)` or sees premature EOF and can race cleanly against early job exit.
    let rx = tokio::net::unix::pipe::OpenOptions::new()
        .open_receiver(&fifo)
        .unwrap();
    let keepalive_tx = tokio::net::unix::pipe::OpenOptions::new()
        .open_sender(&fifo)
        .unwrap();
    let mut reader = BufReader::new(rx);
    let fifo_s = serde_json::to_string(&fifo).unwrap();
    let req_c = j(&format!(
        r#"{{"job_id":"c-1","repo":"vulcancodehq/cancel-app","commit_sha":"{sha}","command":["node","hang.mjs",{fifo_s}],"timeout_secs":30}}"#
    ));
    let sock_c = env.sock.clone();
    let mut job = tokio::spawn(async move { rpc(&sock_c, "diag.pr_check", req_c).await });
    let mut line = String::new();
    let gpid: i32 = tokio::select! {
        res = &mut job => {
            panic!("diag.pr_check exited before writing ready.fifo: {res:?}");
        }
        read = reader.read_line(&mut line) => {
            assert!(read.unwrap() > 0, "ready.fifo closed before writing grandchild pid");
            line.trim().parse().unwrap()
        }
    };
    drop((reader, keepalive_tx));
    assert!(gpid > 1);
    let can: CancelResponse = rpc_ok(
        &env.sock,
        "diag.cancel",
        j(r#"{"job_id":"c-1","reason":"abort"}"#),
    )
    .await;
    assert_eq!((can.cancelled, can.state), (true, DiagJobState::Running));
    assert_eq!(err_code(job.await.unwrap()).as_deref(), Some(ERR_CANCELLED));
    wait_for_condition(HANG_GUARD, || {
        matches!(
            process_live_start_time_ns(gpid as u32),
            Err(RuntimeError::ProcessNotFound { .. })
        )
        .then_some(())
    })
    .expect("grandchild survived PGID cancel");

    let pid_file = env.tmp.path().join("orphan.pid");
    let pf_s = serde_json::to_string(&pid_file).unwrap();
    let req_n = j(&format!(
        r#"{{"job_id":"n-1","repo":"vulcancodehq/cancel-app","commit_sha":"{sha}","command":["node","hang.mjs",{pf_s},"exit"],"timeout_secs":10}}"#
    ));
    let norm: PrCheckResponse = rpc_ok(&env.sock, "diag.pr_check", req_n).await;
    assert_eq!(norm.exit_code, 0);
    let orphan_pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_for_condition(HANG_GUARD, || {
        matches!(
            process_live_start_time_ns(orphan_pid as u32),
            Err(RuntimeError::ProcessNotFound { .. })
        )
        .then_some(())
    })
    .expect("orphaned grandchild survived normal leader exit");

    let gate_path = env.tmp.path().join("timeout.sock");
    let gate = tokio::net::UnixListener::bind(&gate_path).unwrap();
    let gate_s = serde_json::to_string(&gate_path).unwrap();
    let to_req = j(&format!(
        r#"{{"job_id":"t-1","repo":"vulcancodehq/cancel-app","commit_sha":"{sha}","command":["node","-e","require('node:net').connect(process.argv[1]); setInterval(() => {{}}, 60000)",{gate_s}],"timeout_secs":45}}"#
    ));
    let sock_t = env.sock.clone();
    let mut job = tokio::spawn(async move { rpc(&sock_t, "diag.pr_check", to_req).await });
    let _running = tokio::select! {
        res = &mut job => panic!("diag.pr_check exited before the command connected: {res:?}"),
        connection = gate.accept() => connection.unwrap(),
    };
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(46)).await;
    tokio::time::resume();
    let response = job.await.unwrap();
    let timed: PrCheckResponse =
        serde_json::from_value(response.result().unwrap().clone()).unwrap();
    assert_eq!((timed.timed_out, timed.exit_code), (true, -1));
    env.stop().await;
}

#[tokio::test]
async fn cancel_by_pr_and_startup_orphan_sweep_work_end_to_end() {
    let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 4, 1);
    let repo = RepoFixture::new("vulcancodehq/cancel-pr-app");
    let hang = r#"import { writeFileSync } from "node:fs";
writeFileSync(process.argv[2], `${process.pid}\n`);
setInterval(() => {}, 60000);"#;
    let sha = repo.commit(&[("hang.mjs", hang)], "hang");
    repo.sync(env.ws.mirrors()).await;

    let stale_ws = env.ws.workspaces_root().join("stale-job-99");
    let stale_tmp = env.tmp.path().join("home").join("tmp").join("stale-tmp-99");
    fs::create_dir_all(&stale_ws).unwrap();
    fs::create_dir_all(&stale_tmp).unwrap();
    let (ws_swept, tmp_swept) = env.svc.sweep_orphaned_dirs().await;
    assert!(
        ws_swept >= 1 && tmp_swept >= 1,
        "expected >=1 swept in each dir, got ws={ws_swept}, tmp={tmp_swept}"
    );
    assert!(!stale_ws.exists() && !stale_tmp.exists());

    let fifo = env.tmp.path().join("pr-ready.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let rx = tokio::net::unix::pipe::OpenOptions::new()
        .open_receiver(&fifo)
        .unwrap();
    let keepalive_tx = tokio::net::unix::pipe::OpenOptions::new()
        .open_sender(&fifo)
        .unwrap();
    let mut reader = BufReader::new(rx);
    let fifo_s = serde_json::to_string(&fifo).unwrap();
    let req = j(&format!(
        r#"{{"job_id":"pr-job-1","repo":"vulcancodehq/cancel-pr-app","pr":42,"commit_sha":"{sha}","command":["node","hang.mjs",{fifo_s}],"timeout_secs":30}}"#
    ));
    let sock_c = env.sock.clone();
    let mut job = tokio::spawn(async move { rpc(&sock_c, "diag.pr_check", req).await });
    let mut line = String::new();
    tokio::select! {
        res = &mut job => panic!("diag.pr_check exited early: {res:?}"),
        read = reader.read_line(&mut line) => {
            assert!(read.unwrap() > 0);
        }
    }
    drop((reader, keepalive_tx));

    let can: Value = rpc_ok(
        &env.sock,
        "diag.cancel",
        j(r#"{"repo":"vulcancodehq/cancel-pr-app","pr":42,"reason":"merge_conflict"}"#),
    )
    .await;
    assert_eq!(can["cancelled"], json!(true));
    assert_eq!(can["count"], json!(1));
    assert_eq!(can["cancelled_jobs"], json!(["pr-job-1"]));
    assert_eq!(err_code(job.await.unwrap()).as_deref(), Some(ERR_CANCELLED));

    env.stop().await;
}

/// Adds sealed base trees named after `digits`, each newer than the one before it.
fn plant_base_trees(repo_bases: &Path, digits: &str) {
    for (age, digit) in digits.chars().rev().enumerate() {
        let tree = repo_bases.join(digit.to_string().repeat(40));
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("file"), b"sealed").unwrap();
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000 - age as u64);
        let dir = fs::File::open(&tree).unwrap();
        dir.set_modified(modified).unwrap();
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o555)).unwrap();
    }
}

fn retained_base_trees(repo_bases: &Path) -> String {
    ('0'..='9')
        .filter(|digit| repo_bases.join(digit.to_string().repeat(40)).exists())
        .collect()
}

fn unseal_base_trees(repo_bases: &Path) {
    for entry in fs::read_dir(repo_bases).unwrap() {
        let writable = fs::Permissions::from_mode(0o755);
        fs::set_permissions(entry.unwrap().path(), writable).unwrap();
    }
}

#[tokio::test]
async fn startup_bounds_the_base_trees_of_each_repository() {
    let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 1, 1);
    env.handle.abort();
    let repos = ["bases/acme/app", "bases/acme/other"].map(|repo| env.tmp.path().join(repo));
    plant_base_trees(&repos[0], "12345");
    plant_base_trees(&repos[1], "12");
    env.svc.sweep_orphaned_dirs().await;
    let retained = repos.each_ref().map(|repo| retained_base_trees(repo));
    repos.iter().for_each(|repo| unseal_base_trees(repo));
    assert_eq!(retained, ["345", "12"]);
}

#[tokio::test]
async fn a_serving_daemon_prunes_base_trees_without_a_restart() {
    let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_FOUNDER, 1, 1);
    let repo = env.tmp.path().join("bases/acme/app");
    plant_base_trees(&repo, "12345");
    let pruned = wait_until_async(HANG_GUARD, async || {
        (retained_base_trees(&repo) == "345").then_some(())
    })
    .await;
    env.sd.send(true).unwrap();
    env.handle.await.unwrap().unwrap();
    unseal_base_trees(&repo);
    pruned.expect("base trees beyond the bound stayed");
}
