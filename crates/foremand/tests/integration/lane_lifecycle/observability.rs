use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use foreman_contract::schema::validate_command_result;
use foreman_protocol::observability::{
    CaptureStatus, ERR_PAGE_TOO_SMALL, GenerationExitCode, GenerationOutcome, GenerationRole,
    GenerationRoute, GenerationSummary, LANE_LOG_DIR, LaneDetailResult, ListGenerationsResult,
    MIN_OBSERVABILITY_RESPONSE_BYTES, ParkDisposition, StartFailureStage, StreamMetrics,
};
use foreman_protocol::{
    CapabilitySecret, ERR_INTERNAL, HarnessKind, LaneAccount, LaneExitOutcome, LaneState,
    MAX_CONTROL_FRAME_BYTES,
};
use foreman_runtime::{
    BoxFuture, LaneRuntime, PortAllocator, ProcessIdentity, RuntimeError, SessionRole,
    SignalAuthority, SpawnSpec, SpawnedLane, StopAction,
};
use foreman_store::Store;
use foreman_test_support::{FifoRendezvous, rpc_call as rpc, rpc_ok};
use foremand::lifecycle::{LaneLogDir, LaneLogFile, LaneLogFiles, StoredLaneLog};
use foremand::{DaemonConfig, ERR_INVALID_PARAMS, ForemandDaemon, WorkspaceProvisioningMode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    CFG_YAML, GatedPosixRuntime, LaneCredentials, RecordingBroker, RecordingTransport, T0, builder,
    departing, get_lane, jstr, juuid, launch_one, park_ok, put_issue, ready_issue, register_repo,
    stop_kill, test_cfg, tracked, wait_until, write_roles_file,
};

const DAY_SECS: i64 = 86_400;

async fn detail(sock: &Path, id: &str) -> LaneDetailResult {
    let detail = rpc_ok(sock, "observability.lane_detail", json!({"attempt_id": id})).await;
    serde_json::from_value(detail).unwrap()
}

/// Waits until the newest generation has ended and its log is closed.
async fn settled(sock: &Path, id: &str) -> Vec<GenerationSummary> {
    wait_until(
        || async {
            let newest = detail(sock, id).await.generations.into_iter().next();
            newest.is_some_and(|row| {
                row.exit_code.is_some() && row.capture_status != CaptureStatus::Active
            })
        },
        "generation settled",
    )
    .await;
    detail(sock, id).await.generations
}

async fn launch_script(sock: &Path, issue: u64, script: &str) -> String {
    let request = json!({
        "repo": "acme/app", "issues": [issue], "command": "/bin/sh", "args": ["-c", script],
    });
    jstr(
        &rpc_ok(sock, "launch", request).await["launched"][0],
        "attempt_id",
    )
}

async fn resume_script(sock: &Path, id: &str, script: &str) {
    let request = json!({
        "attempt_id": id, "reason": "manual", "command": "/bin/sh", "args": ["-c", script],
    });
    rpc_ok(sock, "resume", request).await;
}

/// Runs `script` as every native harness.
fn harness_cfg(tmp: &TempDir, script: &str) -> DaemonConfig {
    use std::os::unix::fs::PermissionsExt;

    let path = tmp.path().join("fake-harness");
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = logged_cfg(tmp.path());
    cfg.default_lane_program = None;
    for harness in [HarnessKind::Claude, HarnessKind::Codex, HarnessKind::Agy] {
        cfg.harness_commands.insert(harness, path.clone());
    }
    cfg
}

async fn launch_or_resume(sock: &Path, attempt: Option<String>) -> String {
    let Some(id) = attempt else {
        return jstr(&launch_one(sock, 1).await, "attempt_id");
    };
    let resume = json!({"attempt_id": id, "reason": "manual"});
    rpc_ok(sock, "resume", resume).await;
    id
}

fn log_records(root: &Path, id: &str) -> Vec<Value> {
    let path = root.join(LANE_LOG_DIR).join(format!("{id}.jsonl"));
    let text = fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Gives logs all the time they need, so that a busy host cannot cut them short.
fn logged_cfg(root: &Path) -> DaemonConfig {
    let mut cfg = test_cfg(root, WorkspaceProvisioningMode::EmptyDirForTests);
    cfg.lane_log_drain = Duration::from_secs(30);
    cfg
}

async fn ready_env(
    tmp: &TempDir,
    port: u16,
) -> (ForemandDaemon, Arc<RecordingBroker>, Arc<GatedPosixRuntime>) {
    ready_env_with(logged_cfg(tmp.path()), tmp, port).await
}

async fn ready_env_with(
    cfg: DaemonConfig,
    tmp: &TempDir,
    port: u16,
) -> (ForemandDaemon, Arc<RecordingBroker>, Arc<GatedPosixRuntime>) {
    let broker = RecordingBroker::new();
    let rt = GatedPosixRuntime::new(port, 8, None);
    let h = builder(tmp.path(), cfg, broker.clone(), rt.clone(), T0)
        .start()
        .await
        .unwrap();
    let sha = "a".repeat(40);
    register_repo(h.socket_path(), None, &sha, CFG_YAML).await;
    for issue in 1..=2 {
        put_issue(&h, ready_issue(issue, &sha, &[&format!("src/{issue}.rs")])).await;
    }
    (h, broker, rt)
}

#[tokio::test]
async fn each_generation_is_logged_scrubbed_and_settled_with_its_own_facts() {
    let tmp = TempDir::new().unwrap();
    let (h, _, rt) = ready_env(&tmp, 63_100).await;
    let sock = h.socket_path();
    let id = launch_script(sock, 1, "echo cap=$FOREMAN_LANE_CAP; echo oops >&2").await;
    let first = &settled(sock, &id).await[0];
    assert_eq!(
        (first.generation, first.exit_code, first.outcome),
        (
            1,
            Some(GenerationExitCode::Zero),
            Some(GenerationOutcome::Failed)
        )
    );
    assert_eq!(first.capture_status, CaptureStatus::Complete);
    assert_eq!((first.role, first.harness), (None, None));
    assert_eq!(first.route, GenerationRoute::Primary);
    assert_eq!(first.started_at_ms, T0 * 1000);
    assert_eq!(first.ended_at_ms, Some(T0 * 1000));
    assert!(first.duration_ms.is_some() && first.spawn_ms.is_some());
    assert!(first.provision_ms.is_some());
    assert_eq!((first.rounds_reported, first.followups_count), (None, None));
    let file = format!("{id}.jsonl");
    assert_eq!(first.log_file.as_deref(), Some(file.as_str()));

    let path = tmp.path().join(LANE_LOG_DIR).join(&file);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
    let texts: HashSet<_> = log_records(tmp.path(), &id)
        .into_iter()
        .filter_map(|record| Some(record.get("text")?.as_str()?.to_owned()))
        .collect();
    assert_eq!(texts, ["cap=[REDACTED]", "oops"].map(String::from).into());

    rt.fail_after_spawn.store(true, Ordering::SeqCst);
    let resume = json!({"attempt_id": id, "reason": "manual"});
    assert!(rpc(sock, "resume", resume).await.error().is_some());
    rt.fail_after_spawn.store(false, Ordering::SeqCst);
    let failed = detail(sock, &id).await;
    assert_eq!(
        failed.lane.last_start_failure_stage,
        Some(StartFailureStage::Activation)
    );
    assert_eq!(failed.generations.len(), 1);

    resume_script(sock, &id, "echo again; exit 3").await;
    let rows = settled(sock, &id).await;
    let codes: Vec<_> = rows
        .iter()
        .map(|row| (row.generation, row.exit_code))
        .collect();
    assert_eq!(
        codes,
        [
            (2, Some(GenerationExitCode::Nonzero)),
            (1, Some(GenerationExitCode::Zero))
        ]
    );
    assert_eq!(detail(sock, &id).await.lane.last_start_failure_stage, None);
    let ends: Vec<_> = log_records(tmp.path(), &id)
        .into_iter()
        .filter(|record| record["event"] == "generation_end")
        .map(|record| record["gen"].as_u64().unwrap())
        .collect();
    assert_eq!(ends, [1, 2]);
    h.shutdown().await.unwrap();
}

/// Checks a hand-back with a report, and a routed lane that failed over to another harness.
pub(super) async fn assert_native_generations(sock: &Path, reported: &str, routed: &str) {
    let row = settled(sock, reported).await.pop().unwrap();
    assert_eq!(row.outcome, Some(GenerationOutcome::HandBack));
    assert_eq!(
        (row.rounds_reported, row.followups_count),
        (Some(2), Some(1))
    );
    let executed: Vec<_> = settled(sock, routed)
        .await
        .into_iter()
        .map(|row| {
            let model = row.model.unwrap();
            (row.harness.unwrap(), model, row.role, row.account)
        })
        .collect();
    let role = Some(GenerationRole::Implementer);
    let expected = [
        (HarnessKind::Codex, "qwen/qwen3-coder"),
        (HarnessKind::Claude, "deepseek/deepseek-v4.1"),
    ]
    .map(|(harness, model)| (harness, model.to_owned(), role, LaneAccount::Routed));
    assert_eq!(executed, expected);
    let rows = settled(sock, routed).await;
    assert_eq!(rows[0].route, GenerationRoute::Fallback);
    let windows = [&rows[0], &rows[1]].map(|row| row.metrics.context_window_tokens);
    assert_eq!(windows, [None, Some(128_000)]);
    assert_eq!(rows[1].auto_compact_tokens, None);
}

#[tokio::test]
async fn usage_after_the_thread_id_is_settled_for_ended_and_stopped_lanes() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let script = tmp.path().join("fake-claude");
    let body = r#"#!/bin/sh
init() { echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"$1\"}"; }
usage='"usage":{"input_tokens":5,"cache_creation_input_tokens":7,"cache_read_input_tokens":11,"output_tokens":13}'
call="{\"type\":\"assistant\",\"message\":{\"id\":\"m1\",$usage}}"
case "$*" in
  *"--resume s-1"*) printf '%s\n%s\n' "$(init s-2)" "$call"; exec sleep 600 ;;
esac
init s-1
echo "$call"
echo "{\"type\":\"result\",\"session_id\":\"s-1\",$usage,\"modelUsage\":{\"m\":{\"contextWindow\":200000}}}"
"#;
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = logged_cfg(tmp.path());
    cfg.default_lane_program = None;
    for &harness in HarnessKind::ALL {
        cfg.harness_commands.insert(harness, script.clone());
    }
    let rt = GatedPosixRuntime::new(64_100, 4, None);
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    let sha = "a".repeat(40);
    let config = format!("{CFG_YAML}design:\n  skill: pair:design\n");
    register_repo(sock, None, &sha, &config).await;
    let mut design = ready_issue(3, &sha, &["docs/design.md"]);
    design.body = design
        .body
        .replace("```yaml\n", "```yaml\ndesign: {for: 2}\n");
    put_issue(&h, design).await;
    let id = jstr(&launch_one(sock, 3).await, "attempt_id");
    let ended = StreamMetrics {
        peak_input_tokens: Some(23),
        context_window_tokens: Some(200_000),
        compaction_count: Some(0),
        uncached_input_tokens: Some(5),
        cached_input_tokens: Some(11),
        cache_creation_input_tokens: Some(7),
        output_tokens: Some(13),
    };
    assert_eq!(settled(sock, &id).await[0].metrics, ended);

    let resume = json!({"attempt_id": id, "reason": "manual"});
    rpc_ok(sock, "resume", resume).await;
    let store = &h.core().store;
    wait_until(
        || async {
            let lane = store.get_lane(&id).await.unwrap().unwrap();
            lane.thread_id.as_deref() == Some("s-2")
        },
        "second thread ID stored",
    )
    .await;
    rpc_ok(sock, "stop", json!({"attempt_id": id, "action": "kill"})).await;
    let rows = settled(sock, &id).await;
    let stopped = StreamMetrics {
        context_window_tokens: None,
        output_tokens: None,
        ..ended
    };
    assert_eq!([rows[0].metrics, rows[1].metrics], [stopped, ended]);
    h.shutdown().await.unwrap();
}

struct Feed(FifoRendezvous);

impl Feed {
    fn open(path: PathBuf) -> Self {
        Self(FifoRendezvous::open(path).unwrap())
    }

    fn print(&self, line: impl std::fmt::Display) {
        use std::io::Write;

        let mut fifo = fs::OpenOptions::new()
            .write(true)
            .open(self.0.path())
            .unwrap();
        fifo.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn env(&self) -> Value {
        json!({"LANE_FEED": self.0.path()})
    }
}

async fn fed_env(
    tmp: &TempDir,
    port: u16,
) -> (
    DaemonConfig,
    ForemandDaemon,
    Arc<GatedPosixRuntime>,
    Arc<RecordingBroker>,
) {
    use std::os::unix::fs::PermissionsExt;

    let script = tmp.path().join("fake-harness");
    fs::write(&script, "#!/bin/sh\nexec cat \"$LANE_FEED\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = logged_cfg(tmp.path());
    cfg.lane_socket_path = Some(tmp.path().join("run/foremand-lane.sock"));
    cfg.webhook.secret = Some(super::PR_BINDING_WEBHOOK_SECRET.into());
    cfg.default_lane_program = None;
    cfg.default_lane_args.clear();
    for &harness in HarnessKind::ALL {
        cfg.harness_commands.insert(harness, script.clone());
    }
    write_roles_file(
        &cfg.roles_file_path,
        json!({"implementer": {
            "agy": {"model": "gemini-4-neon", "effort": "high"},
            "claude": {"model": "sonnet", "effort": "high"},
            "codex": {"model": "gpt-6.2-sol", "effort": "high"},
            "zen": {
                "provider": "openrouter", "model": "deepseek/deepseek-v4.1",
                "context_window_tokens": 1_000_000, "auto_compact_window_tokens": 800_000,
                "max_output_tokens": 64_000,
            },
        }}),
    );
    let rt = GatedPosixRuntime::new(port, 8, None);
    let broker = RecordingBroker::signed(CapabilitySecret::new([42; 32]));
    let h = builder(tmp.path(), cfg.clone(), broker.clone(), rt.clone(), T0)
        .with_workspace_access(LaneCredentials::new(
            tmp.path(),
            Some(r#"{"CLAUDE_CODE_OAUTH_TOKEN":"lane-token"}"#),
            Some(r#"{"OPENROUTER_API_KEY":"route-key"}"#),
        ))
        .start()
        .await
        .unwrap();
    let sha = "a".repeat(40);
    let config = format!(
        "{CFG_YAML}implementer:\n  fallbacks:\n    - name: deepseek\n      provider: openrouter\n      harness: claude\n      model: deepseek/deepseek-v4.1\n      effort: high\n      context_window_tokens: 128000\n"
    );
    register_repo(h.socket_path(), None, &sha, &config).await;
    for issue in 1..=4 {
        put_issue(&h, ready_issue(issue, &sha, &[&format!("src/{issue}.rs")])).await;
    }
    (cfg, h, rt, broker)
}

async fn launch_fed(sock: &Path, issue: u64, route: &str, feed: &Feed) -> String {
    let request = json!({
        "repo": "acme/app", "issues": [issue], "route": route, "env": feed.env(),
    });
    let launched = rpc_ok(sock, "launch", request).await;
    jstr(&launched["launched"][0], "attempt_id")
}

async fn founder_occupancy(sock: &Path, id: &str) -> Value {
    let status = rpc_ok(sock, "status", json!({"repo": "acme/app"})).await;
    validate_command_result("v2-status", &status).unwrap();
    let lanes = status["lanes"].as_array().unwrap();
    let lane = lanes.iter().find(|lane| lane["attempt_id"] == id).unwrap();
    assert!(lane["live_occupancy"].is_object() || lane.get("live_occupancy").is_none());
    without_elapsed(lane["live_occupancy"].clone())
}

/// Checks that a known occupancy has an elapsed time, and drops it.
fn without_elapsed(mut occupancy: Value) -> Value {
    if let Some(fields) = occupancy.as_object_mut() {
        assert!(fields.remove("elapsed_secs").unwrap().is_u64());
    }
    occupancy
}

fn seen(reporting: &str, turns: u64, mut occupancy: Value) -> Value {
    occupancy["usage_reporting"] = json!(reporting);
    occupancy["assistant_turns"] = json!(turns);
    occupancy["tool_calls"] = json!(0);
    occupancy
}

async fn await_occupancy(sock: &Path, id: &str, expected: &Value) {
    wait_until(
        || async { founder_occupancy(sock, id).await == *expected },
        &format!("live occupancy {expected}"),
    )
    .await;
}

/// Waits for the occupancy without what it says about activity.
async fn await_tokens(sock: &Path, id: &str, expected: &Value) {
    let tokens = async || {
        let mut tokens = founder_occupancy(sock, id).await;
        for field in ["usage_reporting", "assistant_turns", "tool_calls"] {
            tokens.as_object_mut()?.remove(field);
        }
        Some(tokens).filter(|tokens| *tokens != json!({}))
    };
    let known = async || tokens().await.unwrap_or_default() == *expected;
    wait_until(known, &format!("live occupancy {expected}")).await;
}

fn claude_call(id: &str, input: u64) -> Value {
    json!({"type": "assistant", "message": {"id": id, "usage": {"input_tokens": input}}})
}

fn claude_result(window: u64) -> Value {
    json!({
        "type": "result", "usage": {"input_tokens": 9, "output_tokens": 1},
        "modelUsage": {"m": {"contextWindow": window}},
    })
}

#[tokio::test]
async fn live_occupancy_follows_what_each_harness_reports_until_output_is_lost() {
    let init = json!({"type": "system", "subtype": "init", "session_id": "s-1"});
    let compacted = json!({"type": "system", "subtype": "compact_boundary"});
    let codex_turn = json!({
        "type": "turn.completed", "usage": {"input_tokens": 900_000, "output_tokens": 1},
    });
    let agy_step = |input: u64| {
        json!({"event": "step_update", "step_update": {
            "step_type": "agent_response",
            "usage": {"input_tokens": input, "output_tokens": 1, "cache_read_tokens": 20},
        }})
    };
    let cases = [
        (
            "claude",
            Value::Null,
            vec![
                (vec![init.clone()], json!({"compaction_count": 0})),
                (
                    vec![claude_call("m1", 50_000)],
                    json!({"peak_input_tokens": 50_000, "compaction_count": 0}),
                ),
                (
                    vec![compacted, claude_call("m2", 10)],
                    json!({"peak_input_tokens": 50_000, "compaction_count": 1}),
                ),
                (
                    vec![claude_result(200_000)],
                    json!({
                        "peak_input_tokens": 50_000, "context_window": 200_000,
                        "compaction_count": 1, "peak_utilization_pct": 25,
                    }),
                ),
            ],
            json!({"context_window": 200_000}),
        ),
        (
            "codex",
            Value::Null,
            vec![
                (
                    vec![json!({"type": "context_compacted"})],
                    json!({"compaction_count": 1}),
                ),
                (
                    vec![codex_turn, json!({"type": "context_compacted"})],
                    json!({"compaction_count": 2}),
                ),
            ],
            Value::Null,
        ),
        (
            "agy",
            Value::Null,
            vec![
                (vec![agy_step(80)], json!({"peak_input_tokens": 100})),
                (
                    vec![agy_step(5), agy_step(180)],
                    json!({"peak_input_tokens": 200}),
                ),
            ],
            Value::Null,
        ),
        (
            "deepseek",
            json!({"context_window": 128_000}),
            vec![(
                vec![init, claude_call("m1", 64_000), claude_result(1_000_000)],
                json!({
                    "peak_input_tokens": 64_000, "context_window": 128_000,
                    "compaction_count": 0, "peak_utilization_pct": 50,
                }),
            )],
            json!({"context_window": 128_000}),
        ),
    ];
    let tmp = TempDir::new().unwrap();
    let (_, h, _, _) = fed_env(&tmp, 64_300).await;
    let sock = h.socket_path();
    for (issue, (route, at_launch, steps, after_loss)) in (1..).zip(cases) {
        let feed = Feed::open(tmp.path().join(format!("{route}.fifo")));
        let id = launch_fed(sock, issue, route, &feed).await;
        assert_eq!(founder_occupancy(sock, &id).await, at_launch, "{route}");
        for (lines, expected) in steps {
            for line in lines {
                feed.print(line);
            }
            await_tokens(sock, &id, &expected).await;
        }
        let bootstrap = rpc_ok(sock, "bootstrap", json!({"repo": "acme/app"})).await;
        validate_command_result("bootstrap", &bootstrap).unwrap();
        let mut lanes = bootstrap["lanes"].as_array().unwrap().iter();
        assert!(lanes.any(|lane| lane["attempt_id"] == id && lane.get("live_occupancy").is_none()));
        feed.print("{malformed");
        await_tokens(sock, &id, &after_loss).await;
        stop_kill(sock, &id).await;
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn occupancy_covers_only_the_live_generation_of_the_callers_own_attempt() {
    let tmp = TempDir::new().unwrap();
    let (cfg, h, rt, broker) = fed_env(&tmp, 64_400).await;
    let sock = h.socket_path();
    let token = |spec: usize| {
        let specs = rt.captured_specs.lock().unwrap();
        specs[spec].capability_token.clone().unwrap()
    };
    let lane_status = async |h: &ForemandDaemon, token: &str| {
        let params = json!({"capability": token});
        let mut status = rpc_ok(h.lane_socket_path().unwrap(), "status", params).await;
        if let Some(occupancy) = status.get_mut("occupancy") {
            *occupancy = without_elapsed(occupancy.take());
        }
        status
    };
    let feeds = ["one", "two", "resumed"].map(|name| Feed::open(tmp.path().join(name)));
    let first = launch_fed(sock, 1, "claude", &feeds[0]).await;
    let second = launch_fed(sock, 2, "claude", &feeds[1]).await;
    assert!(lane_status(&h, &token(0)).await.get("occupancy").is_none());
    for (spec, id, input) in [(0, &first, 100), (1, &second, 200)] {
        feeds[spec].print(claude_call("m1", input));
        let own = seen("reported", 1, json!({"peak_input_tokens": input}));
        await_occupancy(sock, id, &own).await;
        assert_eq!(lane_status(&h, &token(spec)).await["occupancy"], own);
    }
    let own = seen("reported", 1, json!({"peak_input_tokens": 100}));
    assert_eq!(lane_status(&h, &token(0)).await["occupancy"], own);
    let foreign = json!({"capability": token(0), "attempt_id": second});
    let refused = rpc(h.lane_socket_path().unwrap(), "status", foreign).await;
    assert_eq!(refused.error().unwrap().code, ERR_INVALID_PARAMS);

    let parked = juuid(&json!(get_lane(&h, &first).await), "capability_id");
    park_ok(sock, &first, 52).await;
    assert_eq!(departing(&h, &first).await, 1);
    assert_eq!(founder_occupancy(sock, &first).await, Value::Null);
    let resume = json!({"attempt_id": first, "reason": "manual", "env": feeds[2].env()});
    rpc_ok(sock, "resume", resume).await;
    assert_eq!(departing(&h, &first).await, 1);
    assert_eq!(founder_occupancy(sock, &first).await, Value::Null);
    feeds[0].print(claude_call("m2", 900));
    feeds[2].print(claude_call("m1", 30));
    let live = seen("reported", 1, json!({"peak_input_tokens": 30}));
    await_occupancy(sock, &first, &live).await;
    assert_eq!(lane_status(&h, &token(2)).await["occupancy"], live);
    let lifecycle = h.try_lifecycle().unwrap();
    let ended = Uuid::parse_str(&first).unwrap();
    let resumed = juuid(&json!(get_lane(&h, &first).await), "capability_id");
    assert!(lifecycle.live_occupancy(ended, resumed).await.is_some());
    assert_eq!(lifecycle.live_occupancy(ended, parked).await, None);

    stop_kill(sock, &first).await;
    assert_eq!(lifecycle.live_occupancy(ended, resumed).await, None);
    let remaining: Vec<_> = lifecycle.live_occupancies().await.into_keys().collect();
    assert_eq!(remaining, [second.as_str()]);
    h.shutdown().await.unwrap();

    let h = builder(tmp.path(), cfg, broker, rt.clone(), T0 + 1)
        .start()
        .await
        .unwrap();
    let reattached = tracked(&h).await;
    assert!(reattached.contains(&second), "{reattached:?}");
    assert_eq!(
        founder_occupancy(h.socket_path(), &second).await,
        Value::Null
    );
    assert!(lane_status(&h, &token(1)).await.get("occupancy").is_none());
    stop_kill(h.socket_path(), &second).await;
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_configured_route_window_reaches_the_launch_the_record_and_live_status() {
    let tmp = TempDir::new().unwrap();
    let (_, h, rt, _) = fed_env(&tmp, 64_500).await;
    let sock = h.socket_path();
    let feed = Feed::open(tmp.path().join("zen.fifo"));
    let id = launch_fed(sock, 1, "zen", &feed).await;
    let env = rt.captured_specs.lock().unwrap()[0].env_allowlist.clone();
    let limits = [
        "MAX_CONTEXT_TOKENS",
        "AUTO_COMPACT_WINDOW",
        "MAX_OUTPUT_TOKENS",
    ];
    let limits = limits.map(|name| env[&format!("CLAUDE_CODE_{name}")].as_str());
    assert_eq!(limits, ["1000000", "800000", "64000"]);
    let row = detail(sock, &id).await.generations.remove(0);
    assert_eq!(row.metrics.context_window_tokens, Some(1_000_000));
    assert_eq!(row.auto_compact_tokens, Some(800_000));
    let window = json!({"context_window": 1_000_000});
    assert_eq!(founder_occupancy(sock, &id).await, window);
    feed.print(claude_call("m1", 0));
    let zero = seen("zero_from_provider", 1, window.clone());
    await_occupancy(sock, &id, &zero).await;
    feed.print(claude_result(0));
    await_occupancy(sock, &id, &seen("reported", 1, window)).await;
    stop_kill(sock, &id).await;
    h.shutdown().await.unwrap();
}

/// Records the fields of each event that lane telemetry logs on this thread.
#[derive(Clone, Default)]
struct TelemetryLog(Arc<Mutex<Vec<LogFields>>>);

#[derive(Default)]
struct LogFields(std::collections::HashMap<&'static str, String>);

impl TelemetryLog {
    /// The space-separated fields of each event that has them all.
    fn fields(&self, names: &str) -> Vec<String> {
        let row = |event: &LogFields| {
            let values = names.split(' ').map(|name| event.0.get(name).cloned());
            Some(values.collect::<Option<Vec<_>>>()?.join(" "))
        };
        self.0.lock().unwrap().iter().filter_map(row).collect()
    }
}

impl tracing::field::Visit for LogFields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

impl tracing::Subscriber for TelemetryLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "foremand::lifecycle::telemetry"
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = LogFields::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn context_rot_warns_once_and_exits_log_result_loss_and_park_apart() {
    let log = TelemetryLog::default();
    let _second_dispatcher = tracing::Dispatch::new(log.clone());
    let _scope = tracing::subscriber::set_default(log.clone());
    let tmp = TempDir::new().unwrap();
    let (_, h, _, _) = fed_env(&tmp, 64_600).await;
    let sock = h.socket_path();
    let warned = || log.fields("review_fix_cycles assistant_turns");
    let at = |turns| seen("reported", turns, json!({"peak_input_tokens": 5}));
    let mut exits = Vec::new();
    for (issue, turns, ending) in [(1, 61, "clean"), (2, 1, "lost"), (3, 1, "parked")] {
        let (lost, parked) = (ending == "lost", ending == "parked");
        let feed = Feed::open(tmp.path().join(format!("{issue}.fifo")));
        let id = launch_fed(sock, issue, "claude", &feed).await;
        for turn in 1..=turns {
            feed.print(claude_call(&format!("m{turn}"), 5));
        }
        await_occupancy(sock, &id, &at(turns)).await;
        if lost {
            feed.print("{malformed");
            await_occupancy(sock, &id, &seen("lost", turns, json!({}))).await;
        } else {
            assert_eq!(warned().len(), exits.len().min(1), "{turns}");
            feed.print(claude_result(200));
            feed.print(claude_result(200));
            let ended = || async { founder_occupancy(sock, &id).await["context_window"] == 200 };
            wait_until(ended, "result scanned").await;
            wait_until(|| async { warned().len() == 1 }, "turns warned").await;
        }
        assert_eq!(get_lane(&h, &id).await.state, LaneState::Running);
        if parked {
            park_ok(sock, &id, 53).await;
        }
        stop_kill(sock, &id).await;
        exits.push(format!("{} {lost} {parked} {id:?}", !lost));
    }
    let names = "result_observed scanner_lost committed_park attempt_id";
    assert_eq!(log.fields(names), exits);
    assert_eq!(warned(), ["0 61"]);

    let feed = Feed::open(tmp.path().join("reviewed.fifo"));
    let id = launch_fed(sock, 4, "claude", &feed).await;
    feed.print(claude_call("m1", 5));
    await_occupancy(sock, &id, &at(1)).await;
    let (sha, clean) = ("b".repeat(40), super::MergeableLocal::Clean);
    for (number, issue) in [(54, 4), (55, 9)] {
        let pull = super::make_pull(number, "open", &sha, vec![issue], clean);
        super::put_pull(&h, pull).await;
    }
    let secret = Some(super::PR_BINDING_WEBHOOK_SECRET);
    let webhook = super::WhClient::new(h.webhook_addr().unwrap(), secret);
    for (review, pr, warnings) in [(1, 55, 1), (2, 55, 1), (3, 54, 1), (4, 54, 2), (5, 54, 2)] {
        let body = json!({
            "action": "submitted", "repository": {"full_name": "acme/app"},
            "pull_request": {"number": pr},
            "review": {"id": review, "state": "changes_requested", "user": {"login": "alice"}},
        });
        let delivery = format!("review-{review}");
        webhook.ok("pull_request_review", &delivery, body).await;
        wait_until(|| async { warned().len() == warnings }, &delivery).await;
    }
    assert_eq!(get_lane(&h, &id).await.state, LaneState::Running);
    stop_kill(sock, &id).await;
    assert_eq!(warned()[1..], ["2 1"]);
    h.shutdown().await.unwrap();
}

/// Keeps the output tail of the last spawned lane.
struct TailRuntime {
    inner: Arc<GatedPosixRuntime>,
    tail: Mutex<Option<foreman_runtime::OutputTailBuffer>>,
}

impl LaneRuntime for TailRuntime {
    fn spawn(&self, spec: SpawnSpec) -> BoxFuture<'_, Result<SpawnedLane, RuntimeError>> {
        Box::pin(async move {
            let spawned = self.inner.spawn(spec).await?;
            *self.tail.lock().unwrap() = Some(spawned.output_tail.clone());
            Ok(spawned)
        })
    }

    fn stop(
        &self,
        id: ProcessIdentity,
        action: StopAction,
    ) -> BoxFuture<'_, Result<LaneExitOutcome, RuntimeError>> {
        self.inner.stop(id, action)
    }

    fn watch_existing(
        &self,
        id: ProcessIdentity,
    ) -> BoxFuture<'_, Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError>> {
        self.inner.watch_existing(id)
    }

    fn register_signal_authority(
        &self,
        id: ProcessIdentity,
        authority: SignalAuthority,
    ) -> Result<(), RuntimeError> {
        self.inner.register_signal_authority(id, authority)
    }

    fn port_allocator(&self) -> &PortAllocator {
        self.inner.port_allocator()
    }
}

#[tokio::test]
async fn a_burst_that_overflows_the_pipe_leaves_only_covered_metrics() {
    use std::os::unix::fs::PermissionsExt;

    let usage = json!({
        "input_tokens": 5, "cache_creation_input_tokens": 7, "cache_read_input_tokens": 11,
        "output_tokens": 13,
    });
    let init = json!({"type": "system", "subtype": "init", "session_id": "s-1"});
    let call = json!({"type": "assistant", "message": {"id": "m1", "usage": usage}});
    let result = json!({
        "type": "result", "session_id": "s-1", "usage": usage,
        "modelUsage": {"m": {"contextWindow": 200_000}},
    });
    let agy_init = json!({"event": "init", "conversation_id": "s-1"});
    let agy_result = json!({"event": "result", "result": {"conversation_id": "s-1", "usage": {
        "input_tokens": 5, "output_tokens": 13, "cache_read_tokens": 11,
    }}});
    let filler = format!(r#"{{"type":"user","text":"{}"}}"#, "x".repeat(1000));
    let flood = format!("{filler}\n").repeat(4000);
    let window = StreamMetrics {
        context_window_tokens: Some(200_000),
        ..StreamMetrics::default()
    };
    let billed = StreamMetrics {
        uncached_input_tokens: Some(5),
        cached_input_tokens: Some(11),
        output_tokens: Some(13),
        ..StreamMetrics::default()
    };
    for (name, route, model, burst, rest, expected) in [
        (
            "dropped at the end",
            "claude",
            "sonnet",
            format!("{init}\n{call}\n{result}\n{flood}"),
            String::new(),
            window,
        ),
        (
            "dropped before a session total",
            "agy",
            "gemini-4-neon",
            format!("{agy_init}\n{flood}"),
            format!("{filler}\n{agy_result}\n"),
            billed,
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let path = |name: &str| tmp.path().join(name);
        let mut start = FifoRendezvous::open(path("start.fifo")).unwrap();
        let mut end = FifoRendezvous::open(path("end.fifo")).unwrap();
        fs::write(path("burst"), &burst).unwrap();
        fs::write(path("rest"), &rest).unwrap();
        let script = path("fake-harness");
        let dir = tmp.path().display();
        let wait = if rest.is_empty() {
            String::new()
        } else {
            format!("read _ < '{dir}/end.fifo'\n")
        };
        fs::write(
            &script,
            format!("#!/bin/sh\nread _ < '{dir}/start.fifo'\ncat '{dir}/burst'\n{wait}cat '{dir}/rest'\n"),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = logged_cfg(tmp.path());
        cfg.default_lane_program = None;
        for &harness in HarnessKind::ALL {
            cfg.harness_commands.insert(harness, script.clone());
        }
        write_roles_file(
            &cfg.roles_file_path,
            json!({"implementer": {"model": model, "effort": "high"}}),
        );
        let gated = GatedPosixRuntime::new(64_200, 4, None);
        let rt = Arc::new(TailRuntime {
            inner: Arc::clone(&gated),
            tail: Mutex::default(),
        });
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), gated, T0)
            .with_runtime(rt.clone())
            .start()
            .await
            .unwrap();
        let sock = h.socket_path();
        let sha = "a".repeat(40);
        register_repo(sock, None, &sha, CFG_YAML).await;
        put_issue(&h, ready_issue(1, &sha, &["src/a.rs"])).await;
        let request = json!({"repo": "acme/app", "issues": [1], "route": route});
        let launched = rpc_ok(sock, "launch", request).await;
        let id = jstr(&launched["launched"][0], "attempt_id");

        let (held, holding) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let core = Arc::clone(h.core());
        let writer = tokio::spawn(async move {
            let hold = core.store.write_tx(move |_| {
                held.send(()).unwrap();
                released.recv().unwrap();
                Ok(())
            });
            hold.await.unwrap();
        });
        holding.await.unwrap();
        start.signal().unwrap();
        let tail = rt.tail.lock().unwrap().clone().unwrap();
        wait_until(
            || async { tail.stats().stdout_total_bytes == burst.len() as u64 },
            "burst read",
        )
        .await;
        assert!(tail.stats().dropped_chunks > 0, "{name}");
        release.send(()).unwrap();
        writer.await.unwrap();
        wait_until(
            || async { get_lane(&h, &id).await.thread_id.as_deref() == Some("s-1") },
            "thread ID stored",
        )
        .await;
        if !rest.is_empty() {
            end.signal().unwrap();
        }
        let row = settled(sock, &id).await.remove(0);
        assert_eq!(row.capture_status, CaptureStatus::Partial, "{name}");
        assert!(row.bytes_dropped.unwrap() > 0, "{name}");
        assert_eq!(row.metrics, expected, "{name}");
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_design_lane_keeps_its_role_through_launch_and_resume() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let script = tmp.path().join("fake-claude");
    fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = logged_cfg(tmp.path());
    cfg.default_lane_program = None;
    cfg.harness_commands.insert(HarnessKind::Claude, script);
    let transport = Arc::new(RecordingTransport::default());
    let rt = GatedPosixRuntime::new(63_800, 4, None);
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
        .with_session_transport(transport.clone())
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    let sha = "a".repeat(40);
    let config = format!("{CFG_YAML}design:\n  skill: pair:design\n");
    register_repo(sock, None, &sha, &config).await;
    let mut design = ready_issue(3, &sha, &["docs/design.md"]);
    design.body = design
        .body
        .replace("```yaml\n", "```yaml\ndesign: {for: 2}\n");
    put_issue(&h, design).await;
    let id = jstr(&launch_one(sock, 3).await, "attempt_id");
    settled(sock, &id).await;
    rpc_ok(
        sock,
        "resume",
        json!({"attempt_id": id, "reason": "manual"}),
    )
    .await;
    settled(sock, &id).await;

    let detail = detail(sock, &id).await;
    let designer = Some(GenerationRole::Designer);
    assert_eq!(detail.lane.role, designer);
    let roles: Vec<_> = detail
        .generations
        .iter()
        .map(|row| (row.role, row.harness, row.model.as_deref()))
        .collect();
    assert_eq!(
        roles,
        [(designer, Some(HarnessKind::Claude), Some("fable")); 2]
    );
    let sessions: Vec<_> = transport.0.lock().unwrap().iter().map(|s| s.role).collect();
    assert_eq!(sessions, [SessionRole::Designer; 2]);
    for (role, expected) in [("designer", 2), ("implementer", 0)] {
        let page = rpc_ok(
            sock,
            "observability.list_generations",
            json!({"role": role}),
        )
        .await;
        assert_eq!(
            page["generations"].as_array().unwrap().len(),
            expected,
            "{role}"
        );
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_start_from_parking_keeps_the_lane_parked_without_a_generation() {
    let tmp = TempDir::new().unwrap();
    let (h, broker, rt) = ready_env(&tmp, 63_200).await;
    let sock = h.socket_path();
    let release = rt.gate_next_successful_exit();
    let id = jstr(&launch_one(sock, 1).await, "attempt_id");
    park_ok(sock, &id, 52).await;
    release.send(true).unwrap();
    let parked = &settled(sock, &id).await[0];
    assert_eq!(parked.current_lane_state, LaneState::ParkedArmed);
    assert!(parked.first_observed_pr_ms.is_some());

    rt.fail_after_spawn.store(true, Ordering::SeqCst);
    let resume = json!({"attempt_id": id, "reason": "manual"});
    assert!(rpc(sock, "resume", resume).await.error().is_some());
    let lane = detail(sock, &id).await;
    assert_eq!(lane.lane.state, LaneState::ParkedArmed);
    assert_eq!(lane.lane.exit_cause, None);
    assert_eq!(
        lane.lane.last_start_failure_stage,
        Some(StartFailureStage::Activation)
    );
    assert_eq!(lane.generations.len(), 1);

    broker.fail_mint.store(true, Ordering::SeqCst);
    let request = json!({"repo": "acme/app", "issues": [2]});
    assert!(rpc(sock, "launch", request).await.error().is_some());
    let store = &h.core().store;
    let failed = store.list_lanes_for_issue("acme/app", 2).await.unwrap();
    let lane = detail(sock, &failed[0].attempt_id).await;
    assert_eq!(
        lane.lane.last_start_failure_stage,
        Some(StartFailureStage::CapabilityMint)
    );
    assert!(lane.generations.is_empty());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn output_held_open_by_a_detached_child_leaves_the_log_partial() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
    let (h, _, _) = ready_env_with(cfg, &tmp, 63_900).await;
    let sock = h.socket_path();
    let pid = FifoRendezvous::open(tmp.path().join("pid.fifo")).unwrap();
    let mut detached = FifoRendezvous::open(tmp.path().join("detached.fifo")).unwrap();
    let script = format!(
        "echo done; perl -e 'use POSIX; exit if fork; POSIX::setsid(); \\
         open(F, q(>), shift); print F qq($$\\n); close F; sleep 300' '{}'; read _ < '{}'",
        pid.path().display(),
        detached.path().display()
    );
    let id = launch_script(sock, 1, &script).await;
    let child = pid.read_line_async(Duration::from_secs(30)).await.unwrap();
    detached.signal().unwrap();
    let row = settled(sock, &id).await.remove(0);
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.trim().parse().unwrap()),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    assert_eq!(row.exit_code, Some(GenerationExitCode::Zero));
    assert_eq!(row.capture_status, CaptureStatus::Partial);
    assert_eq!((row.bytes_captured, row.bytes_dropped), (Some(5), Some(0)));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_departing_exit_after_its_replacement_settles_only_its_own_generation() {
    let tmp = TempDir::new().unwrap();
    let (h, _, rt) = ready_env(&tmp, 63_300).await;
    let sock = h.socket_path();
    let departing_gate = rt.gate_next_exit();
    let id = jstr(&launch_one(sock, 1).await, "attempt_id");
    park_ok(sock, &id, 52).await;
    let live_gate = rt.gate_next_exit();
    rpc_ok(
        sock,
        "resume",
        json!({"attempt_id": id, "reason": "manual"}),
    )
    .await;
    departing_gate.send(true).unwrap();
    wait_until(
        || async {
            let rows = detail(sock, &id).await.generations;
            rows[1].exit_code.is_some() && rows[1].capture_status != CaptureStatus::Active
        },
        "departing generation settled",
    )
    .await;
    let rows = detail(sock, &id).await.generations;
    assert_eq!((rows[0].generation, rows[0].exit_code), (2, None));
    assert_eq!(rows[0].capture_status, CaptureStatus::Active);
    assert_eq!(rows[1].exit_code, Some(GenerationExitCode::Nonzero));
    assert_eq!((rows[1].outcome, rows[1].rounds_reported), (None, None));
    assert!(rows[1].duration_ms.is_some() && rows[1].ended_at_ms.is_some());

    live_gate.send(true).unwrap();
    let rows = settled(sock, &id).await;
    assert_eq!(rows[0].outcome, Some(GenerationOutcome::Failed));
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_park_and_a_lane_result_are_reported_apart() {
    use GenerationExitCode::{Nonzero, Signaled, Zero};
    const FAILED: Option<GenerationOutcome> = Some(GenerationOutcome::Failed);
    let killed = Some(GenerationOutcome::Signaled);
    let hand_back = Some(GenerationOutcome::HandBack);
    let forged = r#"{"outcome":"parked_armed","pr":12}"#;

    let tmp = TempDir::new().unwrap();
    let step = tmp.path().join("step");
    let cfg = harness_cfg(&tmp, &format!(". '{}'", step.display()));
    let (h, _, _) = ready_env_with(cfg, &tmp, 64_700).await;
    let sock = h.socket_path();
    let mut attempt = None;
    for (index, (result, ending, parks, code, outcome)) in [
        ("", "exit 143", false, Nonzero, FAILED),
        ("", "kill -TERM $$", false, Signaled, killed),
        (forged, "exit 0", false, Zero, FAILED),
        (
            r#"{"outcome":"hand_back"}"#,
            "exit 0",
            true,
            Zero,
            hand_back,
        ),
        (r#"{"outcome":"failed"}"#, "exit 143", true, Nonzero, FAILED),
        (forged, "exit 143", true, Nonzero, None),
        ("", "exit 143", true, Nonzero, None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut gate = FifoRendezvous::open(tmp.path().join(format!("{index}.gate"))).unwrap();
        let script = format!(
            "read -r _ < '{}'\n[ -z '{result}' ] || echo '{result}' > \"$FOREMAN_RESULT\"\n{ending}\n",
            gate.path().display()
        );
        fs::write(&step, script).unwrap();
        let id = launch_or_resume(sock, attempt.take()).await;
        if parks {
            park_ok(sock, &id, 52).await;
        }
        let park = parks.then_some(ParkDisposition::ManualParked);
        let running = detail(sock, &id).await.generations.remove(0);
        assert_eq!((running.park_disposition, running.exit_code), (park, None));
        gate.signal().unwrap();
        let row = settled(sock, &id).await.remove(0);
        assert_eq!(
            (row.park_disposition, row.exit_code, row.outcome),
            (park, Some(code), outcome),
            "{index}: {result} {ending}"
        );
        attempt = Some(id);
    }
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_manual_park_keeps_its_disposition_through_a_restart_and_without_a_port() {
    let manual = Some(ParkDisposition::ManualParked);
    for (without_port, dies_unwatched) in [(false, false), (false, true), (true, false)] {
        let tmp = TempDir::new().unwrap();
        let (mut h, _, rt) = ready_env(&tmp, 64_900).await;
        let exit = rt.gate_next_exit();
        let id = jstr(&launch_one(h.socket_path(), 1).await, "attempt_id");
        let identity = *rt.exit_gates.lock().unwrap().keys().next().unwrap();
        let restart = |at| {
            builder(
                tmp.path(),
                logged_cfg(tmp.path()),
                RecordingBroker::new(),
                rt.clone(),
                at,
            )
        };
        if without_port {
            let row = id.clone();
            h.core()
                .store
                .write_tx(move |tx| {
                    tx.execute("DELETE FROM port_leases WHERE attempt_id = ?1", [&row])?;
                    let forget = "UPDATE lanes SET port_base = NULL WHERE attempt_id = ?1";
                    Ok(tx.execute(forget, [&row])?)
                })
                .await
                .unwrap();
            h.shutdown().await.unwrap();
            h = restart(T0 + 1).start().await.unwrap();
        }
        if without_port {
            rt.exit_gates.lock().unwrap().remove(&identity);
        }
        park_ok(h.socket_path(), &id, 52).await;
        if !without_port {
            h.shutdown().await.unwrap();
            if dies_unwatched {
                let exited = rt.inner.watch_existing(identity).await.unwrap();
                exit.send(true).unwrap();
                exited.await.unwrap();
            }
            h = restart(T0 + 1).start().await.unwrap();
            exit.send_replace(true);
        }
        let row = settled(h.socket_path(), &id).await.remove(0);
        assert_eq!(
            row.park_disposition, manual,
            "{without_port} {dies_unwatched}"
        );
        assert_eq!(row.outcome, None);
        let during_restart = row.exit_code == Some(GenerationExitCode::ExitedDuringRestart);
        assert_eq!(during_restart, dies_unwatched);
        h.shutdown().await.unwrap();
    }
}

/// Leaves the captures open, as a daemon does that is killed.
async fn reopen_captures(db_path: &Path) {
    let profile = foreman_store::SchemaProfile::Foremand;
    let config = foreman_store::StoreConfig::default().with_schema_profile(profile);
    let store = Store::open_with_config(db_path, config).unwrap();
    let reopened = store
        .write_tx(|tx| Ok(tx.execute("UPDATE lane_generations SET capture_status = 'active'", [])?))
        .await;
    assert_eq!(reopened.unwrap(), 1);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_keeps_the_ordinal_and_reports_only_what_was_observed() {
    for (dies_unwatched, daemon_crashed) in [(false, false), (true, false), (false, true)] {
        let tmp = TempDir::new().unwrap();
        let (h, _, rt) = ready_env(&tmp, 63_400).await;
        let exit = rt.gate_next_exit();
        let id = jstr(&launch_one(h.socket_path(), 1).await, "attempt_id");
        let identity = *rt.exit_gates.lock().unwrap().keys().next().unwrap();
        h.shutdown().await.unwrap();
        if dies_unwatched {
            let exited = rt.inner.watch_existing(identity).await.unwrap();
            exit.send(true).unwrap();
            exited.await.unwrap();
        }
        let cfg = logged_cfg(tmp.path());
        if daemon_crashed {
            reopen_captures(&cfg.db_path).await;
        }
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt.clone(), T0 + 60)
            .start()
            .await
            .unwrap();
        let sock = h.socket_path();
        let reattached = &detail(sock, &id).await.generations[0];
        assert_eq!(reattached.capture_status, CaptureStatus::Interrupted);
        assert_eq!(
            (reattached.ended_at_ms, reattached.duration_ms),
            (None, None)
        );
        assert_eq!(reattached.metrics, StreamMetrics::default());
        if dies_unwatched {
            assert_eq!(
                reattached.exit_code,
                Some(GenerationExitCode::ExitedDuringRestart)
            );
        } else {
            assert_eq!(reattached.exit_code, None);
            exit.send(true).unwrap();
            let row = &settled(sock, &id).await[0];
            assert_eq!(row.generation, 1);
            assert_eq!(row.capture_status, CaptureStatus::Interrupted);
            assert_eq!(
                (row.ended_at_ms, row.duration_ms),
                (Some((T0 + 60) * 1000), None)
            );
        }
        let last = log_records(tmp.path(), &id).pop().unwrap();
        assert_eq!(last["event"], "capture_interrupted");
        h.shutdown().await.unwrap();
    }
}

/// Lane logs on a disk that blocks every write, or refuses it.
struct BrokenFiles(Arc<BrokenDisk>);

struct BrokenDisk {
    blocks: bool,
    released: Mutex<bool>,
    changed: Condvar,
}

struct BrokenFile(Arc<BrokenDisk>);

impl LaneLogFiles for BrokenFiles {
    fn open(&self, _: &str) -> io::Result<Box<dyn LaneLogFile>> {
        Ok(Box::new(BrokenFile(Arc::clone(&self.0))))
    }

    fn list(&self) -> io::Result<Vec<StoredLaneLog>> {
        Ok(Vec::new())
    }

    fn remove(&self, _: &str) -> io::Result<()> {
        Ok(())
    }
}

impl LaneLogFile for BrokenFile {
    fn size(&self) -> u64 {
        0
    }

    fn append(&mut self, _: &[u8]) -> io::Result<()> {
        if self.0.blocks {
            let released = self.0.released.lock().unwrap();
            drop(self.0.changed.wait_while(released, |done| !*done).unwrap());
        }
        Err(io::Error::from_raw_os_error(libc::EIO))
    }

    fn truncate(&mut self, _: u64) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EIO))
    }
}

#[tokio::test]
async fn a_broken_log_disk_affects_neither_the_thread_id_nor_the_login_check() {
    use std::os::unix::fs::PermissionsExt;

    for (blocks, expected) in [
        (true, CaptureStatus::Partial),
        (false, CaptureStatus::WriteFailed),
    ] {
        let tmp = TempDir::new().unwrap();
        let script = tmp.path().join("fake-claude");
        let gate = tmp.path().join("exit.fifo");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
echo '{{"type":"system","subtype":"init","session_id":"s-1"}}'
i=0; while [ $i -lt 2000 ]; do echo "build output $i"; echo "warning $i" >&2; i=$((i+1)); done
read _ < '{}'
echo '{{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login"}}'
exit 1
"#,
                gate.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut gate = FifoRendezvous::open(gate).unwrap();
        let mut cfg = test_cfg(tmp.path(), WorkspaceProvisioningMode::EmptyDirForTests);
        cfg.default_lane_program = None;
        cfg.harness_commands.insert(HarnessKind::Claude, script);
        write_roles_file(
            &cfg.roles_file_path,
            json!({"implementer":{"model":"sonnet","effort":"high"}}),
        );
        let disk = Arc::new(BrokenDisk {
            blocks,
            released: Mutex::default(),
            changed: Condvar::new(),
        });
        let rt = GatedPosixRuntime::new(63_500, 4, None);
        let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, T0)
            .with_lane_log_files(Arc::new(BrokenFiles(Arc::clone(&disk))))
            .start()
            .await
            .unwrap();
        let sock = h.socket_path();
        let sha = "a".repeat(40);
        register_repo(sock, None, &sha, CFG_YAML).await;
        put_issue(&h, ready_issue(1, &sha, &["src/a.rs"])).await;
        let request = json!({"repo": "acme/app", "issues": [1], "route": "claude"});
        let id = jstr(
            &rpc_ok(sock, "launch", request).await["launched"][0],
            "attempt_id",
        );
        wait_until(
            || async { get_lane(&h, &id).await.thread_id.as_deref() == Some("s-1") },
            "thread ID captured",
        )
        .await;
        gate.signal().unwrap();
        let row = settled(sock, &id).await.remove(0);
        assert_eq!(row.capture_status, expected);
        assert_eq!(row.exit_code, Some(GenerationExitCode::NotLoggedIn));
        assert_eq!(row.harness, Some(HarnessKind::Claude));
        assert_eq!(row.model.as_deref(), Some("sonnet"));
        assert_eq!(row.bytes_captured, Some(0));
        assert!(row.bytes_dropped.unwrap() > 40_000);
        let lane = get_lane(&h, &id).await;
        assert_eq!(lane.state, LaneState::Exited);
        assert_eq!(lane.exit_cause.as_deref(), Some("not_logged_in: exited(1)"));
        *disk.released.lock().unwrap() = true;
        disk.changed.notify_all();
        h.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn retention_removes_expired_and_excess_logs_and_a_resumed_attempt_says_so() {
    let tmp = TempDir::new().unwrap();
    let (h, _, rt) = ready_env(&tmp, 63_600).await;
    let ended = launch_script(h.socket_path(), 1, "echo first").await;
    settled(h.socket_path(), &ended).await;
    let running_gate = rt.gate_next_exit();
    let running = jstr(&launch_one(h.socket_path(), 2).await, "attempt_id");
    h.shutdown().await.unwrap();

    let dir = tmp.path().join(LANE_LOG_DIR);
    let now = T0 + 14 * DAY_SECS;
    let orphan = |age_days: i64, size: u64| {
        let path = dir.join(format!("{}.jsonl", Uuid::new_v4()));
        let file = fs::File::create(&path).unwrap();
        file.set_len(size).unwrap();
        let modified =
            std::time::UNIX_EPOCH + Duration::from_secs((now - age_days * DAY_SECS).unsigned_abs());
        file.set_modified(modified).unwrap();
        path
    };
    let gib = 1 << 30;
    let kept = [orphan(1, gib), orphan(2, gib / 2)];
    let removed = [orphan(3, gib), orphan(14, 10)];
    let unrelated = dir.join("notes.txt");
    fs::write(&unrelated, "").unwrap();

    let cfg = logged_cfg(tmp.path());
    let h = builder(tmp.path(), cfg, RecordingBroker::new(), rt, now)
        .start()
        .await
        .unwrap();
    let sock = h.socket_path();
    let ended_log = dir.join(format!("{ended}.jsonl"));
    wait_until(
        || async { !ended_log.exists() && removed.iter().all(|path| !path.exists()) },
        "expired and excess logs removed",
    )
    .await;
    assert!(kept.iter().chain([&unrelated]).all(|path| path.exists()));
    assert!(dir.join(format!("{running}.jsonl")).exists());
    let pruned = &detail(sock, &ended).await.generations[0];
    assert_eq!(pruned.capture_status, CaptureStatus::Pruned);

    resume_script(sock, &ended, "echo second").await;
    settled(sock, &ended).await;
    let header = &log_records(tmp.path(), &ended)[0];
    assert_eq!(header["event"], "prior_generations_pruned");
    assert_eq!(
        (&header["up_to_gen"], &header["gen"]),
        (&json!(1), &json!(2))
    );
    running_gate.send(true).unwrap();
    h.shutdown().await.unwrap();
}

/// Lane logs whose first removal waits until the test lets it proceed.
struct GatedRemoval {
    logs: LaneLogDir,
    entered: tokio::sync::mpsc::UnboundedSender<String>,
    proceed: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl LaneLogFiles for GatedRemoval {
    fn open(&self, name: &str) -> io::Result<Box<dyn LaneLogFile>> {
        self.logs.open(name)
    }

    fn list(&self) -> io::Result<Vec<StoredLaneLog>> {
        self.logs.list()
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let gate = self.proceed.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = self.entered.send(name.to_owned());
            let _ = gate.recv();
        }
        self.logs.remove(name)
    }
}

#[tokio::test]
async fn a_sweep_keeps_the_log_of_an_attempt_that_ran_again_since_it_was_listed() {
    let tmp = TempDir::new().unwrap();
    let (h, _, rt) = ready_env(&tmp, 64_000).await;
    let mut ids = Vec::new();
    for issue in 1..=2 {
        let id = launch_script(h.socket_path(), issue, "echo stale").await;
        settled(h.socket_path(), &id).await;
        ids.push(id);
    }
    h.shutdown().await.unwrap();
    let dir = tmp.path().join(LANE_LOG_DIR);
    let last = dir.join(format!("{}.jsonl", Uuid::new_v4()));
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(T0.unsigned_abs() + 60);
    fs::File::create(&last)
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let (entered, mut removals) = tokio::sync::mpsc::unbounded_channel();
    let (proceed, gate) = std::sync::mpsc::channel();
    let files = GatedRemoval {
        logs: LaneLogDir::new(dir.clone()),
        entered,
        proceed: Mutex::new(Some(gate)),
    };
    let cfg = logged_cfg(tmp.path());
    let h = builder(
        tmp.path(),
        cfg,
        RecordingBroker::new(),
        rt,
        T0 + 15 * DAY_SECS,
    )
    .with_lane_log_files(Arc::new(files))
    .start()
    .await
    .unwrap();
    let sock = h.socket_path();
    let removing = removals.recv().await.unwrap();
    let (expired, resumed): (Vec<_>, Vec<_>) =
        ids.iter().partition(|id| removing == format!("{id}.jsonl"));
    let (expired, resumed) = (expired[0], resumed[0]);
    resume_script(sock, resumed, "echo fresh").await;
    settled(sock, resumed).await;
    proceed.send(()).unwrap();
    wait_until(|| async { !last.exists() }, "sweep reached the last log").await;

    let texts: Vec<_> = log_records(tmp.path(), resumed)
        .into_iter()
        .filter_map(|record| Some(record.get("text")?.as_str()?.to_owned()))
        .collect();
    assert_eq!(texts, ["stale", "fresh"]);
    let statuses = async |id: &str| -> Vec<_> {
        let rows = detail(sock, id).await.generations;
        rows.iter().map(|row| row.capture_status).collect()
    };
    assert_eq!(statuses(resumed).await, [CaptureStatus::Complete; 2]);
    assert_eq!(statuses(expired).await, [CaptureStatus::Pruned]);
    assert!(!dir.join(&removing).exists());
    h.shutdown().await.unwrap();
}

#[tokio::test]
async fn counts_that_cannot_be_stored_do_not_keep_a_lane_from_settling() {
    let tmp = TempDir::new().unwrap();
    let report = tmp.path().join("report");
    let cfg = harness_cfg(
        &tmp,
        &format!("cat '{}' > \"$FOREMAN_RESULT\"", report.display()),
    );
    let (h, _, _) = ready_env_with(cfg, &tmp, 64_100).await;
    let sock = h.socket_path();
    let too_large = "9223372036854775808";
    let mut attempt = None;
    for (field, value, stored) in [
        ("rounds", too_large, None),
        ("followups", too_large, None),
        ("pr", too_large, None),
        ("rounds", "3", Some(3)),
        ("rounds", "0", Some(0)),
    ] {
        let content = format!(r#"{{"outcome":"hand_back","{field}":{value}}}"#);
        fs::write(&report, &content).unwrap();
        let id = launch_or_resume(sock, attempt.take()).await;
        let row = settled(sock, &id).await.remove(0);
        assert_eq!(row.exit_code, Some(GenerationExitCode::Zero), "{content}");
        assert_eq!(row.rounds_reported, stored, "{content}");
        let outcome = if stored.is_some() {
            GenerationOutcome::HandBack
        } else {
            GenerationOutcome::Failed
        };
        assert_eq!(row.outcome, Some(outcome), "{content}");
        assert_eq!(get_lane(&h, &id).await.state, LaneState::Exited);
        assert!(h.core().store.list_port_leases().await.unwrap().is_empty());
        attempt = Some(id);
    }
    h.shutdown().await.unwrap();
}

/// Checks that an error keeps its full message in every budget that can hold it, and its code in
/// all others. Returns the length of the full response.
async fn assert_error_fits_every_budget(
    sock: &Path,
    op: &str,
    mut params: Value,
    code: &str,
) -> usize {
    let full = rpc(sock, op, params.clone()).await;
    let full_len = serde_json::to_vec(&full).unwrap().len();
    assert_eq!(full.error().unwrap().code, code, "{op} {params}");
    for budget in [
        MIN_OBSERVABILITY_RESPONSE_BYTES,
        full_len - 1,
        full_len,
        MAX_CONTROL_FRAME_BYTES,
    ] {
        let budget = budget.max(MIN_OBSERVABILITY_RESPONSE_BYTES);
        params["max_response_bytes"] = json!(budget);
        let reply = rpc(sock, op, params.clone()).await;
        let len = serde_json::to_vec(&reply).unwrap().len();
        assert!(len <= budget, "{op} {params}: {len}");
        assert_eq!(reply.error().unwrap().code, code, "{op} {params}");
        let kept = reply.error() == full.error();
        assert_eq!(kept, full_len <= budget, "{op} {params}");
    }
    full_len
}

#[tokio::test]
async fn pages_fit_the_callers_budget_as_serialized_and_continue_to_the_end() {
    let tmp = TempDir::new().unwrap();
    let (h, _, _) = ready_env(&tmp, 63_700).await;
    let sock = h.socket_path();
    let id = launch_script(sock, 1, "exit 0").await;
    settled(sock, &id).await;
    for n in 0..60 {
        let finding = foreman_store::NewFinding {
            repo: "acme/app".into(),
            issue: Some(1),
            category: "lane".into(),
            message: format!("{n} {}", "ü\"\n".repeat(300)),
            created_at: "2026-12-24T00:00:00Z".into(),
        };
        h.core()
            .store
            .insert_finding_if_unique(finding)
            .await
            .unwrap();
    }
    const BUDGET: usize = 32 * 1024;
    let (mut cursor, mut findings, mut pages) = (Value::Null, 0, 0);
    loop {
        let mut params = json!({"attempt_id": id, "max_response_bytes": BUDGET});
        if !cursor.is_null() {
            params["cursor"] = cursor;
        }
        let response = rpc(sock, "observability.lane_detail", params).await;
        assert!(serde_json::to_vec(&response).unwrap().len() <= BUDGET);
        let result = response.result().unwrap();
        assert_eq!(
            result["generations"].as_array().unwrap().len(),
            usize::from(pages == 0)
        );
        findings += result["findings"].as_array().unwrap().len();
        pages += 1;
        cursor = result["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(findings, 60);
    assert!(pages > 2);

    let code = |reply: foreman_protocol::RpcResponse| reply.error().map(|e| e.code.clone());
    for op in [
        "observability.lane_detail",
        "observability.list_generations",
    ] {
        for budget in [
            MIN_OBSERVABILITY_RESPONSE_BYTES - 1,
            MIN_OBSERVABILITY_RESPONSE_BYTES,
            200,
        ] {
            let mut params = json!({"max_response_bytes": budget});
            if op == "observability.lane_detail" {
                params["attempt_id"] = json!(id);
            }
            let reply = rpc(sock, op, params).await;
            let len = serde_json::to_vec(&reply).unwrap().len();
            let expected = if budget < MIN_OBSERVABILITY_RESPONSE_BYTES {
                ERR_INVALID_PARAMS
            } else {
                assert!(len <= budget, "{op}: {len} > {budget}");
                ERR_PAGE_TOO_SMALL
            };
            assert_eq!(code(reply).as_deref(), Some(expected), "{op} {budget}");
        }
    }
    for (op, params, expected) in [
        (
            "observability.list_generations",
            json!({"limit": 201}),
            ERR_INVALID_PARAMS,
        ),
        (
            "observability.list_generations",
            json!({"limit": 0}),
            ERR_INVALID_PARAMS,
        ),
        (
            "observability.list_generations",
            json!({"cursor": "x"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "observability.list_generations",
            json!({"repo": "x".repeat(200)}),
            ERR_INVALID_PARAMS,
        ),
        (
            "observability.lane_detail",
            json!({"attempt_id": id, "cursor": "x"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "observability.lane_detail",
            json!({"attempt_id": Uuid::nil()}),
            "not_found",
        ),
        (
            "observability.list_generations",
            json!({"extra": 1}),
            ERR_INVALID_PARAMS,
        ),
        (
            "observability.list_generations",
            json!({"role": "nobody"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "observability.lane_detail",
            json!({"attempt_id": "x"}),
            ERR_INVALID_PARAMS,
        ),
    ] {
        assert_error_fits_every_budget(sock, op, params, expected).await;
    }

    resume_script(sock, &id, "exit 0").await;
    settled(sock, &id).await;
    let list = async |params: Value| -> ListGenerationsResult {
        let page = rpc_ok(sock, "observability.list_generations", params).await;
        serde_json::from_value(page).unwrap()
    };
    let first = list(json!({"repo": "Acme/App", "issue": 1, "limit": 1})).await;
    let next =
        list(json!({"repo": "acme/app", "issue": 1, "limit": 1, "cursor": first.next_cursor}))
            .await;
    let generations = [&first, &next].map(|page| page.generations[0].generation);
    assert_eq!(generations, [2, 1]);
    assert_eq!((next.cutoff_ms, next.next_cursor), (first.cutoff_ms, None));

    h.core()
        .store
        .write_tx(|tx| Ok(tx.execute_batch("ALTER TABLE lane_generations RENAME TO gone")?))
        .await
        .unwrap();
    for op in [
        "observability.lane_detail",
        "observability.list_generations",
    ] {
        let params = if op == "observability.lane_detail" {
            json!({"attempt_id": id})
        } else {
            json!({})
        };
        let full_len = assert_error_fits_every_budget(sock, op, params, ERR_INTERNAL).await;
        assert!(full_len > MIN_OBSERVABILITY_RESPONSE_BYTES, "{op}");
    }
    h.shutdown().await.unwrap();
}
