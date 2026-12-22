use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR};
use serde_json::Value;

use super::{private_tempdir, run_pair};

#[test]
fn pair_config_set_refuses_retired_role_settings_without_writing() {
    let tmp = private_tempdir();
    let config = tmp.path().join("config.json");
    let stored =
        r#"{"implementer_model":"sonnet","designer_model":"sonnet","reviewer_model":"sonnet"}"#;
    fs::write(&config, stored).unwrap();
    for (role, key, value) in [
        ("implementer", "implementer_model", "opus"),
        ("implementer", "implementer_effort", "high"),
        ("designer", "designer_model", "opus"),
        ("designer", "designer_effort", "high"),
        ("reviewer", "reviewer_model", "opus"),
        ("reviewer", "reviewer_effort", "high"),
    ] {
        let (code, _, stderr) = run_pair(
            &[
                "config",
                "--config",
                config.to_str().unwrap(),
                "set",
                key,
                value,
            ],
            &[],
        );
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{key}: {stderr}");
        assert!(
            stderr.contains(&format!("foreman roles set {role}")),
            "{stderr}"
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), stored);
    }
}

#[test]
fn pair_config_show_get_set_unset_atomic_0600_and_rejections() {
    let tmp = private_tempdir();
    let cfg_path = tmp.path().join("pair/config.json");

    let (code, stdout, stderr) = run_pair(
        &[
            "config",
            "--config",
            cfg_path.to_str().unwrap(),
            "set",
            "max_rounds",
            "7",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_OK, "config set failed: {stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["value"], 7);
    let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let (code, stdout, stderr) = run_pair(
        &[
            "config",
            "--config",
            cfg_path.to_str().unwrap(),
            "get",
            "max_rounds",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_OK, "config get failed: {stderr}");
    let got: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(got["value"], 7);
    assert_eq!(got["source"], cfg_path.display().to_string());

    let (code, stdout, stderr) = run_pair(
        &[
            "config",
            "--config",
            cfg_path.to_str().unwrap(),
            "show",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_OK, "config show failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["config"]["max_rounds"],
        7
    );

    let (code, stdout, stderr) = run_pair(
        &[
            "config",
            "--config",
            cfg_path.to_str().unwrap(),
            "unset",
            "max_rounds",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_OK, "config unset failed: {stderr}");
    let unset_val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(unset_val["removed"], true);
    assert_eq!(unset_val["config"]["max_rounds"], 5);
    assert_eq!(
        fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    for (k, v) in [
        ("evidence_repeat", "once-per-pr"),
        ("max_rounds", "10"),
        ("qa_wait_seconds", "60"),
        ("split_min_lines", "500"),
    ] {
        let (code, _, stderr) = run_pair(
            &[
                "config",
                "--config",
                cfg_path.to_str().unwrap(),
                "set",
                k,
                v,
                "--json",
            ],
            &[],
        );
        assert_eq!(code, EXIT_OK, "expected valid set {k}={v}: {stderr}");
    }

    let real_target = tmp.path().join("real.json");
    fs::write(&real_target, "{}").unwrap();
    let sym_target = tmp.path().join("sym-config.json");
    symlink(&real_target, &sym_target).unwrap();
    let dangling_target = tmp.path().join("dangling-config.json");
    symlink(tmp.path().join("missing-target.json"), &dangling_target).unwrap();
    let sym_parent = tmp.path().join("sym-parent");
    symlink(tmp.path().join("pair"), &sym_parent).unwrap();
    let through_sym_parent = sym_parent.join("config.json");

    let cfg_str = cfg_path.to_str().unwrap();
    let sym_target_str = sym_target.to_str().unwrap();
    let dangling_str = dangling_target.to_str().unwrap();
    let sym_parent_cfg_str = through_sym_parent.to_str().unwrap();
    let bad_invocations: &[&[&str]] = &[
        &["config", "--config", cfg_str, "get", "bogus_key"],
        &["config", "--config", cfg_str, "set", "harness", "codex"],
        &["config", "--config", cfg_str, "set", "max_rounds", "0"],
        &["config", "--config", cfg_str, "set", "max_rounds", "11"],
        &[
            "config",
            "--config",
            cfg_str,
            "set",
            "qa_wait_seconds",
            "59",
        ],
        &[
            "config",
            "--config",
            cfg_str,
            "set",
            "qa_wait_seconds",
            "7201",
        ],
        &[
            "config",
            "--config",
            cfg_str,
            "set",
            "split_min_lines",
            "9007199254740992",
        ],
        &[
            "config",
            "--config",
            cfg_str,
            "set",
            "evidence_repeat",
            "once",
        ],
        &["config", "--config", "../escape.json", "show"],
        &[
            "config",
            "--config",
            "/etc/pair/config.json",
            "set",
            "max_rounds",
            "3",
        ],
        &[
            "config",
            "--config",
            sym_target_str,
            "set",
            "max_rounds",
            "3",
        ],
        &["config", "--config", dangling_str, "set", "max_rounds", "3"],
        &[
            "config",
            "--config",
            sym_parent_cfg_str,
            "set",
            "max_rounds",
            "3",
        ],
    ];
    for args in bad_invocations {
        let (code, _, _) = run_pair(args, &[]);
        assert_eq!(
            code, EXIT_USAGE_OR_ERROR,
            "expected usage error for {args:?}"
        );
    }

    let (code, _, _) = run_pair(
        &["config", "set", "max_rounds", "3"],
        &[("XDG_CONFIG_HOME", "/etc")],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    #[cfg(target_os = "macos")]
    {
        let (code, _, _) = run_pair(
            &[
                "config",
                "--config",
                "/private/etc/pair/config.json",
                "set",
                "max_rounds",
                "3",
            ],
            &[],
        );
        assert_eq!(code, EXIT_USAGE_OR_ERROR);
        let (code, _, _) = run_pair(
            &["config", "set", "max_rounds", "3"],
            &[("XDG_CONFIG_HOME", "/private/etc")],
        );
        assert_eq!(code, EXIT_USAGE_OR_ERROR);
    }

    let (code, stdout, stderr) = run_pair(
        &[
            "config",
            "show",
            "--config",
            cfg_path.to_str().unwrap(),
            "--cwd",
            tmp.path().to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(
        code, EXIT_OK,
        "config show trailing --config/--cwd failed: {stderr}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["path"],
        cfg_path.display().to_string()
    );
}

#[test]
fn pair_config_unset_removes_leftover_role_keys_when_config_is_usable() {
    let tmp = private_tempdir();
    let cfg = tmp.path().join("config.json");
    let cwd = tmp.path().to_str().unwrap();
    for &key in foreman_protocol::models::PAIR_ROLE_KEYS {
        let args = [
            "config",
            "--config",
            cfg.to_str().unwrap(),
            "--cwd",
            cwd,
            "unset",
            key,
            "--json",
        ];
        fs::write(
            &cfg,
            serde_json::json!({key: "invalid", "max_rounds": 7}).to_string(),
        )
        .unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();

        let (code, stdout, stderr) = run_pair(&args, &[]);
        assert_eq!(code, EXIT_OK, "{key}: {stderr}");
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap()["removed"],
            true
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&cfg).unwrap()).unwrap(),
            serde_json::json!({"max_rounds": 7})
        );
        assert_eq!(
            fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fs::remove_file(&cfg).unwrap();
    fs::write(
        tmp.path().join(".pair.json"),
        r#"{"max_rounds":"invalid","unknown_config_key":true}"#,
    )
    .unwrap();
    for stored in [None, Some(r#"{"reviewer_effort":"high","max_rounds":7}"#)] {
        if let Some(contents) = stored {
            fs::write(&cfg, contents).unwrap();
            fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let (code, _, _) = run_pair(
            &[
                "config",
                "--config",
                cfg.to_str().unwrap(),
                "--cwd",
                cwd,
                "unset",
                "reviewer_effort",
            ],
            &[],
        );
        assert_eq!(code, EXIT_USAGE_OR_ERROR);
        match stored {
            Some(contents) => assert_eq!(fs::read_to_string(&cfg).unwrap(), contents),
            None => assert!(!cfg.exists()),
        }
    }
}
