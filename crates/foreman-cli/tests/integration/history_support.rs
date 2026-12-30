use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use foreman_protocol::RpcError;
use foreman_protocol::observability::{
    AssessmentDetailParams, LANE_LOG_DIR, LaneDetailParams, ListAssessmentsParams,
    ListGenerationsParams, ListJobsParams, QaTranscriptParams, ReviewTranscriptParams,
};
use foreman_test_support::MockUnixRpcServer;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;

pub(crate) const ATTEMPT: &str = "550e8400-e29b-41d4-a716-446655440000";
pub(crate) const OTHER_ATTEMPT: &str = "550e8400-e29b-41d4-a716-446655440001";
pub(crate) const JOB: &str = "6fa459ea-ee8a-4ca4-894e-db77e160355e";
pub(crate) const ASSESSMENT: &str = "7d444840-9dc0-41d1-b245-5ffdce74fad2";
pub(crate) const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

type Answer = Result<Value, RpcError>;

pub(crate) struct Host {
    _tmp: TempDir,
    pub(crate) home: PathBuf,
    pub(crate) env: Vec<(&'static str, String)>,
    servers: Vec<MockUnixRpcServer>,
    pub(crate) asked: Arc<Mutex<Vec<String>>>,
}

impl Host {
    pub(crate) fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let absent = |name: &str| home.join(name).display().to_string();
        let env = vec![
            ("FOREMAN_SOCKET", absent("no-foremand.sock")),
            ("PAIR_REVIEWER_SOCKET", absent("no-reviewer.sock")),
            ("PAIR_QA_FOUNDER_SOCKET", absent("no-qa.sock")),
        ];
        Self {
            _tmp: tmp,
            home,
            env,
            servers: Vec::new(),
            asked: Arc::default(),
        }
    }

    pub(crate) fn serve(
        mut self,
        variable: &'static str,
        answer: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static,
    ) -> Self {
        let asked = Arc::clone(&self.asked);
        let server = MockUnixRpcServer::start("daemon.sock", move |op, params| {
            asked.lock().unwrap().push(op.to_owned());
            let limit = params["max_response_bytes"].as_u64();
            if op != "status" && limit.is_none_or(|bytes| bytes > 1024 * 1024) {
                return Err(RpcError::new("no_response_limit", op));
            }
            check_params(op, params).map_err(|error| RpcError::new("invalid_params", error))?;
            answer(op, params)
        });
        let path = server.socket_path.display().to_string();
        self.set(variable, path);
        self.servers.push(server);
        self
    }

    pub(crate) fn foremand(
        self,
        answer: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static,
    ) -> Self {
        self.serve("FOREMAN_SOCKET", answer)
    }

    pub(crate) fn reviewer(
        self,
        answer: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static,
    ) -> Self {
        self.serve("PAIR_REVIEWER_SOCKET", answer)
    }

    pub(crate) fn qa(
        self,
        answer: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static,
    ) -> Self {
        self.serve("PAIR_QA_FOUNDER_SOCKET", answer)
    }

    pub(crate) fn set(&mut self, variable: &'static str, value: String) {
        self.env.retain(|(name, _)| *name != variable);
        self.env.push((variable, value));
    }

    pub(crate) fn link_dir(&self, name: &str) -> PathBuf {
        let target = self.home.join(format!("behind-{name}"));
        fs::create_dir_all(target.join("inner")).unwrap();
        symlink(&target, self.home.join(name)).unwrap();
        target
    }

    pub(crate) fn write_lane_log(&self, attempt: &str, records: &[String]) {
        let dir = self.home.join(LANE_LOG_DIR);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.join(format!("{attempt}.jsonl"));
        fs::write(&file, records.join("\n") + "\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_foreman"));
        command
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env_remove("PAIR_REVIEWER_UID")
            .env_remove("PAIR_QA_UID")
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .args(args);
        command
    }

    pub(crate) fn run(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let Output {
            status,
            stdout,
            stderr,
        } = self.command(args).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (status.code(), text(stdout), text(stderr))
    }
}

fn check_params(op: &str, params: &Value) -> Result<(), String> {
    fn read<T: DeserializeOwned>(params: &Value) -> Result<(), String> {
        let read = T::deserialize(params);
        read.map(drop).map_err(|error| error.to_string())
    }
    match op {
        "observability.list_generations" => read::<ListGenerationsParams>(params),
        "observability.lane_detail" => read::<LaneDetailParams>(params),
        "reviewer.list_jobs" => read::<ListJobsParams>(params),
        "reviewer.transcript" => read::<ReviewTranscriptParams>(params),
        "qa.list_assessments" => read::<ListAssessmentsParams>(params),
        "qa.assessment_detail" => read::<AssessmentDetailParams>(params),
        "qa.transcript" => read::<QaTranscriptParams>(params),
        _ => Ok(()),
    }
}

fn merged(mut row: Value, changes: Value) -> Value {
    row.as_object_mut()
        .unwrap()
        .extend(changes.as_object().unwrap().clone());
    row
}

pub(crate) fn generation(changes: Value) -> Value {
    let row = json!({
        "attempt_id": ATTEMPT, "generation": 1, "repo": "acme/app", "issue": 7, "pr": 9,
        "attempt_num": 1, "skill": "pair:implement", "current_lane_state": "exited",
        "role": "implementer", "route": "primary", "account": "primary", "harness": "claude",
        "model": "opus", "effort": "xhigh", "started_at_ms": 1_000, "capture_status": "complete",
        "outcome": "completed", "exit_code": "zero", "exit_cause": "exited(0): stored cause",
    });
    merged(row, changes)
}

pub(crate) fn job(changes: Value) -> Value {
    let row = json!({
        "job_id": JOB, "loop_id": JOB, "repo": "acme/app", "pr": 9, "head_sha": SHA,
        "reviewer_id": "primary", "kind": "review", "scope": "full", "round": 1,
        "state": "completed", "verdict": "approve", "origin_issue": 7,
        "origin_attempt_id": ATTEMPT, "corr_issue": 7, "corr_attempt_id": ATTEMPT,
        "corr_source": "cap_claims", "harness": "agy", "model": "gemini-4-neon",
        "effort": "high", "order_ts_ms": 1_000, "admitted_at_ms": 1_000, "started_at_ms": 1_500,
        "discussion_exchanges": 0, "capture_status": "complete",
    });
    merged(row, changes)
}

pub(crate) fn assessment(changes: Value) -> Value {
    let row = json!({
        "assessment_id": ASSESSMENT, "repo": "acme/app", "pr": 9, "head_sha": SHA,
        "target_kind": "pr_screens", "corr_issue": 7, "corr_attempt_id": ATTEMPT,
        "corr_source": "founder_hint", "status": "completed", "screens_total": 2,
        "screens_passed": 2, "screens_failed": 0, "vision_invoked": 1, "harness": "claude",
        "model": "opus", "effort": "high", "started_at_ms": 1_000, "capture_status": "complete",
    });
    merged(row, changes)
}

pub(crate) fn screen(index: u32, scenario: &str) -> Value {
    json!({
        "screen_index": index, "scenario_id": scenario, "status": "completed",
        "verdict": "passed", "vision_invoked": true,
    })
}

pub(crate) fn lane_detail(generations: &[Value]) -> Value {
    json!({
        "lane": {
            "attempt_id": ATTEMPT, "repo": "acme/app", "issue": 7, "pr": 9, "attempt_num": 1,
            "state": "exited", "role": "implementer", "account": "primary", "started_at": 0,
        },
        "generations": generations,
        "findings": [{"id": 1, "category": "note", "message": "a finding", "created_at": "now"}],
        "notices": [],
        "next_cursor": null,
    })
}

pub(crate) fn page(field: &str, rows: &[Value], params: &Value, size: usize) -> Value {
    let from: usize = params["cursor"]
        .as_str()
        .map_or(0, |at| at.parse().unwrap());
    let limit = params["limit"]
        .as_u64()
        .map_or(size, |limit| limit as usize);
    let to = rows.len().min(from + size.min(limit));
    json!({
        "cutoff_ms": 0,
        (field): rows[from..to],
        "next_cursor": (to < rows.len()).then(|| to.to_string()),
    })
}

pub(crate) fn transcript(lines: &[String], params: &Value, size: usize) -> Value {
    let size = size.min(params["max_lines"].as_u64().unwrap() as usize);
    let (from, to) = match params["mode"].as_str().unwrap() {
        "tail" => (lines.len().saturating_sub(size), lines.len()),
        _ => {
            let from = params["cursor"]
                .as_str()
                .map_or(0, |at| at.parse().unwrap());
            (from, lines.len().min(from + size))
        }
    };
    let more = to < lines.len();
    json!({
        "status": if more { "ok" } else { "eof" }, "capture_status": "complete",
        "lines": lines[from..to], "has_more": more, "next_cursor": to.to_string(),
    })
}

pub(crate) fn no_transcript(status: &str, capture_status: &str) -> Value {
    json!({
        "status": status, "capture_status": capture_status, "lines": [], "has_more": false,
        "next_cursor": null,
    })
}

pub(crate) fn text_record(tags: Value, text: &str) -> String {
    let row = json!({"v": 1, "ts_ms": 0, "stream": "stdout", "text": text});
    merged(row, tags).to_string()
}

pub(crate) fn unknown_op(op: &str) -> Answer {
    Err(RpcError::new("unknown_op", op))
}

pub(crate) fn system_temp_dir() -> TempDir {
    // macOS Seatbelt denies writes to /tmp; lanes write inside their private TMPDIR instead.
    if cfg!(target_os = "macos") && std::env::var_os("FOREMAN_SEATBELT_ACTIVE").is_some() {
        TempDir::new().unwrap()
    } else {
        TempDir::new_in("/tmp").unwrap()
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn dir_with_inherited_acl(host: &Host) -> PathBuf {
    let dir = host.home.join("shared");
    fs::create_dir(&dir).unwrap();
    let granted = Command::new("/bin/chmod")
        .args([
            "+a",
            "everyone allow read,list,file_inherit,directory_inherit",
        ])
        .arg(&dir)
        .status()
        .unwrap();
    assert!(granted.success());
    dir
}
