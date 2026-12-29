use std::fs::Permissions;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use foreman_coordinatord::CoordError;
use foreman_coordinatord::config::{CoordinatorConfig, JudgeConfig, JudgeOverride};
use foreman_coordinatord::control::{self, ControlOp};
use foreman_coordinatord::engine::Mode;
use foreman_coordinatord::judge::{
    JudgeError, JudgeOutput, JudgeProfile, JudgeRequest, JudgeRole, JudgeRunner, SudoJudge,
};
use foreman_coordinatord::scope::GoalPolicy;
use foreman_coordinatord::services::{Events, Services};
use foreman_coordinatord::state::Reservation;
use foreman_ipc::IpcError;
use foreman_protocol::{
    ERR_INVALID_PARAMS, FrameReader, HarnessKind, MAX_CONTROL_FRAME_BYTES, RpcRequest, RpcResponse,
    write_json_frame,
};
use foreman_runtime::{ProcessIdentity, list_live_pgid_members, process_start_time_ns};
use foreman_test_support::{HANG_GUARD, TestGitRepo, create_fifo};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio::sync::{Notify, watch};

use crate::support::{NOW, World};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/integration/fixtures")
        .join(name)
}

/// One judge with its own exchange directory, whose hanging jobs block on a FIFO there.
struct Host {
    exchange: TempDir,
    repo: TestGitRepo,
    commit: String,
    spawned: Arc<Mutex<Option<ProcessIdentity>>>,
    ready: Arc<Notify>,
    overdue: Arc<Notify>,
}

impl Host {
    fn new() -> Self {
        let exchange = TempDir::new().unwrap();
        create_fifo(&exchange.path().join("gate")).unwrap();
        let repo = TestGitRepo::empty();
        let commit = repo.commit_file("file.txt", b"first", "one");
        repo.commit_file("file.txt", b"second", "two");
        Self {
            exchange,
            repo,
            commit,
            spawned: Arc::default(),
            ready: Arc::default(),
            overdue: Arc::default(),
        }
    }

    /// Links a fixture below the exchange directory, and returns the link.
    fn link(&self, name: &str, to: &str) -> PathBuf {
        let link = self.exchange.path().join(to);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        if !link.exists() {
            std::os::unix::fs::symlink(fixture(name), &link).unwrap();
        }
        link
    }

    fn judge(&self, command: PathBuf) -> Arc<SudoJudge> {
        self.judge_with(command, None)
    }

    /// A judge whose primary model always fails.
    fn fallback_judge(&self, harness: HarnessKind, command: PathBuf) -> Arc<SudoJudge> {
        let fallback = JudgeOverride {
            harness,
            model: "fixture".into(),
            effort: None,
            command: Some(command),
        };
        self.judge_with("/usr/bin/false".into(), Some(fallback))
    }

    fn judge_with(&self, command: PathBuf, fallback: Option<JudgeOverride>) -> Arc<SudoJudge> {
        let config = JudgeConfig {
            user: "foreman-judge".into(),
            home: "/home/foreman-judge".into(),
            harness: HarnessKind::Claude,
            model: "opus".into(),
            effort: None,
            command: Some(command),
            exchange_dir: self.exchange.path().to_path_buf(),
        };
        let sudo = self.link("sudo.sh", "sudo");
        let overdue = Arc::clone(&self.overdue);
        let judge =
            SudoJudge::with_sudo(sudo, config, HANG_GUARD).with_expiry(Arc::new(move || {
                let overdue = Arc::clone(&overdue);
                Box::pin(async move { overdue.notified().await })
            }));
        Arc::new(judge.with_fallback(fallback))
    }

    async fn run(&self, judge: &SudoJudge, text: &str) -> Result<JudgeOutput, JudgeError> {
        self.run_as(judge, JudgeProfile::Primary, text).await
    }

    async fn run_as(
        &self,
        judge: &SudoJudge,
        profile: JudgeProfile,
        text: &str,
    ) -> Result<JudgeOutput, JudgeError> {
        self.resume_as(judge, profile, (JudgeRole::Drafter, None), text)
            .await
    }

    async fn resume_as(
        &self,
        judge: &SudoJudge,
        profile: JudgeProfile,
        (role, session): (JudgeRole, Option<&str>),
        text: &str,
    ) -> Result<JudgeOutput, JudgeError> {
        let (spawned, ready) = (Arc::clone(&self.spawned), Arc::clone(&self.ready));
        let request = JudgeRequest {
            role,
            profile,
            context: json!({ "text": text }),
            commit: self.commit.clone(),
            resume_session_id: session.map(str::to_owned),
            on_spawn: Arc::new(move |process| {
                *spawned.lock().unwrap() = Some(process);
                ready.notify_one();
                Box::pin(async {})
            }),
        };
        judge.run(request, self.repo.root().join("work")).await
    }

    fn expected_answer(&self) -> String {
        format!("{}|/home/foreman-judge|none|first", self.commit)
    }

    fn live_processes(&self) -> usize {
        let process = self.spawned.lock().unwrap().unwrap();
        list_live_pgid_members(process.pgid, process.start_time_ns)
            .unwrap()
            .len()
    }
}

#[tokio::test]
async fn a_judge_reads_the_pinned_commit_whatever_its_path_holds() {
    for path in ["bin/claude.sh", "bin=1/claude.sh"] {
        let host = Host::new();
        let judge = host.judge(host.link("claude.sh", path));
        let answer = host.run(&judge, "answer").await.unwrap();
        assert_eq!(
            answer.value["draft_markdown"],
            host.expected_answer(),
            "{path}"
        );
        assert_eq!(host.live_processes(), 0);
    }
}

#[tokio::test]
async fn a_judge_dies_with_its_whole_group_on_a_stop_and_on_a_timeout() {
    for (stops, refuses_first_kill) in [(true, false), (true, true), (false, false), (false, true)]
    {
        let host = Host::new();
        let judge = host.judge(fixture("claude.sh"));
        let refusal = host.exchange.path().join("refuse-kill");
        if refuses_first_kill {
            std::fs::write(&refusal, "").unwrap();
        }
        let interrupt = async {
            host.ready.notified().await;
            assert!(host.live_processes() > 0);
            if stops {
                judge.stop().await.unwrap();
            } else {
                host.overdue.notify_one();
            }
        };
        let (ended, ()) = tokio::join!(host.run(&judge, "hang-forever"), interrupt);
        match ended {
            Err(JudgeError::Stopped) => assert!(stops),
            Err(JudgeError::TimedOut) => assert!(!stops),
            other => panic!("{other:?}"),
        }
        assert_eq!(host.live_processes(), 0);
        assert!(!refusal.exists(), "the first signal was refused");
        let again = host.run(&judge, "answer").await;
        assert_eq!(matches!(again, Err(JudgeError::Stopped)), stops);
    }
}

#[tokio::test]
async fn only_a_rejected_or_unnamed_session_is_a_failed_resume() {
    use HarnessKind::{Claude, Codex};
    const CLAUDE: &str = r#"printf '{"subtype":"success","is_error":false,"session_id":"s9","structured_output":{}}'"#;
    const CLAUDE_LOST: &str = "echo 'No conversation found with session ID: s1' >&2; exit 1";
    const CLAUDE_CUT_OFF: &str =
        r"printf '%65494s\nNo conversation found with session ID: s10\n' '' >&2; exit 1";
    const CLAUDE_LOST_EVENT: &str = r#"echo '{"type":"result","is_error":true,"errors":["No conversation found with session ID: s1"]}'; exit 1"#;
    const CLAUDE_QUOTE: &str = r#"echo '{"type":"result","is_error":true,"result":"No conversation found with session ID: s1"}'; exit 1"#;
    const CODEX_LOST: &str = "echo 'Error: thread/resume failed: no rollout found for thread id s1 (code -32600)' >&2; exit 1";
    const CODEX_LOST_EVENT: &str =
        r#"echo '{"type":"error","message":"no rollout found for thread id s1"}'; exit 1"#;
    const CODEX_QUOTE: &str = r#"echo '{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"no rollout found for thread id s1"}}'; exit 1"#;
    const CODEX_LOGIN: &str = "echo 'Error: Not logged in' >&2; exit 1";
    const STARTED: &str = r#"echo '{"type":"thread.started","thread_id":"s9"}'"#;
    const MESSAGE: &str =
        r#"echo '{"type":"item.completed","item":{"type":"agent_message","text":"{}"}}'"#;
    const PROSE: &str =
        r#"echo '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'"#;
    const COMPLETED: &str = r#"echo '{"type":"turn.completed"}'"#;
    let codex = |lines: &[&str]| lines.join("\n");
    let host = Host::new();
    let command = host.exchange.path().join("backend.sh");
    let runs = host.exchange.path().join("runs");
    let lost_with = |exit: &str| CLAUDE_LOST.replace("exit 1", exit);
    let changed = [
        (Claude, CLAUDE_LOST.to_owned(), "unavailable"),
        (Codex, CODEX_LOST.to_owned(), "unavailable"),
        (Codex, codex(&[MESSAGE, COMPLETED]), "invalid answer"),
    ];
    let same = [
        (Claude, CLAUDE.to_owned(), "answered by s9"),
        (
            Codex,
            codex(&[STARTED, MESSAGE, COMPLETED]),
            "answered by s9",
        ),
        (Claude, CLAUDE_QUOTE.to_owned(), "unavailable"),
        (Codex, CODEX_QUOTE.to_owned(), "unavailable"),
        (Claude, "exit 1".to_owned(), "unavailable"),
        (Codex, CODEX_LOGIN.to_owned(), "unavailable"),
        (Claude, CLAUDE_LOST.replace("s1", "s10"), "unavailable"),
        (Codex, CODEX_LOST.replace("s1", "s10"), "unavailable"),
        (Claude, CLAUDE_CUT_OFF.to_owned(), "unavailable"),
        (Claude, CLAUDE_LOST_EVENT.to_owned(), "unavailable"),
        (Codex, CODEX_LOST_EVENT.to_owned(), "unavailable"),
        (Codex, CODEX_LOST_EVENT.replace("s1", "s10"), "unavailable"),
        (
            Codex,
            CODEX_LOST_EVENT.replace("error", "warning"),
            "unavailable",
        ),
        (Claude, lost_with("exit 126"), "unavailable"),
        (Claude, lost_with("exit 127"), "unavailable"),
        (Claude, lost_with("kill -9 $$"), "unavailable"),
        (Claude, "echo '{}'".to_owned(), "invalid answer"),
        (Codex, codex(&[MESSAGE]), "invalid answer"),
        (Codex, codex(&[PROSE, COMPLETED]), "invalid answer"),
        (Codex, codex(&[]), "invalid answer"),
        (Claude, "cat ../gate".to_owned(), "timed out"),
        (Claude, "cat ../gate".to_owned(), "stopped"),
    ];
    let changed = changed.map(|(harness, ending, cold)| (harness, ending, "resume failed", cold));
    let same = same.map(|(harness, ending, always)| (harness, ending, always, always));
    for (harness, ending, resumed, cold) in changed.into_iter().chain(same) {
        for (session, expected) in [(Some("s1"), resumed), (None, cold)] {
            let script = format!("#!/bin/sh\ncat >../prompt\necho \"$*\" >>../runs\n{ending}\n");
            std::fs::write(&command, script).unwrap();
            std::fs::set_permissions(&command, Permissions::from_mode(0o755)).unwrap();
            std::fs::write(&runs, "").unwrap();
            let judge = host.fallback_judge(harness, command.clone());
            let interrupt = async {
                host.ready.notified().await;
                match expected {
                    "timed out" => host.overdue.notify_one(),
                    "stopped" => judge.stop().await.unwrap(),
                    _ => {}
                }
            };
            let job = (JudgeRole::Verifier, session);
            let run = host.resume_as(&judge, JudgeProfile::Fallback, job, "check");
            let (ended, ()) = tokio::join!(run, interrupt);
            assert_eq!(ending_of(ended), expected, "{ending} {session:?}");
            assert_eq!(host.live_processes(), 0, "{ending} {session:?}");
            if ending == "cat ../gate" {
                continue;
            }
            let runs = std::fs::read_to_string(&runs).unwrap();
            assert_eq!(runs.lines().count(), 1, "{ending} {session:?}");
            assert_eq!(runs.contains("resume s1"), session.is_some(), "{runs}");
            let prompt = std::fs::read_to_string(host.exchange.path().join("prompt")).unwrap();
            let followup = include_str!("../../src/prompts/verifier_followup.md");
            assert_eq!(prompt.contains(followup), session.is_some(), "{ending}");
        }
    }
    let judge = host.judge("/nonexistent/claude".into());
    let job = (JudgeRole::Verifier, Some("s1"));
    let missing = host.resume_as(&judge, JudgeProfile::Primary, job, "check");
    assert_eq!(ending_of(missing.await), "unavailable");
}

fn ending_of(ended: Result<JudgeOutput, JudgeError>) -> String {
    match ended {
        Ok(output) => format!("answered by {}", output.session_id.unwrap()),
        Err(JudgeError::ResumeFailed(_)) => "resume failed".into(),
        Err(JudgeError::Unavailable(_)) => "unavailable".into(),
        Err(JudgeError::InvalidAnswer(_)) => "invalid answer".into(),
        Err(JudgeError::TimedOut) => "timed out".into(),
        Err(JudgeError::Stopped) => "stopped".into(),
        Err(error @ JudgeError::StillRunning(_)) => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_fallback_runs_its_own_harness_and_command_on_the_same_checkout() {
    use JudgeProfile::{Fallback, Primary};
    let host = Host::new();
    let codex = host.exchange.path().join("codex.sh");
    let script = r#"#!/bin/sh
cat >/dev/null
echo '{"type":"thread.started","thread_id":"t"}'
printf '{"type":"item.completed","item":{"type":"agent_message","text":"{\\"draft_markdown\\":\\"%s|%s\\"}"}}\n' "$(git rev-parse HEAD)" "$HOME"
printf '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}\n'
"#;
    std::fs::write(&codex, script).unwrap();
    std::fs::set_permissions(&codex, Permissions::from_mode(0o755)).unwrap();
    let codex_answer = format!("{}|/home/foreman-judge", host.commit);
    for (harness, command, expected) in [
        (
            HarnessKind::Claude,
            fixture("claude.sh"),
            host.expected_answer(),
        ),
        (HarnessKind::Codex, codex, codex_answer),
    ] {
        let judge = host.fallback_judge(harness, command);
        let primary = host.run_as(&judge, Primary, "answer").await;
        assert!(matches!(primary, Err(JudgeError::Unavailable(_))));
        let answer = host.run_as(&judge, Fallback, "answer").await.unwrap();
        assert_eq!(answer.value["draft_markdown"], expected, "{harness:?}");
        assert_eq!(host.live_processes(), 0);
    }
    let judge = host.judge(fixture("claude.sh"));
    let missing = host.run_as(&judge, Fallback, "answer").await;
    assert!(matches!(missing, Err(JudgeError::Unavailable(_))));
}

#[test]
fn a_leftover_fallback_judge_dies_at_a_startup_and_at_an_emergency_stop() {
    for stops in [false, true] {
        let world = World::new();
        let host = Host::new();
        let earlier = host.fallback_judge(HarnessKind::Claude, fixture("claude.sh"));
        let engine =
            world.engine_with(host.fallback_judge(HarnessKind::Claude, fixture("claude.sh")));
        world.rt.block_on(async {
            let state = engine.state();
            let reserved = state.reserve_judge(1, None, (9, 9), NOW).await.unwrap();
            let Reservation::Granted(job) = reserved else {
                panic!("expected a free judge slot");
            };
            let replace_daemon = async {
                host.ready.notified().await;
                assert!(host.live_processes() > 0);
                let process = host.spawned.lock().unwrap().unwrap();
                state.judge_started(job, process).await.unwrap();
                if stops {
                    assert!(engine.emergency_stop().await.judge_killed);
                } else {
                    engine.startup().await.unwrap();
                }
                assert_eq!(host.live_processes(), 0);
                assert!(state.open_judges().await.unwrap().is_empty());
            };
            let hanging = host.run_as(&earlier, JudgeProfile::Fallback, "hang-forever");
            let (ended, ()) = tokio::join!(hanging, replace_daemon);
            assert!(ended.is_err());
        });
    }
}

/// Answers one subscription with `responses` and then closes the connection.
async fn events_after(responses: fn(&RpcRequest) -> Vec<RpcResponse>) -> Result<Events, String> {
    let world = tokio::task::spawn_blocking(World::new).await.unwrap();
    let mut config = world.config();
    config.foremand_socket = world.dir.path().join("stream.sock");
    let listener = UnixListener::bind(&config.foremand_socket).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request: RpcRequest = FrameReader::new()
            .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.params["since_seq"], 5);
        for response in responses(&request) {
            write_json_frame(&mut stream, &response, MAX_CONTROL_FRAME_BYTES)
                .await
                .unwrap();
        }
    });
    let services = Services::new(&config, json!({}));
    let events = services.wait_for_events(5, HANG_GUARD).await;
    server.await.unwrap();
    tokio::task::spawn_blocking(move || drop(world))
        .await
        .unwrap();
    events.map_err(|error| error.to_string())
}

#[tokio::test]
async fn events_end_a_wait_and_a_broken_stream_is_an_error() {
    let received = events_after(|request| {
        vec![
            RpcResponse::stream_chunk(request.id, json!({"seq": 6})),
            RpcResponse::stream_chunk(request.id, json!({"seq": 8})),
            RpcResponse::stream_done(request.id, json!({})),
        ]
    });
    assert_eq!(received.await, Ok(Events::Received { last_seq: 8 }));
    let idle = events_after(|request| vec![RpcResponse::stream_done(request.id, json!({}))]);
    assert_eq!(idle.await, Ok(Events::Idle));
    for broken in [
        (|request| vec![RpcResponse::stream_chunk(request.id, json!({"seq": 6}))])
            as fn(&RpcRequest) -> Vec<RpcResponse>,
        |request| vec![RpcResponse::stream_chunk(request.id, json!({}))],
        |request| vec![RpcResponse::ok(request.id, json!({}))],
    ] {
        assert!(events_after(broken).await.is_err());
    }
}

#[test]
fn the_control_socket_drains_and_stops_the_running_engine() {
    let world = World::new();
    let engine = Arc::new(world.started());
    let socket = world.config().control_socket();
    let server = world.rt.block_on(async { control::bind(&socket) }).unwrap();
    let (stop, shutdown) = watch::channel(false);
    world.rt.block_on(async {
        let serving = tokio::spawn(control::serve(server, Arc::clone(&engine), shutdown));
        let call = async |op| control::call(&socket, op).await.unwrap();
        for (params, issues) in [(json!(null), 0), (json!({}), 0), (json!({"issue": 42}), 1)] {
            let report = control::call_with_params(&socket, ControlOp::Inspect, params).await;
            let budgets = &report.unwrap()["budgets"];
            assert_eq!(budgets["issues"].as_array().unwrap().len(), issues);
        }
        let issue = json!({"issue": 42});
        for (op, params) in [
            (ControlOp::Inspect, json!({"issue": "bad"})),
            (ControlOp::Inspect, json!({"issue": -1})),
            (ControlOp::Inspect, json!({"unknown": 1})),
            (ControlOp::Inspect, json!("bad")),
            (ControlOp::Inspect, json!([42])),
            (ControlOp::Inspect, json!([])),
            (ControlOp::Status, issue.clone()),
            (ControlOp::Drain, issue.clone()),
            (ControlOp::Undrain, issue.clone()),
            (ControlOp::EmergencyStop, issue),
        ] {
            let refused = control::call_with_params(&socket, op, params).await;
            let Err(CoordError::Ipc(error)) = refused else {
                panic!("{op:?} accepted its parameters");
            };
            assert!(
                matches!(&*error, IpcError::Remote { code, .. } if code == ERR_INVALID_PARAMS),
                "{op:?}: {error}"
            );
        }
        assert_eq!(engine.mode(), Mode::Running);
        assert_eq!(call(ControlOp::Drain).await["draining"], true);
        assert_eq!(call(ControlOp::Undrain).await["draining"], false);
        assert_eq!(call(ControlOp::EmergencyStop).await["stopped_at"], NOW);
        let health: Value = call(ControlOp::Status).await;
        assert_eq!(health["emergency_stopped"], true);
        assert!(control::call(&socket, ControlOp::Undrain).await.is_err());
        stop.send_replace(true);
        serving.await.unwrap().unwrap();
        let error = control::call(&socket, ControlOp::Status).await.unwrap_err();
        assert!(control::is_offline(&error));
    });
}

#[test]
fn the_documented_configuration_is_valid_and_unknown_keys_are_not() {
    let docs = include_str!("../../../../docs/unattended.md");
    let block = |language: &str| {
        let (_, rest) = docs.split_once(&format!("```{language}\n")).unwrap();
        rest.split_once("```").unwrap().0
    };
    let config: CoordinatorConfig = serde_yaml_ng::from_str(block("yaml")).unwrap();
    config.validate().unwrap();
    GoalPolicy::from_json(block("json").as_bytes()).unwrap();
    let unknown = format!("{}auto_merge: true\n", block("yaml"));
    assert!(serde_yaml_ng::from_str::<CoordinatorConfig>(&unknown).is_err());
    let zero = block("yaml").replace("max_review_rounds: 8", "max_review_rounds: 0");
    let config: CoordinatorConfig = serde_yaml_ng::from_str(&zero).unwrap();
    assert!(config.validate().is_err());
}

#[test]
fn a_command_prints_only_its_result_to_stdout() {
    let world = World::new();
    let config = world.dir.path().join("coordinatord.yml");
    let mut value = world.config_value();
    value["judge"]["user"] = json!("foreman-no-such-judge");
    std::fs::write(&config, value.to_string()).unwrap();
    std::fs::set_permissions(&config, Permissions::from_mode(0o600)).unwrap();
    let command = |name: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_foreman-coordinatord"));
        command
            .arg("--config")
            .arg(&config)
            .arg(name)
            .env("RUST_LOG", "info")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    let engine = Arc::new(world.started());
    let socket = world.config().control_socket();
    let server = world.rt.block_on(async { control::bind(&socket) }).unwrap();
    let (stop, shutdown) = watch::channel(false);
    let serving = control::serve(server, Arc::clone(&engine), shutdown);
    let serving = world.rt.spawn(serving);
    for issue in [None, Some("42")] {
        let mut inspect = command("inspect");
        inspect.args(issue.iter().flat_map(|issue| ["--issue", issue]));
        let output = inspect.output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["mode"], "running");
        let issues = report["budgets"]["issues"].as_array().unwrap();
        assert_eq!(issues.len(), usize::from(issue.is_some()));
    }
    stop.send_replace(true);
    world.rt.block_on(serving).unwrap().unwrap();
    world.rt.block_on(engine.state().shutdown()).unwrap();
    drop(engine);
    for name in ["status", "inspect"] {
        let offline = command(name).output().unwrap();
        assert_eq!(offline.status.code(), Some(2), "{name}");
        assert!(offline.stdout.is_empty() && !offline.stderr.is_empty());
    }

    let mut judge = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let process = ProcessIdentity {
        pid: judge.id(),
        pgid: judge.id(),
        start_time_ns: process_start_time_ns(judge.id()).unwrap(),
    };
    let engine = world.engine();
    world.rt.block_on(async {
        let state = engine.state();
        let job = state.reserve_judge(1, None, (9, 9), NOW).await.unwrap();
        let Reservation::Granted(job) = job else {
            panic!("expected a free judge slot");
        };
        state.judge_started(job, process).await.unwrap();
        state.shutdown().await.unwrap();
    });
    drop(engine);

    let mut stop = command("emergency-stop").spawn().unwrap();
    let mut log = BufReader::new(stop.stderr.take().unwrap()).lines();
    let first_line = log.next();
    judge.kill().unwrap();
    judge.wait().unwrap();
    log.for_each(drop);
    let output = stop.wait_with_output().unwrap();
    assert!(first_line.is_some_and(|line| !line.unwrap().is_empty()));
    assert_eq!(output.status.code(), Some(1), "there is no Telegram token");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["judge_killed"], true);
}
