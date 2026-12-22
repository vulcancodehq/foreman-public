//! End-to-end CLI tests for `foreman`: `--version`, `lint`, `plan`, `--under`,
//! `--json` contract schema conformance, and exit codes `0` / `1` / `2`.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};

use foreman_contract::schema::{validate_command_error, validate_command_result};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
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
        ("openrouter", true, EXIT_OK),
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
fn version_flag_exits_ok_and_prints_name_and_version() {
    for flag in ["--version", "-v", "-V"] {
        let out = run_foreman(&[flag]);
        assert_eq!(out.status.code(), Some(EXIT_OK), "{flag}");
        assert!(
            String::from_utf8(out.stdout)
                .unwrap()
                .starts_with("foreman "),
            "{flag}"
        );
    }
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
    // 1. Offline plan on example snapshot.json -> exit 0, valid plan schema.
    let snap = repo_path("contract/examples/snapshot.json");
    let out = run_foreman(&["plan", "--snapshot", &snap, "--json"]);
    assert_eq!(out.status.code(), Some(EXIT_OK));
    validate_command_result("plan", &serde_json::from_slice(&out.stdout).unwrap()).unwrap();

    // 2-3. Plan on all-states.yml (with and without --under 3 -> exit 1).
    let state_fixture = repo_path("test/fixtures/state/all-states.yml");
    for (extra, expected_ready, expected_targets) in [
        (&[][..], vec![4u64, 13], None),
        (
            &["--under", "3"][..],
            vec![4u64],
            Some(serde_json::json!([4])),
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

    // 4. Clean fixture plan -> exit 0 in human output mode.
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
    // Usage errors (with or without --json, including bad --today dates) -> exit 2, empty stdout, stderr non-empty.
    for args in [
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
fn routes_use_the_first_skill_in_each_hosts_search_order() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    let home = root.join("home");
    let cwd = root.join("repo");
    for (base, rel) in [
        (&cwd, ".claude/skills/foreman-setup"),
        (&cwd, ".agents/skills/foreman-setup"),
        (&home, ".claude/skills/foreman-coordinator"),
        (&home, ".codex/skills/foreman-coordinator"),
        (&home, ".agents/skills/foreman-coordinator"),
        (&home, ".gemini/config/skills/foreman-coordinator"),
        (&home, ".gemini/skills/foreman-coordinator"),
    ] {
        let skill = base.join(rel);
        fs::create_dir_all(&skill)?;
        fs::write(skill.join("SKILL.md"), "# Test skill")?;
    }

    for (host, local_dir, user_dir) in [
        ("claude", ".claude/skills", ".claude/skills"),
        ("codex", ".agents/skills", ".agents/skills"),
        ("agy", ".agents/skills", ".gemini/config/skills"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_foreman"))
            .env("HOME", &home)
            .current_dir(&cwd)
            .args(["routes", "--host", host, "--json"])
            .output()?;
        assert_eq!(out.status.code(), Some(EXIT_OK), "{host}");
        let result: Value = serde_json::from_slice(&out.stdout)?;
        let routes = result["routes"].as_array().ok_or("missing routes")?;
        for (id, path) in [
            ("setup", cwd.join(local_dir).join("foreman-setup")),
            (
                "coordinate",
                home.join(user_dir).join("foreman-coordinator"),
            ),
        ] {
            let route = routes
                .iter()
                .find(|r| r["id"] == id)
                .ok_or("missing route")?;
            assert_eq!(route["source"], path.display().to_string(), "{host} {id}");
        }
    }
    Ok(())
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
