//! End-to-end synchronous `foreman` CLI ↔ real in-process `foremand` tests for
//! `refine` (`--next`, brief, `--apply <file|->`, `--refresh`) and `measure`
//! (`ticket`, `claim`, `import <file|->`, `open-verification`, `refresh`),
//! including FIFO rejection, >1 MiB cap, `--dry-run`, `--json`, and exit codes `0 / 1 / 2`.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::Arc;

use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use foreman_test_support::create_fifo;
use foremand::test_support::{InProcessForemand, MockIssue, MockPull, MockTrackerClient};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::support::{foreman_cmd, run_cli_with_stdin as run_cli};

fn check_brief_files(
    sock: &Path,
    root: &Path,
    original: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = root.join("brief file.md");
    let backup = root.join("previous.md");
    fs::write(&path, "previous")?;
    fs::hard_link(&path, &backup)?;
    let output_path = path.to_string_lossy();
    let brief = |issue: &str, path: &str, extra: &[&str]| {
        let mut args = vec!["refine", "acme/app", issue, "--brief-file", path];
        args.extend_from_slice(extra);
        run_cli(sock, &args, None)
    };
    let blocked_brief = root.join("blocked.md");
    let blocked_assignment = root.join("blocked.correction.md");
    fs::create_dir(&blocked_assignment)?;
    let (code, _, stderr) = brief("1", &blocked_brief.to_string_lossy(), &["--json"]);
    assert_eq!(code, EXIT_USAGE_OR_ERROR, "unsafe assignment: {stderr}");
    for suffix in ["md", "drafter.md", "verifier.md"] {
        assert!(!root.join(format!("blocked.{suffix}")).try_exists()?);
    }
    assert!(blocked_assignment.is_dir());

    let (code, receipt, stderr) = brief("1", &output_path, &["--json"]);
    assert_eq!(code, EXIT_OK, "{stderr}");
    let metadata: Value = serde_json::from_str(&receipt)?;
    assert_eq!(metadata["action"], "brief");
    assert_eq!(metadata["brief_path"], output_path.as_ref());
    for key in ["version", "repo", "issue", "draft_path", "main"] {
        assert_eq!(metadata[key], original[key], "{key}");
    }
    assert_eq!(metadata["reasons"], json!([]));
    assert_eq!(metadata["validate_visual"], false, "validate_visual");
    assert!(metadata.get("base").is_none());
    for key in ["brief", "rendered", "instructions", "template"] {
        assert!(metadata.get(key).is_none(), "{key}");
    }
    let text = fs::read_to_string(&path)?;
    let (code, stdout, stderr) = run_cli(sock, &["refine", "acme/app", "1"], None);
    assert_eq!(code, EXIT_OK, "{stderr}");
    assert_eq!(format!("{text}\n"), stdout);
    assert!(receipt.len() < 1024 && text.len() > receipt.len());
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&backup)?, "previous");

    let hosts = [
        ("claude", ".claude/skills"),
        ("codex", ".agents/skills"),
        ("agy", ".gemini/config/skills"),
    ];
    let checkout = root.join("other checkout");
    let home = root.join("home");
    for (host, _) in hosts {
        let output = foreman_cmd()
            .arg("--socket")
            .arg(sock)
            .env("HOME", &home)
            .args([
                "refine",
                "acme/app",
                "1",
                "--brief-file",
                &output_path,
                "--host",
                host,
                "--checkout",
                checkout.to_str().unwrap(),
                "--json",
            ])
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(EXIT_OK),
            "{host}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: Value = serde_json::from_slice(&output.stdout)?;
        for role in ["drafter", "verifier", "correction"] {
            let assignment = root.join(format!("brief file.{role}.md"));
            assert_eq!(
                receipt[format!("{role}_assignment_path")],
                json!(assignment)
            );
            let contents = fs::read_to_string(&assignment)?;
            for input in [
                output_path.as_ref(),
                checkout.to_str().unwrap(),
                original["draft_path"].as_str().unwrap(),
                original["main"].as_str().unwrap(),
            ] {
                assert!(contents.contains(input), "{host} {role}: {input}");
            }
            if role == "verifier" {
                for (other_host, other_dir) in hosts {
                    let checklist = home
                        .join(other_dir)
                        .join("foreman-coordinator/references/draft-verification.md");
                    assert_eq!(
                        contents.contains(checklist.to_str().unwrap()),
                        other_host == host,
                        "{host}"
                    );
                }
            }
            assert_eq!(
                fs::metadata(assignment)?.permissions().mode() & 0o777,
                0o600
            );
        }
    }

    let link = root.join("brief-link.md");
    let linked_parent = root.join("linked-parent");
    symlink(&path, &link)?;
    symlink(root, &linked_parent)?;
    for unsafe_path in [
        link.to_string_lossy().into_owned(),
        linked_parent
            .join("unexpected.md")
            .to_string_lossy()
            .into_owned(),
        root.to_string_lossy().into_owned(),
        format!("{output_path}/"),
    ] {
        let (code, _, stderr) = brief("1", &unsafe_path, &[]);
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{unsafe_path}: {stderr}");
    }
    assert!(fs::symlink_metadata(link)?.file_type().is_symlink());
    assert!(!root.join("unexpected.md").try_exists()?);
    assert_eq!(fs::read_to_string(path)?, text);

    let new_path = root.join("refresh brief.md");
    let (code, stdout, stderr) = brief("2", &new_path.to_string_lossy(), &[]);
    assert_eq!(code, EXIT_OK, "{stderr}");
    let path_line = format!("brief_path: {}", new_path.display());
    assert!(stdout.lines().any(|line| line == path_line));
    assert!(stdout.lines().any(|line| line == "base: 0000001"));
    assert!(stdout.lines().any(|line| line.starts_with("draft_path: ")));
    for role in ["drafter", "verifier", "correction"] {
        let assignment = root.join(format!("refresh brief.{role}.md"));
        let line = format!("{role}_assignment_path: {}", assignment.display());
        assert!(stdout.lines().any(|entry| entry == line));
        assert!(
            fs::read_to_string(assignment)?
                .contains(root.join("registered checkout").to_str().unwrap())
        );
    }
    assert!(stdout.len() < 1024 && fs::metadata(new_path)?.len() > 1024);
    Ok(())
}

fn check_human_apply(sock: &Path, draft: &str) -> String {
    let added = "Use the transport receipt to identify the write.";
    let revised = draft.replace(
        "- Preserve existing bullet.",
        &format!("- Preserve existing bullet.\n- {added}"),
    );
    let first_choice = "Refinement path: routine — CLI smoke";
    for (flags, body, choice, diff) in [
        (vec!["--dry-run"], draft, first_choice, false),
        (vec![], draft, first_choice, false),
        (vec!["--diff"], revised.as_str(), added, true),
    ] {
        let mut args = vec!["refine", "acme/app", "1", "--apply", "-"];
        args.extend(flags);
        let digest = sha256_hex(body.as_bytes());
        if !args.contains(&"--dry-run") {
            args.extend(["--verified-sha256", &digest]);
        }
        let (code, stdout, stderr) = run_cli(sock, &args, Some(body.as_bytes()));
        assert_eq!(code, EXIT_OK, "{stdout}\n{stderr}");
        assert!(stdout.lines().any(|line| line.starts_with("revision: ")));
        assert!(stdout.lines().any(|line| line.starts_with("choices: ")));
        assert!(stdout.lines().any(|line| line.starts_with("labels: ")));
        assert_eq!(
            stdout.matches(choice).count(),
            usize::from(diff),
            "{stdout}"
        );
        if args.contains(&"--dry-run") && !diff {
            assert!(
                stdout.lines().any(|line| line == "Choices made (+5, -1)"),
                "{stdout}"
            );
        }
    }
    revised
}

const CLI_CONFIG_YAML: &str = "\
contract: 2
control_issue: 99
merge:
  method: squash
  required_checks:
    - check
areas:
  - core
verification:
  production_environments: []
performance:
  workloads:
    - id: bench-core
      boundary: statement
      measure:
        - ./bench.sh
      input_classes:
        - small
      budgets:
        small:
          metric: latency
          unit: ms
          statistic: p95
          ceiling: 150
          samples: 2
          warmup: 0
          load: quiet
";

#[test]
fn refine_and_measure_cli_end_to_end_guards_and_exit_codes()
-> Result<(), Box<dyn std::error::Error>> {
    let writer = Arc::new(MockTrackerClient::new(300));
    writer.state().config_yaml = Some(CLI_CONFIG_YAML.into());
    let mut server = InProcessForemand::start_with_tracker_write(writer.clone());
    let tmp = TempDir::new().unwrap();
    let checkout_path = tmp.path().join("registered checkout");
    fs::create_dir(&checkout_path)?;
    let cfg_path = tmp.path().join("foreman.yml");
    fs::write(&cfg_path, CLI_CONFIG_YAML).unwrap();

    let main_sha = "1234567890abcdef1234567890abcdef12345678";
    let main_short = "1234567";
    let pr_head = "fedcba0987654321fedcba0987654321fedcba09";

    let (code, _, stderr) = run_cli(
        &server.socket_path,
        &[
            "register",
            "acme/app",
            "--default-sha",
            main_sha,
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "register failed: {stderr}");

    let issue1_body = "\
## Goal
Add CLI refine flow.

## Done when
- [ ] Refine applies cleanly.

## Out of scope
None.

## Choices made
- Preserve existing bullet.
";
    let issue2_body = "\
## Goal
Refreshable issue.

## Done when
- [ ] Refreshed.

## Out of scope
None.

## Choices made
- Refinement path: routine
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: direct

## Foreman
```yaml
lane:
  base: \"0000001\"
  refreshed_at: 2025-01-01T00:00:00Z
  touches:
    - src/two.rs
  reads: []
  resources: []
  run_surface: none
```
";
    let issue3_body = "\
## Goal
Isolated benchmark.

## Done when
- [ ] Stays under 150ms.

## Out of scope
None.

## Choices made
- Direct.

## Foreman
```yaml
lane:
  base: \"1234567\"
  refreshed_at: 2025-01-01T00:00:00Z
  touches:
    - src/bench.rs
  reads: []
  resources: []
  run_surface: none
  performance:
    - id: core-small
      workload: bench-core
      input_class: small
      purpose: regression
      baseline:
        value: 200
        bound: exact
        environment: isolated
        at: \"2025-01-01\"
        source: bench
      environment: isolated
      pre_arm: measured
```
";

    for (num, body, labels) in [
        (99u64, "## Goal\nControl.\n", vec![]),
        (
            1u64,
            issue1_body,
            vec!["area: core", "priority: p1", "spec: draft"],
        ),
        (
            2u64,
            issue2_body,
            vec!["area: core", "priority: p2", "spec: ready"],
        ),
        (
            3u64,
            issue3_body,
            vec!["area: core", "priority: p1", "spec: ready"],
        ),
    ] {
        let lbl_objs: Vec<Value> = labels.iter().map(|l| json!({ "name": l })).collect();
        server.send_signed_issue_webhook(
            "acme/app",
            json!({
                "number": num,
                "state": "open",
                "title": format!("Issue #{num}"),
                "body": body,
                "labels": lbl_objs,
                "milestone": { "title": "v1" },
                "type": { "name": "Task" },
                "updated_at": "2026-01-01T00:00:00Z"
            }),
        );
        let mut issue = MockIssue::task(num, body, &labels);
        issue.node["milestone"] = json!({ "title": "v1" });
        writer.seed_issue("acme/app", num, issue);
    }

    server.send_signed_webhook(
        "pull_request",
        &json!({
            "action": "opened",
            "repository": { "full_name": "acme/app" },
            "pull_request": {
                "number": 10,
                "state": "open",
                "draft": false,
                "title": "Bench PR #10",
                "body": "Closes #3",
                "head": { "sha": pr_head, "ref": "feat/3-bench" },
                "base": { "sha": main_sha, "ref": "main" },
                "auto_merge": null,
                "updated_at": "2026-01-01T00:00:00Z"
            }
        }),
    );
    writer.seed_pull("acme/app", 10, MockPull::open("feat/10", pr_head, vec![3]));
    writer.seed_pair_review(pr_head, "success", "Approved.");

    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["refine", "acme/app", "--next", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK, "refine --next failed: {stderr}");
    assert_eq!(stdout.lines().count(), 1);
    let next_json: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        next_json["candidates"]
            .as_array()
            .unwrap()
            .contains(&json!(1))
    );

    let bad_cli_combos: &[&[&str]] = &[
        &["refine", "acme/app", "--next", "1", "--json"],
        &["refine", "acme/app", "--next", "--limit", "0", "--json"],
        &["refine", "acme/app", "1", "--force", "--refresh", "--json"],
        &[
            "refine",
            "acme/app",
            "1",
            "--expect-revision",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "--json",
        ],
        &["refine", "acme/app", "1", "--founder", "--json"],
        &[
            "refine",
            "acme/app",
            "1",
            "--verified-sha256",
            "0",
            "--json",
        ],
        &["refine", "acme/app", "1", "--brief-file", "", "--json"],
        &["refine", "acme/app", "1", "--brief-file", "   ", "--json"],
        &["refine", "acme/app", "1", "--brief-file", "-", "--json"],
        &[
            "refine",
            "acme/app",
            "--next",
            "--brief-file",
            "brief.md",
            "--json",
        ],
        &[
            "refine",
            "acme/app",
            "1",
            "--apply",
            "-",
            "--brief-file",
            "brief.md",
            "--json",
        ],
        &[
            "refine",
            "acme/app",
            "1",
            "--refresh",
            "--brief-file",
            "brief.md",
            "--json",
        ],
        &["refine", "acme/app", "--next", "--diff", "--json"],
        &["refine", "acme/app", "1", "--diff", "--json"],
        &["refine", "acme/app", "1", "--refresh", "--diff", "--json"],
        &[
            "measure",
            "ticket",
            "acme/app",
            "--issue",
            "3",
            "--obligation",
            "core-small",
            "--stage",
            "baseline",
            "--parameters",
            "-",
            "--capture-file",
            "-",
            "--json",
        ],
        &[
            "measure",
            "refresh",
            "acme/app",
            "--pr",
            "10",
            "--publish",
            "--dry-run",
            "--json",
        ],
        &[
            "measure",
            "open-verification",
            "acme/app",
            "--pr",
            "10",
            "--publish",
            "--dry-run",
            "--json",
        ],
    ];
    let unused_socket = tmp.path().join("no-daemon.sock");
    for combo in bad_cli_combos {
        let (code, stdout, stderr) = run_cli(&unused_socket, combo, None);
        assert_eq!(
            code, EXIT_USAGE_OR_ERROR,
            "expected exit 2 for invalid combo {combo:?}"
        );
        assert!(stdout.is_empty(), "{combo:?}: {stdout}");
        assert!(!stderr.is_empty(), "{combo:?}");
    }

    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["refine", "acme/app", "1", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK, "refine brief failed: {stderr}");
    let brief_json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(brief_json["main"], main_short);
    let (code, _, stderr) = run_cli(
        &server.socket_path,
        &[
            "register",
            "acme/app",
            "--checkout-path",
            checkout_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "register checkout failed: {stderr}");
    check_brief_files(&server.socket_path, tmp.path(), &brief_json)?;

    let refused_path = tmp.path().join("refused-brief.md");
    let (code, stdout, _) = run_cli(
        &server.socket_path,
        &[
            "refine",
            "acme/app",
            "999",
            "--brief-file",
            &refused_path.to_string_lossy(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_FINDINGS);
    let refused_brief: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refused_brief["action"], "refused");
    assert!(!refused_path.try_exists()?);

    let missing_path = tmp.path().join("does-not-exist.md");
    let (code, stdout, _) = run_cli(
        &server.socket_path,
        &[
            "refine",
            "acme/app",
            "1",
            "--apply",
            missing_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_FINDINGS);
    let missing_json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(missing_json["action"], "refused");

    let fifo_path = tmp.path().join("draft.fifo");
    create_fifo(&fifo_path).unwrap();
    let (code, _, _) = run_cli(
        &server.socket_path,
        &[
            "refine",
            "acme/app",
            "1",
            "--apply",
            fifo_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let big_path = tmp.path().join("huge.md");
    fs::write(&big_path, vec![b'a'; 1024 * 1024 + 64]).unwrap();
    let (code, _, _) = run_cli(
        &server.socket_path,
        &[
            "refine",
            "acme/app",
            "1",
            "--apply",
            big_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let valid_draft = format!(
        "\
## Choices made
- Refinement path: routine — CLI smoke
- Preserve existing bullet.
- Evidence plan (other): Done-when checks verify.
- Done-when coverage:
  - Item 1: refine applies cleanly

## Foreman
```yaml
lane:
  base: \"{main_short}\"
  touches:
    - src/one.rs
  reads: []
  resources: []
  run_surface: none
```
"
    );
    let draft_path = tmp.path().join("draft1.md");
    fs::write(&draft_path, &valid_draft).unwrap();
    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &[
            "refine",
            "acme/app",
            "1",
            "--apply",
            draft_path.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "dry-run apply failed: {stderr}");
    let dry_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(dry_res["action"], "applied");
    assert_eq!(dry_res["dry_run"], true);
    assert!(
        dry_res["changes"]
            .as_array()
            .is_some_and(|changes| !changes.is_empty())
    );
    assert_eq!(writer.write_count(), 0);

    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["refine", "acme/app", "1", "--apply", "-", "--json"],
        Some(valid_draft.as_bytes()),
    );
    assert_eq!(code, EXIT_FINDINGS, "{stderr}");
    let unverified: Value = serde_json::from_str(&stdout)?;
    assert_eq!(unverified["action"], "refused");
    assert_eq!(writer.write_count(), 0);

    let valid_draft = check_human_apply(&server.socket_path, &valid_draft);
    let digest = sha256_hex(valid_draft.as_bytes());
    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &[
            "refine",
            "acme/app",
            "1",
            "--apply",
            "-",
            "--verified-sha256",
            &digest,
            "--json",
        ],
        Some(valid_draft.as_bytes()),
    );
    assert_eq!(code, EXIT_OK, "live stdin apply failed: {stderr}");
    let live_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(live_res["action"], "applied");
    assert_eq!(live_res["dry_run"], false);
    assert!(writer.write_count() > 0);

    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["refine", "acme/app", "2", "--refresh", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK, "refine refresh failed: {stderr}");
    let ref_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(ref_res["action"], "refreshed");

    let params_path = tmp.path().join("params.json");
    fs::write(&params_path, r#"{"seed":42}"#).unwrap();
    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &[
            "measure",
            "ticket",
            "acme/app",
            "--issue",
            "3",
            "--obligation",
            "core-small",
            "--stage",
            "candidate",
            "--pr",
            "10",
            "--parameters",
            params_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "measure ticket failed: {stderr}");
    let ticket_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(ticket_res["action"], "issued");
    let ticket_id = ticket_res["ticket"]["id"].as_str().unwrap().to_owned();
    let ps_id = ticket_res["ticket"]["parameter_set"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ps_ver = ticket_res["ticket"]["parameter_set"]["version"]
        .as_u64()
        .unwrap();

    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["measure", "claim", "acme/app", &ticket_id, "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK, "measure claim failed: {stderr}");
    let claim_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(claim_res["action"], "claimed");
    let claim_nonce = claim_res["environment"]["FOREMAN_MEASURE_CLAIM"]
        .as_str()
        .unwrap()
        .to_owned();

    let (code, _, _) = run_cli(
        &server.socket_path,
        &[
            "measure",
            "import",
            "acme/app",
            &ticket_id,
            "--observation",
            fifo_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let (code, _, _) = run_cli(
        &server.socket_path,
        &[
            "measure",
            "import",
            "acme/app",
            &ticket_id,
            "--observation",
            big_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_USAGE_OR_ERROR);

    let obs_json = json!({
        "version": 1,
        "public": {
            "ticket": ticket_id,
            "claim": claim_nonce,
            "workload": "bench-core",
            "input_class": "small",
            "parameter_set": { "id": ps_id, "version": ps_ver },
            "unit": "ms",
            "run_conditions": { "load": "quiet", "environment": "isolated" },
            "attempts": [
                { "n": 1, "warmup": false, "outcome": "ok", "elapsed_ms": 80.0 },
                { "n": 2, "warmup": false, "outcome": "ok", "elapsed_ms": 95.0 }
            ]
        },
        "private": {}
    })
    .to_string();

    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &[
            "measure",
            "import",
            "acme/app",
            &ticket_id,
            "--observation",
            "-",
            "--publish",
            "--json",
        ],
        Some(obs_json.as_bytes()),
    );
    assert_eq!(
        code, EXIT_OK,
        "measure import --publish failed: stdout={stdout} stderr={stderr}"
    );
    let import_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(import_res["action"], "imported");
    assert_eq!(import_res["decision"]["verdict"], "passed");
    assert_eq!(writer.state().check_runs.len(), 1);

    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["measure", "refresh", "acme/app", "--pr", "10", "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK, "measure refresh failed: {stderr}");
    let refresh_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(refresh_res["action"], "previewed");
    assert_eq!(refresh_res["decision"]["verdict"], "passed");

    let (code, stdout, _) = run_cli(
        &server.socket_path,
        &[
            "measure",
            "open-verification",
            "acme/app",
            "--pr",
            "10",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_FINDINGS);
    let ov_res: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(ov_res["action"], "refused");

    server.shutdown();
    Ok(())
}
