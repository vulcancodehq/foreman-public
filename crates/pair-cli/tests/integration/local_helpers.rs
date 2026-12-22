use std::fs;
use std::os::unix::fs::PermissionsExt;

use foreman_protocol::{EXIT_FINDINGS, EXIT_OK};
use foreman_test_support::git;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::run_pair;

#[test]
fn pair_comment_check_files_staged_and_base_modes() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();

    let clean_rs = repo.join("src/clean.rs");
    fs::write(
        &clean_rs,
        "// Standard explanation\n// eslint-disable-next-line finding #1\nfn f() {}\n",
    )
    .unwrap();
    let bad_rs = repo.join("src/bad.rs");
    fs::write(
        &bad_rs,
        "// Fixed finding #2.3\n// Per Pair review, guard empty input\nfn g() {}\n",
    )
    .unwrap();
    let prose_md = repo.join("NOTES.md");
    fs::write(&prose_md, "// Per Pair review, finding #1\n").unwrap();

    let (code, stdout, stderr) = run_pair(
        &[
            "comment-check",
            "--files",
            clean_rs.to_str().unwrap(),
            prose_md.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_OK, "clean files check failed: {stderr}");
    assert!(
        serde_json::from_str::<Value>(&stdout).unwrap()["matches"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let (code, stdout, _) = run_pair(
        &[
            "comment-check",
            "--files",
            bad_rs.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_FINDINGS);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    let matches = parsed["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["rule"], "numbered-finding");
    assert_eq!(matches[1]["rule"], "reviewer-attribution");

    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["add", "src/clean.rs", "NOTES.md"]);
    git(&repo, &["commit", "-m", "base"]);

    git(&repo, &["add", "src/bad.rs"]);
    let (code, stdout, _) = run_pair(
        &[
            "comment-check",
            "--staged",
            "--cwd",
            repo.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["matches"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    git(&repo, &["commit", "-m", "add bad comments"]);
    let (code, stdout, _) = run_pair(
        &[
            "comment-check",
            "--base",
            "HEAD~1",
            "--cwd",
            repo.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["base"],
        "HEAD~1"
    );
}

#[cfg(debug_assertions)]
#[test]
fn pair_attribution_reads_roles_and_launcher_without_leaking_secrets() {
    let tmp = TempDir::new().unwrap();
    let xdg = tmp.path().join("xdg");
    let pair_dir = xdg.join("pair");
    fs::create_dir_all(&pair_dir).unwrap();
    fs::write(
        pair_dir.join("config.json"),
        r#"{ "implementer_model": "sonnet", "reviewer_model": "sonnet", "reviewer_effort": "medium", "private_key_path": "/secret/path/key.pem" }"#,
    )
    .unwrap();
    fs::set_permissions(
        pair_dir.join("config.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let launcher = tmp.path().join("launcher.json");
    fs::write(
        &launcher,
        r#"{ "implementer": { "model": "sonnet", "effort": "medium", "resolved_model": "claude-sonnet-4-6" } }"#,
    )
    .unwrap();

    let roles = tmp.path().join("roles.json");
    let write_reviewer = |model: &str| {
        fs::write(
            &roles,
            json!({
                "version":1,"revision":1,"updated_at":"2026-12-15T00:00:00Z",
                "roles":{"reviewer":{"model":model,"effort":"high"}}
            })
            .to_string(),
        )
        .unwrap();
    };
    write_reviewer("opus");

    let (code, stdout, stderr) = run_pair(
        &[
            "attribution",
            "--cwd",
            tmp.path().to_str().unwrap(),
            "--json",
        ],
        &[
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
            ("PAIR_TEST_ROLES_FILE", roles.to_str().unwrap()),
            ("PAIR_LAUNCHER_FILE", launcher.to_str().unwrap()),
        ],
    );
    assert_eq!(code, EXIT_OK, "attribution failed: {stderr}");
    assert!(!stdout.contains("/secret/path/key.pem"));
    let val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        val["implementer_line"],
        "Implemented by Sonnet (claude-sonnet-4-6), effort medium"
    );
    assert_eq!(
        val["reviewer_line"],
        "Review performed by Opus, effort high"
    );

    let (code, stdout, _) = run_pair(
        &[
            "attribution",
            "--implementer",
            "--cwd",
            tmp.path().to_str().unwrap(),
        ],
        &[
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
            ("PAIR_LAUNCHER_FILE", launcher.to_str().unwrap()),
        ],
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        stdout.trim(),
        "Implemented by Sonnet (claude-sonnet-4-6), effort medium"
    );

    let (code, stdout, stderr) = run_pair(
        &[
            "attribution",
            "--cwd",
            tmp.path().to_str().unwrap(),
            "--json",
        ],
        &[("XDG_CONFIG_HOME", xdg.to_str().unwrap())],
    );
    assert_eq!(
        code, EXIT_OK,
        "attribution without launcher failed: {stderr}"
    );
    let no_launcher: Value = serde_json::from_str(&stdout).unwrap();
    assert!(no_launcher["implementer_line"].is_null());
    for field in ["reviewer_line", "reviewer_model", "reviewer_effort"] {
        assert!(no_launcher.get(field).is_none());
    }

    let (code, stdout, _) = run_pair(
        &[
            "attribution",
            "--implementer",
            "--cwd",
            tmp.path().to_str().unwrap(),
        ],
        &[("XDG_CONFIG_HOME", xdg.to_str().unwrap())],
    );
    assert_eq!(code, EXIT_OK);
    assert!(stdout.trim().is_empty());

    write_reviewer("gemini-4-carbon");
    fs::write(
        &launcher,
        r#"{ "implementer": { "model": "gemini-4-neon", "effort": "xhigh", "resolved_model": "gemini-4-neon-xhigh" } }"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_pair(
        &[
            "attribution",
            "--cwd",
            tmp.path().to_str().unwrap(),
            "--json",
        ],
        &[
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
            ("PAIR_TEST_ROLES_FILE", roles.to_str().unwrap()),
            ("PAIR_LAUNCHER_FILE", launcher.to_str().unwrap()),
        ],
    );
    assert_eq!(code, EXIT_OK, "agy attribution failed: {stderr}");
    let agy_attr: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        agy_attr["implementer_line"],
        "Implemented by Gemini 4 Neon (gemini-4-neon), effort xhigh"
    );
    assert_eq!(
        agy_attr["reviewer_line"],
        "Review performed by Gemini 4 Carbon, effort high"
    );

    fs::write(
        &launcher,
        r#"{ "implementer": { "model": "claude-fable-5-2", "effort": "high", "resolved_model": "claude-fable-5-2-20261201" } }"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_pair(
        &[
            "attribution",
            "--implementer",
            "--cwd",
            tmp.path().to_str().unwrap(),
        ],
        &[
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
            ("PAIR_LAUNCHER_FILE", launcher.to_str().unwrap()),
        ],
    );
    assert_eq!(code, EXIT_OK, "fable-5-2 attribution failed: {stderr}");
    assert_eq!(
        stdout.trim(),
        "Implemented by Fable-5.2 (claude-fable-5-2-20261201), effort high"
    );
}
