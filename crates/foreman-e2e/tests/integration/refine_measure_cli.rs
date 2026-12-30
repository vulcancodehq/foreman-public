//! End-to-end synchronous `foreman` CLI ↔ real in-process `foremand` tests for
//! `refine` (`--next`, brief, `--apply <file|->`, `--refresh`) and `measure`
//! (`ticket`, `claim`, `import <file|->`, `open-verification`, `refresh`),
//! including FIFO rejection, >1 MiB cap, `--dry-run`, `--json`, and exit codes `0 / 1 / 2`.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_contract::sha256::sha256_hex;
use foreman_protocol::{
    EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, PeerRole, RpcError, RpcRequest,
};
use foreman_qad::foreman_github::{GitHubClient, GovernorConfig};
use foreman_reviewerd::backend::{
    BackendError, BoxFuture, ReviewBackend, ReviewBackendOutput, ReviewBackendRequest,
    ReviewerAnswer,
};
use foreman_reviewerd::broker::UnixReviewerBrokerClient;
use foreman_reviewerd::config::{PairConfigLayer, ReviewerConfig};
use foreman_reviewerd::peer::SystemClock;
use foreman_reviewerd::service::{ReviewerDependencies, ReviewerServerLimits, ReviewerService};
use foreman_reviewerd::store::{ReviewVerdict, ReviewerStore};
use foreman_reviewerd::workspace::ReviewerWorkspaceManager;
use foreman_test_support::{MockUnixRpcServer, TestGitRepo, create_fifo};
use foremand::test_support::{InProcessForemand, MockIssue, MockPull, MockTrackerClient};
use foremand::tracker_write::WriteMethod;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::support::{
    assert_schema_rejects, foreman_cmd, run_cli_with_stdin as run_cli, schema_result,
};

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
            assert!(!contents.contains("{{"), "{host} {role}: unfilled");
            for input in [
                output_path.as_ref(),
                checkout.to_str().unwrap(),
                original["draft_path"].as_str().unwrap(),
                original["main"].as_str().unwrap(),
            ] {
                assert!(contents.contains(input), "{host} {role}: {input}");
            }
            assert_eq!(
                contents.contains("foreman refine patch-draft"),
                role == "verifier" && host != "agy",
                "{host} {role}"
            );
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
        let contents = fs::read_to_string(assignment)?;
        assert!(contents.contains(root.join("registered checkout").to_str().unwrap()));
        assert!(!contents.contains("foreman refine patch-draft"), "{role}");
    }
    assert!(stdout.len() < 1024 && fs::metadata(new_path)?.len() > 1024);
    Ok(())
}

fn live_revision(sock: &Path, draft: &str) -> String {
    let args = [
        "refine",
        "acme/app",
        "1",
        "--apply",
        "-",
        "--dry-run",
        "--json",
    ];
    let (code, stdout, stderr) = run_cli(sock, &args, Some(draft.as_bytes()));
    assert_eq!(code, EXIT_OK, "{stderr}");
    let preview: Value = serde_json::from_str(&stdout).unwrap();
    preview["revision_before"].as_str().unwrap().to_owned()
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
        let revision = live_revision(sock, body);
        if !args.contains(&"--dry-run") {
            args.extend(["--verified-sha256", &digest]);
            args.extend(["--expect-revision", &revision]);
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
            "--dry-run",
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
            "--dry-run",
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
            "--dry-run",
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

    let digest = sha256_hex(valid_draft.as_bytes());
    let revision = dry_res["revision_before"].as_str().unwrap();
    for proof in [
        &[][..],
        &["--verified-sha256", &digest],
        &["--expect-revision", revision],
    ] {
        let mut args = vec!["refine", "acme/app", "1", "--apply", "-", "--json"];
        args.extend(proof);
        let (code, stdout, _) = run_cli(&unused_socket, &args, Some(valid_draft.as_bytes()));
        assert_eq!(code, EXIT_USAGE_OR_ERROR, "{proof:?}");
        assert!(stdout.is_empty(), "{proof:?}: {stdout}");
    }

    let valid_draft = check_human_apply(&server.socket_path, &valid_draft);
    let digest = sha256_hex(valid_draft.as_bytes());
    let revision = live_revision(&server.socket_path, &valid_draft);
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
            "--expect-revision",
            &revision,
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
    let claim_res = schema_result("measure-claim", &stdout);
    assert_eq!(claim_res["action"], "claimed");
    assert_schema_rejects(
        "measure-claim",
        &claim_res,
        &["/repo", "/action", "/ticket", "/dry_run"],
        &[
            ("/ticket/claimed_by", Value::Null),
            ("/ticket/claimed_at", json!("later")),
        ],
    );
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
    let import_res = schema_result("measure-import", &stdout);
    assert_eq!(import_res["action"], "imported");
    assert_eq!(import_res["decision"]["verdict"], "passed");
    assert_schema_rejects(
        "measure-import",
        &import_res,
        &["/repo", "/action", "/ticket", "/dry_run"],
        &[
            ("/action", json!("claimed")),
            ("/dry_run", json!("false")),
            ("/ticket/parameter_set/digest", json!("short")),
        ],
    );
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

    writer.state().check_runs.clear();
    writer.fail_rest(WriteMethod::Post, "check-runs");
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
    assert_eq!(code, EXIT_USAGE_OR_ERROR, "{stdout} {stderr}");
    assert_eq!(
        schema_result("measure-import", &stdout)["action"],
        "partial"
    );

    server.shutdown();
    Ok(())
}

const CAPTURE_STDOUT: &str = "SELECT fast_query($1)\n";

fn sandbox_exec_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/sandbox-exec")
            .env_clear()
            .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn native_capture_config_yaml() -> String {
    "\
contract: 2
control_issue: 99
merge:
  method: squash
  required_checks:
    - Pair review
areas:
  - core
verification:
  production_environments: []
performance:
  workloads:
    - id: search
      boundary: statement
      capture:
        - node
        - capture.cjs
      measure:
        - node
        - measure.cjs
      input_classes:
        - large
      budgets:
        large:
          metric: latency
          unit: ms
          statistic: p95
          ceiling: 150
          samples: 2
          warmup: 0
          load: quiet
"
    .to_owned()
}

fn performance_issue_body(base_short: &str) -> String {
    format!(
        "\
## Goal
Keep search fast.

## Done when
- [ ] Search stays within budget.

## Out of scope
None.

## Choices made
- Direct.

## Foreman
```yaml
lane:
  base: \"{base_short}\"
  refreshed_at: 2025-01-01T00:00:00Z
  touches:
    - src/search.rs
  reads: []
  resources: []
  run_surface: none
  performance:
    - id: search-p95
      workload: search
      input_class: large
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
"
    )
}

struct ApprovingBackend {
    prompts: Arc<Mutex<Vec<String>>>,
}

impl ReviewBackend for ApprovingBackend {
    fn execute<'a>(
        &'a self,
        request: ReviewBackendRequest,
        _cancel: tokio::sync::watch::Receiver<Option<String>>,
    ) -> BoxFuture<'a, Result<ReviewBackendOutput, BackendError>> {
        self.prompts.lock().unwrap().push(request.prompt);
        Box::pin(async move {
            Ok(ReviewBackendOutput {
                answer: ReviewerAnswer::Review {
                    verdict: ReviewVerdict::Approve,
                    summary: "Approved.".into(),
                    findings: Vec::new(),
                    resolutions: Vec::new(),
                },
                session_id: None,
            })
        })
    }
}

fn native_review_check(
    repo: &TestGitRepo,
    (base_sha, head_sha): (&str, &str),
    config_yaml: &str,
    issue_body: &str,
) -> (Value, String, Vec<String>) {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("roles.json"),
        br#"{"version":1,"revision":1,"updated_at":"2026-12-15T00:00:00Z","roles":{"reviewer":{"model":"gpt-6.2-sol","effort":"high"}}}"#,
    )
    .unwrap();
    let generation = uuid::Uuid::new_v4();
    let broker = MockUnixRpcServer::start("broker.sock", move |op, _| match op {
        "broker.ping" => Ok(json!({"status": "ok", "generation": generation, "role": "reviewer"})),
        "broker.reviewer_token" => {
            Ok(json!({"token": "ghs_test", "expires_at": "2030-01-01T00:00:00Z", "cached": false}))
        }
        "broker.reviewer_credential" => Ok(json!({"env": {"OPENAI_API_KEY": "sk-test"}})),
        other => Err(RpcError::new("unknown_op", format!("unexpected {other}"))),
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let broker_socket = broker.socket_path.clone();
    rt.block_on(async move {
        let github_http = MockServer::start().await;
        let context_config = config_yaml.to_owned();
        let context_issue = issue_body.to_owned();
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(move |request: &Request| {
                let body: Value = request.body_json().unwrap_or_default();
                let query = body["query"].as_str().unwrap_or_default();
                let data = if query.contains("object(expression:") {
                    json!({"repository": {"object": {"text": context_config, "isTruncated": false}}})
                } else if query.contains("pullRequest(number:") {
                    json!({"repository": {
                        "defaultBranchRef": {"name": "main"},
                        "pullRequest": {
                            "title": "Bench PR",
                            "body": "Closes #42",
                            "closingIssuesReferences": {"totalCount": 1, "nodes": [{
                                "number": 42,
                                "title": "Fast search",
                                "body": context_issue,
                                "repository": {"nameWithOwner": "acme/app"},
                                "parent": null,
                                "userContentEdits": {"nodes": []}
                            }]}
                        }
                    }})
                } else {
                    json!({})
                };
                ResponseTemplate::new(200).set_body_json(json!({"data": data}))
            })
            .mount(&github_http)
            .await;
        let head = head_sha.to_owned();
        let base = base_sha.to_owned();
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/10"))
            .respond_with(move |_: &Request| {
                ResponseTemplate::new(200).set_body_json(json!({
                    "head": {"sha": head, "ref": "feat/10"},
                    "base": {"sha": base, "ref": "main"},
                    "labels": [],
                }))
            })
            .mount(&github_http)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/app/pulls/10/reviews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 101,
                "html_url": "https://github.com/acme/app/pull/10#r101",
            })))
            .mount(&github_http)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/acme/app/check-runs"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 202})))
            .mount(&github_http)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/repos/acme/app/check-runs/202"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&github_http)
            .await;
        let layer = PairConfigLayer {
            socket_path: Some(home.join("reviewer.sock")),
            broker_socket_path: Some(broker_socket.clone()),
            api_base_url: Some(github_http.uri()),
            git_base_url: Some(repo.base_url_str()),
            ..Default::default()
        };
        let cfg = ReviewerConfig::from_layers(layer, None, &home).unwrap();
        assert!(cfg.state_dir.starts_with(&home));
        let store = ReviewerStore::open(cfg.db_path()).unwrap();
        let workspaces = Arc::new(
            ReviewerWorkspaceManager::start(&cfg.state_dir, cfg.git_base_url.clone()).unwrap(),
        );
        let github = Arc::new(
            GitHubClient::builder()
                .api_base_url(cfg.api_base_url.as_str())
                .governor_config(GovernorConfig {
                    mutation_spacing: Duration::ZERO,
                    ..GovernorConfig::default()
                })
                .build()
                .unwrap(),
        );
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let service = Arc::new(ReviewerService::new(
            cfg,
            store,
            ReviewerDependencies {
                broker: Arc::new(UnixReviewerBrokerClient::new(broker_socket)),
                github,
                workspaces,
                backend: Arc::new(ApprovingBackend {
                    prompts: Arc::clone(&prompts),
                }),
                clock: Arc::new(SystemClock),
            },
            ReviewerServerLimits::default(),
        ));
        let queued = service
            .handle_request(
                Some(PeerRole::Founder),
                RpcRequest::new(
                    "reviewer.review",
                    json!({
                        "repo": "acme/app", "pr": 10,
                        "head_sha": head_sha, "base_sha": base_sha,
                        "base_ref_name": "main", "scope": "full"
                    }),
                ),
            )
            .await;
        let queued = queued
            .result()
            .unwrap_or_else(|| panic!("review admission failed: {queued:?}"))
            .clone();
        let job_id = queued["job_id"].as_str().unwrap().to_owned();
        let done = service
            .handle_request(
                Some(PeerRole::Founder),
                RpcRequest::new(
                    "reviewer.wait",
                    json!({"job_id": job_id, "timeout_ms": 60_000}),
                ),
            )
            .await;
        let done = done.result().expect("review wait ok").clone();
        let summary = github_http
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| {
                request.method.as_str() == "PATCH"
                    && request.url.path() == "/repos/acme/app/check-runs/202"
            })
            .filter_map(|request| request.body_json::<Value>().ok())
            .next_back()
            .and_then(|body| body["output"]["summary"].as_str().map(str::to_owned))
            .expect("final Pair review check summary");
        (done, summary, prompts.lock().unwrap().clone())
    })
}

fn node_on_path() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join("node"))
                .find(|candidate| candidate.is_file())
        })
        .expect("node on PATH")
}

fn measure_adapter_script(ps_id: &str, ps_version: u64) -> String {
    let template = r#"const fs = require('node:fs');
const env = process.env;
const required = [
  'FOREMAN_MEASURE_CLAIM', 'FOREMAN_MEASURE_INPUT_CLASS', 'FOREMAN_MEASURE_WARMUP',
  'FOREMAN_MEASURE_SAMPLES', 'FOREMAN_MEASURE_TICKET', 'FOREMAN_MEASURE_PARAMETERS',
  'FOREMAN_MEASURE_OUTPUT',
];
if (required.some((key) => !env[key])) process.exit(2);
if (env.FOREMAN_MEASURE_INPUT_CLASS !== 'large') process.exit(3);
const parameters = JSON.parse(fs.readFileSync(env.FOREMAN_MEASURE_PARAMETERS, 'utf8'));
if (parameters.seed !== 42) process.exit(4);
const samples = Number(env.FOREMAN_MEASURE_SAMPLES);
const warmup = Number(env.FOREMAN_MEASURE_WARMUP);
const attempts = [];
for (let i = 0; i < warmup + samples; i++) {
  attempts.push({ n: i + 1, warmup: i < warmup, outcome: 'ok', elapsed_ms: 80 + i });
}
const observation = {
  version: 1,
  public: {
    ticket: env.FOREMAN_MEASURE_TICKET,
    claim: env.FOREMAN_MEASURE_CLAIM,
    workload: 'search',
    input_class: 'large',
    parameter_set: { id: '__PS_ID__', version: __PS_VERSION__ },
    unit: 'ms',
    run_conditions: { load: 'quiet', environment: 'isolated' },
    attempts,
  },
  private: { capture_output: __CAPTURE__ },
};
fs.writeFileSync(env.FOREMAN_MEASURE_OUTPUT, JSON.stringify(observation));
"#;
    template
        .replace("__PS_ID__", ps_id)
        .replace("__PS_VERSION__", &ps_version.to_string())
        .replace(
            "__CAPTURE__",
            &serde_json::to_string(CAPTURE_STDOUT).unwrap(),
        )
}

fn native_capture_repo() -> Result<(TestGitRepo, String, String), Box<dyn std::error::Error>> {
    let capture_script = format!(
        "process.stdout.write({});\n",
        serde_json::to_string(CAPTURE_STDOUT)?
    );
    Ok(TestGitRepo::with_pr_branch(
        "acme",
        "app",
        "feat/10",
        &[("app.txt", b"base\n")],
        &[
            ("capture.cjs", capture_script.as_bytes()),
            ("app.txt", b"head\n"),
        ],
    ))
}

fn assert_native_performance(
    review: &Value,
    check_summary: &str,
    prompts: &[String],
    config_yaml: &str,
) {
    assert_eq!(review["state"], "completed", "{review}");
    assert_eq!(review["verdict"], "approve", "{review}");
    let decl_id = sha256_hex(config_yaml.replace("\r\n", "\n").as_bytes());
    let performance = review
        .get("performance")
        .unwrap_or_else(|| panic!("native review result lacks performance: {review}"));
    assert_eq!(performance["declaration_identity"], decl_id);
    let obligation = &performance["obligations"][0];
    assert_eq!(obligation["issue"], 42);
    assert_eq!(obligation["id"], "search-p95");
    assert_eq!(obligation["workload"], "search");
    assert_eq!(obligation["input_class"], "large");
    let expected_digest = sha256_hex(
        format!("foreman-workload-v1\nsearch\nlarge\n{decl_id}\n{CAPTURE_STDOUT}").as_bytes(),
    );
    if sandbox_exec_available() {
        assert_eq!(obligation["workload_digest"], expected_digest);
        assert!(obligation["reason"].is_null());
        assert!(
            check_summary.contains(&format!(
                "Performance workload digest: #42 search-p95 {expected_digest}"
            )),
            "{check_summary}"
        );
    } else {
        assert!(obligation["workload_digest"].is_null());
        assert_eq!(obligation["reason"], "capture-failed");
        assert!(
            check_summary
                .contains("Performance workload digest unavailable: #42 search-p95 capture-failed"),
            "{check_summary}"
        );
    }
    let prompt = prompts.last().expect("review prompt");
    assert!(
        prompt.contains("\n[begin performance-workload-data "),
        "{prompt}"
    );
    assert!(prompt.contains(&decl_id), "{prompt}");
}

fn seed_measure_foremand(
    writer: &Arc<MockTrackerClient>,
    config_yaml: &str,
    issue_body: &str,
    (base_sha, head_sha): (&str, &str),
    marker: &str,
) -> Result<(InProcessForemand, TempDir), Box<dyn std::error::Error>> {
    writer.state().config_yaml = Some(config_yaml.to_owned());
    let server = InProcessForemand::start_with_tracker_write(writer.clone());
    let tmp = TempDir::new()?;
    let cfg_path = tmp.path().join("foreman.yml");
    fs::write(&cfg_path, config_yaml)?;
    let (code, _, stderr) = run_cli(
        &server.socket_path,
        &[
            "register",
            "acme/app",
            "--default-sha",
            base_sha,
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "register failed: {stderr}");
    let labels = ["area: core", "priority: p1", "spec: ready"];
    for (num, body) in [
        (99u64, "## Goal\nControl.\n".to_owned()),
        (42u64, issue_body.to_owned()),
    ] {
        let label_objs: Vec<Value> = labels.iter().map(|label| json!({"name": label})).collect();
        server.send_signed_issue_webhook(
            "acme/app",
            json!({
                "number": num, "state": "open", "title": format!("Issue #{num}"),
                "body": body, "labels": label_objs, "milestone": {"title": "v1"},
                "type": {"name": "Task"}, "updated_at": "2026-01-01T00:00:00Z"
            }),
        );
        let mut issue = MockIssue::task(num, &body, &labels);
        issue.node["milestone"] = json!({"title": "v1"});
        writer.seed_issue("acme/app", num, issue);
    }
    server.send_signed_webhook(
        "pull_request",
        &json!({
            "action": "opened",
            "repository": {"full_name": "acme/app"},
            "pull_request": {
                "number": 10, "state": "open", "draft": false,
                "title": "Bench PR #10", "body": "Closes #42",
                "head": {"sha": head_sha, "ref": "feat/10"},
                "base": {"sha": base_sha, "ref": "main"},
                "auto_merge": null, "updated_at": "2026-01-01T00:00:00Z"
            }
        }),
    );
    writer.seed_pull(
        "acme/app",
        10,
        MockPull::open("feat/10", head_sha, vec![42]),
    );
    writer.seed_pair_review(head_sha, "success", marker);
    Ok((server, tmp))
}

fn ticket_args(params_path: &Path, capture: &Path) -> Vec<String> {
    vec![
        "measure".to_owned(),
        "ticket".to_owned(),
        "acme/app".to_owned(),
        "--issue".to_owned(),
        "42".to_owned(),
        "--obligation".to_owned(),
        "search-p95".to_owned(),
        "--stage".to_owned(),
        "candidate".to_owned(),
        "--pr".to_owned(),
        "10".to_owned(),
        "--parameters".to_owned(),
        params_path.to_string_lossy().into_owned(),
        "--capture-file".to_owned(),
        capture.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ]
}

fn run_args(server: &InProcessForemand, args: &[String]) -> (i32, String, String) {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(&server.socket_path, &borrowed, None)
}

fn issue_candidate_ticket(
    server: &InProcessForemand,
    params_path: &Path,
    capture_path: &Path,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (code, stdout, stderr) = run_args(server, &ticket_args(params_path, capture_path));
    assert_eq!(code, EXIT_OK, "measure ticket failed: {stdout}\n{stderr}");
    let ticket: Value = serde_json::from_str(&stdout)?;
    assert_eq!(ticket["action"], "issued", "{ticket}");
    Ok(ticket)
}

fn assert_stale_capture_refused(server: &InProcessForemand, params_path: &Path, stale_path: &Path) {
    let (code, stdout, stderr) = run_args(server, &ticket_args(params_path, stale_path));
    assert_eq!(code, EXIT_FINDINGS, "{stdout}\n{stderr}");
    let stale: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(stale["action"], "refused");
    assert!(
        stale["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("workload-digest-mismatch")),
        "{stale}"
    );
}

fn claim_run_adapter_and_import(
    server: &InProcessForemand,
    tmp: &TempDir,
    ticket: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let ticket_id = ticket["ticket"]["id"].as_str().unwrap().to_owned();
    let ps_id = ticket["ticket"]["parameter_set"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ps_version = ticket["ticket"]["parameter_set"]["version"]
        .as_u64()
        .unwrap();
    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["measure", "claim", "acme/app", &ticket_id, "--json"],
        None,
    );
    assert_eq!(code, EXIT_OK, "measure claim failed: {stdout}\n{stderr}");
    let claimed = schema_result("measure-claim", &stdout);
    assert_eq!(claimed["action"], "claimed", "{claimed}");
    let claim_env = claimed["environment"].as_object().unwrap();
    for key in [
        "FOREMAN_MEASURE_CLAIM",
        "FOREMAN_MEASURE_INPUT_CLASS",
        "FOREMAN_MEASURE_WARMUP",
        "FOREMAN_MEASURE_SAMPLES",
        "FOREMAN_MEASURE_TICKET",
        "FOREMAN_MEASURE_PARAMETERS",
        "FOREMAN_MEASURE_OUTPUT",
    ] {
        assert!(
            claim_env
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty()),
            "{key} missing in {claimed}"
        );
    }
    assert_eq!(claim_env["FOREMAN_MEASURE_TICKET"], ticket_id.as_str());
    assert_eq!(claim_env["FOREMAN_MEASURE_INPUT_CLASS"], "large");
    assert_eq!(claim_env["FOREMAN_MEASURE_WARMUP"], "0");
    assert_eq!(claim_env["FOREMAN_MEASURE_SAMPLES"], "2");
    let parameters_path = PathBuf::from(claim_env["FOREMAN_MEASURE_PARAMETERS"].as_str().unwrap());
    let output_path = PathBuf::from(claim_env["FOREMAN_MEASURE_OUTPUT"].as_str().unwrap());
    assert_eq!(fs::read(&parameters_path)?, br#"{"seed":42}"#);
    assert_eq!(
        fs::metadata(&parameters_path)?.permissions().mode() & 0o777,
        0o600
    );
    assert!(!output_path.exists());
    assert_eq!(claimed["command"], json!(["node", "measure.cjs"]));
    let checkout = tmp.path().join("checkout");
    fs::create_dir(&checkout)?;
    fs::write(
        checkout.join("measure.cjs"),
        measure_adapter_script(&ps_id, ps_version),
    )?;
    let mut adapter = Command::new(node_on_path());
    adapter
        .arg("measure.cjs")
        .current_dir(&checkout)
        .env_clear();
    for (key, value) in claim_env {
        adapter.env(key, value.as_str().unwrap());
    }
    let adapter_out = adapter.output()?;
    assert!(
        adapter_out.status.success(),
        "adapter failed: {}",
        String::from_utf8_lossy(&adapter_out.stderr)
    );
    assert!(output_path.is_file());
    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &[
            "measure",
            "import",
            "acme/app",
            &ticket_id,
            "--observation",
            output_path.to_str().unwrap(),
            "--publish",
            "--json",
        ],
        None,
    );
    assert_eq!(code, EXIT_OK, "measure import failed: {stdout}\n{stderr}");
    let imported = schema_result("measure-import", &stdout);
    assert_eq!(imported["action"], "imported", "{imported}");
    assert_eq!(imported["decision"]["verdict"], "passed", "{imported}");
    Ok(())
}

fn assert_tampered_parameters_refused(
    server: &InProcessForemand,
    params_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let baseline_args = vec![
        "measure".to_owned(),
        "ticket".to_owned(),
        "acme/app".to_owned(),
        "--issue".to_owned(),
        "42".to_owned(),
        "--obligation".to_owned(),
        "search-p95".to_owned(),
        "--stage".to_owned(),
        "baseline".to_owned(),
        "--parameters".to_owned(),
        params_path.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ];
    let (code, stdout, stderr) = run_args(server, &baseline_args);
    assert_eq!(code, EXIT_OK, "baseline ticket failed: {stdout}\n{stderr}");
    let baseline: Value = serde_json::from_str(&stdout)?;
    assert_eq!(baseline["action"], "issued", "{baseline}");
    let baseline_id = baseline["ticket"]["id"].as_str().unwrap().to_owned();
    let parameter_file = server
        .daemon()
        .core()
        .config
        .db_path
        .parent()
        .unwrap()
        .join("measure/private/parameters")
        .join(format!("{baseline_id}.json"));
    assert!(parameter_file.is_file(), "{}", parameter_file.display());
    fs::write(&parameter_file, r#"{"seed":99}"#)?;
    fs::File::options()
        .write(true)
        .open(&parameter_file)?
        .set_modified(
            std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(server.now_unix() as u64),
        )?;
    let (code, stdout, stderr) = run_cli(
        &server.socket_path,
        &["measure", "claim", "acme/app", &baseline_id, "--json"],
        None,
    );
    assert_eq!(code, EXIT_FINDINGS, "{stdout}\n{stderr}");
    let tampered = schema_result("measure-claim", &stdout);
    assert_eq!(tampered["action"], "refused");
    assert!(
        tampered["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("parameter-set-changed")),
        "{tampered}"
    );
    Ok(())
}

#[test]
fn native_reviewer_performance_digest_round_trips_through_measure_cli()
-> Result<(), Box<dyn std::error::Error>> {
    let (repo, base_sha, head_sha) = native_capture_repo()?;
    let base_short = &base_sha[..7];
    let config_yaml = native_capture_config_yaml();
    let issue_body = performance_issue_body(base_short);
    let (review, check_summary, prompts) =
        native_review_check(&repo, (&base_sha, &head_sha), &config_yaml, &issue_body);
    assert_native_performance(&review, &check_summary, &prompts, &config_yaml);
    let decl_id = sha256_hex(config_yaml.replace("\r\n", "\n").as_bytes());
    let expected_digest = sha256_hex(
        format!("foreman-workload-v1\nsearch\nlarge\n{decl_id}\n{CAPTURE_STDOUT}").as_bytes(),
    );

    let writer = Arc::new(MockTrackerClient::new(300));
    let (mut server, tmp) = seed_measure_foremand(
        &writer,
        &config_yaml,
        &issue_body,
        (&base_sha, &head_sha),
        &check_summary,
    )?;
    let params_path = tmp.path().join("params.json");
    fs::write(&params_path, r#"{"seed":42}"#)?;
    let capture_path = tmp.path().join("capture.txt");
    fs::write(&capture_path, CAPTURE_STDOUT)?;
    let stale_path = tmp.path().join("stale-capture.txt");
    fs::write(&stale_path, "stale output\n")?;
    if !sandbox_exec_available() {
        let (code, stdout, stderr) = run_args(&server, &ticket_args(&params_path, &capture_path));
        assert_eq!(code, EXIT_FINDINGS, "{stdout}\n{stderr}");
        let refused: Value = serde_json::from_str(&stdout)?;
        assert_eq!(refused["action"], "refused");
        assert!(
            refused["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("reviewer-digest-unavailable")),
            "{refused}"
        );
        writer.seed_pair_review(
            &head_sha,
            "success",
            &format!("Approved.\nPerformance workload digest: #42 search-p95 {expected_digest}"),
        );
    }
    assert_stale_capture_refused(&server, &params_path, &stale_path);
    let ticket = issue_candidate_ticket(&server, &params_path, &capture_path)?;
    claim_run_adapter_and_import(&server, &tmp, &ticket)?;
    assert_tampered_parameters_refused(&server, &params_path)?;
    server.shutdown();
    Ok(())
}
