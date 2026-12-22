use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use foreman_contract::sha256::sha256_hex;
use foreman_git::RepoSlug;
use foreman_github::{GitHubError, Priority, RateLimitBucket, RateLimitReason};
use foreman_protocol::{
    AuthorityAction, AuthorityGrantParams, ERR_CONCURRENCY_LIMIT, ERR_SHUTTING_DOWN, LaneState,
    PressureLevel, RpcError,
};
use foreman_runtime::{BoxFuture, StaticPressureProbe};
use foreman_store::LaneRecord;
use foreman_store::test_support::{make_issue, make_pull, make_repo, starting_lane};
use foreman_test_support::{AtomicClock, MockUnixRpcServer, TestGitRepo};
use foremand::admin::handle_authority_grant;
use foremand::test_support::{
    MockIssue, MockPull, MockTrackerClient, RecordedCall, WhClient, test_daemon_config,
};
use foremand::{
    DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder, ForemandDaemon, ForemandResult,
    HydratedRelations, InMemoryBrokerClient, MergePlanDecision, MergePlanEvaluator,
    MergePlanRequest, SidecarEndpoints, TrackerDeltaClient,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};
use uuid::Uuid;

const NOW: i64 = 1_700_000_000;
const REPO: &str = "acme/app";
const PR: u64 = 7;
const SECRET: &str = "visual-qa-wakes";
const FOREMAN_APP: u64 = 1001;
const REVIEWER_APP: u64 = 2001;
const QA_APP: u64 = 3001;
const HANG_GUARD: Duration = Duration::from_secs(10);
const CONFIG: &str = "contract: 2\nareas: [core]\nmerge:\n  auto: true\n  required_checks: [Pair review, Visual QA]\nvisual_qa:\n  scenario_dir: qa\n  ui_paths:\n    - paths: [ui/**]\n      recipes: [recipes/screen#header]\n";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";

struct ScheduledWakes(mpsc::UnboundedSender<i64>);

#[derive(Default)]
struct WakeFields {
    message: String,
    due: Option<i64>,
}

impl Visit for WakeFields {
    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == "due" {
            self.due = Some(value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
}

impl Subscriber for ScheduledWakes {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event() && metadata.target() == "foremand::core"
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = WakeFields::default();
        event.record(&mut fields);
        if fields.message == "wake scheduled" {
            let _ = self.0.send(fields.due.unwrap());
        }
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

struct ChangedFiles(&'static str);

impl TrackerDeltaClient for ChangedFiles {
    fn fetch_issues_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
    }

    fn fetch_pulls_delta<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        _: Option<i64>,
        _: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
        Box::pin(async { Ok(DeltaFetchOutcome::NotModified) })
    }

    fn fetch_default_branch_sha<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    fn fetch_issue_relations<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a [u64],
    ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
        Box::pin(async { Ok(HydratedRelations::complete(Vec::new())) })
    }

    fn fetch_pull_files<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<String>>>> {
        Box::pin(async { Ok(Some(vec![self.0.to_owned()])) })
    }
}

struct ApproveMergePlan;

impl MergePlanEvaluator for ApproveMergePlan {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> BoxFuture<'_, ForemandResult<MergePlanDecision>> {
        Box::pin(async move {
            Ok(MergePlanDecision {
                repo: request.repo,
                pr: request.pr,
                head_sha: request.head_sha,
                arm: true,
                reasons: Vec::new(),
            })
        })
    }
}

type Outage = Box<dyn Fn() -> GitHubError + Send>;

struct ClockStep {
    during: &'static str,
    to: i64,
}

struct Script {
    clock: Arc<AtomicClock>,
    clock_step: Option<ClockStep>,
    gate_after_review: Option<&'static str>,
    qa_unreachable: bool,
    github_outage: Option<Outage>,
    assessments: VecDeque<&'static str>,
    live: HashMap<String, Value>,
}

impl Script {
    fn new(clock: Arc<AtomicClock>, live: HashMap<String, Value>) -> Self {
        Self {
            clock,
            clock_step: None,
            gate_after_review: None,
            qa_unreachable: false,
            github_outage: None,
            assessments: VecDeque::new(),
            live,
        }
    }

    fn step_clock(&mut self, call: &str) {
        if let Some(step) = self.clock_step.take_if(|step| call.contains(step.during)) {
            self.clock.set(step.to);
        }
    }
}

struct Rig {
    daemon: ForemandDaemon,
    github: Arc<MockTrackerClient>,
    clock: Arc<AtomicClock>,
    script: Arc<Mutex<Script>>,
    scheduled: mpsc::UnboundedReceiver<i64>,
    assessed: mpsc::UnboundedReceiver<Value>,
    changed_file: &'static str,
    base: String,
    heads: [String; 2],
}

fn with_rig<F: Future<Output = ()>>(changed_file: &'static str, test: impl FnOnce(Rig) -> F) {
    let (log, scheduled) = mpsc::unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let origin = TestGitRepo::named("acme", "app");
    let pin = origin.commit_file("recipe.txt", b"reviewed recipe", "recipe");
    let base = origin.commit_file("ui/header.ts", b"base", "base");
    let heads = [b"one", b"two"].map(|text| origin.commit_file("ui/header.ts", text, "pull"));
    origin.push_ref("main");

    let tmp = TempDir::new().unwrap();
    let config = test_daemon_config(tmp.path(), Some(SECRET));
    std::fs::create_dir_all(&config.mirrors_root).unwrap();
    let github = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(NOW);
    let script = Arc::new(Mutex::new(Script::new(clock.clone(), ui_evidence(&base))));
    serve_github(&github, &script, &pin);
    let (send, assessed) = mpsc::unbounded_channel();
    let qa = serve_qa(&github, &script, send);
    let mirrors = config.mirrors_root.canonicalize().unwrap();
    let diag = MockUnixRpcServer::start("diag.sock", move |op, _| match op {
        "diag.ping" => Ok(json!({"status": "ok", "mirror_root": mirrors})),
        _ => Ok(json!([])),
    });
    let builder = ForemandBuilder::new(config)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_sidecar_endpoints(SidecarEndpoints {
            qa_founder: qa.socket_path.clone(),
            diag: diag.socket_path.clone(),
            ..SidecarEndpoints::with_broker(tmp.path().join("broker.sock"))
        })
        .with_clock(clock.clone())
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Critical,
        )))
        .with_delta_client(Arc::new(ChangedFiles(changed_file)))
        .with_tracker_write(github.clone())
        .with_merge_planner(Arc::new(ApproveMergePlan));
    tracing::subscriber::with_default(ScheduledWakes(log), || {
        runtime.block_on(async {
            let daemon = builder.start().await.unwrap();
            let mut repo = make_repo(REPO);
            repo.checkout_path = Some(origin.origin_url().into());
            repo.config_yaml = Some(CONFIG.into());
            repo.default_sha = Some(base.clone());
            daemon.core().store.upsert_repo(repo).await.unwrap();
            test(Rig {
                daemon,
                github,
                clock,
                script,
                scheduled,
                assessed,
                changed_file,
                base,
                heads,
            })
            .await;
        });
    });
}

fn ui_evidence(base: &str) -> HashMap<String, Value> {
    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG)
        .unwrap();
    let scenario = json!({
        "version": 1, "repository": REPO, "implementation": {"commit": base},
        "reference": {"kind": "approved_design", "revision": "approved", "path": "header.png",
            "sha256": sha256_hex(&png)},
        "state": {"scenario": "Header", "id": "header"}, "fixture": {"identity": "fixture"},
        "recipe": {"reference": "recipes/screen#header", "revision": "declaration"},
        "viewport": {"width": 1, "height": 1, "scale": 1.0},
        "acceptance": {"details": ["Header is visible"], "accepted_differences": []},
    })
    .to_string();
    let oid = "b".repeat(40);
    let directory =
        |name: &str| json!({"entries": [{"name": name, "oid": base, "size": 0, "mode": 0o040000}]});
    HashMap::from([
        (
            format!("{base}:qa/designs/7-demo/header.json"),
            json!({"text": scenario, "isTruncated": false}),
        ),
        (format!("{base}:qa"), directory("designs")),
        (format!("{base}:qa/designs"), directory("7-demo")),
        (
            format!("{base}:qa/designs/7-demo"),
            json!({"entries": [
                {"name": "header.json", "oid": "a".repeat(40), "size": scenario.len(), "mode": 0o100644},
                {"name": "header.png", "oid": oid, "size": png.len(), "mode": 0o100644},
            ]}),
        ),
        (
            format!("/repos/{REPO}/git/blobs/{oid}"),
            json!({"encoding": "base64", "size": png.len(), "sha": oid, "content": PNG}),
        ),
    ])
}

fn serve_github(github: &MockTrackerClient, script: &Arc<Mutex<Script>>, pin: &str) {
    let recipe = json!({"environment": "isolated", "launch": {"timeoutSeconds": 600}, "checks": [{
        "id": "header", "drive": {"argv": ["app-check"]},
        "state": {"scenario": "Header", "id": "header"}, "fixture": "fixture",
        "recording": "video",
        "captures": [{"op": "navigate", "path": "/screen"},
            {"op": "screenshot", "name": "viewport"}],
    }]});
    {
        let mut state = github.state();
        state.foreman_app_id = Some(FOREMAN_APP);
        state.config_yaml = Some(CONFIG.into());
        state.file_at_ref.insert(
            format!("{pin}:recipes/screen/checks.json"),
            Some(recipe.to_string()),
        );
    }
    let (script, pin) = (script.clone(), pin.to_owned());
    github.override_response(Arc::new(move |_, _, call| {
        let mut script = script.lock().unwrap();
        if let RecordedCall::RestGet(path) = call {
            script.step_clock(path);
        }
        let object = |key: &Value| script.live.get(key.as_str().unwrap()).cloned();
        match call {
            RecordedCall::RestGet(path) => {
                if let Some(outage) = &script.github_outage {
                    return Some(Err(outage().into()));
                }
                script.live.get(path).cloned().map(Ok)
            }
            RecordedCall::GraphqlQuery(query, vars) => {
                let object = if query.contains("VisualQaHeadRepository") {
                    let head = json!({"headRepository": {"nameWithOwner": REPO}});
                    return Some(Ok(json!({"repository": {"pullRequest": head}})));
                } else if query.contains("VisualQaScenarios") {
                    return Some(Ok(
                        json!({"repository": {"entry0": object(&vars["path0"])}}),
                    ));
                } else if query.contains("VisualQaTree") {
                    json!(object(&vars["expr"]))
                } else if query.contains("VisualQaDeclarationPin") {
                    json!({"history": {"nodes": [{"oid": pin}]}})
                } else {
                    return None;
                };
                Some(Ok(json!({"repository": {"object": object}})))
            }
            _ => None,
        }
    }));
}

fn serve_qa(
    github: &Arc<MockTrackerClient>,
    script: &Arc<Mutex<Script>>,
    assessed: mpsc::UnboundedSender<Value>,
) -> MockUnixRpcServer {
    let (github, script) = (github.clone(), script.clone());
    MockUnixRpcServer::start("qa-founder.sock", move |op, params| match op {
        "qa.watch_events" => Ok(json!([])),
        "qa.ping" if script.lock().unwrap().qa_unreachable => {
            Err(RpcError::new("unavailable", "qa daemon is restarting"))
        }
        "qa.ping" => Ok(json!({"app_identities": {
            "foreman_app_id": FOREMAN_APP, "qa_app_id": QA_APP, "reviewer_app_id": REVIEWER_APP,
        }})),
        "qa.assess" => {
            let outcome = script.lock().unwrap().assessments.pop_front();
            assessed.send(params.clone()).unwrap();
            match outcome {
                Some(code) => Err(RpcError::new(code, "scripted")),
                None => Ok(json!({"verdict": "passed"})),
            }
        }
        "qa.gate" => {
            let mut script = script.lock().unwrap();
            script.step_clock(op);
            let (conclusion, reason) = match script.gate_after_review {
                Some(reason) => ("failure", reason),
                None => ("success", "delegated_acceptance_only"),
            };
            let head = params["head_sha"].as_str().unwrap();
            let gate = gate_check(9_000, head, conclusion, reason);
            github.state().check_runs.push(gate);
            Ok(json!({"gate_check_run_id": 9_000}))
        }
        _ => Err(RpcError::new("unknown_op", op)),
    })
}

fn gate_check(id: u64, head: &str, conclusion: &str, reason: &str) -> Value {
    let payload = json!({"reasons": [reason]});
    json!({
        "id": id, "name": "Visual QA", "head_sha": head, "status": "completed",
        "conclusion": conclusion, "app": {"id": QA_APP},
        "external_id": format!("pair-qa-gate:v1:{PR}:{head}"),
        "output": {"text": format!("<!-- pair-qa-gate:v1 -->\n{payload}")},
    })
}

impl Rig {
    fn publish_head(&self, head: &str, approved: bool) {
        let live = json!({
            "state": "open", "head": {"sha": head}, "base": {"sha": self.base, "ref": "main"},
        });
        let path = format!("/repos/{REPO}/pulls/{PR}");
        self.script.lock().unwrap().live.insert(path, live);
        let mut github = self.github.state();
        github.compare_responses.insert(
            format!("{}...{head}", self.base),
            json!({"status": "ahead", "total_commits": 1,
                "files": [{"filename": self.changed_file, "status": "modified"}]}),
        );
        drop(github);
        if approved {
            self.approve(head);
        }
    }

    fn approve(&self, head: &str) -> Value {
        let review = json!({
            "id": 100, "name": "Pair review", "head_sha": head, "status": "completed",
            "conclusion": "success", "app": {"id": REVIEWER_APP, "slug": "pair"},
            "pull_requests": [{"number": PR}],
        });
        self.github.state().check_runs.push(review.clone());
        review
    }

    async fn deliver_review(&self, review: Value) {
        self.deliver(
            "check_run",
            json!({"action": "completed", "check_run": review}),
        )
        .await;
    }

    async fn deliver(&self, event: &str, mut body: Value) {
        body["repository"] = json!({"full_name": REPO});
        let client = WhClient::new(self.daemon.webhook_addr().unwrap(), Some(SECRET));
        client.ok(event, &Uuid::new_v4().to_string(), body).await;
    }

    async fn deliver_pull(&self, action: &str, head: &str) {
        let state = if action == "closed" { "closed" } else { "open" };
        let pull = json!({
            "number": PR, "state": state, "merged": false, "draft": false, "body": "Closes #7",
            "head": {"sha": head, "ref": "feat/7-ui"}, "base": {"sha": self.base, "ref": "main"},
        });
        self.deliver(
            "pull_request",
            json!({"action": action, "pull_request": pull}),
        )
        .await;
    }

    async fn next_due(&mut self) -> i64 {
        let due = tokio::time::timeout(HANG_GUARD, self.scheduled.recv()).await;
        due.expect("no wake was scheduled").unwrap() - self.clock.get()
    }

    async fn assessment(&mut self) -> Value {
        let assessed = tokio::time::timeout(HANG_GUARD, self.assessed.recv()).await;
        assessed.expect("no assessment was dispatched").unwrap()
    }

    async fn tick_after(&self, secs: i64) {
        self.github.clear();
        self.clock.advance(secs);
        self.daemon.trigger_watch_tick().await.unwrap();
    }

    fn assert_no_attempt_since_tick(&mut self, case: &str) {
        let prepared = self.github.calls().iter().any(|call| {
            matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaHeadRepository"))
        });
        assert!(!prepared, "{case}: a pass prepared an assessment");
        assert!(self.assessed.try_recv().is_err(), "{case}");
    }
}

#[test]
fn each_visual_qa_attempt_starts_at_its_deadline_and_never_after_a_result() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let attempts = [
            ("qa_error", 60),
            (ERR_SHUTTING_DOWN, 15),
            (ERR_CONCURRENCY_LIMIT, 30),
            ("qa_error", 120),
        ];
        rig.script.lock().unwrap().assessments = attempts.map(|(code, _)| code).into();
        let core = rig.daemon.core();
        let pressure = core.governor.poll_pressure(core).await.unwrap();
        assert_eq!(pressure.level, PressureLevel::Critical);
        let head = rig.heads[0].clone();
        rig.publish_head(&head, true);
        rig.deliver_pull("opened", &head).await;
        for (number, (code, delay)) in attempts.into_iter().enumerate() {
            assert_eq!(rig.assessment().await["head_sha"], head, "{code}");
            assert_eq!(rig.next_due().await, delay, "{code}");
            rig.clock.advance(delay - 1);
            let issue = json!({"number": 50 + number, "state": "open", "title": "Unrelated"});
            rig.deliver("issues", json!({"action": "opened", "issue": issue}))
                .await;
            rig.tick_after(0).await;
            rig.assert_no_attempt_since_tick(code);
            rig.tick_after(1).await;
        }
        assert_eq!(rig.assessment().await["head_sha"], head);
        rig.tick_after(3_600).await;
        rig.assert_no_attempt_since_tick("completed");
        assert!(rig.scheduled.try_recv().is_err());
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn failed_visual_qa_passes_are_retried_until_one_dispatches() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let head = rig.heads[0].clone();
        rig.publish_head(&head, true);
        rig.script.lock().unwrap().qa_unreachable = true;
        rig.deliver_pull("opened", &head).await;
        assert_eq!(rig.next_due().await, 15);
        rig.tick_after(15).await;
        assert_eq!(rig.next_due().await, 30);

        let reset = rig.clock.get() + 30 + 400;
        {
            let mut script = rig.script.lock().unwrap();
            script.qa_unreachable = false;
            script.github_outage = Some(Box::new(move || GitHubError::RateLimited {
                bucket: RateLimitBucket::Core,
                priority: Priority::Critical,
                retry_at: chrono::DateTime::from_timestamp(reset, 0).unwrap(),
                reason: RateLimitReason::PrimaryExhausted,
            }));
        }
        rig.tick_after(30).await;
        assert_eq!(rig.next_due().await, 400);
        rig.script.lock().unwrap().github_outage = None;
        rig.tick_after(399).await;
        rig.assert_no_attempt_since_tick("quota exhausted");
        rig.tick_after(1).await;
        assert_eq!(rig.assessment().await["head_sha"], head);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_deadline_survives_the_clock_moving_while_a_pass_runs() {
    for (call, pass_at, clock_to) in [
        ("qa.gate", 59, 60),
        ("/pulls/7", 60, 30),
        ("qa.gate", 60, 30),
    ] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            let head = rig.heads[0].clone();
            rig.script.lock().unwrap().assessments = ["qa_error"].into();
            rig.publish_head(&head, false);
            let review = rig.approve(&head);
            rig.deliver_pull("opened", &head).await;
            assert_eq!(rig.assessment().await["head_sha"], head);
            assert_eq!(rig.next_due().await, 60, "{call}");

            let waiting = gate_check(8_000, &head, "failure", "pair_review_not_approved");
            rig.github.state().check_runs.push(waiting);
            rig.script.lock().unwrap().gate_after_review = Some("qa_review_missing");
            if pass_at < 60 {
                rig.clock.set(NOW + pass_at - 15);
                rig.script.lock().unwrap().qa_unreachable = true;
                rig.deliver_review(review).await;
                assert_eq!(rig.next_due().await, 15, "{call}");
                rig.script.lock().unwrap().qa_unreachable = false;
            }
            rig.script.lock().unwrap().clock_step = Some(ClockStep {
                during: call,
                to: NOW + clock_to,
            });
            rig.clock.set(NOW + pass_at);
            rig.tick_after(0).await;
            assert!(rig.script.lock().unwrap().clock_step.is_none(), "{call}");
            rig.tick_after(60 - clock_to).await;
            assert_eq!(rig.assessment().await["head_sha"], head, "{call}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_retry_deadline_starts_nothing_for_a_closed_pull_or_another_head() {
    for action in ["closed", "synchronize"] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            let [first, second] = rig.heads.clone();
            rig.script.lock().unwrap().assessments = ["qa_error"].into();
            rig.publish_head(&first, true);
            rig.deliver_pull("opened", &first).await;
            assert_eq!(rig.assessment().await["head_sha"], first);
            assert_eq!(rig.next_due().await, 60);
            let mut review = None;
            if action == "synchronize" {
                rig.publish_head(&second, false);
                rig.deliver_pull(action, &second).await;
                review = Some(rig.approve(&second));
            } else {
                rig.deliver_pull(action, &first).await;
            }
            rig.tick_after(60).await;
            rig.assert_no_attempt_since_tick(action);
            assert!(rig.scheduled.try_recv().is_err(), "{action}");
            if let Some(review) = review {
                rig.deliver_review(review).await;
                assert_eq!(rig.assessment().await["head_sha"], second);
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_retried_pass_arms_a_delegated_acceptance_pull_and_parks_its_lane() {
    with_rig("recipes/screen/checks.json", async |mut rig: Rig| {
        let issue = PR + 100;
        let head = rig.heads[0].clone();
        let refreshed = foreman_store::format_rfc3339_utc(NOW);
        let mut item = make_issue(REPO, issue, "open");
        item.issue_type = Some("Task".into());
        item.body = format!(
            "## Goal\nShip\n\n## Done when\n- [ ] Passes\n\n## Out of scope\nNone\n\n## Choices made\nDirect\n\n## Foreman\n```yaml\nlane:\n  base: {}\n  refreshed_at: {refreshed}\n  touches: [src/a.rs]\n```\n",
            rig.base
        );
        let node = MockIssue::new(
            &item.title,
            &item.body,
            Some("Task"),
            None,
            item.labels.clone(),
        );
        rig.github.seed_issue(REPO, issue, node);
        let branch = format!("fix/{issue}-acceptance");
        let mut live = MockPull::open(&branch, &head, vec![issue]);
        live.node["baseRefOid"] = json!(rig.base);
        live.node["body"] = json!(format!("Closes #{issue}"));
        rig.github.seed_pull(REPO, PR, live);

        let core = rig.daemon.core();
        core.store.upsert_issue(item).await.unwrap();
        let grant = AuthorityGrantParams {
            repo: REPO.into(),
            id: "acceptance".into(),
            allow: vec![AuthorityAction::AcceptanceChange],
            expires: foreman_store::format_rfc3339_utc(NOW + 86_400),
            actor: None,
            subjects: vec![issue],
            retry_allowance: None,
            intake_org: None,
            environment: None,
            workload: None,
            staging_reasons: vec![],
            expect_revision: None,
            dry_run: false,
        };
        handle_authority_grant(core, grant).await.unwrap();
        let attempt = Uuid::new_v4().to_string();
        let lane = LaneRecord {
            state: LaneState::Running,
            pr_number: Some(PR),
            ..starting_lane(&attempt, REPO, issue, 1)
        };
        core.store.insert_lane(lane).await.unwrap();
        let mut pull = make_pull(REPO, PR, &head, &rig.base);
        pull.branch = branch;
        pull.closing_issues = vec![issue];
        core.store.upsert_pull(pull).await.unwrap();

        rig.publish_head(&head, true);
        rig.script.lock().unwrap().qa_unreachable = true;
        let review = rig.github.state().check_runs[0].clone();
        rig.deliver_review(review).await;
        assert_eq!(rig.next_due().await, 15);
        let store = &rig.daemon.core().store;
        let state = || async { store.get_lane(&attempt).await.unwrap().unwrap().state };
        assert_eq!(state().await, LaneState::Running);

        rig.script.lock().unwrap().qa_unreachable = false;
        rig.tick_after(15).await;
        assert_eq!(state().await, LaneState::ParkedArmed);
        assert!(store.get_pull(REPO, PR).await.unwrap().unwrap().auto_merge);
        rig.daemon.shutdown().await.unwrap();
    });
}
