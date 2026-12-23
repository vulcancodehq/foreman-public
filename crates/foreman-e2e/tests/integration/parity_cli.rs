use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use foreman_protocol::{
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, FrameReader, MAX_CONTROL_FRAME_BYTES, RpcRequest,
    RpcResponse, write_json_frame,
};
use foreman_test_support::create_fifo;
use foremand::test_support::{InProcessForemand, MockTrackerClient};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::UnixListener;

use super::support::{foreman_cmd, run_cli};

fn init_temp_git_repo(dir: &Path, remote_url: &str) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["remote", "add", "origin", remote_url]);
    fs::write(dir.join("README.md"), "# test\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial"]);
}

fn context_checkouts() -> std::io::Result<TempDir> {
    let tmp = TempDir::new()?;
    for (name, origin) in [
        ("here", "https://github.com/acme/demo.git"),
        ("other checkout", "git@github.com:else/target.git"),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir)?;
        foreman_test_support::git(&dir, &["init", "-b", "main"]);
        foreman_test_support::git(&dir, &["remote", "add", "origin", origin]);
    }
    foreman_test_support::git(
        &tmp.path().join("here"),
        &["commit", "--allow-empty", "-m", "fixture"],
    );
    Ok(tmp)
}

fn run_context_from_file(
    root: &Path,
    skill: &str,
    raw: &str,
    flags: &[&str],
) -> Result<(i32, String, String), Box<dyn std::error::Error>> {
    let cwd = root.join("here");
    let args_file = root.join("args.txt");
    fs::write(&args_file, raw)?;
    let mut args = vec![
        "context",
        "--cwd",
        cwd.to_str().ok_or("cwd must be UTF-8")?,
        "--skill",
        skill,
        "--args-file",
        args_file.to_str().ok_or("args file path must be UTF-8")?,
        "--json",
    ];
    args.extend_from_slice(flags);
    Ok(run_cli(None, &args))
}

#[test]
fn context_resolves_args_file_targets_and_refuses_conflicts()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = context_checkouts()?;
    let cwd = tmp.path().join("here");
    let checkout = tmp.path().join("other checkout");
    let path = checkout.to_str().ok_or("checkout must be UTF-8")?;
    let explicit = &["--repo", "ELSE/Target", "--checkout", path][..];
    let space_form = format!("--repo 'Else/Target' --checkout {path:?} -- --repo ignored/repo");
    let equals_form = format!("--checkout='{path}' --repo=else/target Keep this request.");
    let positional = format!("else/target {path:?}");
    let wrong_repo = format!("--repo acme/demo --checkout {path:?}");
    let wrong_setup_repo = format!("acme/demo {path:?}");
    let wrong_checkout = format!("--repo else/target --checkout {cwd:?}");
    for (skill, raw, flags, expected) in [
        ("file", space_form.as_str(), &[][..], EXIT_OK),
        ("file", equals_form.as_str(), explicit, EXIT_OK),
        ("setup", positional.as_str(), &[][..], EXIT_OK),
        ("setup", "else/target", explicit, EXIT_OK),
        (
            "setup",
            wrong_setup_repo.as_str(),
            explicit,
            EXIT_USAGE_OR_ERROR,
        ),
        ("file", wrong_repo.as_str(), explicit, EXIT_USAGE_OR_ERROR),
        (
            "file",
            wrong_checkout.as_str(),
            explicit,
            EXIT_USAGE_OR_ERROR,
        ),
        ("file", "--repo --checkout", &[][..], EXIT_USAGE_OR_ERROR),
        (
            "file",
            "--checkout='unterminated",
            &[][..],
            EXIT_USAGE_OR_ERROR,
        ),
        ("issue", wrong_repo.as_str(), &[][..], EXIT_FINDINGS),
        ("file", "--repo else/target", &[][..], EXIT_FINDINGS),
        ("issue", "--repo else/target", &[][..], EXIT_OK),
        ("issue", "", &explicit[..2], EXIT_OK),
    ] {
        let (code, stdout, stderr) = run_context_from_file(tmp.path(), skill, raw, flags)?;
        assert_eq!(code, expected, "{raw:?}: {stderr}");
        if code == EXIT_USAGE_OR_ERROR {
            assert!(stdout.is_empty());
            continue;
        }
        let json: Value = serde_json::from_str(&stdout)?;
        if code == EXIT_FINDINGS {
            assert_eq!(json["code"], "origin_mismatch");
            continue;
        }
        assert_eq!(json["repo"], "else/target");
        assert_eq!(json["args_raw"], raw);
        if skill == "issue" {
            for field in ["checkout", "origin", "branch", "head"] {
                assert_eq!(json[field], Value::Null);
            }
            assert_eq!(json["sources"]["checkout"], "none");
        } else {
            assert_eq!(
                json["checkout"],
                checkout.canonicalize()?.to_string_lossy().as_ref()
            );
            assert_eq!(
                json["sources"]["checkout"],
                if flags.is_empty() {
                    "args-file"
                } else {
                    "flag"
                }
            );
        }
    }
    Ok(())
}

#[test]
fn context_refuses_args_file_targets_after_other_arguments()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = context_checkouts()?;
    let checkout = tmp.path().join("other checkout");
    let late_checkout = format!("--interactive --checkout {checkout:?}");
    let mixed_checkout = format!("acme/demo --checkout {checkout:?}");
    let extra_checkout = format!("--repo acme/demo {checkout:?}");
    for (skill, raw) in [
        ("file", "--afk --repo else/target"),
        ("file", late_checkout.as_str()),
        ("setup", mixed_checkout.as_str()),
        ("setup", "acme/demo --repo other/repo"),
        ("setup", extra_checkout.as_str()),
    ] {
        let (code, stdout, stderr) = run_context_from_file(tmp.path(), skill, raw, &[])?;
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{raw}: {stdout} {stderr}");
        assert!(stdout.is_empty());
    }
    Ok(())
}

#[test]
fn offline_context_routes_ci_profile_upgrade_state_and_config_e2e() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    init_temp_git_repo(&repo_dir, "https://github.com/acme/demo.git");

    let args_file = tmp.path().join("args.txt");
    fs::write(&args_file, "--under 42").unwrap();
    let (code, stdout, stderr) = run_cli(
        None,
        &[
            "context",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "--skill",
            "entry",
            "--args-file",
            args_file.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "context failed: {stderr}");
    let ctx: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(ctx["repo"], "acme/demo");
    assert_eq!(ctx["branch"], "main");
    assert_eq!(ctx["skill"], "entry");
    assert_eq!(ctx["args_raw"], "--under 42");
    assert!(ctx.get("roles").is_none());

    let fifo_path = tmp.path().join("args.fifo");
    create_fifo(&fifo_path).unwrap();
    let (code, _, _) = run_cli(
        None,
        &[
            "context",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "--args-file",
            fifo_path.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let big_file = tmp.path().join("big.txt");
    fs::write(&big_file, vec![b'a'; 1024 * 1024 + 16]).unwrap();
    let (code, _, _) = run_cli(
        None,
        &[
            "context",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "--args-file",
            big_file.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let skill_dir = repo_dir.join("skills/demo-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(skill_dir.join("SKILL.md"), "# Demo Skill\n").unwrap();
    let (code, stdout, stderr) = run_cli(
        None,
        &[
            "routes",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "--route",
            "demo-skill",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "routes failed: {stderr}");
    let routes_val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(routes_val["routes"][0]["id"], "demo-skill");
    assert_eq!(routes_val["routes"][0]["available"], true);

    let (code, _, _) = run_cli(
        None,
        &[
            "routes",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "--route",
            "nonexistent-route",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FINDINGS);

    let wf_dir = repo_dir.join(".github/workflows");
    fs::create_dir_all(&wf_dir).unwrap();
    fs::write(
        wf_dir.join("ci.yml"),
        "name: CI\non:\n  push:\n  pull_request:\njobs:\n  test:\n    name: Rust checks\n    runs-on: ubuntu-latest\n",
    )
    .unwrap();
    let cfg_file = repo_dir.join(".github/foreman.yml");
    fs::write(
        &cfg_file,
        "contract: 2\nareas: [core]\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n",
    )
    .unwrap();

    let (code, stdout, stderr) = run_cli(
        None,
        &["ci-profile", "--cwd", repo_dir.to_str().unwrap(), "--json"],
    );
    assert_eq!(code, EXIT_OK, "ci-profile failed: {stderr}");
    let ci_val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(ci_val["check_names"], json!(["Rust checks"]));
    assert_eq!(ci_val["workflows"][0]["jobs"][0]["id"], "test");

    let external_wf = tmp.path().join("external.yml");
    fs::write(&external_wf, "name: Sneaky\non: push\njobs:\n  x:\n").unwrap();
    symlink(&external_wf, wf_dir.join("linked.yml")).unwrap();
    let (code, _, _) = run_cli(
        None,
        &["ci-profile", "--cwd", repo_dir.to_str().unwrap(), "--json"],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let sym_repo = tmp.path().join("sym-repo");
    let outside_wf_dir = tmp.path().join("outside-workflows");
    fs::create_dir_all(sym_repo.join(".github")).unwrap();
    fs::create_dir_all(&outside_wf_dir).unwrap();
    fs::write(
        outside_wf_dir.join("ci.yml"),
        "name: External\non: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n",
    )
    .unwrap();
    symlink(&outside_wf_dir, sym_repo.join(".github/workflows")).unwrap();
    let (code, _, _) = run_cli(
        None,
        &["ci-profile", "--cwd", sym_repo.to_str().unwrap(), "--json"],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    {
        let empty_bin = tmp.path().join("empty-bin");
        fs::create_dir_all(&empty_bin).unwrap();
        let home = tmp.path().join("offline-home");
        fs::create_dir_all(&home).unwrap();
        let socket = tmp.path().join("offline.sock");
        let out = foreman_cmd()
            .args(["upgrade", "--check", "--json"])
            .env("PATH", &empty_bin)
            .env("HOME", &home)
            .env("FOREMAN_SOCKET", &socket)
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .expect("spawn foreman upgrade --check");
        assert_eq!(
            out.status.code().unwrap_or(-1),
            EXIT_OK,
            "upgrade --check failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let up: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(up["contract"], 2);
        assert_eq!(up["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(up["mode"], "check");
        assert_eq!(up["status"], "skipped");
        assert_eq!(up["target_version"], Value::Null);
        assert!(up.get("sudo_prompts").is_none());
        assert!(up.get("target_assets_inspected").is_none());
        #[cfg(target_os = "macos")]
        assert!(
            up["service_manifest"]
                .as_str()
                .unwrap()
                .ends_with("com.vulcancodehq.foreman.foremand.plist")
        );

        let stub_bin = tmp.path().join("stub-bin");
        fs::create_dir_all(&stub_bin).unwrap();
        let fake_gh = stub_bin.join("gh");
        fs::write(
            &fake_gh,
            "#!/bin/sh\necho '{\"tagName\":\"v9.9.9\",\"isDraft\":false}'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755)).unwrap();
        let config_dir = home.join(".config/foreman");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("foremand.yaml"),
            "lane_socket_path: /var/run/foreman/lane/foremand-lane.sock\n",
        )
        .unwrap();

        let out = foreman_cmd()
            .args([
                "upgrade",
                "--dry-run",
                "--prefix",
                tmp.path().join("fake-prefix").to_str().unwrap(),
                "--releases-dir",
                tmp.path().join("fake-releases").to_str().unwrap(),
                "--json",
            ])
            .env("PATH", &stub_bin)
            .env("HOME", &home)
            .env("FOREMAN_SOCKET", &socket)
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .expect("spawn foreman upgrade --dry-run");
        assert_eq!(
            out.status.code().unwrap_or(-1),
            EXIT_OK,
            "upgrade --dry-run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let up: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(up["contract"], 2);
        assert_eq!(up["mode"], "dry-run");
        assert_eq!(up["dry_run"], true);
        assert_eq!(up["status"], "planned");
        assert_eq!(up["target_version"], "9.9.9");
        assert_eq!(up["target_assets_inspected"], false);
        for prompt in up["sudo_prompts"].as_array().unwrap() {
            assert!(prompt["step"].is_string() && prompt["reason"].is_string());
        }
        let steps = up["steps"].as_array().unwrap();
        let install = steps
            .iter()
            .position(|s| s["step"] == "install-binaries")
            .unwrap();
        let after_install = &steps[install + 1..];
        let skills = after_install
            .iter()
            .position(|s| s["step"] == "foreman-skills")
            .unwrap();
        assert_eq!(after_install[0]["step"], "roles-helper");
        let manifest_steps = &after_install[1..skills];
        let manifest_steps = if cfg!(target_os = "macos") {
            let (rundir, manifests) = manifest_steps
                .split_first_chunk::<2>()
                .expect("rundir steps");
            for (step, name) in rundir.iter().zip(["rundir-helper", "rundir"]) {
                assert_eq!(step["step"], name);
                assert_eq!(step["status"], "planned");
            }
            manifests
        } else {
            manifest_steps
        };
        for step in manifest_steps {
            let name = step["step"].as_str().unwrap();
            assert!(name.starts_with("plist-") || name == "refresh-service-foremand");
        }
        assert!(
            after_install[skills]["detail"]
                .as_str()
                .unwrap()
                .ends_with("fake-prefix/share/foreman/skills")
        );
        assert!(!tmp.path().join("fake-prefix").exists());
        assert!(!tmp.path().join("fake-releases").exists());

        let (code, _, _) = run_cli(None, &["upgrade", "--repo", "../bad", "--check", "--json"]);
        assert_eq!(code, EXIT_USAGE_OR_ERROR);
        let (code, _, _) = run_cli(
            None,
            &["upgrade", "--release", "not-semver", "--check", "--json"],
        );
        assert_eq!(code, EXIT_USAGE_OR_ERROR);
        let (code, _, _) = run_cli(
            None,
            &["upgrade", "--prefix", "relative/path", "--check", "--json"],
        );
        assert_eq!(code, EXIT_USAGE_OR_ERROR);
    }

    let (code, stdout, stderr) = run_cli(
        None,
        &[
            "config",
            "--file",
            cfg_file.to_str().unwrap(),
            "--explain",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "config --file failed: {stderr}");
    let cfg_val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(cfg_val["status"], "ok");
    assert!(!cfg_val["rows"].as_array().unwrap().is_empty());

    let bad_cfg = tmp.path().join("bad.yml");
    fs::write(&bad_cfg, "contract: 99\n").unwrap();
    let (code, stdout, _) = run_cli(
        None,
        &["config", "--file", bad_cfg.to_str().unwrap(), "--json"],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["status"],
        "invalid"
    );

    let dangling_cfg = tmp.path().join("dangling.yml");
    symlink(tmp.path().join("does-not-exist.yml"), &dangling_cfg).unwrap();
    let (code, _, _) = run_cli(
        None,
        &["config", "--file", dangling_cfg.to_str().unwrap(), "--json"],
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let valid_fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contract/fixtures/valid-minimal.yml");
    let (code, stdout, stderr) = run_cli(
        None,
        &[
            "state",
            "--fixture",
            valid_fixture.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "state --fixture failed: {stderr}");
    let st: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(st["has_invalid"], false);

    let invalid_fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contract/fixtures/issue-rules.yml");
    let (code, stdout, _) = run_cli(
        None,
        &[
            "state",
            "--fixture",
            invalid_fixture.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FINDINGS);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["has_invalid"],
        true
    );
}

#[test]
fn online_parity_cli_commands_and_direct_diag_socket_e2e() {
    let writer = Arc::new(MockTrackerClient::new(100));
    {
        let mut state = writer.state();
        state.labels.push("priority: p0".into());
        state.project.id = "PVT_cli_1".into();
    }
    let daemon = InProcessForemand::start_with_tracker_write(writer.clone());
    let sock = daemon.socket_path.as_path();
    let tmp = TempDir::new().unwrap();

    let cfg_path = tmp.path().join("foreman.yml");
    fs::write(
        &cfg_path,
        "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  method: squash\n  auto: true\n  required_checks: [Pair review]\n",
    )
    .unwrap();
    let sha = "a".repeat(40);
    let (code, _, stderr) = run_cli(
        Some(sock),
        &[
            "register",
            "acme/app",
            "--default-branch",
            "main",
            "--default-sha",
            &sha,
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "register failed: {stderr}");
    daemon.seed_ready_issue("acme/app", 1);
    daemon.seed_exited_lane_and_pull("acme/app", 2, 10, (false, "[]"));

    let (code, stdout, stderr) = run_cli(Some(sock), &["state", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK, "state failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["repo"],
        "acme/app"
    );

    let (code, stdout, stderr) =
        run_cli(Some(sock), &["config", "acme/app", "--explain", "--json"]);
    assert_eq!(code, EXIT_OK, "config failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["status"],
        "ok"
    );

    let (code, stdout, _) = run_cli(Some(sock), &["lanes", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["lanes"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let (code, stdout, _) = run_cli(Some(sock), &["lanes", "acme/app", "--all", "--json"]);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["lanes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &["activity", "--repo", "acme/app", "--limit", "5", "--json"],
    );
    assert_eq!(code, EXIT_OK, "activity failed: {stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["limit"], 5);

    let (code, stdout, stderr) = run_cli(Some(sock), &["handover", "acme/app", "--json"]);
    assert_eq!(code, EXIT_OK, "handover failed: {stderr}");
    assert!(
        serde_json::from_str::<Value>(&stdout).unwrap()["markdown"]
            .as_str()
            .unwrap()
            .contains("# Foreman handover: acme/app")
    );

    let git_dir = tmp.path().join("checkout");
    fs::create_dir_all(&git_dir).unwrap();
    init_temp_git_repo(&git_dir, "git@github.com:acme/app.git");
    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "recovery-prompt",
            "--cwd",
            git_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "recovery-prompt failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["repo"],
        "acme/app"
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &["init", "acme/app", "--area", "core", "--dry-run", "--json"],
    );
    assert_eq!(code, EXIT_OK, "init --dry-run failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["action"],
        "previewed"
    );

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "project-sync",
            "acme/app",
            "--project",
            "acme/7",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "project-sync --dry-run failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["project_id"],
        "PVT_cli_1"
    );
    assert_eq!(writer.write_count(), 0);

    let diag_sock = tmp.path().join("diag.sock");
    let diag_sock_srv = diag_sock.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server_thread = std::thread::spawn(move || {
        rt.block_on(async move {
            let listener = UnixListener::bind(&diag_sock_srv).unwrap();
            ready_tx.send(()).unwrap();
            for (exit_code, expected_timeout_secs) in [(0i32, Some(45u64)), (1i32, None)] {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut reader_half, mut writer_half) = stream.into_split();
                let mut reader = FrameReader::new();
                let frame = reader
                    .read_frame(&mut reader_half, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .unwrap()
                    .unwrap();
                let req: RpcRequest = serde_json::from_slice(&frame).unwrap();
                assert_eq!(req.op(), Some("diag.pr_check"));
                assert_eq!(
                    req.params.get("timeout_secs").and_then(Value::as_u64),
                    expected_timeout_secs
                );
                let resp = RpcResponse::ok(
                    req.id,
                    json!({
                        "job_id": "diag-job-1",
                        "exit_code": exit_code,
                        "timed_out": false,
                        "stdout_summary": "ok",
                        "seed_reused": false
                    }),
                );
                write_json_frame(&mut writer_half, &resp, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .unwrap();
            }
        });
    });
    ready_rx.recv().unwrap();

    let (code, stdout, stderr) = run_cli(
        Some(sock),
        &[
            "--timeout-ms",
            "45000",
            "run-diagnostic",
            "acme/app",
            "--ref",
            &sha,
            "--command",
            "cargo test",
            "--diag-socket",
            diag_sock.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_OK, "run-diagnostic clean failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["job_id"],
        "diag-job-1"
    );

    let (code, _, _) = run_cli(
        Some(sock),
        &[
            "run-diagnostic",
            "acme/app",
            "--ref",
            &sha,
            "--command",
            "cargo test",
            "--diag-socket",
            diag_sock.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, EXIT_FINDINGS);
    server_thread.join().unwrap();
}

#[test]
fn routes_host_filtering_and_agy_discovery_respect_plugin_enablement() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&cwd).unwrap();

    for rel in [
        ".agents/skills/shared-skill",
        ".claude/skills/claude-only",
        ".codex/skills/codex-only",
        ".gemini/config/skills/agy-config-skill",
        ".gemini/skills/agy-global-skill",
    ] {
        let dir = home.join(rel);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "# Skill\n").unwrap();
    }

    let pair_plugin = home.join(".gemini/config/plugins/pair");
    fs::create_dir_all(pair_plugin.join("skills/review")).unwrap();
    fs::write(
        pair_plugin.join("plugin.json"),
        r#"{"name":"pair","version":"0.29.2"}"#,
    )
    .unwrap();
    fs::write(pair_plugin.join("skills/review/SKILL.md"), "# Review\n").unwrap();

    let disabled_plugin = home.join(".gemini/config/plugins/muted");
    fs::create_dir_all(disabled_plugin.join("skills/hidden")).unwrap();
    fs::write(
        disabled_plugin.join("plugin.json"),
        r#"{"name":"muted","disabled":true}"#,
    )
    .unwrap();
    fs::write(disabled_plugin.join("skills/hidden/SKILL.md"), "# Hidden\n").unwrap();

    let toggled_off_plugin = home.join(".gemini/config/plugins/toggled-off");
    fs::create_dir_all(toggled_off_plugin.join("skills/off")).unwrap();
    fs::write(
        toggled_off_plugin.join("plugin.json"),
        r#"{"name":"toggled-off"}"#,
    )
    .unwrap();
    fs::write(toggled_off_plugin.join("skills/off/SKILL.md"), "# Off\n").unwrap();

    let reenabled_plugin = home.join(".gemini/config/plugins/opt-in");
    fs::create_dir_all(reenabled_plugin.join("skills/live")).unwrap();
    fs::write(
        reenabled_plugin.join("plugin.json"),
        r#"{"name":"opt-in","disabled":true}"#,
    )
    .unwrap();
    fs::write(reenabled_plugin.join("skills/live/SKILL.md"), "# Live\n").unwrap();

    let alt_plugin = home.join(".gemini/config/plugins/alt-plug");
    fs::create_dir_all(alt_plugin.join(".antigravity-plugin")).unwrap();
    fs::create_dir_all(alt_plugin.join("skills/one")).unwrap();
    fs::write(
        alt_plugin.join(".antigravity-plugin/plugin.json"),
        r#"{"name":"alt"}"#,
    )
    .unwrap();
    fs::write(alt_plugin.join("skills/one/SKILL.md"), "# One\n").unwrap();

    let gem_plugin = home.join(".gemini/config/plugins/dir-default");
    fs::create_dir_all(gem_plugin.join(".gemini-plugin")).unwrap();
    fs::create_dir_all(gem_plugin.join("skills/two")).unwrap();
    fs::write(gem_plugin.join(".gemini-plugin/plugin.json"), r#"{}"#).unwrap();
    fs::write(gem_plugin.join("skills/two/SKILL.md"), "# Two\n").unwrap();

    for (dir_name, manifest_json, skill_name) in [
        ("bad-name", r#"{"name":"bad:name"}"#, "s1"),
        ("bad-name-type", r#"{"name":123}"#, "s2"),
        (
            "bad-disabled-type",
            r#"{"name":"ok","disabled":"true"}"#,
            "s3",
        ),
        ("bad:dir", r#"{}"#, "s4"),
        (
            "bad-skill-plug",
            r#"{"name":"bad-skill-plug"}"#,
            "bad:skill",
        ),
    ] {
        let p = home.join(".gemini/config/plugins").join(dir_name);
        fs::create_dir_all(p.join("skills").join(skill_name)).unwrap();
        fs::write(p.join("plugin.json"), manifest_json).unwrap();
        fs::write(
            p.join("skills").join(skill_name).join("SKILL.md"),
            "# Bad\n",
        )
        .unwrap();
    }

    let shadow_plugin = home.join(".gemini/config/plugins/shadowed");
    fs::create_dir_all(shadow_plugin.join(".antigravity-plugin")).unwrap();
    fs::create_dir_all(shadow_plugin.join("skills/leak")).unwrap();
    fs::write(shadow_plugin.join("plugin.json"), "{not-json").unwrap();
    fs::write(
        shadow_plugin.join(".antigravity-plugin/plugin.json"),
        r#"{"name":"shadowed"}"#,
    )
    .unwrap();
    fs::write(shadow_plugin.join("skills/leak/SKILL.md"), "# Leak\n").unwrap();

    {
        let broken_plugin = home.join(".gemini/config/plugins/broken-link");
        fs::create_dir_all(broken_plugin.join(".antigravity-plugin")).unwrap();
        fs::create_dir_all(broken_plugin.join("skills/leak2")).unwrap();
        std::os::unix::fs::symlink(
            broken_plugin.join("does-not-exist.json"),
            broken_plugin.join("plugin.json"),
        )
        .unwrap();
        fs::write(
            broken_plugin.join(".antigravity-plugin/plugin.json"),
            r#"{"name":"broken-link"}"#,
        )
        .unwrap();
        fs::write(broken_plugin.join("skills/leak2/SKILL.md"), "# Leak2\n").unwrap();
    }

    let malformed_override = home.join(".gemini/config/plugins/bad-override");
    fs::create_dir_all(malformed_override.join("skills/skip")).unwrap();
    fs::write(
        malformed_override.join("plugin.json"),
        r#"{"name":"bad-override"}"#,
    )
    .unwrap();
    fs::write(malformed_override.join("skills/skip/SKILL.md"), "# Skip\n").unwrap();

    fs::write(
        home.join(".gemini/config/config.json"),
        r#"{"plugins":{"toggled-off":{"enabled":false},"opt-in":{"enabled":true},"bad-override":{"enabled":"yes"}}}"#,
    )
    .unwrap();

    let run_routes_with_home = |extra: &[&str]| -> (i32, String, String) {
        let mut cmd = foreman_cmd();
        cmd.env("HOME", &home)
            .args(["routes", "--cwd", cwd.to_str().unwrap()])
            .args(extra)
            .arg("--json");
        let out = cmd.output().expect("spawn foreman routes");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, stdout, stderr) = run_routes_with_home(&[]);
    assert_eq!(code, EXIT_OK, "unfiltered routes failed: {stderr}");
    let all_val: Value = serde_json::from_str(&stdout).unwrap();
    assert!(all_val.get("host").is_none());
    let all_ids: Vec<&str> = all_val["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        all_ids,
        vec![
            "agy-config-skill",
            "agy-global-skill",
            "alt:one",
            "claude-only",
            "codex-only",
            "dir-default:two",
            "opt-in:live",
            "pair:review",
            "shared-skill",
        ]
    );

    for (host, id, exit) in [
        ("agy", "agy-config-skill", EXIT_OK),
        ("agy", "agy-global-skill", EXIT_OK),
        ("agy", "alt:one", EXIT_OK),
        ("agy", "dir-default:two", EXIT_OK),
        ("agy", "opt-in:live", EXIT_OK),
        ("agy", "shared-skill", EXIT_OK),
        ("claude", "claude-only", EXIT_OK),
        ("codex", "codex-only", EXIT_OK),
        ("codex", "shared-skill", EXIT_OK),
        ("claude", "shared-skill", EXIT_FINDINGS),
        ("claude", "agy-config-skill", EXIT_FINDINGS),
        ("codex", "agy-global-skill", EXIT_FINDINGS),
    ] {
        let (code, _, stderr) = run_routes_with_home(&["--host", host, "--route", id]);
        assert_eq!(code, exit, "{host} {id}: {stderr}");
    }

    let (code, stdout, _) = run_routes_with_home(&["--host", "agy", "--route", "pair:review"]);
    assert_eq!(code, EXIT_OK);
    let hit: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(hit["routes"][0]["available"], true);
    assert_eq!(hit["routes"][0]["kind"], "agy-plugin");

    for (host, route) in [
        ("agy", "muted:hidden"),
        ("agy", "bad-override:skip"),
        ("claude", "pair:review"),
    ] {
        let (code, stdout, _) = run_routes_with_home(&["--host", host, "--route", route]);
        assert_eq!(code, EXIT_FINDINGS, "host={host} route={route}");
        let miss: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(miss["routes"][0]["available"], false);
    }

    for invalid_host in ["bogus", "AGY", " agy "] {
        let (code, _, stderr) = run_routes_with_home(&["--host", invalid_host]);
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "host={invalid_host:?}");
        assert!(stderr.contains("agy"), "stderr={stderr}");
    }

    let cfg_path = home.join(".gemini/config/config.json");
    let oversized = format!(r#"{{"pad":"{}"}}"#, "a".repeat(300 * 1024));
    for (label, content) in [
        ("malformed json", "{not-json"),
        ("non-object plugins", r#"{"plugins":["toggled-off"]}"#),
        ("oversized config", oversized.as_str()),
    ] {
        fs::write(&cfg_path, content).unwrap();
        let (code, stdout, stderr) = run_routes_with_home(&[]);
        assert_eq!(code, EXIT_OK, "{label}: {stderr}");
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert!(
            v["routes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["kind"] != "agy-plugin")
        );
        assert_eq!(
            run_routes_with_home(&["--host", "agy", "--route", "review"]).0,
            EXIT_FINDINGS
        );
    }
    fs::remove_file(&cfg_path).unwrap();
    fs::create_dir(&cfg_path).unwrap();
    assert_eq!(
        run_routes_with_home(&["--host", "agy", "--route", "review"]).0,
        EXIT_FINDINGS
    );
}

fn routes(home: &Path, cwd: &Path, host: &str, route: Option<&str>, exit: i32) -> Value {
    let mut cmd = foreman_cmd();
    cmd.env("HOME", home)
        .env("PATH", "")
        .args(["routes", "--json", "--host", host, "--cwd"])
        .arg(cwd);
    if let Some(id) = route {
        cmd.args(["--route", id]);
    }
    let output = cmd.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(exit),
        "{host} {route:?} {output:?}"
    );
    let mut report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["host"], host);
    if let Some(id) = route {
        assert_eq!(report["routes"].as_array().unwrap().len(), 1);
        let row = report["routes"][0].take();
        assert_eq!(row["id"], id);
        assert_eq!(row["available"], exit == EXIT_OK);
        if exit == EXIT_FINDINGS {
            assert_eq!(row["source"], "not-found");
        }
        row
    } else {
        report["routes"].take()
    }
}

fn install_file(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn entry_routes_resolve_in_host_order_and_keep_raw_workflow_queries() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path();
    let home = cwd.join("home");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"));
    let relative = foreman_cmd()
        .current_dir(checkout)
        .env("HOME", &home)
        .args([
            "routes",
            "--cwd",
            ".",
            "--host",
            "agy",
            "--route",
            "coordinate",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(relative.status.success(), "{relative:?}");
    let hit: Value = serde_json::from_slice(&relative.stdout).unwrap();
    assert!(
        hit["routes"][0]["source"]
            .as_str()
            .unwrap()
            .ends_with("/skills/foreman-coordinator")
    );
    let ids = [
        "coordinate",
        "status",
        "setup",
        "issue",
        "file",
        "product",
        "publish",
        "review",
        "audit",
        "investigate",
        "verify",
        "lessons",
    ];
    for (host, prefix, local, roots) in [
        (
            "agy",
            "/",
            ".agents/skills",
            &[".gemini/config/skills", ".gemini/skills", ".agents/skills"][..],
        ),
        (
            "codex",
            "$",
            ".agents/skills",
            &[".agents/skills", ".codex/skills"][..],
        ),
        ("claude", "/", ".claude/skills", &[".claude/skills"][..]),
    ] {
        let catalog = routes(&home, cwd, host, None, EXIT_OK);
        let rows = catalog.as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ids
        );
        for row in rows {
            let id = row["id"].as_str().unwrap();
            let (kind, source, exit) = match id {
                "status" => ("cli", "cli", EXIT_OK),
                "review" => ("plugin", "not-found", EXIT_FINDINGS),
                _ => ("skill", "not-found", EXIT_FINDINGS),
            };
            assert_eq!(row["kind"], kind);
            assert_eq!(row["source"], source);
            assert_eq!(row["available"], exit == EXIT_OK);
            assert!(row["summary"].is_string());
            if exit == EXIT_OK {
                assert!(row.get("fix").is_none());
            } else {
                assert!(row["fix"].is_string());
            }

            let entry = routes(&home, cwd, host, Some(id), exit);
            assert_eq!(entry["summary"], row["summary"]);
            assert!(entry["writes"].is_string());
            if id == "status" {
                assert_eq!(entry.get("workflow"), Some(&Value::Null));
                assert_eq!(entry.get("handoff"), Some(&Value::Null));
            } else {
                assert_eq!(
                    entry["invoke"],
                    format!("{prefix}{}", entry["workflow"].as_str().unwrap())
                );
            }
            match id {
                "coordinate" => {
                    assert_eq!(entry["workflow"], "foreman-coordinator");
                    assert_eq!(
                        entry["handoff"],
                        "--repo {repo} --checkout {checkout} {afk} {interactive} {arguments}"
                    );
                    assert_eq!(row["fix"], "foreman skills install");
                }
                "issue" => assert_eq!(entry["handoff_repo_only"], "--repo {repo} {request}"),
                "product" => {
                    assert_eq!(entry["target"], "optional");
                    assert_eq!(entry["owner"], "workflow");
                }
                "publish" => assert_eq!(
                    row["fix"],
                    "node <release>/install.mjs link-skills --skill publish-backlog"
                ),
                "review" => {
                    assert_eq!(
                        row["fix"],
                        format!("node <release>/install.mjs plan {host}")
                    );
                    assert_eq!(entry["workflow"], "pair:review");
                }
                _ => {}
            }
        }

        let mut installed = Vec::new();
        for dir in roots
            .iter()
            .rev()
            .map(|p| home.join(p))
            .chain([cwd.join(local)])
        {
            let path = dir.join("foreman-coordinator");
            install_file(&path.join("SKILL.md"), "# Test");
            for id in ["coordinate", "foreman-coordinator"] {
                let row = routes(&home, cwd, host, Some(id), EXIT_OK);
                assert_eq!(row["source"], path.to_str().unwrap());
                assert!(row["fix"].is_null());
            }
            installed.push(path.join("SKILL.md"));
        }
        for file in installed {
            fs::remove_file(file).unwrap();
        }
    }
}

#[test]
fn review_requires_a_real_enabled_host_plugin_even_when_a_skill_claims_its_name() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path();
    let home = cwd.join("home");
    for path in [
        ".agents/skills/pair:review",
        ".claude/skills/pair:review",
        "packages/pair/skills/review",
    ] {
        install_file(&cwd.join(path).join("SKILL.md"), "# Spoof");
    }
    for host in ["agy", "codex", "claude"] {
        let check = |exit| {
            let review = routes(&home, cwd, host, Some("review"), exit);
            let raw = routes(&home, cwd, host, Some("pair:review"), exit);
            assert_eq!(review["source"], raw["source"]);
            review["source"].clone()
        };
        check(EXIT_FINDINGS);
        let (config, root, file, valid, invalid) = match host {
            "agy" => (
                ".gemini/config/config.json",
                ".gemini/config/plugins/pair",
                "skills/review/SKILL.md",
                r#"{"plugins":{"pair":{"enabled":true}}}"#,
                vec![
                    r#"{"plugins":{"pair":{"enabled":false}}}"#,
                    r#"{"plugins":{"pair":{"enabled":false,"enabled":true}}}"#,
                ],
            ),
            "claude" => (
                ".claude/settings.json",
                ".claude/plugins/cache/vulcancode-local/pair/1.0.0",
                "commands/review.md",
                r#"{"enabledPlugins":{"pair@vulcancode-local":true}}"#,
                vec![
                    r#"{"enabledPlugins":{"pair@vulcancode-local":false}}"#,
                    r#"{"enabledPlugins":{"pair@other":true}}"#,
                ],
            ),
            _ => (
                ".codex/config.toml",
                ".codex/plugins/cache/vulcancode-local/pair/1.0.0",
                "skills/review/SKILL.md",
                "model = \"demo\"\n[plugins.\"pair@vulcancode-local\"]\nenabled = true# active",
                vec![
                    "[plugins.\"pair@vulcancode-local\"]\nenabled=false\n[other]\nenabled=true",
                    "[plugins.\"pair@vulcancode-local\"]\nenabled=\"true\"",
                    "[plugins.\"pair@vulcancode-local\"]\nenabled=false\nenabled=true",
                    "note=\"\"\"\n[plugins.\"pair@vulcancode-local\"]\nenabled=true\n\"\"\"",
                    "[plugins.\"pair@other\"]\nenabled=true",
                    "[plugins.\"pair@vulcancode-local\"]\nenabled=true\npad=[null]",
                    "[plugins.\"pair@vulcancode-local\"]\n\u{00a0}enabled=true",
                ],
            ),
        };
        let root = home.join(root);
        let path = root.join(file);
        let config = home.join(config);
        install_file(&config, valid);
        install_file(&path, "# Review");
        if host == "claude" {
            check(EXIT_FINDINGS);
            install_file(
                &home.join(".claude/plugins/installed_plugins.json"),
                &json!({"plugins":{"pair@vulcancode-local":[{"scope":"user","installPath":root}]}})
                    .to_string(),
            );
        }
        check(EXIT_FINDINGS);
        let manifest = match host {
            "agy" => root.join("plugin.json"),
            _ => root.join(format!(".{host}-plugin/plugin.json")),
        };
        install_file(&manifest, r#"{"name":"pair"}"#);
        assert_eq!(check(EXIT_OK), path.parent().unwrap().to_str().unwrap());
        for text in invalid.into_iter().chain(["{broken"]) {
            fs::write(&config, text).unwrap();
            check(EXIT_FINDINGS);
        }
        fs::remove_file(&config).unwrap();
        let other = home.join(format!("{host}-other"));
        fs::write(&other, valid).unwrap();
        symlink(&other, &config).unwrap();
        check(EXIT_FINDINGS);
        fs::remove_file(&config).unwrap();
        if host == "agy" {
            fs::write(root.join("plugin.json"), r#"{"disabled":true}"#).unwrap();
            check(EXIT_FINDINGS);
        } else {
            check(EXIT_FINDINGS);
        }
    }
}
