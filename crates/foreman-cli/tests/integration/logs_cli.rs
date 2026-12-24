use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use foreman_protocol::observability::LANE_LOG_DIR;
use foreman_protocol::{ERR_FORBIDDEN, EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, RpcError};
use foreman_test_support::{ChildGuard, MockUnixRpcServer};
use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tempfile::TempDir;

const ID: &str = "550e8400-e29b-41d4-a716-446655440000";

fn record(generation: u32, seq: u32, body: Value) -> String {
    let mut record = json!({"v": 1, "ts_ms": 0, "gen": generation, "seq": seq});
    record
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    record.to_string()
}

/// A home directory with the log of one attempt.
fn home_with_log(records: &[String]) -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let dir = home.join(LANE_LOG_DIR);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let file = dir.join(format!("{ID}.jsonl"));
    fs::write(&file, records.join("\n") + "\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    (tmp, home)
}

fn foreman(home: &Path, socket: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_foreman"));
    command
        .current_dir(home)
        .env("HOME", home)
        .arg("--socket")
        .arg(socket)
        .arg("logs")
        .args(args);
    command
}

fn run(home: &Path, socket: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = foreman(home, socket, args).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (status.code(), text(stdout), text(stderr))
}

fn generation(repo: &str, generation: u32, capture_status: &str) -> Value {
    json!({
        "attempt_id": ID, "generation": generation, "repo": repo, "issue": 7, "attempt_num": 1,
        "current_lane_state": "exited", "route": "primary", "account": "primary",
        "started_at_ms": 0, "capture_status": capture_status, "log_file": format!("{ID}.jsonl"),
    })
}

fn lane_detail(repo: &str, generations: &[Value]) -> Value {
    json!({
        "lane": {
            "attempt_id": ID, "repo": repo, "issue": 7, "attempt_num": 1,
            "state": "exited", "role": "implementer", "account": "primary", "started_at": 0,
        },
        "generations": generations, "findings": [], "notices": [], "next_cursor": null,
    })
}

fn daemon(repos: &'static [&'static str]) -> MockUnixRpcServer {
    MockUnixRpcServer::start("foremand.sock", move |op, params| match op {
        "observability.list_generations" => {
            assert!(params["max_response_bytes"].is_u64());
            let wanted = |repo: &&&str| params["repo"].is_null() || params["repo"] == **repo;
            let rows: Vec<_> = repos
                .iter()
                .filter(wanted)
                .map(|repo| generation(repo, 2, "complete"))
                .collect();
            Ok(json!({"cutoff_ms": 0, "generations": rows, "next_cursor": null}))
        }
        "observability.lane_detail" if params["attempt_id"] == ID => Ok(lane_detail(
            repos[0],
            &[
                generation(repos[0], 2, "complete"),
                generation(repos[0], 1, "pruned"),
            ],
        )),
        "observability.lane_detail" => Err(RpcError::new("not_found", "no lane")),
        _ => Err(RpcError::new("unknown_op", op)),
    })
}

#[test]
fn logs_resolve_one_attempt_and_report_what_they_cannot_show() {
    let records = [
        record(1, 1, json!({"stream": "stdout", "text": "old"})),
        record(2, 1, json!({"stream": "stdout", "text": "new"})),
        record(2, 2, json!({"stream": "meta", "event": "generation_end"})),
    ];
    let (_tmp, home) = home_with_log(&records);
    let single = daemon(&["acme/app"]);
    let several = daemon(&["acme/app", "acme/web"]);
    let newest = format!("{}\n{}\n", records[1], records[2]);
    for (server, args, code, stdout, stderr) in [
        (
            &single,
            vec!["lane", ID, "--raw"],
            EXIT_OK,
            newest.as_str(),
            "",
        ),
        (
            &single,
            vec!["lane", "issue:7", "--raw"],
            EXIT_OK,
            &newest,
            "",
        ),
        (
            &several,
            vec!["lane", "pr:7", "--repo", "Acme/App", "--raw"],
            EXIT_OK,
            &newest,
            "",
        ),
        (
            &several,
            vec!["lane", "pr:7"],
            EXIT_USAGE_OR_ERROR,
            "",
            "acme/app, acme/web",
        ),
        (
            &single,
            vec!["lane", "7"],
            EXIT_USAGE_OR_ERROR,
            "",
            "issue:7",
        ),
        (
            &single,
            vec!["lane", ID, "--gen", "1"],
            EXIT_FINDINGS,
            "",
            "pruned",
        ),
        (
            &single,
            vec!["lane", ID, "--gen", "9"],
            EXIT_FINDINGS,
            "",
            "",
        ),
        (&single, vec!["design", ID], EXIT_FINDINGS, "", "design"),
        (
            &single,
            vec!["lane", ID, "--repo", "acme/web"],
            EXIT_FINDINGS,
            "",
            "acme/app",
        ),
        (
            &single,
            vec!["lane", "00000000-0000-4000-8000-000000000000"],
            EXIT_FINDINGS,
            "",
            "00000000-0000-4000-8000-000000000000",
        ),
        (
            &single,
            vec!["lane", ID, "--raw", "--json"],
            EXIT_USAGE_OR_ERROR,
            "",
            "--raw",
        ),
        (
            &single,
            vec!["daemon", "foremand"],
            EXIT_FINDINGS,
            "",
            "foremand.out.log",
        ),
        (
            &single,
            vec!["daemon", "cron"],
            EXIT_USAGE_OR_ERROR,
            "",
            "cron",
        ),
    ] {
        let (status, out, err) = run(&home, &server.socket_path, &args);
        assert_eq!(
            (status, out.as_str()),
            (Some(code), stdout),
            "{args:?}: {err}"
        );
        let named = stderr.split(", ").all(|name| err.contains(name));
        assert!(named, "{args:?}: {err}");
    }
    let (_, document, _) = run(&home, &single.socket_path, &["lane", ID, "--json"]);
    let document: Value = serde_json::from_str(&document).unwrap();
    assert_eq!(document["summary"]["capture_status"], "complete");
    assert_eq!(document["records"].as_array().unwrap().len(), 2);
}

#[test]
fn an_attempt_log_stays_readable_while_foremand_is_offline() {
    let records = [record(1, 1, json!({"stream": "stdout", "text": "kept"}))];
    let (_tmp, home) = home_with_log(&records);
    let socket = home.join("absent.sock");
    let expected = format!("{}\n", records[0]);
    for args in [
        vec!["lane", ID, "--raw"],
        vec!["lane", ID, "--raw", "--follow"],
    ] {
        let (status, out, err) = run(&home, &socket, &args);
        assert_eq!((status, &out), (Some(EXIT_OK), &expected), "{err}");
        assert_eq!(err.lines().count(), args.len() - 2, "{err}");
    }
    let (status, _, _) = run(&home, &socket, &["lane", "issue:7", "--repo", "acme/app"]);
    assert_eq!(status, Some(EXIT_USAGE_OR_ERROR));
    for args in [
        vec!["lane", ID, "--gen", "99"],
        vec!["lane", ID, "--gen", "99", "--follow"],
    ] {
        let (status, out, err) = run(&home, &socket, &args);
        assert_eq!((status, out.as_str()), (Some(EXIT_FINDINGS), ""), "{err}");
    }

    let log = home.join(LANE_LOG_DIR).join(format!("{ID}.jsonl"));
    fs::rename(&log, home.join("moved")).unwrap();
    std::os::unix::fs::symlink(home.join("moved"), &log).unwrap();
    let (status, out, _) = run(&home, &socket, &["lane", ID]);
    assert_eq!((status, out.as_str()), (Some(EXIT_USAGE_OR_ERROR), ""));
}

#[test]
fn an_offline_log_must_confirm_the_requested_role_and_repository() {
    let start = |generation, facts: Value| {
        let mut body = json!({"stream": "meta", "event": "generation_start"});
        body.as_object_mut()
            .unwrap()
            .extend(facts.as_object().unwrap().clone());
        record(generation, 1, body)
    };
    let records = [
        start(1, json!({"repo": "acme/app", "role": "implementer"})),
        start(2, json!({"repo": "acme/app", "role": "designer"})),
        start(3, json!({"repo": "acme/app", "role": null})),
        record(4, 1, json!({"stream": "stdout", "text": "unstarted"})),
    ];
    let (_tmp, home) = home_with_log(&records);
    let socket = home.join("absent.sock");
    for (command, generation, repo, shown) in [
        ("lane", 1, None, true),
        ("lane", 1, Some("Acme/App"), true),
        ("lane", 1, Some("other/repo"), false),
        ("lane", 4, None, true),
        ("lane", 4, Some("acme/app"), false),
        ("design", 1, None, false),
        ("design", 2, None, true),
        ("design", 2, Some("other/repo"), false),
        ("design", 3, None, false),
        ("design", 4, None, false),
    ] {
        for follow in [false, true] {
            let number = generation.to_string();
            let mut args = vec![command, ID, "--raw", "--gen", &number];
            args.extend(repo.iter().flat_map(|repo| ["--repo", repo]));
            args.extend(follow.then_some("--follow"));
            let expected = if shown {
                (Some(EXIT_OK), format!("{}\n", records[generation - 1]))
            } else {
                (Some(EXIT_FINDINGS), String::new())
            };
            let (status, out, err) = run(&home, &socket, &args);
            assert_eq!((status, out), expected, "{args:?}: {err}");
        }
    }
}

#[test]
fn an_empty_log_of_a_failed_writer_has_nothing_to_show() {
    let (_tmp, home) = home_with_log(&[]);
    let file = home.join(LANE_LOG_DIR).join(format!("{ID}.jsonl"));
    fs::write(&file, "").unwrap();
    let server = MockUnixRpcServer::start("foremand.sock", |_, _| {
        Ok(lane_detail(
            "acme/app",
            &[generation("acme/app", 1, "write_failed")],
        ))
    });
    for args in [vec!["lane", ID], vec!["lane", ID, "--follow"]] {
        let (status, out, err) = run(&home, &server.socket_path, &args);
        assert_eq!((status, out.as_str()), (Some(EXIT_FINDINGS), ""), "{err}");
        assert!(err.contains("write_failed"), "{err}");
    }
}

#[test]
fn a_follow_fails_when_foremand_starts_to_refuse_it() {
    let records = [record(1, 1, json!({"stream": "stdout", "text": "a"}))];
    let (_tmp, home) = home_with_log(&records);
    let calls = AtomicUsize::new(0);
    let server = MockUnixRpcServer::start("foremand.sock", move |_, _| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let running = generation("acme/app", 1, "active");
            Ok(lane_detail("acme/app", &[running]))
        } else {
            Err(RpcError::new(ERR_FORBIDDEN, "founder only"))
        }
    });
    let args = ["lane", ID, "--raw", "--follow"];
    let (status, out, err) = run(&home, &server.socket_path, &args);
    assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{err}");
    assert_eq!(out, format!("{}\n", records[0]));
    assert!(err.contains(ERR_FORBIDDEN), "{err}");
}

#[test]
fn a_linked_log_directory_is_refused_even_when_its_target_is_missing() {
    for (source, lane) in [
        (vec!["lane", ID], true),
        (vec!["daemon", "foremand"], false),
    ] {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let logs = home.join("Library/Logs");
        let dir = if lane {
            home.join(LANE_LOG_DIR)
        } else {
            logs.join("foreman")
        };
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let socket = home.join("absent.sock");
        let (status, _, err) = run(&home, &socket, &source);
        assert_eq!(status, Some(EXIT_FINDINGS), "{source:?}: {err}");
        std::os::unix::fs::symlink(home.join("gone"), &dir).unwrap();
        let (status, _, err) = run(&home, &socket, &source);
        assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{source:?}: {err}");
    }
}

#[test]
fn an_interrupted_follow_exits_cleanly() {
    let (_tmp, home) = home_with_log(&[]);
    let dir = home.join("Library/Logs/foreman");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("foremand.err.log"), "first\n").unwrap();
    let args = ["daemon", "foremand", "--err", "--follow"];
    for inherited in [SigHandler::SigDfl, SigHandler::SigIgn] {
        let mut command = foreman(&home, &home.join("absent.sock"), &args);
        command.stdout(Stdio::piped());
        // SAFETY: signal(2) is async-signal-safe and the hook allocates nothing and takes no locks.
        unsafe {
            command.pre_exec(move || Ok(signal(Signal::SIGINT, inherited).map(drop)?));
        }
        let mut child = ChildGuard::new(command.spawn().unwrap());
        let mut line = String::new();
        BufReader::new(child.as_mut().unwrap().stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "first\n", "{inherited:?}");
        let pid = Pid::from_raw(child.as_mut().unwrap().id() as i32);
        kill(pid, Signal::SIGINT).unwrap();
        let code = child.wait().unwrap().code();
        assert_eq!(code, Some(EXIT_OK), "{inherited:?}");
    }
}
