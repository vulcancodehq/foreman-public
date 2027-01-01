//! Fakes of every service that the coordinator talks to, around one shared set of facts.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use foreman_contract::check::render_result_marker;
use foreman_contract::sha256::sha256_hex;
use foreman_coordinatord::CoordResult;
use foreman_coordinatord::config::{CoordinatorConfig, JudgeOverride};
use foreman_coordinatord::engine::{Dependencies, Engine};
use foreman_coordinatord::judge::{
    BoxFuture, JudgeError, JudgeOutput, JudgeProfile, JudgeRequest, JudgeRole, JudgeRunner,
};
use foreman_coordinatord::notify::{Notifier, TelegramSender};
use foreman_coordinatord::scope::GoalPolicy;
use foreman_protocol::{ERR_INTERNAL, HarnessKind, RpcError};
use foreman_runtime::ProcessIdentity;
use foreman_test_support::{AtomicClock, MockUnixRpcServer};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

pub const MAIN: &str = "1111111111111111111111111111111111111111";
pub const HEAD: &str = "abcdef0123456789abcdef0123456789abcdef01";
pub const REPO: &str = "acme/app";
pub const ISSUE: u64 = 3576;
pub const PR: u64 = 40;
pub const BUG: u64 = 90;
pub const NOW: i64 = 1_800_000_000;
pub const REVIEWER_APP: u64 = 77;
pub const FOREMAN_APP: u64 = 1234;
const BRIDGE_ISSUE: &str = include_str!("fixtures/bridge-issue.md");
pub const DRAFT: &str = include_str!("fixtures/draft.md");
pub const REPO_CONFIG: &str = "contract: 2
areas: [web]
merge:
  required_checks: [check, Pair review]
control_issue: 1
visual_qa:
  scenario_dir: qa/scenarios
  ui_paths:
    - paths: ['web/app/**']
      recipes: ['skills/verify-web#home']
  shared_paths:
    - paths: ['web/lib/theme.ts']
      affects: ['skills/verify-web#home']
  generated_acceptance:
    - path: e2e/seed-display.json
      recipes: ['skills/verify-web#home']
";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    Answers,
    /// The lane starts, but the answer is lost.
    StartsSilently,
    /// Neither an answer nor a lane.
    Vanishes,
}

pub struct Facts {
    pub pr_only: Value,
    pub repo_config: String,
    pub mirrors_dir: PathBuf,
    pub implementer_model: String,
    pub reviewer: Value,
    pub paused: bool,
    /// Whether the list of open pull requests is empty although each can be read.
    pub pulls_unlisted: bool,
    pub batch: Vec<u64>,
    pub candidates: Vec<u64>,
    pub prerequisites: Vec<u64>,
    pub reconcile: Vec<Value>,
    pub lanes: Vec<Value>,
    pub cursor: u64,
    /// The default-branch commit.
    pub main: String,
    pub issues: BTreeMap<u64, Value>,
    pub pulls: BTreeMap<u64, Value>,
    pub closing_links: BTreeMap<u64, Value>,
    pub graphql_down: bool,
    pub files: Vec<Value>,
    pub checks: Vec<Value>,
    pub statuses: Vec<Value>,
    /// The head that `checks` and `statuses` belong to, if other heads have none.
    pub checked_head: Option<String>,
    pub reviews: Vec<Value>,
    pub launch: Launch,
    pub reviews_ignore_cancel: bool,
    /// How many of the next launches and resumes are refused.
    pub refusals: u32,
    pub refusal_code: &'static str,
    pub disposition: &'static str,
    /// Fields of the next refused previews. Later previews are judged by their parameters.
    pub preview_refusals: VecDeque<Value>,
    pub github_down: bool,
    /// Fields of the pull request that change while its files are read.
    pub changes_during_diff: Value,
    pub episode: Value,
    pub episode_status: u16,
    /// How many more admission checks find the episode active, if it is about to end.
    pub episode_checks_left: Option<u32>,
    pub telegram: Vec<String>,
    /// Statuses of the next Telegram answers, then 200.
    pub telegram_status: VecDeque<u16>,
    pub calls: Vec<(String, Value)>,
    /// The comments of each issue, oldest first.
    pub comments: BTreeMap<u64, Vec<Value>>,
    /// The path and the query of every comment page that was read.
    pub comment_reads: Vec<String>,
    /// How many issue reads were answered with `304 Not Modified`.
    pub unmodified_reads: u32,
    pub telemetry: Value,
    /// Runs while a telemetry read is answered.
    pub during_telemetry: Option<Box<dyn Fn() + Send>>,
    /// The query of every telemetry read.
    pub telemetry_reads: Vec<String>,
    /// How the next calls of `check.record_outcome` end. Later ones post the comment.
    pub outcomes: VecDeque<Outcome>,
    /// The next answers about a Bug, or null for a lost one. Later Bugs are filed as [`BUG`], and
    /// later searches find none.
    pub filings: VecDeque<Value>,
}

/// The end of one `check.record_outcome` call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The comment is posted, but the answer is lost.
    LandsSilently,
    /// Nothing is posted, and the answer is lost.
    Vanishes,
    /// `foremand` proves that it posted nothing.
    Fails,
}

pub fn issue(number: u64, title: &str, labels: &[&str], body: &str) -> Value {
    json!({
        "number": number, "title": title, "body": body, "state": "open",
        "labels": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
        "milestone": {"number": 27, "title": "v1.x System health", "state": "open"},
        "type": {"name": "Bug"},
    })
}

fn goal_issue(body: &str) -> Value {
    issue(
        ISSUE,
        "Performance regression: store_listing_page",
        &[
            "perf-regression",
            "area: web",
            "priority: p1",
            "spec: draft",
        ],
        body,
    )
}

pub fn file(name: &str) -> Value {
    json!({"filename": name, "status": "modified", "changes": 2, "patch": "@@ -1 +1 @@\n-a\n+b"})
}

pub fn check(name: &str, app: u64, conclusion: &str) -> Value {
    json!({"id": 1, "name": name, "status": "completed", "conclusion": conclusion, "app": {"id": app}})
}

impl Facts {
    fn new() -> Self {
        Self {
            pr_only: json!({"disable_auto_merge": true, "relay_policy_error": null}),
            repo_config: REPO_CONFIG.into(),
            mirrors_dir: "/nonexistent".into(),
            implementer_model: "opus".into(),
            reviewer: json!({"status": "ok", "model": "gpt-6.3-astra", "pr_job_allowance": 4}),
            paused: false,
            pulls_unlisted: false,
            batch: vec![],
            candidates: vec![],
            prerequisites: vec![],
            reconcile: vec![],
            lanes: vec![],
            cursor: 1,
            main: MAIN.into(),
            issues: BTreeMap::from([(ISSUE, goal_issue(BRIDGE_ISSUE))]),
            pulls: BTreeMap::new(),
            closing_links: BTreeMap::new(),
            graphql_down: false,
            files: vec![file("web/server/listing.ts")],
            checks: vec![
                check("Pair review", REVIEWER_APP, "success"),
                check("check", 5, "success"),
            ],
            statuses: vec![],
            checked_head: None,
            reviews: vec![],
            launch: Launch::Answers,
            reviews_ignore_cancel: false,
            refusals: 0,
            refusal_code: "pressure_high",
            disposition: "redraft",
            preview_refusals: VecDeque::new(),
            github_down: false,
            changes_during_diff: json!({}),
            episode: json!(null),
            episode_status: 200,
            episode_checks_left: None,
            telegram: vec![],
            telegram_status: VecDeque::new(),
            calls: vec![],
            comments: BTreeMap::new(),
            comment_reads: vec![],
            unmodified_reads: 0,
            telemetry: Value::Null,
            during_telemetry: None,
            telemetry_reads: vec![],
            outcomes: VecDeque::new(),
            filings: VecDeque::new(),
        }
    }

    /// Makes the issue ready to launch, with a lane that touches `touches`.
    pub fn refined(&mut self, touches: &str) {
        let draft = DRAFT.replace("web/server/listing.ts#readPage", touches);
        self.issues
            .insert(ISSUE, goal_issue(&format!("{BRIDGE_ISSUE}\n{draft}")));
        self.batch = vec![ISSUE];
    }

    pub fn lane(&mut self, attempt: u32, state: &str, pr: Option<u64>) {
        self.lanes.retain(|lane| lane["attempt_num"] != attempt);
        self.lanes.push(json!({
            "attempt_id": format!("attempt-{attempt}"), "repo": REPO, "issue": ISSUE,
            "attempt_num": attempt, "state": state, "route": "claude", "account": "primary",
            "pr_number": pr, "started_at": "2027-01-15T08:00:00Z",
        }));
    }

    pub fn open_pull(&mut self) {
        self.pulls.insert(
            PR,
            json!({
                "number": PR, "state": "open", "draft": false, "auto_merge": null,
                "mergeable": true, "changed_files": 1,
                "head": {"sha": HEAD}, "base": {"ref": "main"},
                "body": format!("## What\nx\n\n## Checks\n\nEvidence result: pass {HEAD} pnpm test:changed\n"),
            }),
        );
    }

    pub fn review(&mut self, job: &str, state: &str) {
        self.reviews.push(json!({
            "job_id": job, "loop_id": "l", "repo": REPO, "pr": PR, "head_sha": HEAD,
            "reviewer_id": "primary", "kind": "review", "scope": "full", "round": 1,
            "state": state, "order_ts_ms": 1, "discussion_exchanges": 0, "capture_status": "complete",
        }));
    }

    pub fn count(&self, op: &str) -> usize {
        self.calls.iter().filter(|(name, _)| name == op).count()
    }

    /// Adds a comment that GitHub stamps with `updated_at`, and returns its ID.
    pub fn comment(&mut self, issue: u64, body: &str, app: Option<u64>, updated_at: &str) -> u64 {
        let ids = self.comments.values().flatten();
        let id = ids.filter_map(|comment| comment["id"].as_u64()).max();
        let id = id.unwrap_or(0) + 1;
        self.comments.entry(issue).or_default().push(json!({
            "id": id, "body": body, "updated_at": updated_at,
            "performed_via_github_app": app.map(|id| json!({"id": id})),
        }));
        id
    }

    fn record_outcome(&mut self, params: &Value) -> Result<Value, RpcError> {
        let lost = || Err(RpcError::new(ERR_INTERNAL, "the answer is lost"));
        let result = &params["result"];
        let anchor = result["issue"].as_u64().unwrap();
        let mode = params["delivery"]["mode"].as_str().unwrap();
        if let "file_failure" | "reconcile_failure" = mode {
            let default = match mode {
                "file_failure" => json!({"status": "filed", "issue": BUG}),
                _ => json!({"status": "uncertain", "reason": "fixture"}),
            };
            let filing = self.filings.pop_front().unwrap_or(default);
            if filing.is_null() {
                return lost();
            }
            let skipped = json!({"status": "skipped", "reason": "not_requested"});
            return Ok(json!({
                "repo": REPO, "issue": anchor, "check_id": result["check_id"], "anchor": skipped,
                "target": skipped, "filing": filing, "dry_run": false,
            }));
        }
        let is_anchor = mode == "anchor_only";
        let outcome = self.outcomes.pop_front();
        let delivery = match outcome {
            Some(Outcome::Fails) => json!({"status": "failed", "reason": "fixture"}),
            Some(Outcome::Vanishes) => return lost(),
            Some(Outcome::LandsSilently) | None => {
                let (issue, body) = if is_anchor {
                    (anchor, render_result_marker(result).unwrap())
                } else {
                    (7, "summary".to_owned())
                };
                let id = self.comment(issue, &body, Some(FOREMAN_APP), "2027-01-15T08:00:00Z");
                json!({"status": "delivered", "comment_id": id})
            }
        };
        if outcome == Some(Outcome::LandsSilently) {
            return lost();
        }
        let skipped = json!({"status": "skipped", "reason": "fixture"});
        let (to_anchor, to_target) = if is_anchor {
            (delivery, skipped)
        } else {
            (skipped, delivery)
        };
        Ok(json!({
            "repo": REPO, "issue": anchor, "check_id": result["check_id"],
            "anchor": to_anchor, "target": to_target, "dry_run": false,
        }))
    }

    /// Calls of `launch` that were no preview.
    pub fn launches(&self) -> usize {
        let live = |(op, params): &&(String, Value)| op == "launch" && params["dry_run"] == false;
        self.calls.iter().filter(live).count()
    }

    fn foremand(&mut self, op: &str, params: &Value) -> Result<Value, RpcError> {
        Ok(match op {
            "status" => {
                let mut status = json!({"mirrors_dir": self.mirrors_dir, "lanes": self.lanes.iter()
                    .filter(|lane| lane["state"] == "running")
                    .map(|lane| { let mut lane = lane.clone(); lane["capability_id"] = json!("cap-1"); lane })
                    .collect::<Vec<_>>()});
                for (key, value) in self.pr_only.as_object().unwrap() {
                    status[key] = value.clone();
                }
                status
            }
            "bootstrap" => json!({
                "repo": {"repo": REPO, "default_branch": "main", "default_sha": self.main, "last_sync_at": NOW - 5},
                "plan": {
                    "paused": self.paused, "batch": self.batch,
                    "refinement": {"count": self.candidates.len(), "candidates": self.candidates},
                    "scope": {"prerequisites": self.prerequisites.iter().map(|n| json!({"issue": n})).collect::<Vec<_>>()},
                },
                "event_cursor": self.cursor,
            }),
            "repo.lanes" => json!({"repo": REPO, "all": true, "lanes": self.lanes}),
            "repo.config" => json!({
                "repo": REPO, "status": "ok", "source": "s",
                "config": foreman_contract::config::parse_config(&self.repo_config).unwrap(),
                "rows": [{"key": "implementer.model", "value": self.implementer_model, "source": "s"}],
            }),
            "repo.state" => json!({
                "repo": REPO, "today": "2027-01-15", "has_invalid": false, "rendered": "",
                "issues": [{"number": ISSUE, "title": "t", "state": "ready", "reasons": []}],
            }),
            "reconcile" => json!({"repo": REPO, "actions": self.reconcile}),
            "refine.next" => json!({
                "repo": REPO, "count": self.candidates.len(), "complete": false,
                "next": self.candidates.iter().map(|n| json!({"issue": n, "disposition": self.disposition})).collect::<Vec<_>>(),
            }),
            "refine.brief" => json!({
                "issue": params["issue"], "action": "brief",
                "brief": {
                    "version": 1, "repo": REPO, "draft_path": "/private/draft.md",
                    "issue": {"number": params["issue"], "title": "t", "state": "open"},
                    "main": &self.main[..7], "truncated": false,
                    "instructions": "Read the issue with gh issue view", "template": "## Foreman",
                },
            }),
            "refine.apply" => self.apply(params),
            "refine.refresh" => {
                json!({"dry_run": false, "issue": params["issue"], "base": "1111111", "action": "applied"})
            }
            "launch" => return self.launch(params),
            "resume" => {
                self.refuse()?;
                let attempt = params["attempt_id"].clone();
                let starts = self.launch != Launch::Vanishes;
                for lane in &mut self.lanes {
                    if lane["attempt_id"] == attempt && starts {
                        lane["state"] = json!("running");
                        lane["ended_at"] = Value::Null;
                    }
                }
                if self.launch != Launch::Answers {
                    return Err(RpcError::new(ERR_INTERNAL, "the answer is lost"));
                }
                json!({})
            }
            "stop" => {
                for lane in &mut self.lanes {
                    if lane["attempt_id"] == params["attempt_id"] {
                        lane["state"] = json!("exited");
                    }
                }
                json!({})
            }
            "launch.queue_cancel" => {
                json!({"cancelled": true, "dry_run": false, "issue": params["issue"]})
            }
            "check.record_outcome" => return self.record_outcome(params),
            _ => return Err(RpcError::new("unknown_op", op)),
        })
    }

    fn apply(&mut self, params: &Value) -> Value {
        let number = params["issue"].as_u64().unwrap();
        let body = self.issues[&number]["body"].as_str().unwrap().to_owned();
        let draft = params["draft_body"].as_str().unwrap();
        let live = sha256_hex(body.as_bytes());
        let verified = if params["dry_run"] == true {
            params["verified_sha256"].is_null()
        } else {
            params["verified_sha256"] == sha256_hex(draft.as_bytes())
        };
        let refusal = if params["dry_run"] == true {
            self.preview_refusals.pop_front()
        } else {
            None
        };
        let current = params["expect_revision"] == live;
        let open_pr = &params["open_pr"];
        let pull = open_pr["pr_number"].as_u64();
        let pull = pull.and_then(|number| self.pulls.get(&number));
        let moved = pull.is_some_and(|pull| pull["head"]["sha"] != open_pr["head_sha"]);
        let accepted = verified && current && !moved && refusal.is_none();
        let mut result = json!({"dry_run": params["dry_run"], "issue": number, "base": "1111111",
            "action": if accepted { "applied" } else { "refused" }});
        if let Some(refusal) = refusal {
            for (key, value) in refusal.as_object().unwrap() {
                result[key] = value.clone();
            }
        } else if !verified {
            result["reasons"] = json!(["draft-unverified: fixture"]);
        } else if !current {
            let expected = params["expect_revision"].as_str().unwrap();
            result["reasons"] = json!([format!(
                "stale issue body: expected revision {expected}, live revision {live}"
            )]);
        } else if moved {
            result["reasons"] = json!(["open PR head moved"]);
        } else if params["dry_run"] == false && !open_pr.is_null() {
            let (kept, _) = body.split_once("## Choices made").unwrap();
            let merged = format!("{kept}{draft}");
            result["revision_after"] = json!(sha256_hex(merged.as_bytes()));
            self.issues.get_mut(&number).unwrap()["body"] = json!(merged);
        } else if params["dry_run"] == false {
            self.issues.get_mut(&number).unwrap()["body"] = json!(format!("{body}\n{draft}"));
            self.candidates.clear();
            self.batch = vec![number];
        }
        result
    }

    fn refuse(&mut self) -> Result<(), RpcError> {
        if self.refusals == 0 {
            return Ok(());
        }
        self.refusals -= 1;
        Err(RpcError::new(self.refusal_code, "host pressure"))
    }

    fn launch(&mut self, params: &Value) -> Result<Value, RpcError> {
        let attempt = self.lanes.len() as u32 + 1;
        let entry = json!({
            "issue": ISSUE, "attempt_id": uuid::Uuid::from_u128(attempt.into()), "attempt_num": attempt,
            "account": "primary", "route": "claude", "state": "running",
            "workspace_path": "/w", "pid": null, "port_base": null, "capability_id": null,
        });
        let answer = json!({"repo": REPO, "dry_run": params["dry_run"], "launched": [entry]});
        if params["dry_run"] == true {
            return Ok(answer);
        }
        self.refuse()?;
        if self.launch != Launch::Vanishes {
            self.lane(attempt, "running", None);
            self.lanes.last_mut().unwrap()["attempt_id"] = entry["attempt_id"].clone();
        }
        Ok(if self.launch == Launch::Answers {
            answer
        } else {
            json!("lost")
        })
    }

    fn reviewer(&mut self, op: &str, params: &Value) -> Result<Value, RpcError> {
        match op {
            "reviewer.ping" => Ok(self.reviewer.clone()),
            "reviewer.list_jobs" => {
                let jobs: Vec<_> = self
                    .reviews
                    .iter()
                    .filter(|job| params["pr"].is_null() || params["pr"] == job["pr"])
                    .collect();
                Ok(json!({"cutoff_ms": 1, "jobs": jobs, "next_cursor": null}))
            }
            "reviewer.cancel" => {
                for job in &mut self.reviews {
                    if job["job_id"] == params["job_id"] && !self.reviews_ignore_cancel {
                        job["state"] = json!("cancelled");
                    }
                }
                Ok(json!({"cancelled": true}))
            }
            _ => Err(RpcError::new("unknown_op", op)),
        }
    }

    fn github(&mut self, path: &str) -> Option<Value> {
        let rest = path.strip_prefix("/repos/acme/app/")?;
        if self.github_down {
            return None;
        }
        if let Some(number) = rest.strip_prefix("issues/") {
            if let Some(number) = number.strip_suffix("/comments") {
                let comments = self.comments.get(&number.parse().ok()?);
                return Some(json!(comments.cloned().unwrap_or_default()));
            }
            return self.issues.get(&number.parse().ok()?).cloned();
        }
        if rest == "pulls" && self.pulls_unlisted {
            return Some(json!([]));
        }
        if rest == "pulls" {
            return Some(json!(self.pulls.values().collect::<Vec<_>>()));
        }
        if rest.ends_with("/files") {
            for (key, value) in self.changes_during_diff.as_object().unwrap() {
                self.pulls.get_mut(&PR).unwrap()[key] = value.clone();
            }
            return Some(json!(self.files));
        }
        if let Some(number) = rest.strip_prefix("pulls/") {
            return self.pulls.get(&number.parse().ok()?).cloned();
        }
        let is_checked = |head: &String| rest.contains(head.as_str());
        let (checks, statuses) = if self.checked_head.as_ref().is_none_or(is_checked) {
            (self.checks.as_slice(), self.statuses.as_slice())
        } else {
            (&[][..], &[][..])
        };
        if rest.ends_with("/check-runs") {
            return Some(json!({"total_count": checks.len(), "check_runs": checks}));
        }
        rest.ends_with("/statuses").then(|| json!(statuses))
    }
}

#[derive(Clone)]
struct Web(Arc<Mutex<Facts>>);

/// The comments that changed at or after the `since` of the request.
fn changed_since(request: &Request, value: Value) -> Value {
    let mut pairs = request.url.query_pairs();
    let since = pairs.find_map(|(key, value)| (key == "since").then(|| value.into_owned()));
    match (value, since) {
        (Value::Array(rows), Some(since)) => rows
            .into_iter()
            .filter(|row| row["updated_at"].as_str().is_some_and(|at| at >= &*since))
            .collect(),
        (value, _) => value,
    }
}

/// The requested page of a list, or `value` itself.
fn page_of(request: &Request, value: Value) -> Value {
    let number = |name: &str| {
        let mut pairs = request.url.query_pairs();
        pairs.find_map(|(key, value)| (key == name).then(|| value.parse::<usize>().ok())?)
    };
    match (value, number("page"), number("per_page")) {
        (Value::Array(rows), Some(page), Some(size)) => rows
            .into_iter()
            .skip((page - 1) * size)
            .take(size)
            .collect(),
        (value, _, _) => value,
    }
}

impl Respond for Web {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut facts = self.0.lock().unwrap();
        let path = request.url.path();
        if path.ends_with("/sendMessage") {
            let body: Value = request.body_json().unwrap();
            facts
                .telegram
                .push(body["text"].as_str().unwrap().to_owned());
            return ResponseTemplate::new(facts.telegram_status.pop_front().unwrap_or(200));
        }
        if path == "/episode" {
            if let Some(left) = facts.episode_checks_left {
                facts.episode["active"] = json!(left > 0);
                facts.episode_checks_left = Some(left.saturating_sub(1));
            }
            return ResponseTemplate::new(facts.episode_status).set_body_json(&facts.episode);
        }
        if path == "/graphql" {
            if facts.github_down || facts.graphql_down {
                return ResponseTemplate::new(500)
                    .set_body_json(json!({"message": "Internal Server Error"}));
            }
            let body: Value = request.body_json().unwrap();
            let pr = body["variables"]["number"].as_u64().unwrap_or(0);
            let node = facts.closing_links.get(&pr).cloned().unwrap_or_else(|| {
                facts
                    .pulls
                    .get(&pr)
                    .map(|pull| {
                        json!({
                            "state": pull["state"].as_str().unwrap_or("open").to_ascii_uppercase(),
                            "headRefOid": pull["head"]["sha"],
                            "headRefName": pull["head"]["ref"].as_str().unwrap_or(""),
                            "closingIssuesReferences": {
                                "pageInfo": { "hasNextPage": false },
                                "nodes": [],
                            },
                        })
                    })
                    .unwrap_or(Value::Null)
            });
            return ResponseTemplate::new(200)
                .set_body_json(json!({"data": {"repository": {"pullRequest": node}}}));
        }
        if request.method.as_str() != "GET" {
            facts.calls.push(("github-write".into(), json!(path)));
        }
        if path == "/telemetry" {
            let query = request.url.query().unwrap_or_default().to_owned();
            facts.telemetry_reads.push(query);
            if let Some(during) = &facts.during_telemetry {
                during();
            }
            return match &facts.telemetry {
                Value::Null => ResponseTemplate::new(503),
                snapshot => ResponseTemplate::new(200).set_body_json(snapshot),
            };
        }
        if path.ends_with("/comments") {
            let query = request.url.query().unwrap_or_default();
            facts.comment_reads.push(format!("{path}?{query}"));
        }
        let issue = path
            .rsplit_once("/issues/")
            .and_then(|(_, number)| number.parse::<u64>().ok());
        match facts.github(path) {
            Some(mut value) if issue.is_some() => {
                let comments = issue.and_then(|issue| facts.comments.get(&issue));
                value["comments"] = json!(comments.map_or(0, Vec::len));
                let content = json!([value, comments]).to_string();
                let etag = format!("\"{}\"", sha256_hex(content.as_bytes()));
                let known = request.headers.get("if-none-match");
                if known.is_some_and(|known| known.as_bytes() == etag.as_bytes()) {
                    facts.unmodified_reads += 1;
                    return ResponseTemplate::new(304);
                }
                let answer = ResponseTemplate::new(200).set_body_json(value);
                answer.insert_header("etag", etag.as_str())
            }
            Some(value) => {
                let value = changed_since(request, value);
                ResponseTemplate::new(200).set_body_json(page_of(request, value))
            }
            None => ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})),
        }
    }
}

pub type Answer = Box<dyn Fn(&JudgeRequest) -> Result<Value, JudgeError> + Send + Sync>;

/// Names the session that answers a request.
pub type Session = fn(&JudgeRequest) -> Option<String>;

fn default_session(request: &JudgeRequest) -> Option<String> {
    let started = || format!("{:?}-session", request.role);
    Some(request.resume_session_id.clone().unwrap_or_else(started))
}

pub struct FakeJudge {
    pub asked: Mutex<Vec<(JudgeRole, Value)>>,
    /// The profile of each asked job.
    pub profiles: Mutex<Vec<JudgeProfile>>,
    /// The session that each asked job continues.
    pub resumed: Mutex<Vec<Option<String>>>,
    pub answer: Mutex<Answer>,
    pub session: Mutex<Session>,
    /// The model of both profiles.
    pub model: Arc<Mutex<JudgeOverride>>,
    pub stops: Mutex<u32>,
    pub killed: Mutex<Vec<ProcessIdentity>>,
    /// Makes every attempt to end a leftover judge fail.
    pub unkillable: AtomicBool,
    /// Makes a job wait until it is dropped. `hanging` reports that it does.
    pub hang: AtomicBool,
    pub hanging: Notify,
}

/// The process that every fake job claims to run as.
pub const JUDGE: ProcessIdentity = ProcessIdentity {
    pid: 4242,
    pgid: 4242,
    start_time_ns: 7,
};

impl FakeJudge {
    fn end(&self) -> Result<(), JudgeError> {
        if self.unkillable.load(Ordering::SeqCst) {
            Err(JudgeError::StillRunning("fixture".into()))
        } else {
            Ok(())
        }
    }
}

pub fn pass_verdict() -> Value {
    json!({
        "verdict": "pass", "findings": [], "touches": [],
        "founder_questions": false, "investigation_questions": false, "questions": [],
    })
}

/// A passing verdict with other `fields`.
pub fn verdict(fields: Value) -> Value {
    let mut verdict = pass_verdict();
    for (key, value) in fields.as_object().unwrap() {
        verdict[key] = value.clone();
    }
    verdict
}

fn default_answer(request: &JudgeRequest) -> Result<Value, JudgeError> {
    Ok(match request.role {
        JudgeRole::Drafter => json!({"draft_markdown": DRAFT}),
        JudgeRole::Verifier => pass_verdict(),
        JudgeRole::Wake => json!({"action": "resume", "reason_code": "fixable_in_scope"}),
        JudgeRole::ObservationJudge => json!({"verdict": "pass", "reason_code": "consistent"}),
    })
}

impl JudgeRunner for FakeJudge {
    fn model_choice(&self, _: JudgeProfile) -> Option<JudgeOverride> {
        Some(self.model.lock().unwrap().clone())
    }

    fn run(
        &self,
        request: JudgeRequest,
        _: PathBuf,
    ) -> BoxFuture<'_, Result<JudgeOutput, JudgeError>> {
        Box::pin(async move {
            self.asked
                .lock()
                .unwrap()
                .push((request.role, request.context.clone()));
            self.profiles.lock().unwrap().push(request.profile);
            let resumed = request.resume_session_id.clone();
            self.resumed.lock().unwrap().push(resumed);
            (request.on_spawn)(JUDGE).await;
            if self.hang.load(Ordering::SeqCst) {
                self.hanging.notify_one();
                std::future::pending::<()>().await;
            }
            let value = (self.answer.lock().unwrap())(&request)?;
            let session_id = (self.session.lock().unwrap())(&request);
            Ok(JudgeOutput { value, session_id })
        })
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), JudgeError>> {
        Box::pin(async {
            *self.stops.lock().unwrap() += 1;
            Ok(())
        })
    }

    fn kill_leftover(&self, process: ProcessIdentity) -> BoxFuture<'_, Result<(), JudgeError>> {
        Box::pin(async move {
            self.killed.lock().unwrap().push(process);
            self.end()
        })
    }
}

/// The host of one coordinator. Engines come and go, as they do across restarts.
pub struct World {
    pub facts: Arc<Mutex<Facts>>,
    pub judge: Arc<FakeJudge>,
    pub clock: Arc<AtomicClock>,
    pub goal: Value,
    pub budgets: Value,
    pub fallback: Value,
    /// Replaces the `telegram` key if it is not null.
    pub notifier: Value,
    pub protect_labels: Vec<String>,
    pub extra_checks: Value,
    /// The `checks` key, if it is not null.
    pub checks: Value,
    web: MockServer,
    _servers: [MockUnixRpcServer; 3],
    pub rt: Runtime,
    pub dir: TempDir,
}

type Handler = fn(&mut Facts, &str, &Value) -> Result<Value, RpcError>;

fn serve(dir: &Path, name: &str, facts: &Arc<Mutex<Facts>>, handler: Handler) -> MockUnixRpcServer {
    let facts = Arc::clone(facts);
    MockUnixRpcServer::start_at(dir.join(name), move |op, params| {
        let mut facts = facts.lock().unwrap();
        facts.calls.push((op.to_owned(), params.clone()));
        handler(&mut facts, op, params)
    })
}

fn broker(_: &mut Facts, op: &str, _: &Value) -> Result<Value, RpcError> {
    match op {
        "broker.control_plane_token" => Ok(json!({"token": "ghs_fixture"})),
        "broker.ping" => Ok(json!({"status": "ok", "control_plane_app_id": FOREMAN_APP})),
        "broker.capability.revoke" => Ok(json!({"revoked": true})),
        _ => Err(RpcError::new("forbidden", op)),
    }
}

impl World {
    pub fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let facts = Arc::new(Mutex::new(Facts::new()));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let web = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(any())
                .respond_with(Web(Arc::clone(&facts)))
                .mount(&server)
                .await;
            server
        });
        let servers = [
            serve(dir.path(), "foremand.sock", &facts, Facts::foremand),
            serve(dir.path(), "reviewer.sock", &facts, Facts::reviewer),
            serve(dir.path(), "broker.sock", &facts, broker),
        ];
        Self {
            facts,
            judge: Arc::new(FakeJudge {
                asked: Mutex::default(),
                profiles: Mutex::default(),
                resumed: Mutex::default(),
                answer: Mutex::new(Box::new(default_answer)),
                session: Mutex::new(default_session),
                model: Arc::new(Mutex::new(JudgeOverride {
                    harness: HarnessKind::Claude,
                    model: "opus".into(),
                    effort: None,
                    command: None,
                })),
                stops: Mutex::default(),
                killed: Mutex::default(),
                unkillable: AtomicBool::new(false),
                hang: AtomicBool::new(false),
                hanging: Notify::new(),
            }),
            clock: AtomicClock::arc(NOW),
            goal: json!({"version": 1, "select": {"all": [
                {"milestone": "v1.x System health"}, {"type": "Bug"}, {"label": "perf-regression"},
            ]}, "case_ids": ["store_listing_page"], "allowed_issues": [ISSUE]}),
            budgets: json!({
                "max_daily_wakes": 20, "max_wakes_per_issue": 6, "max_lane_attempts_per_issue": 2,
                "max_review_rounds": 4, "wake_timeout_secs": 60, "max_lane_wall_secs": 3600,
            }),
            fallback: Value::Null,
            notifier: Value::Null,
            protect_labels: Vec::new(),
            extra_checks: json!([]),
            checks: Value::Null,
            web,
            _servers: servers,
            rt,
            dir,
        }
    }

    pub fn facts(&self) -> MutexGuard<'_, Facts> {
        self.facts.lock().unwrap()
    }

    pub fn config_value(&self) -> Value {
        let path = |name: &str| self.dir.path().join(name);
        let mut config = json!({
            "repo": REPO, "goal_path": path("goal.json"), "state_dir": self.dir.path(),
            "foremand_socket": path("foremand.sock"), "reviewer_socket": path("reviewer.sock"),
            "broker_socket": path("broker.sock"), "reviewer_app_id": REVIEWER_APP,
            "github_api_url": self.web.uri(), "budgets": self.budgets,
            "pr_only_protect_labels": self.protect_labels,
            "extra_required_checks": self.extra_checks,
            "judge": {"user": "foreman-judge", "home": "/home/foreman-judge", "harness": "claude",
                      "model": "opus", "exchange_dir": "/srv/foreman-judge"},
            "fallback_judge": self.fallback,
        });
        if !self.checks.is_null() {
            config["checks"] = self.checks.clone();
        }
        if self.notifier.is_null() {
            config["telegram"] = self.telegram();
        } else {
            config["notifier"] = self.notifier.clone();
        }
        config
    }

    pub fn telegram(&self) -> Value {
        json!({"token_file": self.dir.path().join("token"), "chat_id": 9, "api_url": self.web.uri()})
    }

    pub fn config(&self) -> CoordinatorConfig {
        serde_json::from_value(self.config_value()).unwrap()
    }

    pub fn web_uri(&self) -> String {
        self.web.uri()
    }

    pub fn engine(&self) -> Engine {
        self.engine_with(self.judge.clone())
    }

    pub fn engine_with(&self, judge: Arc<dyn JudgeRunner>) -> Engine {
        let config = self.config();
        config.validate().unwrap();
        let goal = GoalPolicy::from_json(self.goal.to_string().as_bytes()).unwrap();
        let notifier = config.telegram_sink().map_or(Notifier::None, |telegram| {
            let token = "1:t".to_owned().into();
            Notifier::Telegram(TelegramSender::new(telegram, token).unwrap())
        });
        let dependencies = Dependencies {
            judge,
            clock: self.clock.clone(),
            notifier,
        };
        self.rt
            .block_on(async { Engine::new(config, goal, dependencies) })
            .unwrap()
    }

    pub fn started(&self) -> Engine {
        let engine = self.engine();
        self.rt.block_on(engine.startup()).unwrap();
        engine
    }

    /// One pass of the loop, with its alerts.
    pub fn pass(&self, engine: &Engine) -> CoordResult<()> {
        self.rt.block_on(async {
            let pass = engine.pass().await;
            engine.deliver_alerts().await.unwrap();
            pass
        })
    }

    pub fn restart(&self, engine: Engine) -> Engine {
        self.rt.block_on(engine.state().shutdown()).unwrap();
        drop(engine);
        self.started()
    }

    pub fn wakes(&self) -> usize {
        self.judge.asked.lock().unwrap().len()
    }

    pub fn answer(
        &self,
        answer: impl Fn(&JudgeRequest) -> Result<Value, JudgeError> + Send + Sync + 'static,
    ) {
        *self.judge.answer.lock().unwrap() = Box::new(answer);
    }

    /// The status words of the alerts sent so far.
    pub fn alerts(&self) -> Vec<String> {
        let facts = self.facts();
        let status = |text: &String| text.lines().next().unwrap()["foreman ".len()..].to_owned();
        facts.telegram.iter().map(status).collect()
    }
}
