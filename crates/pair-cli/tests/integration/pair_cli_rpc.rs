use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilitySecret, ERR_UNAUTHORIZED_CAPABILITY, EXIT_OK,
    EXIT_USAGE_OR_ERROR, ExpectedBinding, FOREMAN_LANE_CAP_ENV, LaneAccount, RpcError,
    WorkflowFileGrant, WorkflowTier, sign_capability, verify_capability,
};
use foreman_test_support::{MockUnixRpcServer as MockRpcServer, create_fifo};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

fn pair_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_pair"))
}

fn run_pair(cmdline: &str, extra: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(pair_bin());
    cmd.args(cmdline.split_whitespace()).args(extra);
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn pair")
}

fn run_pair_json(cmdline: &str, extra: &[&str], envs: &[(&str, &str)]) -> (i32, Value, String) {
    let out = run_pair(cmdline, extra, envs);
    let code = out.status.code().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON for `{cmdline}` (exit={code}): {e}\nstdout={}\nstderr={stderr}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    (code, val, stderr)
}

#[test]
fn pair_version_and_forbidden_override_flags_fail_closed() {
    let ver = run_pair("--version", &[], &[]);
    assert_eq!(ver.status.code(), Some(EXIT_OK));
    assert!(String::from_utf8_lossy(&ver.stdout).starts_with("pair "));

    for cmd in [
        "review --reviewer-model gpt-4o",
        "review --reviewer-effort low",
        "review --post-as admin",
        "review --app-id 12345",
        "review --private-key-path /etc/secret.pem",
        "discuss --reviewer-model gpt-4o",
        "merge-plan --app-id 12345",
    ] {
        assert_eq!(
            run_pair(cmd, &[], &[]).status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "cmd={cmd}"
        );
    }

    let tmp = TempDir::new().unwrap();
    let big = tmp.path().join("huge.txt");
    fs::write(&big, vec![b'x'; 64 * 1024 + 1]).unwrap();
    let real_ctx = tmp.path().join("ctx.txt");
    fs::write(&real_ctx, "valid context").unwrap();
    let sym_ctx = tmp.path().join("ctx-link.txt");
    std::os::unix::fs::symlink(&real_ctx, &sym_ctx).unwrap();
    let loop_dir = tmp.path().join("loop");
    std::os::unix::fs::symlink("loop", &loop_dir).unwrap();
    let loop_ctx = loop_dir.join("ctx.txt");
    let fifo_ctx = tmp.path().join("ctx.fifo");
    create_fifo(&fifo_ctx).unwrap();
    let (h40, b40) = ("1".repeat(40), "2".repeat(40));
    for (label, path) in [
        ("oversized", &big),
        ("symlink", &sym_ctx),
        ("ancestor symlink loop", &loop_ctx),
        ("fifo", &fifo_ctx),
    ] {
        let out = run_pair(
            &format!(
                "--json --reviewer-socket /nonexistent/reviewer.sock review --repo acme/app --pr 7 --head {h40} --base {b40} --base-ref main"
            ),
            &["--context-file", path.to_str().unwrap()],
            &[],
        );
        assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR), "{label}");
        assert!(
            out.stdout.is_empty(),
            "{label} context should fail locally before RPC"
        );
    }

    let decl = "a".repeat(64);
    for cmd in [
        "--json --reviewer-socket /nonexistent/r.sock review --repo acme/app --pr 7 --head 1111111 --base 2222222 --base-ref main",
        &format!(
            "--json --reviewer-socket /nonexistent/r.sock merge-plan --repo acme/app --pr 7 --head 1111111 --base {b40} --base-ref main --default-branch main --declaration-identity {decl}"
        ),
        "--json --foremand-socket /nonexistent/f.sock land --repo acme/app --pr 7 --head 1111111",
        "--json --foremand-socket /nonexistent/f.sock wait-checks --repo acme/app --pr 7 --head 1111111",
        "--json --reviewer-socket /nonexistent/r.sock discuss --repo acme/app --pr 7 --loop-id l1 --round 1 --finding f-1 --input - --context-file -",
    ] {
        let r = run_pair(cmd, &[], &[]);
        assert_eq!(r.status.code(), Some(EXIT_USAGE_OR_ERROR), "cmd={cmd}");
        assert!(
            r.stdout.is_empty(),
            "expected local usage error for cmd={cmd}"
        );
    }
}

#[test]
fn pair_ping_reports_roles_file_errors() {
    for message in [None, Some("roles file /etc/foreman/roles.json is missing")] {
        let reply = move |op: &str, _: &Value| {
            assert_eq!(op, "reviewer.ping");
            let mut status = json!({ "status": "ok", "backend": "codex", "model": "gpt-6.2-sol" });
            if let Some(error) = message {
                status["roles_file"] = json!({
                    "path": "/etc/foreman/roles.json", "state": "missing", "error": error
                });
            }
            Ok(status)
        };
        let server = MockRpcServer::start("reviewer.sock", reply);
        let socket = server.socket_path.to_str().unwrap();
        let out = run_pair("ping", &["--reviewer-socket", socket], &[]);
        assert_eq!(out.status.code(), Some(EXIT_OK));
        let human = String::from_utf8(out.stdout).unwrap();
        assert!(human.contains("gpt-6.2-sol"));
        assert_eq!(
            human.contains("roles file /etc/foreman/roles.json is missing"),
            message.is_some(),
            "{human}"
        );
    }
}

const TOKEN: &str = "v1.fixture-claims.fixture-signature";

fn refuse_and_echo_capability(code: &'static str) -> MockRpcServer {
    MockRpcServer::start("daemon.sock", move |_: &str, params: &Value| {
        let sent = params["capability"].as_str().unwrap_or("nothing");
        Err(RpcError::new(code, format!("refused {sent}")))
    })
}

fn refused_call(
    server: &MockRpcServer,
    (command, extra, socket_env, capability): (&str, &[&str], &str, Option<&str>),
    exit: i32,
) -> (String, Value) {
    let mut pair = Command::new(pair_bin());
    pair.arg("--json")
        .args(command.split_whitespace())
        .args(extra)
        .env(socket_env, &server.socket_path)
        .env_remove(FOREMAN_LANE_CAP_ENV);
    if let Some(token) = capability {
        pair.env(FOREMAN_LANE_CAP_ENV, token);
    }
    let out = pair.output().unwrap();
    let shown = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert_eq!(out.status.code(), Some(exit), "{command}: {shown}");
    assert!(shown.contains("refused"), "{command}: {shown}");
    assert!(!shown.contains("fixture"), "{command}: {shown}");
    let mut calls = std::mem::take(&mut *server.captured.lock().unwrap());
    assert_eq!(calls.len(), 1, "{command}");
    calls.remove(0)
}

#[test]
fn reviewer_operations_forward_the_lane_capability_and_never_show_it() {
    let (sha, digest) = ("a".repeat(40), "c".repeat(64));
    let finding = "--repo acme/app --pr 7 --loop-id l1 --round 1 --finding 1.1";
    let operations = [
        (
            "reviewer.review",
            format!("review --repo acme/app --pr 7 --head {sha} --base {sha} --base-ref main"),
        ),
        (
            "reviewer.discuss",
            format!("discuss {finding} --message why"),
        ),
        (
            "reviewer.respond",
            format!("respond {finding} --response ok"),
        ),
        ("reviewer.status", "status --job j1".to_owned()),
        ("reviewer.result", "result --job j1".to_owned()),
        ("reviewer.wait", "wait --job j1".to_owned()),
        ("reviewer.cancel", "cancel --job j1".to_owned()),
        (
            "reviewer.merge_plan",
            format!(
                "merge-plan --repo acme/app --pr 7 --head {sha} --base {sha} --base-ref main \
                 --default-branch main --declaration-identity {digest}"
            ),
        ),
        ("reviewer.ping", "ping".to_owned()),
    ];
    for code in ["forbidden", "stale_pr"] {
        let server = refuse_and_echo_capability(code);
        for (op, command) in &operations {
            let has_stale_exit = matches!(*op, "reviewer.review" | "reviewer.wait");
            let exit = match code {
                "stale_pr" if has_stale_exit => 3,
                _ => EXIT_USAGE_OR_ERROR,
            };
            for (env, sent) in [(Some(TOKEN), Some(TOKEN)), (Some("  "), None), (None, None)] {
                let sent = sent.filter(|_| *op != "reviewer.ping");
                let (called, params) =
                    refused_call(&server, (command, &[], "PAIR_REVIEWER_SOCKET", env), exit);
                assert_eq!(called, *op);
                let capability = params.get("capability");
                assert_eq!(capability, sent.map(Value::from).as_ref(), "{op} {env:?}");
            }
        }
    }
}

#[test]
fn qa_operations_forward_the_lane_capability_only_to_the_lane_socket() {
    const LANE: &str = "PAIR_QA_LANE_SOCKET";
    const FOUNDER: &str = "PAIR_QA_FOUNDER_SOCKET";
    const OWN_TOKEN: &str = "v1.fixture-input.fixture-signature";
    let tmp = TempDir::new().unwrap();
    let sha = "a".repeat(40);
    let revision = json!({ "repo": "acme/app", "pr": 7, "head_sha": sha, "base_sha": sha });
    let mut authorized = revision.clone();
    authorized["capability"] = json!(OWN_TOKEN);
    let [plain, with_token] =
        [("plain.json", &revision), ("token.json", &authorized)].map(|(name, params)| {
            let path = tmp.path().join(name);
            fs::write(&path, params.to_string()).unwrap();
            path.to_str().unwrap().to_owned()
        });
    let status = format!("status-qa --repo acme/app --pr 7 --head {sha} --base {sha}");
    let founder_status = format!("{status} --founder");
    let nothing = json!({});
    let server = refuse_and_echo_capability("forbidden");
    let check = |op: &str, command, input: Option<&str>, socket, params: &Value, forwards| {
        let input = input.map(|path| ["--input", path]);
        let input = input.as_ref().map_or(&[][..], |input| input);
        for (env, token) in [(Some(TOKEN), Some(TOKEN)), (Some("  "), None), (None, None)] {
            let mut expected = params.clone();
            if let Some(token) = token.filter(|_| forwards) {
                expected["capability"] = json!(token);
            }
            let sent = refused_call(&server, (command, input, socket, env), EXIT_USAGE_OR_ERROR);
            assert_eq!(
                sent,
                (op.to_owned(), expected),
                "{command} {input:?} {env:?}"
            );
        }
    };
    check("qa.ping", "qa-ping", None, LANE, &nothing, false);
    check("qa.status", &status, None, LANE, &revision, true);
    check(
        "qa.status",
        &founder_status,
        None,
        FOUNDER,
        &revision,
        false,
    );
    for (op, command) in [("qa.gate", "qa-gate"), ("qa.publish", "qa-publish")] {
        check(op, command, Some(&plain), LANE, &revision, true);
        check(op, command, Some(&with_token), LANE, &authorized, false);
    }
    for (op, command) in [
        ("qa.gate", "qa-gate --founder"),
        ("qa.publish", "qa-publish --founder"),
        ("qa.assess", "qa-assess"),
    ] {
        for input in [&plain, &with_token] {
            check(op, command, Some(input), FOUNDER, &revision, false);
        }
    }
}

#[test]
fn push_dry_run_live_create_commit_on_branch_and_capability_redaction() {
    let files_tmp = TempDir::new().unwrap();
    let local_file = files_tmp.path().join("hello.txt");
    fs::write(&local_file, b"hello relay\n").unwrap();
    let head = "a".repeat(40);
    let add_spec = format!("src/hello.txt={}", local_file.display());

    let dry = Command::new(pair_bin())
        .env_remove(FOREMAN_LANE_CAP_ENV)
        .args(format!("--relay-socket /nonexistent/relay.sock --json push --repo acme/app --branch feat/123-relay --expected-head {head} --delete old.txt --dry-run").split_whitespace())
        .args(["--message", "feat: demo\n\nBody", "--add", &add_spec])
        .output()
        .unwrap();
    assert_eq!(dry.status.code(), Some(EXIT_OK));
    let dj: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(
        (dj["dry_run"].as_bool(), dj["mutation"].as_str()),
        (Some(true), Some("createCommitOnBranch"))
    );

    let empty_file = files_tmp.path().join("empty.bin");
    let bin_file = files_tmp.path().join("bin.dat");
    let link_file = files_tmp.path().join("link.txt");
    fs::write(&empty_file, b"").unwrap();
    fs::write(&bin_file, [0x00u8, 0xff, 0x01, 0x80]).unwrap();
    std::os::unix::fs::symlink(&local_file, &link_file).unwrap();

    let wf_cmd = format!(
        "push --repo acme/app --branch feat/123-relay --expected-head {head} --message bad --dry-run"
    );
    for bad_repo_path in [
        ".github/workflows/ci.yml",
        ".GitHub/workflows/ci.yml",
        ".git/config",
        "sub/.GIT/HEAD",
    ] {
        let bad_add = format!("{bad_repo_path}={}", local_file.display());
        assert_eq!(
            run_pair(&wf_cmd, &["--add", &bad_add], &[]).status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "path={bad_repo_path}"
        );
    }
    let sym_add = format!("src/link.txt={}", link_file.display());
    assert_eq!(
        run_pair(&wf_cmd, &["--add", &sym_add], &[]).status.code(),
        Some(EXIT_USAGE_OR_ERROR),
        "symlink local file must fail closed"
    );

    let secret = "cap_v1_top_secret_never_leak_xyz123";
    let oid = "9".repeat(40);
    let oid_srv = oid.clone();
    let relay = MockRpcServer::start("relay.sock", move |op, p| {
        assert_eq!(op, "relay.graphql");
        let br = p["variables"]["input"]["branch"]["branchName"].as_str();
        if br == Some("trigger-error") {
            let tok = p["capability"].as_str().unwrap();
            return Err(RpcError::new(
                format!("unauthorized_{tok}"),
                format!("rejected {tok}"),
            ));
        }
        if br == Some("trigger-gql-error") {
            let tok = p["capability"].as_str().unwrap();
            return Ok(json!({
                "status": 200,
                "headers": {},
                "body": {"data": null, "errors": [{"message": format!("head mismatch for {tok}")}]}
            }));
        }
        Ok(json!({
            "status": 200,
            "headers": {},
            "body": {"data": {"createCommitOnBranch": {"commit": {"oid": oid_srv, "url": "https://github.com/acme/app/commit/9999"}}}}
        }))
    });

    let envs = [
        ("FOREMAN_RELAY_SOCKET", relay.socket_path.to_str().unwrap()),
        (FOREMAN_LANE_CAP_ENV, secret),
    ];
    let add_empty = format!("src/empty.bin={}", empty_file.display());
    let add_bin = format!("src/bin.dat={}", bin_file.display());
    let live_cmd = format!(
        "--json push --repo acme/app --branch feat/123-relay --expected-head {head} --delete obsolete.txt"
    );
    let (c, live, err) = run_pair_json(
        &live_cmd,
        &[
            "--message",
            "feat: push via relay",
            "--add",
            &add_spec,
            "--add",
            &add_empty,
            "--add",
            &add_bin,
        ],
        &envs,
    );
    assert_eq!(
        (c, live["oid"].as_str()),
        (EXIT_OK, Some(oid.as_str())),
        "err={err}"
    );

    let reqs = relay.captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let fc = &reqs[0].1["variables"]["input"]["fileChanges"];
    assert_eq!(reqs[0].1["capability"], secret);
    assert_eq!(fc["additions"][0]["contents"], "aGVsbG8gcmVsYXkK");
    assert_eq!(fc["additions"][1]["contents"], "");
    assert_eq!(fc["additions"][2]["contents"], "AP8BgA==");
    assert_eq!(fc["deletions"][0]["path"], "obsolete.txt");
    drop(reqs);

    for bad_branch in ["trigger-error", "trigger-gql-error"] {
        let err_cmd = format!(
            "--json push --repo acme/app --branch {bad_branch} --expected-head {head} --message trigger"
        );
        let err_out = run_pair(&err_cmd, &[], &envs);
        assert_eq!(
            err_out.status.code(),
            Some(EXIT_USAGE_OR_ERROR),
            "branch={bad_branch}"
        );
        let out_txt = format!(
            "{}\n{}",
            String::from_utf8_lossy(&err_out.stdout),
            String::from_utf8_lossy(&err_out.stderr)
        );
        assert!(
            !out_txt.contains(secret),
            "FOREMAN_LANE_CAP leaked on {bad_branch}: {out_txt}"
        );
        assert!(out_txt.contains("[REDACTED]"), "branch={bad_branch}");
    }
}

#[test]
fn push_lane_flags_are_optional_and_a_wrong_attempt_names_the_token_binding() {
    let secret = || CapabilitySecret::new([0x42; 32]);
    let bound = Uuid::from_u128(1);
    let wrong = Uuid::from_u128(2);
    let token = sign_capability(
        &secret(),
        &CapClaims {
            cap_id: Uuid::from_u128(3),
            aud: CapabilityAudience::Relay,
            repo: "acme/app".to_owned(),
            issue: 123,
            attempt_id: bound,
            account: LaneAccount::Primary,
            exp_unix: 2_000,
            workflow_grants: Vec::new(),
        },
    )
    .unwrap();
    let relay = MockRpcServer::start("relay.sock", move |_, params| {
        let aud = CapabilityAudience::Relay;
        let account = LaneAccount::Primary;
        let repo = params["repo"].as_str().unwrap();
        let binding = match (params["issue"].as_u64(), params["attempt_id"].as_str()) {
            (Some(issue), Some(attempt)) => ExpectedBinding::Lane {
                aud,
                repo,
                issue,
                attempt_id: attempt.parse().unwrap(),
                account,
            },
            (None, None) => ExpectedBinding::Repo { aud, repo, account },
            unpaired => panic!("unpaired lane binding {unpaired:?}"),
        };
        verify_capability(
            &secret(),
            params["capability"].as_str().unwrap(),
            1_000,
            binding,
            |_| false,
        )
        .map_err(|error| RpcError::new(ERR_UNAUTHORIZED_CAPABILITY, error.to_string()))?;
        Ok(json!({
            "status": 200,
            "body": {"data": {"createCommitOnBranch": {"commit": {"oid": "9".repeat(40)}}}}
        }))
    });
    let envs = [
        ("FOREMAN_RELAY_SOCKET", relay.socket_path.to_str().unwrap()),
        (FOREMAN_LANE_CAP_ENV, token.as_str()),
    ];
    for (flags, expected) in [
        (String::new(), EXIT_OK),
        (format!("--issue 123 --attempt-id {bound}"), EXIT_OK),
        (
            format!("--issue 123 --attempt-id {wrong}"),
            EXIT_USAGE_OR_ERROR,
        ),
    ] {
        let (exit, result, stderr) = run_pair_json(
            &format!(
                "--json push --repo acme/app --branch fix/123-x --expected-head {} --message fix --delete old.txt {flags}",
                "a".repeat(40)
            ),
            &[],
            &envs,
        );
        assert_eq!(exit, expected, "{flags}: {result} {stderr}");
        if expected == EXIT_OK {
            continue;
        }
        assert_eq!(result["code"], ERR_UNAUTHORIZED_CAPABILITY);
        let message = result["error"].as_str().unwrap();
        let label = |value: Uuid, other: Uuid| {
            let (before, _) = message.split_once(&value.to_string()).expect(message);
            before.rsplit(&other.to_string()).next().unwrap().to_owned()
        };
        let requested = label(wrong, bound);
        assert!(requested.contains("request"), "{message}");
        assert!(!requested.contains("expected"), "{message}");
        assert!(!requested.contains("token"), "{message}");
        assert!(label(bound, wrong).contains("token"), "{message}");
    }

    relay.captured.lock().unwrap().clear();
    for (branch, allowed) in [
        ("issue-123-foo", false),
        ("feat/99-wrong-issue", false),
        ("refs/heads/issue-123-foo", false),
        ("main", false),
        ("refs/heads/fix/123-x", true),
        ("pr-pictures", true),
    ] {
        let head = "a".repeat(40);
        let push = format!(
            "--json push --repo acme/app --branch {branch} --expected-head {head} --message fix --delete old.txt"
        );
        let output = run_pair(&push, &[], &envs);
        let (exit, stderr) = (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr),
        );
        let calls = std::mem::take(&mut *relay.captured.lock().unwrap());
        if allowed {
            assert_eq!(
                (exit, calls.len()),
                (Some(EXIT_OK), 1),
                "{branch}: {stderr}"
            );
        } else {
            assert_eq!(
                (exit, calls.len()),
                (Some(EXIT_USAGE_OR_ERROR), 0),
                "{branch}"
            );
            assert!(stderr.contains("<type>/<issue>-<slug>"), "{stderr}");
        }
    }
}

#[test]
fn push_creates_missing_ref_and_retries_once_at_the_same_head() {
    let head = "a".repeat(40);
    let default_head = "b".repeat(40);
    let attempt = "1777e0fa-7704-4f4e-91f7-72b788c3c6b0";
    let cap = "fixture-cap-for-branch-create";
    let missing = json!({"message": "Branch not found"});
    let repository_id = (
        "PushRepositoryId",
        Ok(json!({"data": {"repository": {"id": "R_acme_app"}}})),
    );
    let created = (
        "CreateBranch",
        Ok(json!({"data": {"createRef": {"ref": {"name": "refs/heads/feat/123-relay"}}}})),
    );
    let retry = (
        "CreateCommit",
        Ok(json!({"data": {"createCommitOnBranch": {"commit": {"oid": "9".repeat(40)}}}})),
    );
    let create_ref_errors = |errors| ("CreateBranch", Ok(json!({"errors": errors})));
    let race = |message| create_ref_errors(json!([{"message": message}]));
    let permission_message = "Resource not accessible by integration";
    let forbidden = json!({"type": "FORBIDDEN", "message": permission_message});
    let denied = create_ref_errors(json!([forbidden]));
    let tree = |digit: &str| json!({"oid": digit.repeat(40)});
    let comparison = |base, default| {
        (
            "PushWorkflowBase",
            Ok(json!({"data": {"repository": {
                "base": {"workflows": base},
                "defaultBranchRef": {
                    "name": "main",
                    "target": {"oid": default_head, "workflows": default},
                },
            }}})),
        )
    };
    for (error, branch_operations, expected) in [
        (
            json!({"message": "No ref found for 'refs/heads/feat/123-relay'"}),
            vec![created.clone(), retry.clone()],
            EXIT_OK,
        ),
        (
            json!({"message": "Could not resolve to a Ref with the name feat/123-relay"}),
            vec![race("Reference already exists"), retry.clone()],
            EXIT_OK,
        ),
        (
            missing.clone(),
            vec![
                race("A ref named refs/heads/feat/123-relay ALREADY EXISTS."),
                retry.clone(),
            ],
            EXIT_OK,
        ),
        (
            missing.clone(),
            vec![
                created.clone(),
                (
                    "CreateCommit",
                    Ok(json!({"errors": [{"message": format!("head mismatch for {cap}")}]})),
                ),
            ],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            json!({"type": "NOT_FOUND", "path": ["createCommitOnBranch", "branch"]}),
            vec![created, retry],
            EXIT_OK,
        ),
        (
            json!({"type": "NOT_FOUND", "message": "Repository not found"}),
            vec![],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            missing.clone(),
            vec![denied.clone(), comparison(tree("c"), tree("d"))],
            3,
        ),
        (
            missing.clone(),
            vec![
                create_ref_errors(json!([{
                    "message": format!("Cannot update a workflow without `WORKFLOWS` permission ({cap})")
                }])),
                comparison(Value::Null, tree("d")),
            ],
            3,
        ),
        (
            missing.clone(),
            vec![denied.clone(), comparison(tree("c"), tree("c"))],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            missing.clone(),
            vec![
                denied.clone(),
                (
                    "PushWorkflowBase",
                    Ok(json!({"data": {"repository": {"defaultBranchRef": null}}})),
                ),
            ],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            missing.clone(),
            vec![
                denied.clone(),
                (
                    "PushWorkflowBase",
                    Err(RpcError::new("upstream_error", "comparison unavailable")),
                ),
            ],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            missing.clone(),
            vec![create_ref_errors(
                json!([forbidden, {"message": "Invalid ref"}]),
            )],
            EXIT_USAGE_OR_ERROR,
        ),
        (
            missing,
            vec![(
                "CreateBranch",
                Err(RpcError::new(
                    "disallowed_operation",
                    "createRef cannot target a protected branch",
                )),
            )],
            EXIT_USAGE_OR_ERROR,
        ),
    ] {
        let last_operation = branch_operations.last().map(|(op, _)| *op);
        let operations: Vec<_> = std::iter::once(("CreateCommit", Ok(json!({"errors": [error]}))))
            .chain((!branch_operations.is_empty()).then(|| repository_id.clone()))
            .chain(branch_operations)
            .collect();
        let expected_operations: Vec<_> = operations.iter().map(|(op, _)| *op).collect();
        let call_index = AtomicUsize::new(0);
        let relay = MockRpcServer::start("relay.sock", move |op, _| {
            assert_eq!(op, "relay.graphql");
            let (_, response) = &operations[call_index.fetch_add(1, Ordering::SeqCst)];
            response
                .clone()
                .map(|body| json!({"status": 200, "body": body}))
        });
        let envs = [
            ("FOREMAN_RELAY_SOCKET", relay.socket_path.to_str().unwrap()),
            (FOREMAN_LANE_CAP_ENV, cap),
        ];
        let (exit, result, stderr) = run_pair_json(
            &format!(
                "--json push --repo acme/app --branch feat/123-relay --expected-head {head} --issue 123 --attempt-id {attempt} --delete old.txt"
            ),
            &["--message", "feature commit"],
            &envs,
        );
        assert_eq!(exit, expected, "{result} {stderr}");
        assert!(!stderr.contains(cap));
        assert!(!result.to_string().contains(cap));
        if expected == 3 {
            assert_eq!(result["code"], "stale_workflow_base");
            let message = result["error"].as_str().unwrap();
            for detail in [
                "feat/123-relay",
                "--expected-head",
                &head[..7],
                "main",
                &default_head[..7],
                ".github/workflows",
                "rebase",
            ] {
                assert!(message.to_ascii_lowercase().contains(detail), "{message}");
            }
        } else if last_operation == Some("PushWorkflowBase") {
            assert_eq!(result["error"], format!("createRef: {permission_message}"));
        }

        let calls = relay.captured.lock().unwrap();
        let actual_operations: Vec<_> = calls
            .iter()
            .map(|(_, params)| params["operation_name"].as_str().unwrap())
            .collect();
        assert_eq!(actual_operations, expected_operations, "{error} {stderr}");
        if last_operation.is_none() {
            continue;
        }
        if last_operation == Some("CreateCommit") {
            assert_eq!(calls[0].1, calls[3].1);
        }
        if last_operation == Some("PushWorkflowBase") {
            assert_eq!(
                calls[3].1["variables"],
                json!({"owner": "acme", "name": "app", "expectedHead": head})
            );
        }
        for (_, params) in calls.iter() {
            assert_eq!(params["capability"], cap);
            assert_eq!(params["repo"], "acme/app");
            assert_eq!(params["issue"], 123);
            assert_eq!(params["attempt_id"], attempt);
        }
        assert_eq!(calls[0].1["variables"]["input"]["expectedHeadOid"], head);
        assert_eq!(
            calls[1].1["variables"],
            json!({"owner": "acme", "name": "app"})
        );
        assert_eq!(
            calls[2].1["variables"]["input"],
            json!({
                "repositoryId": "R_acme_app", "name": "refs/heads/feat/123-relay", "oid": head,
            })
        );
    }
}

#[test]
fn push_routes_granted_workflows_through_a_chained_workflow_commit() {
    const CI: &str = ".github/workflows/ci.yml";
    let attempt = Uuid::from_u128(1);
    let claims = CapClaims {
        cap_id: Uuid::from_u128(3),
        aud: CapabilityAudience::Relay,
        repo: "acme/app".to_owned(),
        issue: 123,
        attempt_id: attempt,
        account: LaneAccount::Primary,
        exp_unix: 2_000,
        workflow_grants: vec![WorkflowFileGrant {
            path: CI.to_owned(),
            tier: WorkflowTier::Tier1SafeCi,
        }],
    };
    let token = sign_capability(&CapabilitySecret::new([0x42; 32]), &claims).unwrap();
    let tmp = TempDir::new().unwrap();
    let local = tmp.path().join("file");
    fs::write(&local, "hello").unwrap();
    let add = |path: &str| format!("--add {path}={}", local.display());
    let (workflow, code) = (add(CI), add("src/a.rs"));
    let [head, code_oid, workflow_oid] = ["a", "b", "c"].map(|digit| digit.repeat(40));
    let graphql = |data: Value| Ok(json!({ "status": 200, "body": { "data": data } }));
    let code_commit = (
        "relay.graphql",
        graphql(json!({ "createCommitOnBranch": { "commit": { "oid": code_oid } } })),
    );
    let workflow_commit = (
        "relay.workflow_commit",
        Ok(json!({ "oid": workflow_oid, "url": null, "tier": "tier1_safe_ci" })),
    );
    let failure = |code: &str| {
        let error = RpcError::new(code, format!("refused {token}"));
        ("relay.workflow_commit", Err(error))
    };
    let repository = (
        "relay.graphql",
        graphql(json!({ "repository": { "id": "R_1" } })),
    );
    let created = (
        "relay.graphql",
        graphql(json!({ "createRef": { "ref": { "name": "x" } } })),
    );
    let ungranted = add(".github/workflows/other.yml");
    let recased = add(".GITHUB/workflows/ci.yml");
    let deletion = format!("--delete {CI}");
    let dry_run = format!("{workflow} --dry-run");
    let mixed = format!("{workflow} {code}");
    let mixed_ungranted = format!("{mixed} {ungranted}");
    for (branch, flags, replies, parent, expected) in [
        ("feat/123-x", &ungranted, vec![], None, Err(None)),
        ("feat/123-x", &recased, vec![], None, Err(None)),
        ("feat/123-x", &mixed_ungranted, vec![], None, Err(None)),
        ("feat/123-x", &deletion, vec![], None, Err(None)),
        ("pr-pictures", &workflow, vec![], None, Err(None)),
        ("refs/heads/pr-pictures", &workflow, vec![], None, Err(None)),
        ("feat/123-x", &dry_run, vec![], None, Ok(None)),
        (
            "refs/heads/feat/123-x",
            &workflow,
            vec![workflow_commit.clone()],
            Some(&head),
            Ok(Some(&workflow_oid)),
        ),
        (
            "feat/123-x",
            &code,
            vec![code_commit.clone()],
            None,
            Ok(Some(&code_oid)),
        ),
        (
            "feat/123-x",
            &mixed,
            vec![code_commit.clone(), workflow_commit.clone()],
            Some(&code_oid),
            Ok(Some(&workflow_oid)),
        ),
        (
            "feat/123-x",
            &mixed,
            vec![code_commit, failure("disallowed_operation")],
            Some(&code_oid),
            Err(Some(&code_oid)),
        ),
        (
            "feat/123-x",
            &workflow,
            vec![
                failure("branch_not_found"),
                repository,
                created,
                workflow_commit,
            ],
            Some(&head),
            Ok(Some(&workflow_oid)),
        ),
    ] {
        let calls = AtomicUsize::new(0);
        let expected_ops: Vec<_> = replies.iter().map(|(op, _)| *op).collect();
        let relay = MockRpcServer::start("relay.sock", move |_, _| {
            replies[calls.fetch_add(1, Ordering::SeqCst)].1.clone()
        });
        let out = run_pair(
            &format!(
                "--json push --repo acme/app --branch {branch} --expected-head {head} {flags}"
            ),
            &["--message", "ci: change"],
            &[
                ("FOREMAN_RELAY_SOCKET", relay.socket_path.to_str().unwrap()),
                (FOREMAN_LANE_CAP_ENV, &token),
            ],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains(&token), "{stderr}");
        match expected {
            Err(landed) => {
                assert_eq!(out.status.code(), Some(EXIT_USAGE_OR_ERROR), "{flags}");
                if let Some(oid) = landed {
                    assert!(stderr.contains(oid), "{flags}: {stderr}");
                }
            }
            Ok(oid) => {
                assert_eq!(out.status.code(), Some(EXIT_OK), "{flags}: {stderr}");
                let shown: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(shown["oid"].as_str(), oid.map(String::as_str));
                if oid.is_none() {
                    assert_eq!(shown["workflow_additions"][0]["path"], CI);
                }
            }
        }
        let sent = relay.captured.lock().unwrap();
        let ops: Vec<_> = sent.iter().map(|(op, _)| op.as_str()).collect();
        assert_eq!(ops, expected_ops, "{flags}: {stderr}");
        if let Some(parent) = parent {
            assert_eq!(
                sent.last().unwrap().1,
                json!({
                    "capability": token, "repo": "acme/app", "issue": 123,
                    "attempt_id": attempt, "branch": "feat/123-x",
                    "expected_head_oid": parent, "message": "ci: change",
                    "additions": [{ "path": CI, "contents_b64": "aGVsbG8=" }],
                })
            );
        }
    }
}
