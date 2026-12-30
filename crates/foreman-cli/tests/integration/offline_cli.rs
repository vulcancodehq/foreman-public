//! End-to-end CLI tests for `foreman`: `--version`, `lint`, `plan`, `--under`,
//! `--json` contract schema conformance, and exit codes `0` / `1` / `2`.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

use foreman_contract::schema::{validate_command_error, validate_command_result};
use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use foreman_test_support::{MockUnixRpcServer, TestGitRepo};
use serde_json::{Value, json};
use tempfile::TempDir;

fn run_foreman(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_foreman"))
        .args(args)
        .output()
        .expect("run foreman")
}

fn repo_path(rel: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel)
        .to_str()
        .unwrap()
        .to_owned()
}

#[test]
fn offline_config_explain_reports_roles_file_source() {
    let path = repo_path(".github/foreman.yml");
    let output = run_foreman(&["config", "--file", &path, "--explain", "--json"]);
    assert_eq!(output.status.code(), Some(EXIT_OK));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "ok");
    let rows = report["rows"].as_array().unwrap();
    for key in [
        "implementer.route",
        "implementer.model",
        "implementer.effort",
        "designer.model",
        "designer.effort",
    ] {
        let row = rows
            .iter()
            .find(|row| row["key"] == key)
            .unwrap_or_else(|| panic!("missing {key} explain row"));
        assert_eq!(row["source"], "/etc/foreman/roles.json");
    }
}

#[test]
fn offline_config_route_explains_a_declared_fallback_and_requires_explain() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("foreman.yml");
    fs::write(&path, "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\nimplementer:\n  fallbacks:\n    - name: metered\n      provider: openrouter\n      harness: codex\n      model: qwen/qwen3-coder\n      effort: high\n").unwrap();
    let path = path.to_str().unwrap();
    for (route, explain, status) in [
        ("metered", true, EXIT_OK),
        ("metered", false, EXIT_USAGE_OR_ERROR),
        ("  ", true, EXIT_USAGE_OR_ERROR),
    ] {
        let mut args = vec!["config", "--file", path, "--route", route, "--json"];
        if explain {
            args.push("--explain");
        }
        let output = run_foreman(&args);
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        if status == EXIT_OK {
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            let rows = report["rows"].as_array().unwrap();
            for (key, value) in [
                ("implementer.route", "metered"),
                ("implementer.model", "qwen/qwen3-coder"),
                ("implementer.effort", "high"),
            ] {
                let row = rows.iter().find(|row| row["key"] == key).unwrap();
                assert_eq!(row["value"], value);
                assert_eq!(row["source"], path);
            }
        }
    }
}

#[test]
fn offline_config_explain_reports_retired_role_settings_in_dot_pair() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir(tmp.path().join(".github")).unwrap();
    fs::write(
        tmp.path().join(".github/foreman.yml"),
        "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\n",
    )
    .unwrap();
    fs::create_dir(tmp.path().join("child")).unwrap();
    fs::write(
        tmp.path().join(".pair.json"),
        r#"{"implementer_model":"opus","max_rounds":4}"#,
    )
    .unwrap();
    for cwd in [tmp.path().to_path_buf(), tmp.path().join("child/..")] {
        let output = run_foreman(&[
            "config",
            "--cwd",
            cwd.to_str().unwrap(),
            "--explain",
            "--json",
        ]);
        assert_eq!(output.status.code(), Some(EXIT_OK), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], "ok");
        let rows = report["rows"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|row| row["key"] == "implementer_model")
            .unwrap_or_else(|| panic!("missing leftover .pair.json key for {}", cwd.display()));
        assert_eq!(row["source"], json!(cwd.join(".pair.json")));
        assert_eq!(row["value"], "opus");
        assert!(row["error"].as_str().unwrap().contains("foreman roles set"));
        assert!(rows.iter().all(|row| row["key"] != "max_rounds"));
    }
}

#[test]
fn version_flag_accepts_json_in_either_order_and_rejects_a_timeout() {
    for args in [["--version", "--json"], ["--json", "-v"], ["-V", "--json"]] {
        let out = run_foreman(&args);
        assert_eq!(out.status.code(), Some(EXIT_OK), "{args:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "contract": 2,
                "snapshotFormats": [1],
            })
        );
    }
    let refused = run_foreman(&["--json", "--version", "--timeout-ms", "3000"]);
    assert_eq!(refused.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert!(refused.stdout.is_empty());
}

#[test]
fn lint_fixture_clean_findings_and_warnings_only_exit_codes_and_schema() {
    for (fixture, expected_exit, expect_empty, first_sev) in [
        ("contract/fixtures/valid-minimal.yml", EXIT_OK, true, None),
        (
            "contract/fixtures/issue-rules.yml",
            EXIT_FINDINGS,
            false,
            None,
        ),
        (
            "contract/fixtures/visual-check-no-full-capture.yml",
            EXIT_OK,
            false,
            Some("warning"),
        ),
    ] {
        let p = repo_path(fixture);
        let out = run_foreman(&["lint", "--fixture", &p, "--json"]);
        assert_eq!(out.status.code(), Some(expected_exit), "fixture={fixture}");
        let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
        validate_command_result("lint", &json).expect("lint output conforms to contract schema");
        assert_eq!(
            json["findings"].as_array().unwrap().is_empty(),
            expect_empty
        );
        if let Some(sev) = first_sev {
            assert_eq!(json["findings"][0]["severity"], sev);
        }
    }

    // Snapshot example in human mode -> exit 0.
    let snap = repo_path("contract/examples/snapshot.json");
    let out = run_foreman(&["lint", "--snapshot", &snap]);
    assert_eq!(out.status.code(), Some(EXIT_OK));
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("0 error(s), 0 warning(s)")
    );
}

#[test]
fn plan_fixture_and_snapshot_with_under_conform_to_plan_schema() {
    let snap = repo_path("contract/examples/snapshot.json");
    let out = run_foreman(&["plan", "--snapshot", &snap, "--json"]);
    assert_eq!(out.status.code(), Some(EXIT_OK));
    validate_command_result("plan", &serde_json::from_slice(&out.stdout).unwrap()).unwrap();

    let state_fixture = repo_path("test/fixtures/state/all-states.yml");
    for (extra, expected_ready, expected_targets) in [
        (&[][..], vec![4u64, 13], None),
        (
            &["--under", "3"][..],
            vec![4u64],
            Some(serde_json::json!([4])),
        ),
        (
            &["--target", "3"][..],
            vec![4u64],
            Some(serde_json::json!([4])),
        ),
        (
            &["--target", "3", "--target", "#13"][..],
            vec![4u64, 13],
            Some(serde_json::json!([4, 13])),
        ),
    ] {
        let mut args = vec!["plan", "--fixture", &state_fixture];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--today", "2026-09-27", "--json"]);
        let out = run_foreman(&args);
        assert_eq!(out.status.code(), Some(EXIT_FINDINGS));
        let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
        validate_command_result("plan", &json).expect("plan conforms to schema");
        let ready_nums: Vec<u64> = json["ready"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["number"].as_u64().unwrap())
            .collect();
        assert_eq!(ready_nums, expected_ready);
        if let Some(targets) = expected_targets {
            assert_eq!(json["scope"]["targets"], targets);
        }
    }

    let valid_fixture = repo_path("contract/fixtures/valid-minimal.yml");
    let out = run_foreman(&["plan", "--fixture", &valid_fixture]);
    assert_eq!(out.status.code(), Some(EXIT_OK));
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("foreman plan fixture/repo")
    );
}

#[test]
fn runtime_errors_emit_command_error_json_on_stdout_while_usage_errors_stay_stderr_only() {
    let valid_fixture = repo_path("contract/fixtures/valid-minimal.yml");
    let states = repo_path("test/fixtures/state/all-states.yml");
    // Usage errors (with or without --json, including bad --today dates) -> exit 2, empty stdout, stderr non-empty.
    for args in [
        vec!["plan", "--fixture", &states, "--target", "2", "--json"],
        vec!["plan", "--fixture", &states, "--target", "404", "--json"],
        vec!["lint"],
        vec!["lint", "--json"],
        vec!["lint", "--unknown-flag", "--json"],
        vec![
            "plan",
            "--fixture",
            &valid_fixture,
            "--today",
            "2026-9-27",
            "--json",
        ],
        vec![
            "plan",
            "--fixture",
            &valid_fixture,
            "--today",
            "2026-02-30",
            "--json",
        ],
        vec![
            "plan",
            "--fixture",
            &valid_fixture,
            "--today",
            "not-a-date",
            "--json",
        ],
    ] {
        let out = run_foreman(&args);
        assert_eq!(
            out.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "args={args:?}"
        );
        assert!(out.stdout.is_empty(), "args={args:?}");
        assert!(!out.stderr.is_empty(), "args={args:?}");
    }

    // Runtime failures with --json -> exit 2, valid command-error JSON on stdout + stderr diagnostic.
    let no_cfg = repo_path("contract/fixtures/no-config.yml");
    for args in [
        vec![
            "lint",
            "--fixture",
            "/nonexistent/foreman-fixture.yml",
            "--json",
        ],
        vec!["plan", "--fixture", &no_cfg, "--json"],
    ] {
        let out = run_foreman(&args);
        assert_eq!(
            out.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "args={args:?}"
        );
        let err_json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON error");
        validate_command_error(&err_json).expect("conforms to command-error schema");
        assert_eq!(err_json["exit"], EXIT_USAGE_OR_ERROR);
        assert!(!out.stderr.is_empty());
    }
}

#[test]
fn local_findings_emit_command_error_json_with_exit_1() {
    let repo = TestGitRepo::empty();
    repo.git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/acme/other.git",
    ]);
    let empty_home = TempDir::new().unwrap();
    let home_without_wrapper = TempDir::new().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home_without_wrapper.path().join(".local/bin"))
        .unwrap();
    let checkout = repo.work_dir.to_str().unwrap();
    let context = ["context", "--repo", "acme/app", "--cwd", checkout, "--json"];
    let wrapper = [
        "__foreman-lane-gh-wrapper",
        "--check",
        "--foreman-bin",
        "/opt/foreman",
        "--json",
    ];
    for (home, args, code) in [
        (repo.root(), &context[..], Some("origin_mismatch")),
        (empty_home.path(), &wrapper[..], None),
        (home_without_wrapper.path(), &wrapper[..], None),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_foreman"))
            .env("HOME", home)
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(EXIT_FINDINGS),
            "args={args:?}: {stderr}"
        );
        let err_json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON error");
        validate_command_error(&err_json).expect("conforms to command-error schema");
        assert_eq!(err_json["exit"], EXIT_FINDINGS);
        assert_eq!(err_json.get("code").and_then(Value::as_str), code);
        assert!(!stderr.is_empty());
    }
}

#[test]
fn offline_plan_enforces_max_running_with_and_without_explicit_running() {
    let fixture = r#"description: offline max_running enforcement
config: |
  contract: 2
  areas: [app]
  merge:
    required_checks: [check]
  lanes:
    max_parallel: 2
    max_running: 1
  control_issue: 1
snapshot:
  issues:
    - number: 1
      title: Control
    - number: 2
      title: First ready issue
      labels: [area: app, priority: p1, spec: ready]
      body: |
        ## Goal
        First change.

        ## Done when
        - [ ] First check passes.

        ## Out of scope
        Nothing else.

        ## Choices made
        Focused.

        ## Foreman
        ```yaml
        lane:
          base: ac39c32
          refreshed_at: 2026-09-27T10:12:00Z
          touches: [src/first.ts]
        ```
    - number: 3
      title: Second ready issue
      labels: [area: app, priority: p1, spec: ready]
      body: |
        ## Goal
        Second change.

        ## Done when
        - [ ] Second check passes.

        ## Out of scope
        Nothing else.

        ## Choices made
        Focused.

        ## Foreman
        ```yaml
        lane:
          base: ac39c32
          refreshed_at: 2026-09-27T10:12:00Z
          touches: [src/second.ts]
        ```
"#;
    let tmp_dir = TempDir::new().unwrap();
    let tmp_path = tmp_dir.path().join("max-running.yml");
    fs::write(&tmp_path, fixture).unwrap();
    let tmp_str = tmp_path.to_str().unwrap();

    for (extra, expected_batch, held_idx) in [
        (&["--running", "2"][..], serde_json::json!([]), 0usize),
        (&[][..], serde_json::json!([2]), 1usize),
    ] {
        let mut args = vec!["plan", "--fixture", tmp_str];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--today", "2026-09-27", "--json"]);
        let out = run_foreman(&args);
        assert_eq!(out.status.code(), Some(EXIT_OK));
        let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
        validate_command_result("plan", &json).expect("plan conforms to schema");
        assert_eq!(json["batch"], expected_batch);
        assert_eq!(json["ready"][held_idx]["number"], 3);
        assert_eq!(json["ready"][held_idx]["admitted"], false);
        assert!(
            json["ready"][held_idx]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r
                    .as_str()
                    .is_some_and(|s| s.contains("running limit (1/1)")))
        );
    }
}

#[test]
fn ci_profile_reads_yaml_on_and_ignores_true_as_a_trigger_key() {
    let tmp = TempDir::new().unwrap();
    let workflows = tmp.path().join(".github/workflows");
    fs::create_dir_all(&workflows).unwrap();
    fs::write(
        workflows.join("check.yml"),
        "on: [pull_request, push]\njobs:\n  check: {}\n",
    )
    .unwrap();
    fs::write(
        workflows.join("other.yml"),
        "'true': [workflow_dispatch]\njobs: {}\n",
    )
    .unwrap();
    let out = run_foreman(&[
        "ci-profile",
        "--cwd",
        tmp.path().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(EXIT_OK),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        json["workflows"][0]["triggers"],
        serde_json::json!(["pull_request", "push"])
    );
    assert_eq!(json["workflows"][1]["triggers"], serde_json::json!([]));
}

#[test]
fn installed_pair_routes_keep_host_paths_and_unfiltered_precedence()
-> Result<(), Box<dyn std::error::Error>> {
    let home = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let home = home.path().canonicalize()?;
    let cases = [
        (
            "claude",
            ".claude/plugins/cache/vulcancode-local/pair/1",
            ".claude-plugin/plugin.json",
        ),
        (
            "codex",
            ".codex/plugins/cache/vulcancode-local/pair/1",
            ".codex-plugin/plugin.json",
        ),
        (
            "agy",
            ".gemini/config/plugins/pair",
            ".gemini-plugin/plugin.json",
        ),
    ];
    for (_, rel, manifest) in cases {
        let plugin = home.join(rel);
        let manifest = plugin.join(manifest);
        fs::create_dir_all(manifest.parent().ok_or("missing manifest directory")?)?;
        fs::create_dir_all(plugin.join("skills/review"))?;
        fs::write(manifest, r#"{"name":"pair"}"#)?;
        fs::write(plugin.join("skills/review/SKILL.md"), "# Review")?;
    }
    fs::write(
        home.join(".claude/settings.json"),
        r#"{"enabledPlugins":{"pair@vulcancode-local":true}}"#,
    )?;
    fs::write(
        home.join(".claude/plugins/installed_plugins.json"),
        json!({"plugins":{"pair@vulcancode-local":[{"installPath":home.join(cases[0].1)}]}})
            .to_string(),
    )?;
    fs::write(
        home.join(".codex/config.toml"),
        "[plugins.\"pair@vulcancode-local\"]\nenabled = true\n",
    )?;

    for (host, rel, _) in cases.into_iter().chain([("", cases[2].1, "")]) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_foreman"));
        command.env("HOME", &home).current_dir(&home).args([
            "routes",
            "--route",
            "pair:review",
            "--json",
        ]);
        if !host.is_empty() {
            command.args(["--host", host]);
        }
        let out = command.output()?;
        assert_eq!(out.status.code(), Some(EXIT_OK), "{host}");
        let result: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(
            result["routes"][0]["source"],
            home.join(rel).join("skills/review").display().to_string(),
            "{host}"
        );
    }
    Ok(())
}

#[test]
fn routes_rejects_duplicate_host_config_keys_at_any_depth() {
    let home = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let config = home.path().join(".gemini/config");
    let pair = config.join("plugins/pair");
    fs::DirBuilder::new()
        .mode(0o755)
        .recursive(true)
        .create(pair.join("skills/review"))
        .unwrap();
    fs::write(pair.join("plugin.json"), r#"{"name":"pair"}"#).unwrap();
    fs::write(pair.join("skills/review/SKILL.md"), "# Review").unwrap();
    for (settings, exit) in [
        (r#"{"plugins":{"pair":{"enabled":true}}}"#, EXIT_OK),
        (
            r#"{"plugins":{"pair":{"enabled":false,"enabled":true}}}"#,
            EXIT_FINDINGS,
        ),
        (
            r#"{"plugins":{"pair":{"enabled":true}},"ignored":[{"same":0,"same":1}]}"#,
            EXIT_FINDINGS,
        ),
    ] {
        fs::write(config.join("config.json"), settings).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_foreman"))
            .env("HOME", home.path())
            .current_dir(home.path())
            .args(["routes", "--host", "agy", "--route", "review", "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(exit), "{settings}");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            json["routes"][0]["available"],
            exit == EXIT_OK,
            "{settings}"
        );
    }
}

#[test]
fn exclude_label_and_confirm_unlinked_cli_flags() {
    let snap = repo_path("contract/examples/snapshot.json");
    let ok = run_foreman(&[
        "plan",
        "--snapshot",
        &snap,
        "--exclude-label",
        "priority: p1",
        "--json",
    ]);
    assert_eq!(ok.status.code(), Some(EXIT_OK), "{ok:?}");
    let planned: Value = serde_json::from_slice(&ok.stdout).unwrap();
    validate_command_result("plan", &planned).expect("plan conforms to schema");
    assert!(planned["ready"].as_array().unwrap().is_empty());

    let conflict = run_foreman(&[
        "plan",
        "--snapshot",
        &snap,
        "--exclude-label",
        "priority: p2",
        "--goal",
        "/nonexistent.json",
    ]);
    assert_eq!(conflict.status.code(), Some(EXIT_USAGE_OR_ERROR));

    let missing_pr = run_foreman(&["rearm", "acme/app", "--confirm-unlinked"]);
    assert_eq!(missing_pr.status.code(), Some(EXIT_USAGE_OR_ERROR));
    assert!(
        String::from_utf8_lossy(&missing_pr.stderr).contains("--confirm-unlinked requires --pr")
    );
}

const SESSION_MAIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BOTH: &str = "--drafter-handle drafter-1 --verifier-handle verifier-1";

type SessionOutput = (Option<i32>, Value);

struct SessionWorld {
    _dir: TempDir,
    context: PathBuf,
    session: PathBuf,
}

impl SessionWorld {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let world = Self {
            _dir: dir,
            context: root.join("1.ctx.json"),
            session: root.join("1.verifier-session.json"),
        };
        world.write_brief("issue", json!(1));
        world
    }

    fn brief(field: &str, value: Value) -> Value {
        let mut brief = json!({
            "repo": "acme/app", "issue": 1, "issue_type": "Bug", "body": "text",
            "body_revision": "", "main": SESSION_MAIN, "design": false,
            "visual_qa": null, "unsupported_commands": [], "initial_draft_sha256": null
        });
        brief[field] = value;
        brief["body_revision"] = json!(sha256_hex(brief["body"].as_str().unwrap().as_bytes()));
        brief
    }

    fn write_brief(&self, field: &str, value: Value) {
        fs::write(&self.context, Self::brief(field, value).to_string()).unwrap();
    }

    fn run(&self, verb: &str, host: &str, body: &str, args: &[&str]) -> SessionOutput {
        let output = Command::new(env!("CARGO_BIN_EXE_foreman"))
            .args(["--json", "refine", "verifier-session", verb])
            .args(["--host", host, "--brief"])
            .arg(&self.context)
            .args(["--expect-revision", &sha256_hex(body.as_bytes())])
            .args(args)
            .output()
            .unwrap();
        let result = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        (output.status.code(), result)
    }

    fn bind(&self, args: &str) -> SessionOutput {
        let args: Vec<_> = args.split(' ').collect();
        self.run("bind", "claude", "text", &args)
    }

    fn check(&self, candidate: Option<&str>) -> SessionOutput {
        let mut args = vec!["--main", SESSION_MAIN];
        args.extend(candidate.iter().flat_map(|id| ["--candidate-handle", id]));
        self.run("check", "claude", "text", &args)
    }

    fn assert_unusable(&self, name: &str) {
        for (code, result) in [self.check(None), self.bind(BOTH)] {
            assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{name}: {result}");
            assert!(result.get("action").is_none(), "{name}: {result}");
        }
    }
}

fn assert_session(name: &str, (code, result): SessionOutput, action: &str) {
    let refused = action == "refused";
    let expected = if refused { EXIT_FINDINGS } else { EXIT_OK };
    assert_eq!(code, Some(expected), "{name}: {result}");
    assert_eq!(result["action"], action, "{name}: {result}");
    match action {
        "resume" => assert_eq!(result["verifier_handle"], "verifier-1", "{name}"),
        "bound" => {}
        _ => {
            assert!(result["reason"].is_string(), "{name}: {result}");
            assert!(result.get("verifier_handle").is_none(), "{name}: {result}");
        }
    }
}

#[test]
fn verifier_session_resumes_only_the_bound_independent_verifier() {
    let world = SessionWorld::new();
    let drafter = Some("drafter-1");
    assert_session("nothing recorded", world.check(None), "fresh");
    assert_session("bind", world.bind("--drafter-handle drafter-1"), "bound");
    assert_session("no verifier", world.check(None), "fresh");
    assert_session("drafter, no verifier", world.check(drafter), "refused");

    assert_session("bind", world.bind("--verifier-handle verifier-1"), "bound");
    let mode = fs::metadata(&world.session).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    for (name, candidate, action) in [
        ("bound handle", None, "resume"),
        ("matching candidate", Some("verifier-1"), "resume"),
        ("drafter", drafter, "refused"),
        ("unknown", Some("other"), "refused"),
    ] {
        assert_session(name, world.check(candidate), action);
    }

    let other_main = "b".repeat(40);
    for (name, host, body, main) in [
        ("host", "codex", "text", SESSION_MAIN),
        ("revision", "claude", "new", SESSION_MAIN),
        ("commit", "claude", "text", &other_main),
    ] {
        let result = world.run("check", host, body, &["--main", main]);
        assert_session(name, result, "refused");
    }
}

#[test]
fn verifier_session_is_invalid_after_the_brief_changes() {
    let world = SessionWorld::new();
    assert_session("bind", world.bind(BOTH), "bound");
    let main = "b".repeat(40);
    let leftover = sha256_hex(b"draft");
    for (field, value, body, main, action) in [
        ("repo", json!("acme/other"), "text", SESSION_MAIN, "refused"),
        ("issue", json!(2), "text", SESSION_MAIN, "refused"),
        ("body", json!("new"), "new", SESSION_MAIN, "refused"),
        ("main", json!(main), "text", &main, "refused"),
        (
            "initial_draft_sha256",
            json!(leftover),
            "text",
            SESSION_MAIN,
            "fresh",
        ),
    ] {
        world.write_brief(field, value);
        let result = world.run("check", "claude", body, &["--main", main]);
        assert_session(field, result, action);
    }

    let rebind = world.bind("--verifier-handle verifier-2");
    assert_session("new brief", rebind, "bound");
    let drafter = world.bind("--reset --verifier-handle drafter-1");
    assert_session("earlier drafter", drafter, "refused");
}

#[test]
fn verifier_session_bind_refuses_conflicting_handles() {
    let world = SessionWorld::new();
    let same = world.bind("--drafter-handle same --verifier-handle same");
    assert_session("same handle", same, "refused");
    for (name, args) in [
        ("no handle", &["--reset"][..]),
        ("empty", &["--verifier-handle", ""]),
        ("space", &["--verifier-handle", "verifier-1 "]),
        ("control", &["--drafter-handle", "a\nb"]),
    ] {
        let (code, _) = world.run("bind", "claude", "text", args);
        assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{name}");
    }
    assert!(!world.session.exists());

    assert_session("bind", world.bind("--drafter-handle drafter-1"), "bound");
    let before = fs::read(&world.session).unwrap();
    let args = ["--verifier-handle", "verifier-1"];
    let other_host = world.run("bind", "codex", "text", &args);
    assert_session("host change without a verifier", other_host, "refused");
    assert_eq!(fs::read(&world.session).unwrap(), before);

    assert_session("bind", world.bind(BOTH), "bound");
    assert_session("same handles", world.bind(BOTH), "bound");
    let before = fs::read(&world.session).unwrap();
    for (host, body, args) in [
        ("claude", "text", "--reset --verifier-handle drafter-1"),
        ("claude", "text", "--drafter-handle verifier-1"),
        ("claude", "text", "--verifier-handle verifier-2"),
        (
            "claude",
            "text",
            "--drafter-handle verifier-1 --verifier-handle verifier-2",
        ),
        ("codex", "text", BOTH),
        ("claude", "new", BOTH),
    ] {
        let split: Vec<_> = args.split(' ').collect();
        let name = format!("{host} {body} {args}");
        assert_session(&name, world.run("bind", host, body, &split), "refused");
        assert_eq!(fs::read(&world.session).unwrap(), before, "{name}");
        assert_session(&name, world.check(Some("verifier-2")), "refused");
    }

    let corrector = world.bind("--drafter-handle corrector");
    assert_session("corrector", corrector, "bound");
    assert_session("corrector", world.check(Some("corrector")), "refused");
    for args in ["", "--reset "] {
        let result = world.bind(&format!("{args}--verifier-handle corrector"));
        assert_session("corrector as verifier", result, "refused");
    }
    assert_session("verifier kept", world.check(Some("verifier-1")), "resume");

    let reset = world.bind("--reset --verifier-handle verifier-2");
    assert_session("reset", reset, "bound");
    assert_session("replaced", world.check(Some("verifier-1")), "refused");
}

#[test]
fn verifier_session_bind_keeps_a_contradictory_record() {
    let world = SessionWorld::new();
    assert_session("bind", world.bind(BOTH), "bound");
    let valid = fs::read_to_string(&world.session).unwrap();
    for (field, value) in [
        ("repo", json!("acme/other")),
        ("issue", json!(2)),
        ("body_revision", json!(sha256_hex(b"new"))),
        ("main", json!("b".repeat(40))),
        ("host", json!("codex")),
    ] {
        let mut record: Value = serde_json::from_str(&valid).unwrap();
        record["binding"][field] = value;
        let text = record.to_string();
        fs::write(&world.session, &text).unwrap();
        assert_session(field, world.bind("--drafter-handle other"), "refused");
        if field != "host" {
            let reset = world.bind("--reset --verifier-handle verifier-2");
            assert_session(field, reset, "refused");
        }
        assert_session(field, world.check(Some("verifier-1")), "refused");
        assert_eq!(fs::read_to_string(&world.session).unwrap(), text, "{field}");
    }
}

#[test]
fn publishing_the_same_brief_again_unbinds_the_verifier_but_keeps_drafters() {
    let world = SessionWorld::new();
    let root = world.context.parent().unwrap();
    let draft = root.join("1.md");
    let server = MockUnixRpcServer::start("refine.sock", move |_, _| {
        Ok(json!({
            "action": "brief", "issue": 1, "checkout_path": "/checkout",
            "context": SessionWorld::brief("issue", json!(1)),
            "assignments": {"drafter": "", "verifier": "", "correction": ""},
            "brief": {
                "version": 1, "repo": "acme/app", "draft_path": draft, "main": SESSION_MAIN,
                "issue": {"number": 1, "title": "Work", "state": "open"}, "truncated": false,
                "blockers": [], "running": [], "unlinked_prs": [],
                "instructions": "Draft", "template": ""
            }
        }))
    });
    let publish = || {
        let output = Command::new(env!("CARGO_BIN_EXE_foreman"))
            .arg("--socket")
            .arg(&server.socket_path)
            .args(["refine", "acme/app", "1", "--brief-file"])
            .arg(root.join("brief.md"))
            .output()
            .unwrap();
        output.status.code()
    };
    assert_eq!(publish(), Some(EXIT_OK));
    assert!(!world.session.exists());
    let context = fs::read(&world.context).unwrap();
    assert_session("bind", world.bind(BOTH), "bound");
    assert_session("bound", world.check(None), "resume");

    assert_eq!(publish(), Some(EXIT_OK));
    assert_eq!(fs::read(&world.context).unwrap(), context);
    assert_session("republished", world.check(None), "fresh");
    assert_session("old verifier", world.check(Some("verifier-1")), "fresh");
    assert_session("old drafter", world.check(Some("drafter-1")), "refused");
    let drafter = world.bind("--verifier-handle drafter-1");
    assert_session("old drafter", drafter, "refused");
    let args = ["--verifier-handle", "verifier-2"];
    let other_host = world.run("bind", "codex", "text", &args);
    assert_session("new host", other_host, "bound");

    fs::write(&world.session, "{").unwrap();
    assert_eq!(publish(), Some(EXIT_USAGE_OR_ERROR));
    assert_eq!(fs::read_to_string(&world.session).unwrap(), "{");
    fs::remove_file(&world.session).unwrap();
    symlink(&world.context, &world.session).unwrap();
    assert_eq!(publish(), Some(EXIT_USAGE_OR_ERROR));
    assert_eq!(fs::read(&world.context).unwrap(), context);
}

#[test]
fn verifier_session_fails_closed_on_unsafe_files() {
    let mut world = SessionWorld::new();
    assert_session("bind", world.bind(BOTH), "bound");
    let valid = fs::read_to_string(&world.session).unwrap();
    let verifier = ",\"verifier_handle\":\"verifier-1\"";
    for (name, text) in [
        ("empty", String::new()),
        ("truncated", valid[..valid.len() / 2].to_owned()),
        ("no verifier field", valid.replace(verifier, "")),
        ("same handles", valid.replace("verifier-1", "drafter-1")),
        ("control character", valid.replace("verifier-1", "a\\nb")),
    ] {
        assert_ne!(text, valid, "{name}");
        fs::write(&world.session, &text).unwrap();
        world.assert_unusable(name);
        assert_eq!(fs::read_to_string(&world.session).unwrap(), text, "{name}");
    }

    fs::write(&world.session, &valid).unwrap();
    fs::set_permissions(&world.session, fs::Permissions::from_mode(0o644)).unwrap();
    world.assert_unusable("mode 644");
    assert_eq!(fs::read_to_string(&world.session).unwrap(), valid);

    let root = world.context.parent().unwrap().to_owned();
    let target = root.join("target.json");
    fs::write(&target, &valid).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    for link in [&target, &root.join("absent")] {
        fs::remove_file(&world.session).unwrap();
        symlink(link, &world.session).unwrap();
        world.assert_unusable("symlinked session");
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), valid);
    fs::remove_file(&world.session).unwrap();

    let linked = root.join("linked");
    symlink(&root, &linked).unwrap();
    symlink(&world.context, root.join("2.ctx.json")).unwrap();
    fs::copy(&world.context, root.join("other.json")).unwrap();
    for context in [
        PathBuf::from("1.ctx.json"),
        root.join("../1.ctx.json"),
        linked.join("1.ctx.json"),
        root.join("2.ctx.json"),
        root.join("absent.ctx.json"),
        root.join("other.json"),
    ] {
        world.context = context;
        world.assert_unusable(world.context.to_str().unwrap());
    }
    assert!(!world.session.exists());
}

struct PassWorld {
    _dir: TempDir,
    state: PathBuf,
}

impl PassWorld {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let state = dir.path().canonicalize().unwrap().join("pass.json");
        Self { _dir: dir, state }
    }

    fn run_as(&self, repo: &str, args: &[&str]) -> SessionOutput {
        let output = Command::new(env!("CARGO_BIN_EXE_foreman"))
            .args(["--json", "refine", "pass-state", args[0], "--repo", repo])
            .arg("--state")
            .arg(&self.state)
            .args(&args[1..])
            .output()
            .unwrap();
        let result = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        (output.status.code(), result)
    }

    fn reader(&self, verb: &str, handle: &str, cursor: &str) -> SessionOutput {
        self.run_as("acme/app", &[verb, "--handle", handle, "--cursor", cursor])
    }

    fn assert_refused(&self, repo: &str, args: &[&str]) {
        let before = fs::read(&self.state).ok();
        let (code, result) = self.run_as(repo, args);
        assert_eq!(code, Some(EXIT_FINDINGS), "{args:?}: {result}");
        assert_eq!(result["action"], "refused", "{args:?}");
        assert!(result["reason"].is_string(), "{args:?}: {result}");
        assert_eq!(fs::read(&self.state).ok(), before, "{args:?}");
    }

    fn assert_unusable(&self, name: &str) {
        for args in [
            &["arm-reader", "--handle", "r9", "--cursor", "999"][..],
            &["consume-reader", "--handle", "r1", "--cursor", "999"],
            &["reserve", "--issues", "99"],
            &["complete", "--issue", "20"],
            &["refresh-pass"],
        ] {
            let (code, result) = self.run_as("acme/app", args);
            assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{name} {args:?}: {result}");
            assert!(result.get("action").is_none(), "{name} {args:?}: {result}");
        }
    }
}

fn assert_pass((code, result): SessionOutput, action: &str, sets: [&[u64]; 3]) {
    assert_eq!(code, Some(EXIT_OK), "{action}: {result}");
    assert_eq!(result["action"], action);
    let [in_progress, tried, written] = sets;
    assert_eq!(result["in_progress"], json!(in_progress), "{result}");
    assert_eq!(result["tried"], json!(tried), "{result}");
    assert_eq!(result["written"], json!(written), "{result}");
}

#[test]
fn pass_state_backfills_after_a_merge_while_a_verifier_is_blocked() {
    let event_first = [
        ("consume-reader --handle r1 --cursor 105", "consumed"),
        ("refresh-pass", "refreshed"),
        ("reserve --issues 20", "refused"),
        ("reserve --issues 21", "reserved"),
        ("arm-reader --handle r2 --cursor 105", "armed"),
        ("complete --issue 20", "completed"),
    ];
    let completion_first = [
        ("complete --issue 20", "completed"),
        ("reserve --issues 21", "reserved"),
        ("arm-reader --handle r2 --cursor 105", "refused"),
        ("consume-reader --handle r1 --cursor 105", "consumed"),
        ("refresh-pass", "refreshed"),
        ("arm-reader --handle r2 --cursor 105", "armed"),
    ];
    for (steps, tried) in [
        (event_first, json!([20, 21])),
        (completion_first, json!([21])),
    ] {
        let world = PassWorld::new();
        let run = |command: &str, action: &str| {
            let args: Vec<_> = command.split(' ').collect();
            if action == "refused" {
                return world.assert_refused("acme/app", &args);
            }
            let (code, result) = world.run_as("Acme/App", &args);
            assert_eq!(code, Some(EXIT_OK), "{command}: {result}");
            assert_eq!(result["action"], action, "{command}");
        };
        run("reserve --issues 10", "reserved");
        run("complete --issue 10 --written", "completed");
        run("arm-reader --handle r1 --cursor 100", "armed");
        run("reserve --issues 20", "reserved");
        for (command, action) in steps {
            run(command, action);
        }
        run("reserve --issues 21", "refused");
        run("arm-reader --handle r3 --cursor 106", "refused");
        let state: Value = serde_json::from_slice(&fs::read(&world.state).unwrap()).unwrap();
        let expected = json!({
            "repo": "acme/app", "event_cursor": 105, "pending_reader": "r2",
            "in_progress": [21], "tried": tried, "written": []
        });
        assert_eq!(state, expected);
        let mode = fs::metadata(&world.state).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn private_state_that_would_exceed_the_read_limit_is_not_published() {
    const LIMIT: usize = 1024 * 1024;
    let world = PassWorld::new();
    let run = |args: &[&str]| world.run_as("acme/app", args);
    assert_eq!(run(&["refresh-pass"]).0, Some(EXIT_OK));
    let mut state: Value = serde_json::from_slice(&fs::read(&world.state).unwrap()).unwrap();
    let entry = "1000000000,".len();
    let count = (LIMIT - state.to_string().len()) / entry;
    state["tried"] = (0..count).map(|n| 1_000_000_000 + n).collect();
    let full = state.to_string();
    assert!((LIMIT - entry..=LIMIT).contains(&full.len()));
    fs::write(&world.state, &full).unwrap();
    let (code, result) = run(&["reserve", "--issues", "20000000000"]);
    assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{result}");
    assert_eq!(fs::read_to_string(&world.state).unwrap(), full);
    assert_pass(run(&["refresh-pass"]), "refreshed", [&[], &[], &[]]);

    let world = SessionWorld::new();
    assert_session("bind", world.bind(BOTH), "bound");
    let mut session: Value = serde_json::from_slice(&fs::read(&world.session).unwrap()).unwrap();
    let filler = "x".repeat(LIMIT - session.to_string().len());
    session["drafter_handles"] = json!([filler]);
    let full = session.to_string();
    assert!(full.len() <= LIMIT);
    fs::write(&world.session, &full).unwrap();
    let (code, result) = world.bind("--drafter-handle corrector-beyond-the-limit");
    assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{result}");
    assert_eq!(fs::read_to_string(&world.session).unwrap(), full);
    assert_session("still readable", world.check(None), "resume");
}

#[test]
fn pass_state_refuses_a_second_event_reader() {
    let world = PassWorld::new();
    let consume = |handle, cursor| {
        world.assert_refused(
            "acme/app",
            &["consume-reader", "--handle", handle, "--cursor", cursor],
        );
    };
    let arm = |handle, cursor| {
        world.assert_refused(
            "acme/app",
            &["arm-reader", "--handle", handle, "--cursor", cursor],
        );
    };
    consume("r1", "100");
    assert!(!world.state.exists());
    assert_eq!(world.reader("arm-reader", "r1", "100").0, Some(EXIT_OK));
    for handle in ["r1", "r2"] {
        arm(handle, "101");
    }
    consume("r2", "101");
    consume("r1", "99");
    assert_eq!(world.reader("consume-reader", "r1", "100").0, Some(EXIT_OK));
    consume("r1", "100");
    arm("r2", "99");
    for handle in ["", "a b", "a\nb"] {
        let (code, _) = world.reader("arm-reader", handle, "100");
        assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{handle:?}");
    }
    assert_eq!(world.reader("arm-reader", "r2", "100").0, Some(EXIT_OK));
}

#[test]
fn pass_state_refuses_a_duplicate_active_draft() {
    let world = PassWorld::new();
    let run = |args: &[&str]| world.run_as("acme/app", args);
    let refuse = |args: &[&str]| world.assert_refused("acme/app", args);
    refuse(&["complete", "--issue", "20"]);
    run(&["reserve", "--issues", "20,21,23"]);
    assert_eq!(world.reader("arm-reader", "r2", "105").0, Some(EXIT_OK));

    refuse(&["arm-reader", "--handle", "r3", "--cursor", "106"]);
    refuse(&["reserve", "--issues", "20,22"]);
    refuse(&["reserve", "--issues", "22,20"]);
    refuse(&["complete", "--issue", "22"]);
    let completed = run(&["complete", "--issue", "20", "--written"]);
    assert_pass(completed, "completed", [&[21, 23], &[20, 21, 23], &[20]]);
    refuse(&["reserve", "--issues", "20,22"]);
    refuse(&["complete", "--issue", "20", "--written"]);
    let completed = run(&["complete", "--issue", "23"]);
    assert_pass(completed, "completed", [&[21], &[20, 21, 23], &[20]]);

    refuse(&["refresh-pass", "--open-written", "20,21"]);
    let kept = run(&["refresh-pass", "--open-written", "20"]);
    assert_pass(kept, "refreshed", [&[21], &[20, 21], &[20]]);
    let retired = run(&["refresh-pass", "--open-written", ""]);
    assert_eq!(retired.1["pending_reader"], "r2");
    assert_eq!(retired.1["event_cursor"], 105);
    assert_pass(retired, "refreshed", [&[21], &[21], &[]]);
    let again = run(&["reserve", "--issues", "20,23"]);
    assert_pass(again, "reserved", [&[20, 21, 23], &[20, 21, 23], &[]]);
}

#[test]
fn pass_state_fails_closed_on_another_repository_and_unsafe_files() {
    let mut world = PassWorld::new();
    let run = |args: &[&str]| world.run_as("acme/app", args);
    run(&["reserve", "--issues", "20,21"]);
    run(&["complete", "--issue", "21", "--written"]);
    assert_eq!(world.reader("arm-reader", "r1", "100").0, Some(EXIT_OK));
    for args in [
        &["arm-reader", "--handle", "r2", "--cursor", "101"][..],
        &["consume-reader", "--handle", "r1", "--cursor", "101"],
        &["reserve", "--issues", "22"],
        &["complete", "--issue", "20"],
        &["refresh-pass", "--open-written", "21"],
    ] {
        world.assert_refused("acme/other", args);
    }
    for issues in ["", "0", "22,", "22,x"] {
        let (code, _) = run(&["reserve", "--issues", issues]);
        assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{issues:?}");
    }

    let valid = fs::read_to_string(&world.state).unwrap();
    for (name, text) in [
        ("empty", String::new()),
        ("truncated", valid[..valid.len() / 2].to_owned()),
        ("unknown field", valid.replacen('{', "{\"goal\":null,", 1)),
        (
            "missing reader",
            valid.replace("\"pending_reader\":\"r1\",", ""),
        ),
        ("reader with a space", valid.replace("\"r1\"", "\"r 1\"")),
        ("invalid repo", valid.replace("acme/app", "acme")),
        ("untried issue", valid.replace("[20,21]", "[21]")),
        ("written in progress", valid.replace("[21]", "[20]")),
    ] {
        assert_ne!(text, valid, "{name}");
        fs::write(&world.state, &text).unwrap();
        world.assert_unusable(name);
        assert_eq!(fs::read_to_string(&world.state).unwrap(), text, "{name}");
    }

    fs::write(&world.state, &valid).unwrap();
    for mode in [0o644, 0o640, 0o602, 0o700] {
        fs::set_permissions(&world.state, fs::Permissions::from_mode(mode)).unwrap();
        world.assert_unusable(&format!("mode {mode:o}"));
        assert_eq!(fs::read_to_string(&world.state).unwrap(), valid);
        let kept = fs::metadata(&world.state).unwrap().permissions().mode();
        assert_eq!(kept & 0o777, mode);
    }

    let root = world.state.parent().unwrap().to_owned();
    let target = root.join("target.json");
    fs::write(&target, &valid).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    for link in [&target, &root.join("absent")] {
        fs::remove_file(&world.state).unwrap();
        symlink(link, &world.state).unwrap();
        world.assert_unusable("symlinked state");
    }
    assert!(!root.join("absent").exists());

    let linked = root.join("linked");
    symlink(&root, &linked).unwrap();
    for state in [
        PathBuf::from("target.json"),
        root.join("target.json/"),
        root.join("target.json/."),
        root.join("../target.json"),
        linked.join("target.json"),
        root.join("absent/pass.json"),
        root.clone(),
    ] {
        world.state = state;
        world.assert_unusable(world.state.to_str().unwrap());
        assert_eq!(fs::read_to_string(&target).unwrap(), valid);
    }
}
