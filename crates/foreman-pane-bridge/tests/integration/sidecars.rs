use std::ffi::OsString;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use foreman_ipc::{current_euid, read_json_frame_sync, write_json_frame_sync};
use foreman_pane_bridge::model::{ReviewState, SidecarKind, SidecarStatus};
use foreman_pane_bridge::source::{
    ForemanSource as _, LocalForemanSource, SidecarEndpoint, SidecarSockets, SourceError,
};
use foreman_protocol::observability::TranscriptStatus;
use foreman_protocol::{RpcError, RpcRequest, RpcResponse};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::support::{ATTEMPT, Host, REPO};

const MAX_FRAME: usize = 1024 * 1024;

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// Answers one request on each connection until the test process ends.
fn serve(
    socket: &Path,
    mut answer: impl FnMut(&str, &Value) -> Result<Value, RpcError> + Send + 'static,
) -> Calls {
    let listener = UnixListener::bind(socket).unwrap();
    let calls = Calls::default();
    let log = Arc::clone(&calls);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let Ok(Some(request)) = read_json_frame_sync::<RpcRequest, _>(&mut stream, MAX_FRAME)
            else {
                continue;
            };
            let call = (
                request.op().unwrap_or_default().to_owned(),
                request.params.clone(),
            );
            let response = match answer(&call.0, &call.1) {
                Ok(result) => RpcResponse::ok(request.id, result),
                Err(error) => RpcResponse::err(request.id, error),
            };
            log.lock().unwrap().push(call);
            let _ = write_json_frame_sync(&mut stream, &response, MAX_FRAME);
        }
    });
    calls
}

fn job(state: &str) -> Value {
    json!({"job_id": ATTEMPT, "repo": REPO, "pr": 9, "kind": "review", "round": 2,
        "state": state, "current_phase": "backend", "verdict": null, "error_code": null})
}

fn assessment(status: &str) -> Value {
    json!({"assessment_id": ATTEMPT, "repo": REPO, "pr": 9, "status": status,
        "screens_total": 3, "screens_passed": 1, "screens_failed": 2, "error_code": null})
}

fn page(status: &str, texts: &[&str], cursor: Option<&str>) -> Value {
    let lines = texts
        .iter()
        .map(|text| json!({"v": 1, "ts_ms": 1, "stream": "stdout", "text": text}).to_string());
    json!({"status": status, "capture_status": "active", "lines": lines.collect::<Vec<_>>(),
        "has_more": status == "ok", "next_cursor": cursor})
}

fn endpoint(socket: &Path, uid: u32) -> SidecarEndpoint {
    SidecarEndpoint {
        socket: Some(socket.into()),
        uid: Some(OsString::from(uid.to_string())),
    }
}

fn local(reviewer: SidecarEndpoint, qa: SidecarEndpoint) -> LocalForemanSource {
    LocalForemanSource {
        foreman: "/nonexistent".into(),
        sidecars: SidecarSockets { reviewer, qa },
    }
}

#[test]
fn the_local_source_asks_each_sidecar_on_its_own_socket() {
    let dir = tempfile::tempdir().unwrap();
    let (reviewer, qad) = (dir.path().join("r"), dir.path().join("q"));
    let reviews = serve(&reviewer, |op, params| match op {
        "reviewer.list_jobs" => Ok(json!({"cutoff_ms": 1, "next_cursor": null,
            "jobs": [job("running"), {"job_id": 7}]})),
        _ if params["cursor"] == "c1" => Ok(page("stale_cursor", &[], None)),
        _ => Ok(page("ok", &["\u{1b}[2Ja"], Some("c1"))),
    });
    let assessments = serve(&qad, |op, _| match op {
        "qa.list_assessments" => Ok(json!({"cutoff_ms": 1, "next_cursor": null,
            "assessments": [assessment("partial")]})),
        _ => Err(RpcError::new("not_found", "ID not found")),
    });
    let uid = current_euid();
    let source = local(endpoint(&reviewer, uid), endpoint(&qad, uid));
    let snapshot = source.sidecars(Some("VulcanCodeHQ/Prospector")).unwrap();
    assert!(snapshot.failures.is_empty(), "{:?}", snapshot.failures);
    assert_eq!(snapshot.rows.len(), 2);
    let SidecarStatus::Review { state, phase, .. } = &snapshot.rows[0].status else {
        panic!("{:?}", snapshot.rows[0]);
    };
    let phase = phase.as_deref();
    assert_eq!((*state, phase), (ReviewState::Running, Some("backend")));

    let id: Uuid = ATTEMPT.parse().unwrap();
    let read = |kind, cursor| source.sidecar_transcript(kind, id, cursor).unwrap();
    let head = read(SidecarKind::Review, None);
    assert_eq!(head.records[0][0].text, "␛[2Ja");
    assert_eq!(head.next_cursor.as_deref(), Some("c1"));
    assert!(!head.full_snapshot);
    let stale = read(SidecarKind::Review, Some("c1"));
    assert_eq!(stale.status, TranscriptStatus::StaleCursor);
    let unknown = read(SidecarKind::Qa, None);
    assert_eq!(unknown.status, TranscriptStatus::Unavailable);

    let reviews = reviews.lock().unwrap();
    assert_eq!(reviews[0].1["repo"], REPO);
    let modes: Vec<_> = reviews[1..].iter().map(|(_, p)| &p["mode"]).collect();
    assert_eq!(modes, ["head", "after"]);
    assert!(
        reviews
            .iter()
            .all(|(_, params)| params["max_response_bytes"] == MAX_FRAME)
    );
    assert_eq!(assessments.lock().unwrap()[1].1["assessment_id"], ATTEMPT);
}

#[test]
fn a_local_page_that_cannot_be_continued_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let uid = current_euid();
    for (n, (status, texts, next, is_valid)) in [
        ("ok", &["a"][..], None, false),
        ("ok", &[], None, false),
        ("ok", &["a"], Some("c1"), false),
        ("eof", &["a"], None, false),
        ("eof", &["a"], Some("c1"), false),
        ("ok", &["a"], Some("c2"), true),
        ("eof", &["a"], Some("c2"), true),
        ("eof", &[], Some("c1"), true),
        ("eof", &[], None, true),
        ("stale_cursor", &[], None, true),
    ]
    .into_iter()
    .enumerate()
    {
        let socket = dir.path().join(n.to_string());
        serve(&socket, move |_, _| Ok(page(status, texts, next)));
        let source = local(endpoint(&socket, uid), endpoint(&socket, uid));
        for kind in [SidecarKind::Review, SidecarKind::Qa] {
            let id = ATTEMPT.parse().unwrap();
            let read = source.sidecar_transcript(kind, id, Some("c1"));
            let is_expected = match &read {
                Ok(page) => is_valid && page.records.len() == texts.len(),
                Err(error) => !is_valid && matches!(error, SourceError::Sidecar(_)),
            };
            assert!(is_expected, "{status} {texts:?} {next:?}: {read:?}");
        }
    }
}

#[test]
fn only_a_sidecar_that_is_not_there_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    drop(UnixListener::bind(path("refused")).unwrap());
    let listing = |_: &str, _: &Value| Ok(json!({"jobs": [job("running")]}));
    let calls = serve(&path("reviewer"), listing);
    serve(&path("garbage"), |_, _| Ok(json!({"jobs": "none"})));
    let uid = current_euid();
    let absent = || endpoint(&path("missing"), uid);
    for (reviewer, failures, is_absent) in [
        (absent(), 0, true),
        (endpoint(&path("refused"), uid), 0, true),
        (endpoint(&path("reviewer"), uid + 1), 1, false),
        (endpoint(&path("garbage"), uid), 1, false),
    ] {
        let what = format!("{reviewer:?}");
        let source = local(reviewer, absent());
        let snapshot = source.sidecars(None).unwrap();
        assert_eq!(snapshot.rows, [], "{what}");
        assert_eq!(snapshot.failures.len(), failures, "{what}");
        let id = ATTEMPT.parse().unwrap();
        let error = source.sidecar_transcript(SidecarKind::Review, id, None);
        let error = error.unwrap_err();
        assert_eq!(
            matches!(error, SourceError::Absent),
            is_absent,
            "{what}: {error}"
        );
    }
    assert!(
        calls.lock().unwrap().is_empty(),
        "no request to another account"
    );
}

const BOTH: [&str; 6] = [
    "--backend",
    "hc",
    "--backend",
    "herdr",
    "--sidecar-interval-secs",
    "1",
];

#[test]
fn one_reader_shows_a_review_and_its_last_output_in_both_multiplexers() {
    let mut host = Host::new();
    host.snapshot(10, &json!([]));
    let mut listed = 0;
    let calls = serve(&host.root.join("reviewer.sock"), move |op, params| {
        if op == "reviewer.list_jobs" {
            listed += 1;
            let mut row = job(if listed == 1 { "running" } else { "completed" });
            if listed > 1 {
                row["verdict"] = json!("approve");
            }
            return Ok(json!({"jobs": [row]}));
        }
        let mut answer = match params["cursor"].as_str() {
            None => page("eof", &["first call"], Some("c1")),
            Some("c1") => page("eof", &["last call"], Some("c2")),
            Some(_) => page("eof", &[], Some("c2")),
        };
        if listed > 1 {
            answer["capture_status"] = json!("complete");
        }
        Ok(answer)
    });
    host.live_terminal("t9", &format!("foreman_coordinator={REPO}\n"), "");
    let bridge = host.start(&BOTH);
    for screen in [&mut host.hc, &mut host.herdr] {
        let shown = screen.until("last call\n");
        assert_eq!(shown.matches("first call\n").count(), 1, "{shown}");
        assert!(shown.contains("not while it runs"), "{shown}");
    }
    let calls_of_tools = host
        .calls
        .all_calls(&["hc run", "herdr pane report-metadata"]);
    let run = calls_of_tools
        .iter()
        .find(|call| call.starts_with("hc run"));
    let run = run.unwrap();
    assert!(run.contains(" --name pros-review-pr9-2 "), "{run}");
    assert!(
        run.contains(&format!("foreman_id=review:{ATTEMPT}")),
        "{run}"
    );
    bridge.stop();
    let calls = calls.lock().unwrap();
    let heads = calls.iter().filter(|(_, params)| params["mode"] == "head");
    assert_eq!(heads.count(), 1);
}

#[test]
fn the_vps_source_shows_jobs_and_asks_once_for_a_refused_transcript() {
    let mut host = Host::new();
    host.snapshot(10, &json!([]));
    let health = json!({"loop_heartbeat_at": 9_999_999_999_i64, "daemon_sync_age": 5,
        "draining": false, "emergency_stopped": false, "wakes_today": 3, "open_judges": 1,
        "open_lanes": 0, "undelivered_alerts": 0, "uncertain_alerts": 0,
        "active_judge": {"role": "wake", "issue": 7}});
    host.write("health.json", &health.to_string());
    let jobs = |assessments: Value| json!({"repo": REPO, "reviews": [job("running")], "assessments": assessments});
    host.write("sidecars.json", &jobs(json!([])).to_string());
    let bridge = host.start(&[
        "--source",
        "vps-observe",
        "--repo",
        REPO,
        "--sidecar-interval-secs",
        "1",
    ]);
    let shown = host
        .hc
        .until("transcript disabled by host policy\u{1b}[0m\n");
    assert_eq!(shown.matches("━━ Foreman Coordinator").count(), 1);
    assert!(shown.contains("⚡ JUDGE wake #7 · "), "{shown}");
    host.write(
        "qa_log.json",
        &json!({"status": "eof", "capture_status": "active",
            "records": [{"stream": "stdout", "text": "qa output", "event": null}]})
        .to_string(),
    );
    host.write(
        "sidecars.json",
        &jobs(json!([assessment("running")])).to_string(),
    );
    host.hc.until("qa output\n");
    let calls = host.calls.call(&format!(
        r#"sudo -n /usr/local/libexec/vps-observe {{"assessment_id":"{ATTEMPT}","verb":"foreman-log-qa"}}"#
    ));
    bridge.stop();
    let refused = format!(r#"{{"job_id":"{ATTEMPT}","verb":"foreman-log-review"}}"#);
    let asked = calls.iter().filter(|call| call.ends_with(&refused));
    assert_eq!(asked.count(), 1, "{calls:#?}");
    assert!(
        calls
            .iter()
            .any(|call| call.ends_with(r#"{"verb":"foreman-sidecars"}"#))
    );
    let state = std::fs::read_to_string(host.state_dir().join("state.json")).unwrap();
    assert!(
        state.contains(&format!("coord:{REPO}")),
        "the judge has a pane"
    );
}
