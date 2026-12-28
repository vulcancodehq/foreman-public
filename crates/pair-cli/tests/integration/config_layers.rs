use std::fs;
use std::os::unix::fs::PermissionsExt;

use foreman_protocol::EXIT_OK;
use serde_json::{Value, json};

use super::{private_tempdir, run_pair};

#[cfg(debug_assertions)]
#[test]
fn pair_config_show_reports_retired_role_settings_and_the_roles_file() {
    let tmp = private_tempdir();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let system = tmp.path().join("system.json");
    let user = tmp.path().join("user.json");
    let dot_pair = repo.join(".pair.json");
    let roles = tmp.path().join("roles.json");
    for (path, contents, mode) in [
        (&system, r#"{"implementer_model":"sonnet"}"#, 0o644),
        (
            &user,
            r#"{"reviewer_model":"sonnet","max_rounds":4}"#,
            0o600,
        ),
        (&dot_pair, r#"{"designer_model":"sonnet"}"#, 0o644),
        (
            &roles,
            r#"{"version":1,"revision":1,"updated_at":"2026-12-15T00:00:00Z","roles":{"implementer":{"claude":{"model":"opus","effort":"high"},"codex":{"model":"gpt-6.2-sol","effort":"ultra"}}}}"#,
            0o644,
        ),
    ] {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    let (code, stdout, stderr) = run_pair(
        &[
            "config",
            "show",
            "--config",
            user.to_str().unwrap(),
            "--cwd",
            repo.to_str().unwrap(),
            "--json",
        ],
        &[
            ("PAIR_TEST_SYSTEM_CONFIG", system.to_str().unwrap()),
            ("PAIR_TEST_ROLES_FILE", roles.to_str().unwrap()),
        ],
    );
    assert_eq!(code, EXIT_OK, "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        report["leftover_role_keys"],
        json!([
            {"path": system, "key": "implementer_model"},
            {"path": user, "key": "reviewer_model"},
            {"path": dot_pair, "key": "designer_model"}
        ])
    );
    for key in ["implementer_model", "designer_model", "reviewer_model"] {
        assert!(report["config"].get(key).is_none());
    }
    assert_eq!(report["config"]["max_rounds"], 4);
    assert_eq!(
        report["roles_file"],
        json!({"path": roles, "state": "ok", "error": null})
    );
    assert_eq!(
        report["roles"],
        json!({
            "implementer": null,
            "designer":null, "reviewer":null, "qa":null
        })
    );
    assert_eq!(
        report["implementer_harnesses"],
        json!({
            "claude": {"model":"opus","effort":"high","harness":"claude"},
            "codex": {"model":"gpt-6.2-sol","effort":"ultra","harness":"codex"}
        })
    );
    assert_eq!(report["implementer_providers"], json!({}));

    let glm = json!({"provider": "opencode", "model": "glm-5", "effort": "high"});
    let native = json!({"model": "opus", "effort": "high"});
    let choice = json!({"model": "opus", "effort": "high", "harness": "claude"});
    let invalid = json!({"provider": "opencode", "model": "bad..model"});
    for (implementer, state, role, routes) in [
        (
            json!({"claude": native, "glm": glm}),
            "ok",
            choice.clone(),
            json!({"glm": glm}),
        ),
        (json!({"glm": glm}), "ok", Value::Null, json!({"glm": glm})),
        (
            json!({"claude": native, "glm": invalid}),
            "invalid",
            choice,
            json!({}),
        ),
    ] {
        let file = json!({
            "version": 1, "revision": 1, "updated_at": "",
            "roles": {"implementer": implementer},
        });
        fs::write(&roles, file.to_string()).unwrap();
        let (code, stdout, stderr) = run_pair(
            &[
                "config",
                "show",
                "--config",
                user.to_str().unwrap(),
                "--json",
            ],
            &[
                ("PAIR_TEST_SYSTEM_CONFIG", system.to_str().unwrap()),
                ("PAIR_TEST_ROLES_FILE", roles.to_str().unwrap()),
            ],
        );
        assert_eq!(code, EXIT_OK, "{stderr}");
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["roles_file"]["state"], state, "{implementer}");
        assert_eq!(report["roles"]["implementer"], role, "{implementer}");
        assert_eq!(report["implementer_providers"], routes, "{implementer}");
    }
}

#[test]
fn pair_config_evidence_repeat_uses_the_launcher_policy() {
    let tmp = private_tempdir();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let cwd = repo.join("../repo");
    let repo_config = cwd.join(".pair.json");
    fs::write(&repo_config, r#"{"evidence_repeat":"once-per-pr"}"#).unwrap();
    let user_config = tmp.path().join("user.json");
    fs::write(&user_config, r#"{"evidence_repeat":"every-head"}"#).unwrap();
    fs::set_permissions(&user_config, fs::Permissions::from_mode(0o600)).unwrap();
    let launcher = tmp.path().join("launcher.json");
    let launcher_source = format!("launcher (PAIR_LAUNCHER_FILE={})", launcher.display());

    for (launcher_json, value, source) in [
        (None, "once-per-pr", repo_config.to_str().unwrap()),
        (Some(r#"{"config":{}}"#), "every-head", "default"),
        (
            Some(r#"{"config":{"evidence_repeat":"every-head","performance_app_id":42}}"#),
            "every-head",
            launcher_source.as_str(),
        ),
    ] {
        let envs = if let Some(json) = launcher_json {
            fs::write(&launcher, json).unwrap();
            vec![("PAIR_LAUNCHER_FILE", launcher.to_str().unwrap())]
        } else {
            vec![]
        };
        let (code, stdout, stderr) = run_pair(
            &[
                "config",
                "show",
                "--config",
                user_config.to_str().unwrap(),
                "--cwd",
                cwd.to_str().unwrap(),
                "--json",
            ],
            &envs,
        );
        assert_eq!(code, EXIT_OK, "{stderr}");
        let output: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(output["repo_path"], repo_config.to_str().unwrap());
        assert_eq!(output["config"]["evidence_repeat"], value);
        assert_eq!(output["sources"]["evidence_repeat"], source);
    }
}
