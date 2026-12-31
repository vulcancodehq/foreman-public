use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::slice;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use foreman_contract::sha256::sha256_hex;
use foreman_git::{GitHttpAuth, RepoSlug};
use foreman_github::{GitHubError, Priority, RateLimitBucket, RateLimitReason};
use foreman_protocol::{
    AuthorityAction, AuthorityRevokeParams, ERR_CONCURRENCY_LIMIT, ERR_SHUTTING_DOWN, LaneState,
    MergeableLocal, PressureLevel, RpcError, WatchEvent,
};
use foreman_runtime::{BoxFuture, StaticPressureProbe};
use foreman_store::sidecar::{OwedFollowUp, PullFollowUp};
use foreman_store::test_support::{make_issue, make_pull, make_repo, starting_lane};
use foreman_store::{LaneRecord, Store};
use foreman_test_support::{AtomicClock, HANG_GUARD, MockUnixRpcServer, TestGitRepo, rpc_ok};
use foremand::admin::{handle_authority_grant, handle_authority_revoke};
use foremand::test_support::{
    MockIssue, MockPull, MockTrackerClient, RecordedCall, WhClient, seed_repo_catalog,
    test_daemon_config,
};
use foremand::{
    DaemonCore, DeltaCheckRun, DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder,
    ForemandDaemon, ForemandResult, HydratedRelations, InMemoryBrokerClient, MergePlanDecision,
    MergePlanEvaluator, MergePlanRequest, MirrorAuthProvider, SidecarEndpoints, TrackerDeltaClient,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Barrier, Semaphore, mpsc};
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};
use uuid::Uuid;

const NOW: i64 = 1_700_000_000;
const REPO: &str = "acme/app";
const PR: u64 = 7;
const SECRET: &str = "visual-qa-wakes";
const FOREMAN_APP: u64 = 1001;
const REVIEWER_APP: u64 = foremand::test_support::REVIEWER_APP_ID;
const QA_APP: u64 = 3001;
const CONFIG: &str = "contract: 2\nareas: [core]\nmerge:\n  auto: true\n  required_checks: [Pair review, Visual QA]\nvisual_qa:\n  scenario_dir: qa\n  ui_paths:\n    - paths: [ui/**]\n      recipes: [recipes/screen#header]\n  generated_acceptance:\n    - path: generated.json\n      recipes: [recipes/screen#header]\n";
const CLASSIFICATION: &str = "Visual QA classification";
const DELEGATION: &str = "\"delegation\"";
const ENABLE_AUTO_MERGE: &str = "enablePullRequestAutoMerge";
const DIRECT_MERGE: &str = "mergePullRequest";
const ARMING_READ: &str = "armingEvents:";
const LIVE_PULL_READ: &str = "closingIssuesReferences";
const GATED: &str = "[Pair review, Visual QA]";
const UNGATED: &str = "[Pair review]";
const GRANT_EXPIRES: i64 = NOW + 86_400;
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";

type Warnings = Arc<Mutex<Vec<(String, String)>>>;

struct ScheduledWakes(mpsc::UnboundedSender<i64>, Warnings);

#[derive(Default)]
struct WakeFields {
    message: String,
    due: Option<i64>,
    reason: String,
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
        if field.name() == "reason" {
            self.reason = format!("{value:?}");
        }
    }
}

impl Subscriber for ScheduledWakes {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        let qa = target.starts_with("foremand::ingress::visual_qa");
        metadata.is_event() && (qa || target == "foremand::core")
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
        } else if !fields.reason.is_empty() {
            let warning = (fields.message, fields.reason);
            self.1.lock().unwrap().push(warning);
        }
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

struct ChangedFiles(Vec<&'static str>, Arc<Mutex<Script>>);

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
        Box::pin(async {
            let held = self.1.lock().unwrap().held_catch_up.take();
            if let Some([hydrated, resumed]) = held {
                hydrated.open();
                resumed.opened().await;
            }
            Ok(HydratedRelations::complete(Vec::new()))
        })
    }

    fn fetch_pull_files<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<String>>>> {
        Box::pin(async {
            let together = self.1.lock().unwrap().rendezvous(FILE_LISTING);
            if let Some(all_asked) = together {
                all_asked.wait().await;
            }
            match self.1.lock().unwrap().broken_answer(FILE_LISTING) {
                Some(answer) => answer.map(|_| None),
                None => Ok(Some(self.0.iter().map(ToString::to_string).collect())),
            }
        })
    }

    fn fetch_pull_checks<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaCheckRun>>>> {
        Box::pin(async { Ok(self.1.lock().unwrap().pull_checks.clone()) })
    }
}

struct ScriptedMirrorAuth(Arc<Mutex<Script>>);

impl MirrorAuthProvider for ScriptedMirrorAuth {
    fn http_auth_for(
        &self,
        _: &RepoSlug,
        _: &str,
    ) -> BoxFuture<'_, ForemandResult<Option<GitHttpAuth>>> {
        Box::pin(async {
            let together = self.0.lock().unwrap().rendezvous(MIRROR_FETCH);
            if let Some(all_asked) = together {
                all_asked.wait().await;
            }
            Ok(None)
        })
    }
}

type DuringPlanning = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

#[derive(Clone, Default)]
struct ApproveMergePlan(Arc<Mutex<Option<DuringPlanning>>>);

impl MergePlanEvaluator for ApproveMergePlan {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> BoxFuture<'_, ForemandResult<MergePlanDecision>> {
        Box::pin(async move {
            let meanwhile = self.0.lock().unwrap().take();
            if let Some(meanwhile) = meanwhile {
                meanwhile().await;
            }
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

const FILE_LISTING: &str = "pull request file listing";
const MIRROR_FETCH: &str = "mirror fetch";

/// Every read that names `target` gets `answer`, or an HTTP 503 without one.
struct BrokenRead {
    target: &'static str,
    answer: Option<Value>,
    served: bool,
}

#[derive(Clone)]
struct Latch(Arc<Semaphore>);

impl Latch {
    fn closed() -> Self {
        Self(Arc::new(Semaphore::new(0)))
    }

    fn open(&self) {
        self.0.close();
    }

    fn is_open(&self) -> bool {
        self.0.is_closed()
    }

    async fn opened(&self) {
        assert!(self.0.acquire().await.is_err());
    }

    fn wait(&self) -> Option<BoxFuture<'static, ()>> {
        let latch = self.clone();
        Some(Box::pin(async move { latch.opened().await }))
    }
}

struct Rendezvous {
    after: Option<&'static str>,
    reads: Vec<&'static str>,
    all_asked: Arc<Barrier>,
}

struct ClockStep {
    during: &'static str,
    to: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Refusal {
    Enable,
    MergeOfCleanPull,
    EnableThenOutage,
}

struct Script {
    clock: Arc<AtomicClock>,
    clock_step: Option<ClockStep>,
    gate_after_review: Option<&'static str>,
    qa_refuses: Option<RpcError>,
    sidecar_answers: HashMap<&'static str, Value>,
    fork: Option<u64>,
    gate_calls_until_qa_stops: Option<usize>,
    already_clean: bool,
    arming_refusal: Option<Refusal>,
    pull_checks: Option<Vec<DeltaCheckRun>>,
    github_outage: Option<Outage>,
    broken_read: Option<BrokenRead>,
    rendezvous: Option<Rendezvous>,
    held_catch_up: Option<[Latch; 2]>,
    gate_answered: Option<Latch>,
    assessments: VecDeque<&'static str>,
    qa_feed: Vec<Value>,
    live: HashMap<String, Value>,
}

impl Script {
    fn new(clock: Arc<AtomicClock>, live: HashMap<String, Value>) -> Self {
        Self {
            clock,
            clock_step: None,
            gate_after_review: None,
            qa_refuses: None,
            sidecar_answers: HashMap::new(),
            fork: None,
            gate_calls_until_qa_stops: None,
            already_clean: false,
            arming_refusal: None,
            pull_checks: None,
            github_outage: None,
            broken_read: None,
            rendezvous: None,
            held_catch_up: None,
            gate_answered: None,
            assessments: VecDeque::new(),
            qa_feed: Vec::new(),
            live,
        }
    }

    fn step_clock(&mut self, call: &str) {
        if let Some(step) = self.clock_step.take_if(|step| call.contains(step.during)) {
            self.clock.set(step.to);
        }
    }

    fn answer_gate_call(&mut self, op: &str) -> Result<(), RpcError> {
        if let Some(left) = &mut self.gate_calls_until_qa_stops {
            *left = left
                .checked_sub(1)
                .ok_or_else(|| qa_restarting().unwrap())?;
        }
        self.step_clock(op);
        Ok(())
    }

    fn rendezvous(&mut self, read: &str) -> Option<Arc<Barrier>> {
        let rendezvous = self.rendezvous.as_mut()?;
        if let Some(earlier) = rendezvous.after {
            rendezvous.after = Some(earlier).filter(|earlier| !read.contains(earlier));
            return None;
        }
        let mut reads = rendezvous.reads.iter();
        let asked = reads.position(|target| read.contains(target))?;
        rendezvous.reads.swap_remove(asked);
        Some(rendezvous.all_asked.clone())
    }

    fn refusal_of(&mut self, mutation: &str) -> Option<GitHubError> {
        let enables = mutation.contains(ENABLE_AUTO_MERGE);
        let clean = self.already_clean || self.arming_refusal == Some(Refusal::MergeOfCleanPull);
        let (kind, message) = if enables && clean {
            ("UNPROCESSABLE", "Pull request is in clean status")
        } else {
            self.arming_refusal?;
            ("FORBIDDEN", "Resource not accessible by integration")
        };
        if self.arming_refusal == Some(Refusal::EnableThenOutage) {
            self.broken_read = Some(BrokenRead {
                target: LIVE_PULL_READ,
                answer: None,
                served: false,
            });
        }
        let path = if enables {
            ENABLE_AUTO_MERGE
        } else {
            DIRECT_MERGE
        };
        let errors = json!([{"type": kind, "message": message, "path": [path]}]);
        let errors = serde_json::from_value(errors).unwrap();
        Some(GitHubError::GraphQl { errors })
    }

    fn broken_answer(&mut self, read: &str) -> Option<ForemandResult<Value>> {
        let broken = self.broken_read.as_mut()?;
        if !read.contains(broken.target) {
            return None;
        }
        broken.served = true;
        Some(broken.answer.clone().ok_or_else(|| {
            let message = "scripted outage".into();
            let (status, body) = (503, None);
            GitHubError::Api {
                status,
                message,
                body,
            }
            .into()
        }))
    }
}

struct Rig {
    daemon: ForemandDaemon,
    github: Arc<MockTrackerClient>,
    clock: Arc<AtomicClock>,
    script: Arc<Mutex<Script>>,
    planner: ApproveMergePlan,
    scheduled: mpsc::UnboundedReceiver<i64>,
    assessed: mpsc::UnboundedReceiver<Value>,
    changed_files: Vec<&'static str>,
    sockets: [PathBuf; 2],
    base: String,
    heads: [String; 2],
    warnings: Warnings,
}

fn with_rig<F: Future<Output = ()>>(changed_file: &'static str, test: impl FnOnce(Rig) -> F) {
    with_changes(vec![changed_file], test);
}

struct Origin {
    repo: TestGitRepo,
    pin: String,
    base: String,
    heads: [String; 2],
}

impl Origin {
    fn create() -> Self {
        let repo = TestGitRepo::named("acme", "app");
        let pin = repo.commit_file("recipe.txt", b"reviewed recipe", "recipe");
        let base = repo.commit_file("ui/header.ts", b"base", "base");
        let heads = [b"one", b"two"].map(|text| repo.commit_file("ui/header.ts", text, "pull"));
        repo.push_ref("main");
        Self {
            repo,
            pin,
            base,
            heads,
        }
    }
}

fn with_changes<F: Future<Output = ()>>(
    changed_files: Vec<&'static str>,
    test: impl FnOnce(Rig) -> F,
) {
    with_host_at(&Origin::create(), false, changed_files, test);
}

fn with_changes_at<F: Future<Output = ()>>(
    origin: &Origin,
    changed_files: Vec<&'static str>,
    test: impl FnOnce(Rig) -> F,
) {
    with_host_at(origin, false, changed_files, test);
}

fn with_host_at<F: Future<Output = ()>>(
    origin: &Origin,
    pr_only: bool,
    changed_files: Vec<&'static str>,
    test: impl FnOnce(Rig) -> F,
) {
    let (log, scheduled) = mpsc::unbounded_channel();
    let warnings = Warnings::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (pin, base, heads) = (
        origin.pin.clone(),
        origin.base.clone(),
        origin.heads.clone(),
    );

    let tmp = TempDir::new().unwrap();
    let mut config = test_daemon_config(tmp.path(), Some(SECRET));
    config.disable_auto_merge = pr_only;
    std::fs::create_dir_all(&config.mirrors_root).unwrap();
    let github = Arc::new(MockTrackerClient::new(1));
    let clock = AtomicClock::arc(NOW);
    let script = Arc::new(Mutex::new(Script::new(clock.clone(), ui_evidence(&base))));
    serve_github(&github, &script, &pin);
    let (send, assessed) = mpsc::unbounded_channel();
    let qa = serve_qa(&github, &script, send);
    let mirrors = config.mirrors_root.canonicalize().unwrap();
    let answers = script.clone();
    let diag = MockUnixRpcServer::start("diag.sock", move |op, _| match op {
        _ if answers.lock().unwrap().sidecar_answers.contains_key(op) => {
            Ok(answers.lock().unwrap().sidecar_answers[op].clone())
        }
        "diag.ping" => Ok(json!({"status": "ok", "mirror_root": mirrors})),
        _ => Ok(json!([])),
    });
    let sockets = [qa.socket_path.clone(), diag.socket_path.clone()];
    let planner = ApproveMergePlan::default();
    let builder = ForemandBuilder::new(config)
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_sidecar_endpoints(SidecarEndpoints {
            qa_founder: qa.socket_path.clone(),
            diag: diag.socket_path.clone(),
            ..SidecarEndpoints::in_dir(tmp.path())
        })
        .assume_no_workflow_changes()
        .with_clock(clock.clone())
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Critical,
        )))
        .with_delta_client(Arc::new(ChangedFiles(
            changed_files.clone(),
            script.clone(),
        )))
        .with_mirror_auth(Arc::new(ScriptedMirrorAuth(script.clone())))
        .with_tracker_write(github.clone())
        .with_merge_planner(Arc::new(planner.clone()));
    tracing::subscriber::with_default(ScheduledWakes(log, warnings.clone()), || {
        runtime.block_on(async {
            let daemon = builder.start().await.unwrap();
            finish_boot_wakes_before_any_repo_exists(&daemon).await;
            let mut repo = make_repo(REPO);
            repo.checkout_path = Some(origin.repo.origin_url().into());
            repo.config_yaml = Some(CONFIG.into());
            repo.default_sha = Some(base.clone());
            daemon.core().store.upsert_repo(repo).await.unwrap();
            seed_repo_catalog(daemon.core(), REPO, "main", Some(CONFIG));
            test(Rig {
                daemon,
                github,
                clock,
                script,
                planner,
                scheduled,
                assessed,
                changed_files,
                sockets,
                base,
                heads,
                warnings,
            })
            .await;
        });
    });
}

async fn finish_boot_wakes_before_any_repo_exists(daemon: &ForemandDaemon) {
    daemon.trigger_watch_tick().await.unwrap();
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
        (
            format!("/repos/{REPO}/git/blobs/{}", "a".repeat(40)),
            json!({"encoding": "base64", "size": scenario.len(), "sha": "a".repeat(40),
                "content": base64::engine::general_purpose::STANDARD.encode(&scenario)}),
        ),
    ])
}

fn add_file(live: &mut HashMap<String, Value>, directory: &str, name: &str, text: &str) {
    let oid = &sha256_hex(text.as_bytes())[..40];
    let entries = live.get_mut(directory).unwrap()["entries"].as_array_mut();
    let entry = json!({"name": name, "oid": oid, "size": text.len(), "mode": 0o100644});
    entries.unwrap().push(entry);
    let content = base64::engine::general_purpose::STANDARD.encode(text);
    let blob = json!({"encoding": "base64", "size": text.len(), "sha": oid, "content": content});
    live.insert(format!("/repos/{REPO}/git/blobs/{oid}"), blob);
}

fn read_text(call: &RecordedCall) -> Option<String> {
    match call {
        RecordedCall::RestGet(path) => Some(path.clone()),
        RecordedCall::GraphqlQuery(query, vars) => Some(format!("{query} {vars}")),
        _ => None,
    }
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
        if let RecordedCall::GraphqlMutation { query, .. } = call {
            return script.refusal_of(query).map(|refusal| Err(refusal.into()));
        }
        let read = read_text(call)?;
        if let Some(answer) = script.broken_answer(&read) {
            return Some(answer);
        }
        if let Some(outage) = &script.github_outage {
            return Some(Err(outage().into()));
        }
        let object = |key: &Value| script.live.get(key.as_str().unwrap()).cloned();
        match call {
            RecordedCall::RestGet(path) => script.live.get(path).cloned().map(Ok),
            RecordedCall::GraphqlQuery(query, vars) => {
                let object = if query.contains("VisualQaHeadRepository") {
                    let forked = script.fork.is_some_and(|pr| vars["pr"] == pr);
                    let owner = if forked { "acme/fork" } else { REPO };
                    let head = json!({"headRepository": {"nameWithOwner": owner}});
                    return Some(Ok(json!({"repository": {"pullRequest": head}})));
                } else if query.contains("VisualQaScenarios") {
                    let paths = vars.as_object().unwrap().iter();
                    let entries: serde_json::Map<_, _> = paths
                        .filter_map(|(name, key)| {
                            let index = name.strip_prefix("path")?;
                            Some((format!("entry{index}"), json!(object(key))))
                        })
                        .collect();
                    return Some(Ok(json!({"repository": entries})));
                } else if query.contains("VisualQaTree") {
                    json!(object(&vars["expr"]))
                } else if query.contains("VisualQaMerge") {
                    json!(object(&json!(merge_key(vars["sha"].as_str().unwrap()))))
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
        _ if script.lock().unwrap().sidecar_answers.contains_key(op) => {
            Ok(script.lock().unwrap().sidecar_answers[op].clone())
        }
        "qa.watch_events" => Ok(json!(script.lock().unwrap().qa_feed)),
        "qa.ping" => match script.lock().unwrap().qa_refuses.clone() {
            Some(refusal) => Err(refusal),
            None => Ok(json!({"app_identities": {
                "foreman_app_id": FOREMAN_APP, "qa_app_id": QA_APP, "reviewer_app_id": REVIEWER_APP,
            }})),
        },
        "qa.assess" => {
            let outcome = script.lock().unwrap().assessments.pop_front();
            assessed.send(params.clone()).unwrap();
            match outcome {
                Some(code) => Err(RpcError::new(code, "scripted")),
                None => Ok(json!({"verdict": "passed"})),
            }
        }
        "qa.gate" => {
            let gate_after_review = {
                let mut script = script.lock().unwrap();
                script.answer_gate_call(op)?;
                script.gate_after_review
            };
            let withheld = {
                let checks = &github.state().check_runs;
                let mut newest_first = checks.iter().rev();
                let latest = newest_first.find(|check| check["name"] == CLASSIFICATION);
                latest.is_some_and(|check| {
                    let text = check["output"]["text"].as_str().unwrap();
                    text.contains(r#""classification":"unknown""#) && !text.contains(DELEGATION)
                })
            };
            let (conclusion, reason) = match gate_after_review {
                Some(reason) => ("failure", reason),
                None if withheld => ("action_required", "visual_classification_unknown"),
                None => ("success", "delegated_acceptance_only"),
            };
            let head = params["head_sha"].as_str().unwrap();
            let gate = gate_check(9_000, head, conclusion, reason);
            github.state().check_runs.push(gate);
            if let Some(answered) = &script.lock().unwrap().gate_answered {
                answered.open();
            }
            Ok(json!({"evaluation": {"conclusion": conclusion}, "gate_check_run_id": 9_000}))
        }
        "qa.revoke_non_ui_gate" => {
            script.lock().unwrap().answer_gate_call(op)?;
            for check in &mut github.state().check_runs {
                if check["app"]["id"] == QA_APP && check["head_sha"] == params["head_sha"] {
                    check["conclusion"] = json!("action_required");
                }
            }
            Ok(json!({"gate_check_run_id": null}))
        }
        _ => Err(RpcError::new("unknown_op", op)),
    })
}

fn quota_exhausted_until(reset: i64) -> Option<Outage> {
    Some(Box::new(move || GitHubError::RateLimited {
        bucket: RateLimitBucket::Core,
        priority: Priority::Critical,
        retry_at: chrono::DateTime::from_timestamp(reset, 0).unwrap(),
        reason: RateLimitReason::PrimaryExhausted,
    }))
}

fn qa_restarting() -> Option<RpcError> {
    Some(RpcError::new("unavailable", "qa daemon is restarting"))
}

fn merge_key(sha: &str) -> String {
    format!("merge:{sha}")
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
        let changed: Vec<_> = self
            .changed_files
            .iter()
            .map(|path| json!({"filename": path, "status": "modified"}))
            .collect();
        let mut github = self.github.state();
        github.compare_responses.insert(
            format!("{}...{head}", self.base),
            json!({"status": "ahead", "total_commits": 1,
                "files": changed}),
        );
        drop(github);
        if approved {
            self.approve(head);
        }
    }

    fn move_live_pull(&self, head: &str, approved: bool) {
        self.publish_head(head, approved);
        let moved = |pull: &mut Value| pull["headRefOid"] = json!(head);
        self.github.update_pull(REPO, PR, moved);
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

    async fn deliver_approval(&self, event: &str, head: &str) {
        let review = self.approve(head);
        if event == "check_run" {
            return self.deliver_review(review).await;
        }
        self.report_approval_to_sync(&review);
        let suite = json!({"head_sha": head, "pull_requests": [{"number": PR}]});
        self.deliver(event, json!({"action": "completed", "check_suite": suite}))
            .await;
    }

    fn report_approval_to_sync(&self, review: &Value) {
        self.script.lock().unwrap().pull_checks = Some(vec![DeltaCheckRun {
            name: "Pair review".into(),
            state: "SUCCESS".into(),
            issuer: Some("pair".into()),
            id: review["id"].as_u64(),
            app_id: Some(REVIEWER_APP),
        }]);
    }

    async fn require_checks(&self, required: &str) {
        let store = &self.daemon.core().store;
        let mut repo = store.get_repo(REPO).await.unwrap().unwrap();
        repo.config_yaml = Some(CONFIG.replace(GATED, required));
        store.upsert_repo(repo).await.unwrap();
    }

    async fn sync(&self) {
        let syncer = self.daemon.delta_syncer().unwrap();
        let ctx = self.daemon.sync_context().unwrap();
        syncer.sync_repo(ctx, REPO).await.unwrap();
    }

    async fn lane_state(&self, attempt: &str) -> LaneState {
        let store = &self.daemon.core().store;
        store.get_lane(attempt).await.unwrap().unwrap().state
    }

    async fn deliver(&self, event: &str, mut body: Value) {
        body["repository"] = json!({"full_name": REPO});
        let client = WhClient::new(self.daemon.webhook_addr().unwrap(), Some(SECRET));
        client.ok(event, &Uuid::new_v4().to_string(), body).await;
    }

    async fn deliver_pull(&self, action: &str, head: &str) {
        self.deliver_changed_pull(action, head, json!({})).await;
    }

    async fn deliver_changed_pull(&self, action: &str, head: &str, changed: Value) {
        let state = if action == "closed" { "closed" } else { "open" };
        let mut pull = json!({
            "number": PR, "state": state, "merged": false, "draft": false, "body": "Closes #7",
            "head": {"sha": head, "ref": "feat/7-ui"}, "base": {"sha": self.base, "ref": "main"},
        });
        for (field, value) in changed.as_object().unwrap() {
            pull[field] = value.clone();
        }
        self.deliver(
            "pull_request",
            json!({"action": action, "pull_request": pull}),
        )
        .await;
    }

    fn answer_only_together(&self, after: Option<&'static str>, reads: &[&'static str]) {
        self.script.lock().unwrap().rendezvous = Some(Rendezvous {
            after,
            reads: reads.to_vec(),
            all_asked: Arc::new(Barrier::new(reads.len())),
        });
        let script = self.script.clone();
        self.github.delay_answers(move |call| {
            let all_asked = script.lock().unwrap().rendezvous(&read_text(call)?)?;
            Some(Box::pin(async move {
                all_asked.wait().await;
            }))
        });
    }

    async fn assert_answered_together(&self, case: &str, delivery: impl Future<Output = ()>) {
        let delivered = tokio::time::timeout(HANG_GUARD, delivery).await;
        delivered.unwrap_or_else(|_| panic!("{case}: one of them waited for the other"));
        let left = self.script.lock().unwrap().rendezvous.take().unwrap().reads;
        assert!(left.is_empty(), "{case}: never asked for {left:?}");
    }

    fn break_read(&self, target: &'static str, answer: Option<Value>) {
        self.script.lock().unwrap().broken_read = Some(BrokenRead {
            target,
            answer,
            served: false,
        });
    }

    fn repair_read(&self, case: &str) {
        let broken = self.script.lock().unwrap().broken_read.take().unwrap();
        assert!(broken.served, "{case}: the pass never made this read");
    }

    /// Makes `sha` a default-branch commit that merged `pull`, or that no pull request merged as.
    fn publish_merge(&self, sha: &str, parent: &str, pull: Option<u64>) {
        let merged_as = |number: u64, base: &str, oid: &str| {
            json!({"number": number, "merged": true, "baseRefName": base, "mergeCommit": {"oid": oid},
                "closingIssuesReferences": {"nodes": []}})
        };
        let mut pulls = vec![
            json!({"number": 1, "merged": false}),
            merged_as(2, "release", sha),
            merged_as(3, "main", parent),
        ];
        pulls.extend(pull.map(|number| merged_as(number, "main", sha)));
        let commit = json!({
            "parents": {"nodes": [{"oid": parent}]},
            "associatedPullRequests": {"pageInfo": {"hasNextPage": false}, "nodes": pulls},
        });
        self.script
            .lock()
            .unwrap()
            .live
            .insert(merge_key(sha), commit);
    }

    async fn push(&self, sha: &str) {
        self.deliver("push", json!({"ref": "refs/heads/main", "after": sha}))
            .await;
    }

    async fn deliver_merge(&self, sha: &str) {
        let merged = json!({
            "number": PR, "state": "closed", "merged": true, "merge_commit_sha": sha,
            "draft": false, "body": "", "head": {"sha": self.heads[1], "ref": "feat/7-ui"},
            "base": {"sha": self.base, "ref": "main"},
        });
        let body = json!({"action": "closed", "pull_request": merged});
        self.deliver("pull_request", body).await;
    }

    fn merge_lookups(&self) -> usize {
        let calls = self.github.calls();
        let lookup = |call: &&RecordedCall| matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaMerge"));
        calls.iter().filter(lookup).count()
    }

    fn checks(&self, name: &str) -> Vec<Value> {
        let mut checks = self.github.state().check_runs.clone();
        checks.retain(|check| check["name"] == name);
        checks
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

    async fn events<T>(&self, pick: impl Fn(WatchEvent) -> Option<T>) -> Vec<T> {
        let store = &self.daemon.core().store;
        let rows = store.query_events_since(Some(REPO), 0, 100).await.unwrap();
        rows.iter()
            .filter_map(|row| pick(serde_json::from_str(&row.payload_json).unwrap()))
            .collect()
    }

    /// Saves the first watch state, so that later events are announced. That sync runs without the
    /// Visual QA policy, or it would also schedule a default-branch lookup.
    async fn start_watching(&mut self) {
        let store = &self.daemon.core().store;
        let configured = store.get_repo(REPO).await.unwrap().unwrap();
        let mut plain = configured.clone();
        plain.config_yaml = Some("contract: 2\nareas: [core]\n".into());
        store.upsert_repo(plain).await.unwrap();
        self.sync().await;
        let mut synced = store.get_repo(REPO).await.unwrap().unwrap();
        synced.config_yaml = configured.config_yaml;
        store.upsert_repo(synced).await.unwrap();
        self.daemon.trigger_watch_tick().await.unwrap();
        assert!(self.scheduled.try_recv().is_err());
    }

    async fn store_passed_check(&self, name: &str) {
        let store = &self.daemon.core().store;
        let mut pull = store.get_pull(REPO, PR).await.unwrap().unwrap();
        pull.checks_json =
            json!([{"name": name, "state": "SUCCESS", "app_id": REVIEWER_APP}]).to_string();
        store.upsert_pull(pull).await.unwrap();
    }

    /// The head and reason of every `visual_qa_held`.
    async fn holds(&self) -> Vec<(String, String)> {
        self.events(|event| match event {
            WatchEvent::VisualQaHeld {
                pr_number: PR,
                head_sha,
                reason,
                ..
            } => Some((head_sha, reason)),
            _ => None,
        })
        .await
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
        rig.script.lock().unwrap().qa_refuses = qa_restarting();
        rig.deliver_pull("opened", &head).await;
        assert_eq!(rig.next_due().await, 15);
        rig.tick_after(15).await;
        assert_eq!(rig.next_due().await, 30);
        let reset = rig.clock.get() + 30 + 200;
        rig.script.lock().unwrap().qa_refuses =
            Some(RpcError::with_retry_at("rate_limited", "quota", reset));
        rig.tick_after(30).await;
        assert_eq!(rig.next_due().await, 200);

        let reset = rig.clock.get() + 200 + 400;
        {
            let mut script = rig.script.lock().unwrap();
            script.qa_refuses = None;
            script.github_outage = quota_exhausted_until(reset);
        }
        rig.tick_after(200).await;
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
fn each_head_that_waits_for_a_sidecar_is_held_once_per_reason() {
    const QAD_GONE: &str = "foreman-qad is unreachable";
    const QAD_UNKNOWN: &str = "foreman-qad answered with a state that foremand does not know";
    const DIAGD_GONE: &str = "foreman-diagd is unreachable";
    const DIAGD_UNKNOWN: &str = "foreman-diagd answered with a state that foremand does not know";
    let refuses = |code: &'static str| Some(RpcError::new(code, "scripted"));
    let apps = json!({
        "foreman_app_id": FOREMAN_APP, "qa_app_id": QA_APP, "reviewer_app_id": REVIEWER_APP,
    });
    let dreaming = [
        (
            "qa.ping",
            json!({"status": "dreaming", "app_identities": apps}),
        ),
        (
            "diag.ping",
            json!({"status": "dreaming", "mirror_root": "/elsewhere"}),
        ),
    ];
    let unsynced = vec![
        (
            "diag.ping",
            json!({"status": "ok", "mirror_root": "/elsewhere"}),
        ),
        (
            "diag.sync_mirror",
            json!({"synced": true, "already_present": true}),
        ),
    ];
    let [qad_dreams, diagd_dreams] = dreaming.map(|answer| vec![answer]);
    for (case, refusal, gone, answers, reason) in [
        ("restarting", refuses("unavailable"), None, vec![], QAD_GONE),
        ("unknown", refuses("hibernating"), None, vec![], QAD_UNKNOWN),
        ("no QA socket", None, Some(0), vec![], QAD_GONE),
        ("no diagnostic socket", None, Some(1), vec![], DIAGD_GONE),
        ("QA status", None, None, qad_dreams, QAD_UNKNOWN),
        ("diagnostic status", None, None, diagd_dreams, DIAGD_UNKNOWN),
        ("mirror answer", None, None, unsynced, DIAGD_UNKNOWN),
    ] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            rig.start_watching().await;
            rig.script.lock().unwrap().qa_refuses = refusal.clone();
            rig.script.lock().unwrap().sidecar_answers = answers.into_iter().collect();
            if let Some(index) = gone {
                let socket: &PathBuf = &rig.sockets[index];
                std::fs::rename(socket, socket.with_extension("away")).unwrap();
            }
            let mut expected = Vec::new();
            for (head, action) in rig.heads.clone().iter().zip(["opened", "synchronize"]) {
                rig.publish_head(head, true);
                rig.deliver_pull(action, head).await;
                expected.push((head.clone(), reason.to_owned()));
                for _ in 0..3 {
                    let delay = rig.next_due().await;
                    rig.tick_after(delay).await;
                    assert_eq!(rig.holds().await, expected, "{case}");
                }
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_fork_is_not_held_while_foreman_qad_is_unreachable() {
    const FORK: u64 = 8;
    with_rig("ui/header.ts", async |mut rig: Rig| {
        rig.start_watching().await;
        let [head, fork_head] = rig.heads.clone();
        rig.publish_head(&fork_head, true);
        {
            let mut script = rig.script.lock().unwrap();
            script.qa_refuses = qa_restarting();
            script.fork = Some(FORK);
            let live = script.live[&format!("/repos/{REPO}/pulls/{PR}")].clone();
            let path = format!("/repos/{REPO}/pulls/{FORK}");
            script.live.insert(path, live);
        }
        rig.publish_head(&head, true);
        let fork = json!({"number": FORK, "head": {"sha": fork_head, "ref": "fork"}});
        rig.deliver_changed_pull("opened", &fork_head, fork).await;
        assert_eq!(rig.next_due().await, 15);
        rig.deliver_pull("opened", &head).await;
        assert_eq!(rig.next_due().await, 15);
        for _ in 0..2 {
            rig.tick_after(60).await;
        }
        let held = |event| match event {
            WatchEvent::VisualQaHeld { pr_number, .. } => Some(pr_number),
            _ => None,
        };
        assert_eq!(rig.events(held).await, [PR]);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn an_unknown_gate_answer_holds_the_head_once_and_charges_no_attempt() {
    with_rig("docs/readme.md", async |mut rig: Rig| {
        rig.start_watching().await;
        let unknown_gate = json!({"evaluation": {"conclusion": "dreaming"}});
        rig.script.lock().unwrap().sidecar_answers = HashMap::from([("qa.gate", unknown_gate)]);
        let head = rig.heads[0].clone();
        rig.publish_head(&head, true);
        rig.deliver_pull("opened", &head).await;
        let unknown = "foreman-qad answered with a state that foremand does not know";
        for _ in 0..3 {
            let delay = rig.next_due().await;
            assert_eq!(rig.holds().await, [(head.clone(), unknown.to_owned())]);
            rig.tick_after(delay).await;
        }
        rig.script.lock().unwrap().sidecar_answers.clear();
        let delay = rig.next_due().await;
        rig.tick_after(delay).await;
        assert!(rig.scheduled.try_recv().is_err());
        assert_eq!(rig.holds().await.len(), 1);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_head_that_already_passed_the_gate_does_not_wait_for_an_unreachable_sidecar() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        rig.start_watching().await;
        let head = rig.heads[0].clone();
        rig.publish_head(&head, true);
        rig.deliver_pull("opened", &head).await;
        assert_eq!(rig.assessment().await["head_sha"], head);
        rig.store_passed_check("Visual QA").await;
        rig.script.lock().unwrap().qa_refuses = qa_restarting();
        rig.deliver_pull("reopened", &head).await;
        assert_eq!(rig.next_due().await, 15);
        rig.tick_after(0).await;
        assert!(rig.holds().await.is_empty());
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn the_last_failed_attempt_is_announced_once_and_releases_the_gate_that_waited_for_it() {
    for (code, attempts, reason) in [
        (
            "qa_error",
            6,
            "every Visual QA attempt failed and no further attempt will start for this revision",
        ),
        (
            "invalid_params",
            1,
            "foreman-qad refused the assessment and no further attempt will start for this revision",
        ),
    ] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            rig.start_watching().await;
            rig.tick_after(0).await;
            rig.script.lock().unwrap().assessments = vec![code; attempts].into();
            let head = rig.heads[0].clone();
            rig.publish_head(&head, true);
            rig.deliver_pull("opened", &head).await;
            let gates = |event| match event {
                WatchEvent::AcceptanceGateHeld { reasons, .. } => Some(reasons),
                _ => None,
            };
            for attempt in 1..attempts {
                assert_eq!(rig.assessment().await["head_sha"], head);
                let delay = rig.next_due().await;
                assert_eq!(delay, 60 << (attempt - 1), "{code}");
                if attempt == 1 {
                    rig.store_passed_check("Pair review").await;
                    rig.script.lock().unwrap().qa_feed.push(json!({
                        "id": Uuid::new_v4(), "repo": REPO, "pr": PR, "head_sha": head,
                        "ts_unix": NOW, "state": "gate", "conclusion": "failure",
                        "reasons": ["evidence_readback_unverified"],
                    }));
                }
                rig.tick_after(0).await;
                assert!(rig.holds().await.is_empty(), "{code}: {attempt}");
                assert!(rig.events(gates).await.is_empty(), "{code}: {attempt}");
                rig.tick_after(delay).await;
            }
            assert_eq!(rig.assessment().await["head_sha"], head);
            let expected = [(head.clone(), reason.to_owned())];
            let announced = async {
                while rig.holds().await.is_empty() {
                    rig.tick_after(0).await;
                }
            };
            tokio::time::timeout(HANG_GUARD, announced)
                .await
                .unwrap_or_else(|_| panic!("{code}: the last attempt was not announced"));
            let released = usize::from(attempts > 1);
            for _ in 0..2 {
                rig.tick_after(3_600).await;
                rig.assert_no_attempt_since_tick(code);
                assert_eq!(rig.holds().await, expected, "{code}");
                assert_eq!(rig.events(gates).await.len(), released, "{code}");
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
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
                rig.script.lock().unwrap().qa_refuses = qa_restarting();
                rig.deliver_review(review).await;
                assert_eq!(rig.next_due().await, 15, "{call}");
                rig.script.lock().unwrap().qa_refuses = None;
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

/// Lets `rig` delegate the acceptance of the pull request's first head, and returns its lane.
async fn delegate_acceptance(rig: &Rig) -> String {
    let action = AuthorityAction::AcceptanceChange;
    let attempt = propose_acceptance(rig, action, LaneState::Running).await;
    let grant = serde_json::from_value(acceptance_grant(action)).unwrap();
    handle_authority_grant(rig.daemon.core(), grant)
        .await
        .unwrap();
    attempt
}

fn acceptance_subject(action: AuthorityAction) -> u64 {
    match action {
        AuthorityAction::DesignApproval => PR,
        _ => PR + 100,
    }
}

fn acceptance_grant(action: AuthorityAction) -> Value {
    json!({
        "repo": REPO, "id": "acceptance", "allow": [action],
        "expires": foreman_store::format_rfc3339_utc(GRANT_EXPIRES),
        "subjects": [acceptance_subject(action)],
    })
}

async fn propose_acceptance(rig: &Rig, action: AuthorityAction, lane: LaneState) -> String {
    let issue = PR + 100;
    let head = rig.heads[0].clone();
    let refreshed = foreman_store::format_rfc3339_utc(NOW);
    let mut item = make_issue(REPO, issue, "open");
    item.issue_type = Some("Task".into());
    let design = if action == AuthorityAction::DesignApproval {
        item.labels.push("spec: ready".into());
        format!("design:\n  for: {PR}\n")
    } else {
        String::new()
    };
    item.body = format!(
        "## Goal\nShip\n\n## Done when\n- [ ] Passes\n\n## Out of scope\nNone\n\n## Choices made\nDirect\n\n## Foreman\n```yaml\n{design}lane:\n  base: {}\n  refreshed_at: {refreshed}\n  touches: [src/a.rs]\n```\n",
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
    let attempt = insert_lane(rig, 1, lane).await;
    let mut pull = make_pull(REPO, PR, &head, &rig.base);
    pull.branch = branch;
    pull.closing_issues = vec![issue];
    core.store.upsert_pull(pull).await.unwrap();
    attempt
}

async fn insert_lane(rig: &Rig, number: u32, state: LaneState) -> String {
    let attempt = Uuid::new_v4().to_string();
    let lane = LaneRecord {
        state,
        pr_number: Some(PR),
        ..starting_lane(&attempt, REPO, PR + 100, number)
    };
    rig.daemon.core().store.insert_lane(lane).await.unwrap();
    attempt
}

#[test]
fn a_retried_visual_qa_pass_arms_or_merges_only_outside_pr_only_mode() {
    let origin = Origin::create();
    for (pr_only, clean) in [(false, false), (false, true), (true, false), (true, true)] {
        let changed = vec!["recipes/screen/checks.json"];
        with_host_at(&origin, pr_only, changed, async |mut rig: Rig| {
            let case = format!("PR-only {pr_only}, clean {clean}");
            let head = rig.heads[0].clone();
            let attempt = delegate_acceptance(&rig).await;
            rig.publish_head(&head, true);
            {
                let mut script = rig.script.lock().unwrap();
                script.already_clean = clean;
                script.qa_refuses = qa_restarting();
            }
            let review = rig.github.state().check_runs[0].clone();
            rig.deliver_review(review.clone()).await;
            assert_eq!(rig.next_due().await, 15, "{case}");
            assert_eq!(rig.lane_state(&attempt).await, LaneState::Running, "{case}");
            assert!(rig.checks("Visual QA").is_empty(), "{case}");
            assert_eq!(rig.mutations(ENABLE_AUTO_MERGE), 0, "{case}");

            rig.script.lock().unwrap().qa_refuses = None;
            rig.tick_after(15).await;
            let gate = rig.checks("Visual QA").pop().unwrap();
            assert_eq!(gate["conclusion"], "success", "{case}");
            let merges = usize::from(clean && !pr_only);
            assert_eq!(
                (
                    rig.mutations(ENABLE_AUTO_MERGE),
                    rig.mutations(DIRECT_MERGE)
                ),
                (usize::from(!pr_only), merges),
                "{case}"
            );
            if pr_only {
                rig.deliver_review(review).await;
                rig.sync().await;
                assert_eq!(rig.mutations(ENABLE_AUTO_MERGE), 0, "{case}");
                assert_eq!(rig.mutations(DIRECT_MERGE), 0, "{case}");
                assert_eq!(rig.lane_state(&attempt).await, LaneState::Running, "{case}");
            } else {
                assert_eq!(
                    rig.lane_state(&attempt).await,
                    LaneState::ParkedArmed,
                    "{case}"
                );
                let pull = rig
                    .daemon
                    .core()
                    .store
                    .get_pull(REPO, PR)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(pull.auto_merge, !clean, "{case}");
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_review_delivery_makes_its_independent_github_reads_at_once() {
    const CONFIG_READ: &str = ":.github/foreman.yml";
    let armed = Some(ARMING_READ);
    for (event, required, after, reads) in [
        ("check_run", GATED, None, ["?filter=all", CONFIG_READ]),
        ("check_run", GATED, None, ["/compare/", FILE_LISTING]),
        (
            "check_run",
            GATED,
            None,
            ["VisualQaHeadRepository", LIVE_PULL_READ],
        ),
        ("check_run", GATED, armed, [CONFIG_READ, "/compare/"]),
        ("check_run", UNGATED, None, [ARMING_READ, "/compare/"]),
        ("check_suite", UNGATED, None, [ARMING_READ, "/compare/"]),
    ] {
        with_rig("recipes/screen/checks.json", async |rig: Rig| {
            let case = format!("{event}, required {required}: {reads:?} after {after:?}");
            let head = rig.heads[0].clone();
            let attempt = delegate_acceptance(&rig).await;
            rig.require_checks(required).await;
            rig.publish_head(&head, false);

            rig.answer_only_together(after, &reads);
            rig.assert_answered_together(&case, rig.deliver_approval(event, &head))
                .await;
            let gate = &rig.checks("Visual QA")[0];
            assert_eq!(gate["conclusion"], "success", "{case}");
            assert!(rig.is_armed().await, "{case}");
            assert_eq!(rig.lane_state(&attempt).await, LaneState::ParkedArmed);
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

async fn execute(store: &Store, sql: String) {
    let write = store.write_tx(move |tx| {
        tx.execute(&sql, [])?;
        Ok(())
    });
    write.await.unwrap();
}

async fn refuse_ledger(store: &Store, follow_ups_starting: &str) {
    let refused = format!(
        "CREATE TRIGGER IF NOT EXISTS refuse_ledger BEFORE UPDATE ON repo_watch_state
         WHEN NEW.state_json LIKE '%\"follow_ups\":{follow_ups_starting}%'
         BEGIN SELECT RAISE(ABORT, 'injected write failure'); END"
    );
    execute(store, refused).await;
}

async fn accept_ledger(store: &Store) {
    execute(store, "DROP TRIGGER IF EXISTS refuse_ledger".into()).await;
}

fn is_arming_read(call: &RecordedCall) -> bool {
    read_text(call).is_some_and(|read| read.contains(ARMING_READ))
}

#[test]
fn a_required_visual_qa_gate_passes_before_the_pull_is_armed_once() {
    for event in ["check_run", "check_suite"] {
        with_rig("recipes/screen/checks.json", async |rig: Rig| {
            let head = rig.heads[0].clone();
            let attempt = delegate_acceptance(&rig).await;
            rig.publish_head(&head, false);
            rig.github.clear();
            rig.deliver_approval(event, &head).await;

            let calls = rig.github.calls();
            let classified = calls.iter().position(writes_delegation).unwrap();
            let arming = calls.iter().position(is_arming_read).unwrap();
            assert!(classified < arming, "{event}: {calls:?}");
            let attempts = calls.iter().filter(|call| is_arming_read(call)).count();
            assert_eq!(attempts, 1, "{event}");
            assert_eq!(rig.mutations(ENABLE_AUTO_MERGE), 1, "{event}");
            assert_eq!(rig.lane_state(&attempt).await, LaneState::ParkedArmed);
            rig.assert_owed_arms(0, event).await;
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn an_arm_that_a_catch_up_takes_is_neither_repeated_nor_lost() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Taken {
        BeforeTheGate,
        SeeingTheGate,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fails {
        Nothing,
        ArmingRead,
        StoringTheArm,
        RemovingTheArm,
    }
    use Fails::{ArmingRead, Nothing, RemovingTheArm, StoringTheArm};
    use Refusal::{Enable, MergeOfCleanPull};
    use Taken::{BeforeTheGate, SeeingTheGate};

    for (taken, refusal, fails) in [
        (SeeingTheGate, None, Nothing),
        (SeeingTheGate, Some(Enable), Nothing),
        (SeeingTheGate, Some(MergeOfCleanPull), Nothing),
        (SeeingTheGate, Some(Enable), RemovingTheArm),
        (SeeingTheGate, Some(MergeOfCleanPull), RemovingTheArm),
        (BeforeTheGate, None, Nothing),
        (BeforeTheGate, Some(Enable), Nothing),
        (BeforeTheGate, None, ArmingRead),
        (BeforeTheGate, None, StoringTheArm),
    ] {
        with_rig("recipes/screen/checks.json", async |rig: Rig| {
            let case = format!("{taken:?}, {refusal:?}, fails: {fails:?}");
            let head = rig.heads[0].clone();
            let attempt = delegate_acceptance(&rig).await;
            rig.publish_head(&head, false);
            let [hydrated, resumed, arming, gate, synced] = [(); 5].map(|()| Latch::closed());
            {
                let mut script = rig.script.lock().unwrap();
                script.arming_refusal = refusal;
                script.held_catch_up = Some([hydrated.clone(), resumed.clone()]);
                script.gate_answered = Some(gate.clone());
            }
            let caught_up = synced.clone();
            let store = rig.daemon.core().store.clone();
            rig.github.delay_answers(move |call| {
                if fails == RemovingTheArm
                    && !caught_up.is_open()
                    && matches!(call, RecordedCall::GraphqlMutation { .. })
                {
                    let store = store.clone();
                    return Some(Box::pin(async move {
                        refuse_ledger(&store, "[]").await;
                    }));
                }
                let read = read_text(call)?;
                if read.contains(ARMING_READ) {
                    arming.open();
                } else if read.contains("VisualQaHeadRepository") {
                    resumed.open();
                    return match taken {
                        BeforeTheGate => caught_up.wait(),
                        SeeingTheGate => arming.wait(),
                    };
                } else if read.contains("/compare/") && arming.is_open() && taken == SeeingTheGate {
                    return gate.wait();
                }
                None
            });
            rig.github.clear();
            let catch_up = async {
                rig.sync().await;
                match fails {
                    ArmingRead => rig.break_read(ARMING_READ, None),
                    StoringTheArm => refuse_ledger(&rig.daemon.core().store, "[{").await,
                    Nothing | RemovingTheArm => {}
                }
                synced.open();
            };
            let delivery = async {
                hydrated.opened().await;
                rig.deliver_approval("check_run", &head).await;
            };
            let both = async { tokio::join!(catch_up, delivery) };
            let finished = tokio::time::timeout(HANG_GUARD, both).await;
            finished.unwrap_or_else(|_| panic!("{case}: the catch-up never took the arm"));

            let calls = rig.github.calls();
            let attempts = calls.iter().filter(|call| is_arming_read(call)).count();
            let expected = match (taken, fails) {
                (SeeingTheGate, _) | (_, StoringTheArm) => 1,
                (BeforeTheGate, _) => 2,
            };
            assert_eq!(attempts, expected, "{case}");
            let recovered = usize::from(matches!(fails, ArmingRead | StoringTheArm));
            let owed = usize::from(matches!(fails, ArmingRead | RemovingTheArm));
            rig.assert_mutations(1 - recovered, refusal, &case);
            rig.assert_owed_arms(owed, &case).await;

            rig.script.lock().unwrap().broken_read = None;
            accept_ledger(&rig.daemon.core().store).await;
            rig.report_approval_to_sync(&rig.checks("Pair review")[0]);
            rig.github.clear();
            rig.sync().await;
            rig.assert_mutations(recovered, None, &case);
            rig.assert_owed_arms(0, &case).await;
            let state = match refusal {
                None => LaneState::ParkedArmed,
                Some(_) => LaneState::Running,
            };
            assert_eq!(rig.lane_state(&attempt).await, state, "{case}");
            assert_eq!(rig.is_armed().await, refusal.is_none(), "{case}");

            rig.github.clear();
            rig.deliver_approval("check_run", &head).await;
            let later_arm = usize::from(refusal.is_some());
            rig.assert_mutations(later_arm, refusal, &case);
            rig.assert_owed_arms(0, &case).await;
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn an_arm_refused_beside_a_pass_is_not_repeated_after_it() {
    with_rig("recipes/screen/checks.json", async |rig: Rig| {
        let head = rig.heads[0].clone();
        let attempt = delegate_acceptance(&rig).await;
        rig.require_checks(UNGATED).await;
        rig.publish_head(&head, true);
        rig.script.lock().unwrap().arming_refusal = Some(Refusal::Enable);
        let [passing, refused] = [(); 2].map(|()| Latch::closed());
        let started = passing.clone();
        rig.github.delay_answers(move |call| {
            if matches!(call, RecordedCall::GraphqlMutation { .. }) {
                refused.open();
            } else if read_text(call)?.contains("VisualQaHeadRepository") {
                started.open();
                return refused.wait();
            }
            None
        });
        rig.github.clear();
        let pushed = json!({
            "body": format!("Closes #{}", acceptance_subject(AuthorityAction::AcceptanceChange)),
            "updated_at": foreman_store::format_rfc3339_utc(NOW + 60),
        });
        let push = rig.deliver_changed_pull("synchronize", &head, pushed);
        let review = async {
            passing.opened().await;
            rig.deliver_approval("check_run", &head).await;
        };
        let both = async { tokio::join!(push, review) };
        let finished = tokio::time::timeout(HANG_GUARD, both).await;
        finished.expect("the review never tried to arm beside the pass");

        rig.assert_mutations(1, Some(Refusal::Enable), "beside a pass");
        rig.assert_owed_arms(0, "beside a pass").await;
        assert_eq!(
            rig.gate_conclusion_and_delegation(),
            (json!("success"), true)
        );
        assert_eq!(rig.lane_state(&attempt).await, LaneState::Running);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_late_arm_of_an_abandoned_head_keeps_the_unstored_arm_of_the_current_one() {
    with_rig("recipes/screen/checks.json", async |mut rig: Rig| {
        let [current, abandoned] = rig.heads.clone();
        let attempt = delegate_acceptance(&rig).await;
        let store = rig.daemon.core().store.clone();
        let subject = acceptance_subject(AuthorityAction::AcceptanceChange);
        let pushed = json!({
            "body": format!("Closes #{subject}"),
            "updated_at": foreman_store::format_rfc3339_utc(NOW + 60),
        });
        let passed = (json!("success"), true);

        rig.move_live_pull(&current, true);
        refuse_ledger(&store, "[{").await;
        rig.deliver_changed_pull("synchronize", &current, pushed.clone())
            .await;
        assert_eq!(rig.gate_conclusion_and_delegation(), passed);
        rig.assert_owed_arms(0, "refused by the store").await;

        rig.move_live_pull(&abandoned, true);
        rig.script.lock().unwrap().qa_refuses = qa_restarting();
        rig.deliver_changed_pull("synchronize", &abandoned, pushed)
            .await;
        assert_eq!(rig.next_due().await, 15);
        rig.script.lock().unwrap().qa_refuses = None;

        let [passing, returned] = [(); 2].map(|()| Latch::closed());
        let (started, resumed) = (passing.clone(), returned.clone());
        rig.github.delay_answers(move |call| {
            if !writes_delegation(call) {
                return None;
            }
            started.open();
            resumed.wait()
        });
        let return_to_current = async {
            passing.opened().await;
            rig.move_live_pull(&current, false);
            let mut pull = store.get_pull(REPO, PR).await.unwrap().unwrap();
            assert_eq!(pull.head_sha, abandoned);
            pull.head_sha.clone_from(&current);
            store.upsert_pull(pull).await.unwrap();
            returned.open();
        };
        let both = async { tokio::join!(rig.tick_after(15), return_to_current) };
        let finished = tokio::time::timeout(HANG_GUARD, both).await;
        finished.expect("the wake never classified the abandoned head");
        let gate = rig.checks("Visual QA").pop().unwrap();
        assert_eq!(gate["head_sha"], abandoned);
        assert_eq!(rig.gate_conclusion_and_delegation(), passed);
        rig.assert_mutations(0, None, "abandoned head");
        rig.assert_owed_arms(0, "abandoned head").await;

        accept_ledger(&store).await;
        let review = rig
            .checks("Pair review")
            .into_iter()
            .find(|run| run["head_sha"] == current);
        rig.report_approval_to_sync(&review.unwrap());
        rig.sync().await;
        rig.assert_mutations(1, None, "recovery");
        rig.assert_owed_arms(0, "recovery").await;
        assert!(rig.is_armed().await);
        assert_eq!(rig.lane_state(&attempt).await, LaneState::ParkedArmed);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_pass_takes_over_the_arm_that_a_later_review_left_owed() {
    with_rig("recipes/screen/checks.json", async |rig: Rig| {
        let head = rig.heads[0].clone();
        let attempt = delegate_acceptance(&rig).await;
        rig.publish_head(&head, false);
        let review = json!({"id": 701, "state": "changes_requested", "submitted_at": NOW});
        let store = &rig.daemon.core().store;
        let mut pull = store.get_pull(REPO, PR).await.unwrap().unwrap();
        pull.reviews_json = json!([review]).to_string();
        store.upsert_pull(pull).await.unwrap();
        rig.script.lock().unwrap().arming_refusal = Some(Refusal::Enable);
        rig.break_read(ARMING_READ, None);
        let [passing, dismissed] = [(); 2].map(|()| Latch::closed());
        let (started, resumed) = (passing.clone(), dismissed.clone());
        rig.github.delay_answers(move |call| {
            if !read_text(call)?.contains("VisualQaHeadRepository") {
                return None;
            }
            started.open();
            resumed.wait()
        });
        rig.github.clear();
        let later_review = async {
            passing.opened().await;
            let body =
                json!({"action": "dismissed", "review": review, "pull_request": {"number": PR}});
            rig.deliver("pull_request_review", body).await;
            rig.assert_mutations(0, None, "dismissal");
            rig.assert_owed_arms(1, "dismissal").await;
            rig.repair_read("dismissal");
            dismissed.open();
        };
        let both = async { tokio::join!(rig.deliver_approval("check_run", &head), later_review) };
        let finished = tokio::time::timeout(HANG_GUARD, both).await;
        finished.expect("the review was never dismissed during the pass");

        rig.assert_mutations(1, Some(Refusal::Enable), "taken over");
        rig.assert_owed_arms(0, "taken over").await;
        rig.github.clear();
        rig.sync().await;
        rig.assert_mutations(0, None, "recovery");
        assert_eq!(rig.lane_state(&attempt).await, LaneState::Running);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_refused_arm_is_final_and_an_undecided_one_stays_owed() {
    for (event, required, refusal) in [
        ("check_run", GATED, Some(Refusal::Enable)),
        ("check_run", GATED, Some(Refusal::MergeOfCleanPull)),
        ("check_run", GATED, Some(Refusal::EnableThenOutage)),
        ("check_run", GATED, None),
        ("check_run", UNGATED, Some(Refusal::Enable)),
        ("check_run", UNGATED, Some(Refusal::MergeOfCleanPull)),
        ("check_run", UNGATED, None),
        ("check_suite", GATED, Some(Refusal::Enable)),
        ("check_suite", UNGATED, Some(Refusal::Enable)),
    ] {
        with_rig("recipes/screen/checks.json", async |rig: Rig| {
            let case = format!("{event}, required {required}, {refusal:?}");
            let head = rig.heads[0].clone();
            let attempt = delegate_acceptance(&rig).await;
            rig.require_checks(required).await;
            rig.publish_head(&head, false);
            rig.script.lock().unwrap().arming_refusal = refusal;
            if refusal.is_none() {
                rig.break_read(ARMING_READ, None);
            }
            rig.github.clear();
            rig.deliver_approval(event, &head).await;

            let calls = rig.github.calls();
            let attempts = calls.iter().filter(|call| is_arming_read(call)).count();
            assert_eq!(attempts, 1, "{case}");
            let refused = usize::from(refusal.is_some());
            rig.assert_mutations(refused, refusal, &case);
            assert_eq!(rig.lane_state(&attempt).await, LaneState::Running, "{case}");
            rig.assert_owed_arms(1 - refused, &case).await;

            rig.script.lock().unwrap().broken_read = None;
            rig.github.clear();
            rig.sync().await;
            rig.assert_mutations(1 - refused, None, &case);
            assert_eq!(rig.is_armed().await, refusal.is_none(), "{case}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn an_edited_reference_withdraws_and_restores_a_delegated_pass() {
    with_rig("recipes/screen/checks.json", async |rig: Rig| {
        let head = rig.heads[0].clone();
        delegate_acceptance(&rig).await;
        let edited_at = foreman_store::format_rfc3339_utc(NOW + 60);
        let refs = |issue: u64| json!({"body": format!("Refs #{issue}"), "updated_at": edited_at});
        let subject = acceptance_subject(AuthorityAction::AcceptanceChange);
        rig.github.update_pull(REPO, PR, |pull| {
            pull["body"] = refs(subject)["body"].clone();
            pull["closingIssuesReferences"]["nodes"] = json!([]);
        });
        rig.publish_head(&head, false);
        rig.deliver_changed_pull("opened", &head, refs(subject))
            .await;
        let stored = rig.daemon.core().store.get_pull(REPO, PR).await;
        assert!(stored.unwrap().unwrap().closing_issues.is_empty());
        rig.deliver_approval("check_run", &head).await;
        let passed = (json!("success"), true);
        assert_eq!(rig.gate_conclusion_and_delegation(), passed);

        let withdrawn = (json!("action_required"), false);
        for (issue, expected) in [(999, withdrawn), (subject, passed)] {
            let edited = refs(issue);
            rig.github.update_pull(REPO, PR, |pull| {
                pull["body"] = edited["body"].clone();
            });
            rig.deliver_changed_pull("edited", &head, edited).await;
            assert_eq!(rig.gate_conclusion_and_delegation(), expected, "#{issue}");
        }
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn pull_events_start_visual_qa_only_when_its_inputs_changed() {
    with_rig("ui/header.ts", async |rig: Rig| {
        let [head, next_head] = rig.heads.clone();
        rig.publish_head(&head, false);
        let store = &rig.daemon.core().store;
        let mut stored_by_command = make_pull(REPO, PR, &head, &rig.base);
        stored_by_command.closing_issues = vec![7];
        stored_by_command.updated_at = 0;
        store.upsert_pull(stored_by_command).await.unwrap();

        let same = json!({});
        let other_issue = json!({"body": "Closes #8"});
        let other_base = json!({"body": "Closes #8", "base": {"sha": next_head, "ref": "main"}});
        let retargeted = json!({"body": "Closes #8", "base": {"sha": rig.base, "ref": "release"}});
        let unlinked = json!({"body": "Refs #8", "base": {"sha": rig.base, "ref": "release"}});
        for (case, action, head, changed, starts) in [
            ("first event", "labeled", &head, &same, true),
            ("reordered", "opened", &head, &same, false),
            ("metadata", "labeled", &head, &same, false),
            ("closing issue", "edited", &head, &other_issue, true),
            ("metadata again", "unlabeled", &head, &other_issue, false),
            ("base commit", "edited", &head, &other_base, true),
            ("base branch", "edited", &head, &retargeted, true),
            ("unlinked", "edited", &head, &unlinked, true),
            ("possible reference", "edited", &head, &unlinked, true),
            ("unlinked metadata", "labeled", &head, &unlinked, false),
            ("push", "synchronize", &next_head, &retargeted, true),
            (
                "repeated push",
                "synchronize",
                &next_head,
                &retargeted,
                true,
            ),
        ] {
            let mut pull = store.get_pull(REPO, PR).await.unwrap().unwrap();
            pull.mergeable_local = MergeableLocal::Unknown;
            store.upsert_pull(pull).await.unwrap();
            store.delete_pr_files(REPO, PR).await.unwrap();
            rig.github.clear();
            rig.deliver_changed_pull(action, head, changed.clone())
                .await;

            let listed = store.list_pr_files_for_repo(REPO).await.unwrap();
            assert_eq!(listed.contains_key(&PR), starts, "{case}: file listing");
            let revision = format!("/repos/{REPO}/pulls/{PR}");
            let calls = rig.github.calls();
            let reconciled = calls
                .iter()
                .any(|call| matches!(call, RecordedCall::RestGet(path) if *path == revision));
            assert_eq!(reconciled, starts, "{case}: {calls:?}");
        }
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_new_pull_is_checked_for_conflicts_while_visual_qa_runs() {
    with_rig("ui/header.ts", async |rig: Rig| {
        let head = rig.heads[0].clone();
        rig.publish_head(&head, false);
        rig.answer_only_together(None, &["/pulls/7", MIRROR_FETCH]);
        rig.assert_answered_together("opened", rig.deliver_pull("opened", &head))
            .await;
        assert_eq!(rig.checks(CLASSIFICATION).len(), 1);
        let pull = rig.daemon.core().store.get_pull(REPO, PR).await;
        let mergeable = pull.unwrap().unwrap().mergeable_local;
        assert_eq!(mergeable, MergeableLocal::Clean);
        rig.daemon.shutdown().await.unwrap();
    });
}

/// The tree that `live` serves at `key`, listing only `names`, or `null` without any.
fn listing_only(live: &HashMap<String, Value>, key: &str, names: Option<&[&str]>) -> Value {
    let Some(names) = names else {
        return Value::Null;
    };
    let mut tree = live[key].clone();
    let entries = tree["entries"].as_array_mut().unwrap();
    entries.retain(|entry| names.contains(&entry["name"].as_str().unwrap()));
    assert_eq!(entries.len(), names.len(), "{names:?}");
    tree
}

#[test]
fn a_changed_input_missing_from_the_head_tree_is_retried_before_acceptance() {
    type Directory = (&'static str, &'static str);
    type Listed = Option<&'static [&'static str]>;
    type Case = (Vec<&'static str>, Directory, Listed, bool);
    const DESIGN: Directory = ("qa/designs/7-demo", ":qa/designs/7-demo\"");
    const ROOT: Directory = ("", ":\",");
    const NESTED: &str = "qa/designs/7-demo/assets/illustration.svg";
    let cases: [Case; 8] = [
        (vec![NESTED], DESIGN, None, false),
        (
            vec![NESTED],
            DESIGN,
            Some(&["header.json", "header.png"]),
            false,
        ),
        (vec!["qa/designs/7-demo/header.json"], DESIGN, None, true),
        (
            vec!["qa/designs/7-demo/header.json"],
            DESIGN,
            Some(&["header.png"]),
            true,
        ),
        (vec!["qa/designs/7-demo/header.png"], DESIGN, None, true),
        (
            vec!["qa/designs/7-demo/header.png"],
            DESIGN,
            Some(&["header.json"]),
            true,
        ),
        (
            vec!["qa/designs/7-demo/uncertified.yml"],
            DESIGN,
            Some(&["header.json", "header.png"]),
            false,
        ),
        (
            vec!["recipes/screen/checks.json", "generated.json"],
            ROOT,
            Some(&["README.md"]),
            true,
        ),
    ];
    for (changed, (directory, read), listed, delegated) in cases {
        let case = format!("{changed:?} changed, only {listed:?} listed");
        with_changes(changed, async |mut rig: Rig| {
            let head = rig.heads[0].clone();
            let attempt = delegate_acceptance(&rig).await;
            let partial = {
                let live = &mut rig.script.lock().unwrap().live;
                live.extend(ui_evidence(&head));
                let root = format!("{head}:");
                live.insert(root.clone(), json!({"entries": []}));
                add_file(live, &root, "README.md", "App");
                add_file(live, &root, "generated.json", "{}");
                let design = format!("{head}:qa/designs/7-demo");
                let assets = format!("{design}/assets");
                live.insert(assets.clone(), json!({"entries": []}));
                add_file(live, &assets, "illustration.svg", "<svg/>");
                let entries = live.get_mut(&design).unwrap()["entries"].as_array_mut();
                entries
                    .unwrap()
                    .push(json!({"name": "assets", "oid": head, "size": 0, "mode": 0o040000}));
                if !delegated {
                    add_file(live, &design, "uncertified.yml", "states: invalid");
                }
                listing_only(live, &format!("{head}:{directory}"), listed)
            };
            rig.publish_head(&head, true);
            let passing = gate_check(8_000, &head, "success", "non_ui_classification");
            rig.github.state().check_runs.push(passing.clone());
            rig.break_read(read, answered(partial));
            let review = rig.github.state().check_runs[0].clone();
            rig.deliver_review(review).await;
            let store = &rig.daemon.core().store;
            let lane = || async { store.get_lane(&attempt).await.unwrap().unwrap().state };
            let armed = || async { store.get_pull(REPO, PR).await.unwrap().unwrap().auto_merge };
            assert_eq!(rig.checks("Visual QA"), [passing], "{case}");
            assert!(rig.checks("Visual QA classification").is_empty(), "{case}");
            assert_eq!(
                (lane().await, armed().await),
                (LaneState::Running, false),
                "{case}"
            );
            let due = rig.scheduled.try_recv().unwrap() - rig.clock.get();
            assert_eq!(due, 15, "{case}");
            rig.repair_read(&case);

            rig.tick_after(15).await;
            let [classification] = &rig.checks("Visual QA classification")[..] else {
                panic!("{case}: expected one classification");
            };
            let text = classification["output"]["text"].as_str().unwrap();
            assert_eq!(text.contains("\"delegation\""), delegated, "{case}: {text}");
            let settled = if delegated {
                LaneState::ParkedArmed
            } else {
                LaneState::Running
            };
            assert_eq!(
                (lane().await, armed().await),
                (settled, delegated),
                "{case}"
            );
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

fn answered(object: Value) -> Option<Value> {
    Some(json!({"repository": {"object": object}}))
}

fn scenario_answered(entry: Value) -> Option<Value> {
    Some(json!({"repository": {"entry0": entry}}))
}

#[test]
fn a_failed_read_of_files_or_evidence_changes_no_check_until_a_retry_succeeds() {
    let no_repository = || Some(json!({"repository": null}));
    let head_repository = |pull: Value| Some(json!({"repository": {"pullRequest": pull}}));
    let reads = [
        (FILE_LISTING, None),
        ("/pulls/7", Some(json!({"state": "open"}))),
        ("/compare/", None),
        ("/compare/", Some(json!({"message": "Not ready"}))),
        (
            "/compare/",
            Some(json!({"status": "ahead", "total_commits": 1})),
        ),
        ("/compare/", Some(json!({"status": "unknown", "files": []}))),
        (
            "/compare/",
            Some(json!({"status": "ahead", "files": [{"status": "modified"}]})),
        ),
        ("foreman.yml", None),
        ("foreman.yml", no_repository()),
        ("foreman.yml", Some(json!({"repository": {}}))),
        ("foreman.yml", answered(json!({"isTruncated": false}))),
        ("VisualQaHeadRepository", None),
        ("VisualQaHeadRepository", no_repository()),
        ("VisualQaHeadRepository", head_repository(json!(null))),
        ("VisualQaHeadRepository", head_repository(json!({}))),
        ("VisualQaTree", None),
        ("VisualQaTree", no_repository()),
        ("VisualQaTree", answered(json!({"entries": null}))),
        ("VisualQaTree", answered(json!({}))),
        (":qa/designs\"", answered(json!(null))),
        (":qa/designs/7-demo\"", answered(json!(null))),
        (
            ":qa/designs/7-demo\"",
            answered(json!({"__typename": "Blob"})),
        ),
        ("VisualQaScenarios", scenario_answered(json!(null))),
        (
            "VisualQaScenarios",
            scenario_answered(json!({"isTruncated": false})),
        ),
        (
            "VisualQaScenarios",
            scenario_answered(json!({"text": "{}"})),
        ),
        ("VisualQaDeclarationPin", answered(json!(null))),
        ("VisualQaDeclarationPin", answered(json!({"history": null}))),
        ("checks.json", no_repository()),
        ("checks.json", Some(json!({"repository": {}}))),
        ("checks.json", answered(json!({"isTruncated": false}))),
        ("/git/blobs/", None),
        (
            "/git/blobs/",
            Some(json!({"encoding": "base64", "size": 1})),
        ),
    ];
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let head = rig.heads[0].clone();
        rig.publish_head(&head, true);
        let passing = gate_check(8_000, &head, "success", "non_ui_classification");
        rig.github.state().check_runs.push(passing.clone());
        let mut due = 0;
        for (n, (target, answer)) in reads.into_iter().enumerate() {
            let case = format!("{target}: {answer:?}");
            rig.break_read(target, answer);
            if n == 0 {
                rig.deliver_pull("opened", &head).await;
            } else {
                rig.tick_after(due).await;
            }
            assert_eq!(rig.checks("Visual QA"), slice::from_ref(&passing), "{case}");
            assert!(rig.checks("Visual QA classification").is_empty(), "{case}");
            assert!(rig.assessed.try_recv().is_err(), "{case}");
            due = rig.next_due().await;
            assert_eq!(due, (15 << n.min(5)).min(300), "{case}");
            rig.repair_read(&case);
        }
        rig.tick_after(due).await;
        assert_eq!(rig.checks("Visual QA")[0]["conclusion"], "action_required");
        let [classification] = &rig.checks("Visual QA classification")[..] else {
            panic!("expected one classification");
        };
        assert_eq!(classification["conclusion"], "success");
        assert_eq!(rig.assessment().await["head_sha"], head);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn an_answer_that_evidence_does_not_exist_still_withdraws_the_automatic_pass() {
    let files = vec![json!({"filename": "ui/header.ts", "status": "modified"}); 300];
    for (target, answer) in [
        (
            "/compare/",
            Some(json!({"status": "ahead", "files": files})),
        ),
        ("foreman.yml", answered(json!(null))),
        ("VisualQaTree", answered(json!(null))),
        ("VisualQaTree", answered(json!({"__typename": "Blob"}))),
        (
            "VisualQaScenarios",
            scenario_answered(json!({"text": null, "isTruncated": false})),
        ),
        (
            "VisualQaScenarios",
            scenario_answered(json!({"text": "{", "isTruncated": true})),
        ),
        ("checks.json", answered(json!(null))),
    ] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            let head = rig.heads[0].clone();
            rig.publish_head(&head, true);
            let passing = gate_check(8_000, &head, "success", "non_ui_classification");
            rig.github.state().check_runs.push(passing);
            rig.break_read(target, answer);
            rig.deliver_pull("opened", &head).await;
            rig.repair_read(target);
            let gate = &rig.checks("Visual QA")[0];
            assert_eq!(gate["conclusion"], "action_required", "{target}");
            assert!(rig.scheduled.try_recv().is_err(), "{target}");
            assert!(rig.assessed.try_recv().is_err(), "{target}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn only_a_well_formed_automatic_pass_is_revoked() {
    let origin = Origin::create();
    let head = &origin.heads[0];
    let marker = "<!-- pair-qa-gate:v1 -->";
    let payload = r#"{"reasons":["non_ui_classification"]}"#;
    let valid = format!("{marker}\n{payload}");
    let id = |pr: u64| format!("pair-qa-gate:v1:{pr}:{head}");
    for (case, external_id, text, expected) in [
        ("another pull", id(99), valid.clone(), "action_required"),
        (
            "CRLF",
            id(PR),
            format!("Passed\r\n{marker}\r\n{payload}\r\n"),
            "action_required",
        ),
        (
            "inline marker",
            id(PR),
            format!("Quoted {marker}\n{payload}"),
            "success",
        ),
        ("malformed id", id(0), valid, "success"),
    ] {
        with_changes_at(&origin, vec!["ui/header.ts"], async |rig: Rig| {
            let head = rig.heads[0].clone();
            rig.publish_head(&head, false);
            let mut gate = gate_check(8_000, &head, "success", "non_ui_classification");
            gate["external_id"] = json!(external_id);
            gate["output"]["text"] = json!(text);
            rig.github.state().check_runs.push(gate);
            rig.deliver_pull("opened", &head).await;
            assert_eq!(rig.checks("Visual QA")[0]["conclusion"], expected, "{case}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn each_default_branch_commit_is_assessed_again_at_its_own_deadline() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let [first, second] = rig.heads.clone();
        rig.script.lock().unwrap().assessments = ["qa_error", "qa_error"].into();
        rig.publish_merge(&first, &rig.base, Some(71));
        rig.publish_merge(&second, &first, Some(72));
        for sha in [&first, &second] {
            rig.push(sha).await;
            assert_eq!(rig.assessment().await["head_sha"], *sha);
            assert_eq!(rig.next_due().await, 60);
            rig.clock.advance(20);
        }
        rig.tick_after(19).await;
        assert!(rig.assessed.try_recv().is_err());
        for (wait, sha, pr) in [(1, &first, 71), (20, &second, 72)] {
            rig.tick_after(wait).await;
            let retried = rig.assessment().await;
            assert_eq!(retried["target"], "default_branch");
            assert_eq!(
                (&retried["head_sha"], &retried["pr"]),
                (&json!(sha), &json!(pr))
            );
            assert!(rig.assessed.try_recv().is_err(), "{pr}");
        }
        rig.tick_after(3_600).await;
        assert!(rig.assessed.try_recv().is_err());
        assert!(rig.scheduled.try_recv().is_err());
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn an_incomplete_answer_about_a_default_branch_commit_is_retried() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let commit = rig.heads[0].clone();
        rig.publish_merge(&commit, &rig.base, Some(PR));
        let reads = [
            ("foreman.yml", Some(json!({"repository": null}))),
            ("foreman.yml", answered(json!({"isTruncated": false}))),
            (
                "/compare/",
                Some(json!({"status": "ahead", "total_commits": 1})),
            ),
        ];
        let mut due = 0;
        for (n, (target, answer)) in reads.into_iter().enumerate() {
            let case = format!("{target}: {answer:?}");
            rig.break_read(target, answer);
            if n == 0 {
                rig.push(&commit).await;
            } else {
                rig.tick_after(due).await;
            }
            due = rig.next_due().await;
            assert_eq!(due, 15 << n, "{case}");
            rig.repair_read(&case);
        }
        rig.tick_after(due).await;
        assert_eq!(rig.assessment().await["head_sha"], commit);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn an_added_file_missing_from_the_merged_tree_is_retried_until_it_is_assessed() {
    let directory = "qa/designs/7-demo";
    for (status, listed, screens) in [
        ("added", None, 1),
        ("added", Some(&[][..]), 1),
        ("added", Some(&["header.json"][..]), 1),
        ("removed", None, 0),
    ] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            let case = format!("{status}: only {listed:?} listed");
            let commit = rig.heads[0].clone();
            rig.publish_merge(&commit, &rig.base, Some(PR));
            let partial = {
                let live = &mut rig.script.lock().unwrap().live;
                live.extend(ui_evidence(&commit));
                live.remove(&format!("{}:{directory}", rig.base));
                listing_only(live, &format!("{commit}:{directory}"), listed)
            };
            rig.github.state().compare_responses.insert(
                format!("{}...{commit}", rig.base),
                json!({"status": "ahead", "total_commits": 1, "files": [
                    {"filename": format!("{directory}/header.json"), "status": status},
                    {"filename": format!("{directory}/header.png"), "status": status},
                ]}),
            );
            rig.break_read(":qa/designs/7-demo\"", answered(partial));
            rig.push(&commit).await;
            if status == "added" {
                assert_eq!(rig.next_due().await, 15, "{case}");
                assert!(rig.assessed.try_recv().is_err(), "{case}");
                rig.repair_read(&case);
                rig.tick_after(15).await;
            }
            let assessed = rig.assessment().await;
            assert_eq!(
                assessed["screens"].as_array().unwrap().len(),
                screens,
                "{case}"
            );
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn an_earlier_wake_waits_for_the_quota_reset_that_a_later_pass_reported() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let commit = rig.heads[0].clone();
        rig.publish_merge(&commit, &rig.base, None);
        rig.push(&commit).await;
        assert_eq!(rig.next_due().await, 60);

        rig.publish_merge(&commit, &rig.base, Some(PR));
        let quota = RpcError::with_retry_at("rate_limited", "quota", NOW + 600);
        rig.script.lock().unwrap().qa_refuses = Some(quota);
        rig.deliver_merge(&commit).await;
        rig.script.lock().unwrap().qa_refuses = None;

        rig.tick_after(60).await;
        rig.push(&commit).await;
        rig.deliver_merge(&commit).await;
        assert_eq!(rig.merge_lookups(), 0);
        assert_eq!(rig.next_due().await, 540);
        rig.tick_after(539).await;
        assert_eq!(rig.merge_lookups(), 0);
        assert!(rig.assessed.try_recv().is_err());
        rig.tick_after(1).await;
        assert_eq!(rig.assessment().await["head_sha"], commit);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_merge_webhook_waits_for_the_quota_reset_that_stopped_the_search() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let commit = rig.heads[0].clone();
        rig.publish_merge(&commit, &rig.base, Some(PR));
        rig.script.lock().unwrap().github_outage = quota_exhausted_until(NOW + 600);
        rig.push(&commit).await;
        assert_eq!(rig.next_due().await, 600);
        rig.script.lock().unwrap().github_outage = None;

        rig.tick_after(10).await;
        rig.deliver_merge(&commit).await;
        assert_eq!(rig.merge_lookups(), 0);
        rig.tick_after(589).await;
        assert_eq!(rig.merge_lookups(), 0);
        assert!(rig.assessed.try_recv().is_err());
        rig.tick_after(1).await;
        assert_eq!(rig.merge_lookups(), 1);
        assert_eq!(rig.assessment().await["head_sha"], commit);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn the_search_for_a_merged_pull_stops_after_three_misses_until_a_merge_reopens_it() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        let commit = rig.heads[0].clone();
        rig.publish_merge(&commit, &rig.base, None);
        let pulls = |more: Value, pulls: Value| {
            let page = json!({"pageInfo": {"hasNextPage": more}, "nodes": pulls});
            answered(json!({"associatedPullRequests": page}))
        };
        let merged_as =
            |commit: Value| json!([{"merged": true, "baseRefName": "main", "mergeCommit": commit}]);
        let unanswered = [
            None,
            Some(json!({"repository": null})),
            answered(json!(null)),
            answered(json!({"associatedPullRequests": null})),
            pulls(json!(true), json!([])),
            pulls(json!(null), json!([])),
            pulls(json!(false), json!([null])),
            pulls(json!(false), json!([{"baseRefName": "main"}])),
            pulls(json!(false), json!([{"merged": true}])),
            pulls(json!(false), merged_as(json!(null))),
            pulls(json!(false), merged_as(json!({"oid": ""}))),
            pulls(json!(false), merged_as(json!({"oid": "0".repeat(40)}))),
        ];
        let mut due = 0;
        for (n, answer) in unanswered.into_iter().enumerate() {
            let case = format!("{answer:?}");
            rig.break_read("VisualQaMerge", answer);
            if n == 0 {
                rig.push(&commit).await;
            } else {
                rig.tick_after(due).await;
            }
            assert_eq!(rig.merge_lookups(), 1, "{case}");
            due = rig.next_due().await;
            assert_eq!(due, (15 << n.min(5)).min(300), "{case}");
            rig.repair_read(&case);
        }
        for next in [60, 120] {
            rig.tick_after(due).await;
            assert_eq!(rig.merge_lookups(), 1, "{next}");
            due = rig.next_due().await;
            assert_eq!(due, next);
            rig.push(&commit).await;
            assert_eq!(rig.merge_lookups(), 1, "{next}");
        }
        rig.tick_after(due).await;
        assert_eq!(rig.merge_lookups(), 1);
        rig.tick_after(3_600).await;
        rig.push(&commit).await;
        assert_eq!(rig.merge_lookups(), 0);
        assert!(rig.scheduled.try_recv().is_err());

        rig.publish_merge(&commit, &rig.base, Some(PR));
        rig.deliver_merge(&commit).await;
        assert_eq!(rig.assessment().await["head_sha"], commit);
        rig.daemon.shutdown().await.unwrap();
    });
}

const ACCEPTANCE_INPUTS: [&str; 2] = ["recipes/screen/checks.json", "generated.json"];
const DESIGN_INPUTS: [&str; 1] = ["qa/designs/7-demo/header.json"];

fn with_acceptance<F: Future<Output = ()>>(
    origin: &Origin,
    action: AuthorityAction,
    test: impl FnOnce(Rig) -> F,
) {
    let changed = match action {
        AuthorityAction::DesignApproval => DESIGN_INPUTS.to_vec(),
        _ => ACCEPTANCE_INPUTS.to_vec(),
    };
    with_changes_at(origin, changed, async |rig: Rig| {
        {
            let live = &mut rig.script.lock().unwrap().live;
            let head = &rig.heads[0];
            live.extend(ui_evidence(head));
            let root = format!("{head}:");
            live.insert(root.clone(), json!({"entries": []}));
            add_file(live, &root, "generated.json", "{}");
        }
        test(rig).await;
    });
}

impl Rig {
    async fn run_founder_command_and_due_work(&self, op: &str, params: Value) {
        rpc_ok(self.daemon.socket_path(), op, params).await;
        self.daemon.trigger_watch_tick().await.unwrap();
    }

    fn gate_conclusion_and_delegation(&self) -> (Value, bool) {
        let gate = self.checks("Visual QA").pop().unwrap();
        let classification = self.checks(CLASSIFICATION).pop().unwrap();
        let text = classification["output"]["text"].as_str().unwrap();
        (gate["conclusion"].clone(), text.contains(DELEGATION))
    }

    async fn is_armed(&self) -> bool {
        let store = &self.daemon.core().store;
        store.get_pull(REPO, PR).await.unwrap().unwrap().auto_merge
    }

    fn mutations(&self, name: &str) -> usize {
        let calls = self.github.calls();
        let named = |call: &&RecordedCall| matches!(call, RecordedCall::GraphqlMutation { query, .. } if query.contains(name));
        calls.iter().filter(named).count()
    }

    fn assert_mutations(&self, attempts: usize, refusal: Option<Refusal>, case: &str) {
        let merges = match refusal {
            Some(Refusal::MergeOfCleanPull) => attempts,
            _ => 0,
        };
        assert_eq!(self.mutations(ENABLE_AUTO_MERGE), attempts, "{case}");
        assert_eq!(self.mutations(DIRECT_MERGE), merges, "{case}");
    }

    async fn assert_owed_arms(&self, count: usize, case: &str) {
        let store = &self.daemon.core().store;
        let owed = store.owed_follow_ups(REPO).await.unwrap();
        assert_eq!(owed.len(), count, "{case}: {owed:?}");
        let arms = |owed: &OwedFollowUp| matches!(owed.action, PullFollowUp::Arm { .. });
        assert!(owed.iter().all(arms), "{case}: {owed:?}");
    }

    fn end_grant_after_answers_to(
        &self,
        lost: Lost,
        ends: impl Fn(&RecordedCall) -> bool + Send + Sync + 'static,
    ) {
        let (core, clock) = (self.daemon.core().clone(), self.clock.clone());
        self.github.delay_answers(move |call| {
            let (core, clock) = (core.clone(), clock.clone());
            ends(call).then(|| -> BoxFuture<'static, ()> {
                Box::pin(async move { end_grant_without_a_wake(lost, &core, &clock).await })
            })
        });
    }
}

#[test]
fn each_authority_change_reruns_visual_qa_for_the_pulls_in_its_scope() {
    use AuthorityAction::{AcceptanceChange, DesignApproval};

    let revoke = json!({"repo": REPO, "id": "acceptance"});
    let other_subject =
        json!({"repo": REPO, "id": "acceptance", "expect_revision": 2, "subjects": [999]});
    let role = |scope: &str| json!({"scope": scope, "role": "autonomous"});
    let unscoped = |scope: &str| json!({"scope": scope});
    let grant = "authority.grant";
    let set = "authority.role.set";
    let clear = "authority.role.clear";
    let origin = Origin::create();
    for (action, (gives, given), (takes, taken)) in [
        (
            AcceptanceChange,
            (grant, acceptance_grant(AcceptanceChange)),
            ("authority.revoke", revoke.clone()),
        ),
        (
            DesignApproval,
            (grant, acceptance_grant(DesignApproval)),
            ("authority.revoke", revoke),
        ),
        (
            AcceptanceChange,
            (grant, acceptance_grant(AcceptanceChange)),
            ("authority.update", other_subject),
        ),
        (
            AcceptanceChange,
            (set, role("Acme/App")),
            (clear, unscoped(REPO)),
        ),
        (
            AcceptanceChange,
            (set, role("ACME")),
            (clear, unscoped("acme")),
        ),
    ] {
        with_acceptance(&origin, action, async |rig: Rig| {
            let case = format!("{action}: {gives} {given}, {takes} {taken}");
            let attempt = propose_acceptance(&rig, action, LaneState::Running).await;
            let head = rig.heads[0].clone();
            rig.publish_head(&head, true);
            let review = rig.github.state().check_runs[0].clone();
            rig.deliver_review(review).await;
            let refused = (json!("action_required"), false);
            assert_eq!(rig.gate_conclusion_and_delegation(), refused, "{case}");

            let mut preview = given.clone();
            preview["dry_run"] = json!(true);
            for (op, params) in [
                (gives, preview),
                (set, role("other")),
                (clear, unscoped(REPO)),
            ] {
                rig.github.clear();
                rig.run_founder_command_and_due_work(op, params).await;
                assert_eq!(rig.github.calls().len(), 0, "{case}: {op}");
            }
            rig.run_founder_command_and_due_work(clear, unscoped("other"))
                .await;
            let revision = rig.daemon.core().store.authority_revision().await.unwrap();

            rig.run_founder_command_and_due_work(gives, given).await;
            assert_eq!(
                rig.gate_conclusion_and_delegation(),
                (json!("success"), true),
                "{case}"
            );
            assert!(rig.is_armed().await, "{case}");
            let store = &rig.daemon.core().store;
            let lane = store.get_lane(&attempt).await.unwrap().unwrap();
            assert_eq!(lane.state, LaneState::ParkedArmed, "{case}");

            let mut taken = taken;
            if taken["expect_revision"].is_number() {
                taken["expect_revision"] = json!(revision + 1);
            }
            rig.run_founder_command_and_due_work(takes, taken).await;
            assert_eq!(rig.gate_conclusion_and_delegation(), refused, "{case}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lost {
    Nothing,
    Revoked,
    Expired,
}

async fn end_grant_without_a_wake(lost: Lost, core: &DaemonCore, clock: &AtomicClock) {
    match lost {
        Lost::Nothing => {}
        Lost::Revoked => {
            let revoke = AuthorityRevokeParams {
                repo: REPO.into(),
                id: "acceptance".into(),
                expect_revision: None,
                dry_run: false,
            };
            handle_authority_revoke(core, revoke).await.unwrap();
        }
        Lost::Expired => clock.set(GRANT_EXPIRES),
    }
}

fn writes_delegation(call: &RecordedCall) -> bool {
    let RecordedCall::Rest {
        body: Some(body), ..
    } = call
    else {
        return false;
    };
    let text = body["output"]["text"].as_str();
    text.is_some_and(|text| text.contains(DELEGATION))
}

#[derive(Clone, Copy, Debug)]
enum Publishing {
    ReadingEvidence,
    WritingClassification,
}

#[test]
fn authority_lost_before_the_gate_is_asked_leaves_no_delegated_pass() {
    use AuthorityAction::{AcceptanceChange, DesignApproval};
    use Lost::{Expired, Nothing, Revoked};
    use Publishing::{ReadingEvidence, WritingClassification};

    let origin = Origin::create();
    for (granted_first, step, cases) in [
        (
            true,
            ReadingEvidence,
            &[
                (AcceptanceChange, Nothing),
                (AcceptanceChange, Revoked),
                (DesignApproval, Expired),
            ][..],
        ),
        (
            true,
            WritingClassification,
            &[(AcceptanceChange, Expired), (DesignApproval, Revoked)],
        ),
        (
            false,
            WritingClassification,
            &[(AcceptanceChange, Revoked), (DesignApproval, Expired)],
        ),
    ] {
        for &(action, lost) in cases {
            with_acceptance(&origin, action, async |rig: Rig| {
                let case = format!("{action} {lost:?} {step:?}, granted first: {granted_first}");
                propose_acceptance(&rig, action, LaneState::Running).await;
                let grant = async || {
                    let grant = acceptance_grant(action);
                    rig.run_founder_command_and_due_work("authority.grant", grant)
                        .await;
                };
                if granted_first {
                    grant().await;
                }
                let head = rig.heads[0].clone();
                rig.publish_head(&head, true);
                let review = rig.github.state().check_runs[0].clone();
                if !granted_first {
                    rig.deliver_review(review.clone()).await;
                    let refused = (json!("action_required"), false);
                    assert_eq!(rig.gate_conclusion_and_delegation(), refused, "{case}");
                }
                rig.end_grant_after_answers_to(lost, move |call| match (step, call) {
                    (ReadingEvidence, RecordedCall::RestGet(path)) => path.contains("/git/blobs/"),
                    (WritingClassification, call) => writes_delegation(call),
                    _ => false,
                });
                if granted_first {
                    rig.deliver_review(review).await;
                } else {
                    grant().await;
                }

                let kept = lost == Lost::Nothing;
                let conclusion = if kept { "success" } else { "action_required" };
                assert_eq!(
                    (rig.gate_conclusion_and_delegation(), rig.is_armed().await),
                    ((json!(conclusion), kept), kept),
                    "{case}"
                );
                let gates = rig.checks("Visual QA");
                let passed = gates.iter().any(|gate| gate["conclusion"] == "success");
                assert_eq!(passed, kept, "{case}: {gates:?}");
                rig.daemon.shutdown().await.unwrap();
            });
        }
    }
}

#[test]
fn authority_lost_while_a_prior_pass_is_replaced_is_withdrawn_even_if_qa_stops() {
    const REVOKE: &str = "qa.revoke_non_ui_gate";
    let action = AuthorityAction::AcceptanceChange;
    let origin = Origin::create();
    for (prior, expires_during, answered, delegations) in [
        ("non_ui_classification", REVOKE, 1, 0),
        ("non_ui_classification", CLASSIFICATION, 1, 1),
        ("delegated_acceptance_only", CLASSIFICATION, 0, 1),
    ] {
        with_acceptance(&origin, action, async |rig: Rig| {
            let case = format!("{prior}, expires during {expires_during}");
            propose_acceptance(&rig, action, LaneState::Exited).await;
            let grant = acceptance_grant(action);
            rig.run_founder_command_and_due_work("authority.grant", grant)
                .await;
            let head = rig.heads[0].clone();
            rig.publish_head(&head, true);
            let review = rig.github.state().check_runs[0].clone();
            if prior == "delegated_acceptance_only" {
                rig.deliver_review(review.clone()).await;
                let passed = (json!("success"), true);
                assert_eq!(rig.gate_conclusion_and_delegation(), passed, "{case}");
                let unrelated = json!({"scope": "other", "role": "autonomous"});
                rig.run_founder_command_and_due_work("authority.role.set", unrelated)
                    .await;
            } else {
                let gate = gate_check(8_000, &head, "success", prior);
                rig.github.state().check_runs.push(gate);
            }

            rig.github.clear();
            rig.script.lock().unwrap().gate_calls_until_qa_stops = Some(answered);
            if expires_during == REVOKE {
                rig.script.lock().unwrap().clock_step = Some(ClockStep {
                    during: REVOKE,
                    to: GRANT_EXPIRES,
                });
            } else {
                rig.end_grant_after_answers_to(Lost::Expired, writes_delegation);
            }
            rig.deliver_review(review.clone()).await;
            assert_eq!(rig.clock.get(), GRANT_EXPIRES, "{case}");
            let calls = rig.github.calls();
            let written = calls.iter().filter(|call| writes_delegation(call)).count();
            assert_eq!(written, delegations, "{case}");
            assert!(!rig.gate_conclusion_and_delegation().1, "{case}");

            rig.script.lock().unwrap().gate_calls_until_qa_stops = None;
            rig.deliver_review(review).await;
            let withdrawn = (json!("action_required"), false);
            assert_eq!(rig.gate_conclusion_and_delegation(), withdrawn, "{case}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Arming {
    Triggered,
    Planning,
    LookingUpPull,
    RefusedAsClean,
}

#[test]
fn a_delegated_pass_arms_or_merges_only_while_its_authority_lasts() {
    use Arming::{LookingUpPull, Planning, RefusedAsClean, Triggered};
    use AuthorityAction::{AcceptanceChange, DesignApproval};
    use Lost::{Expired, Nothing, Revoked};

    let origin = Origin::create();
    for (step, cases) in [
        (
            Triggered,
            &[
                (AcceptanceChange, Nothing),
                (AcceptanceChange, Expired),
                (DesignApproval, Revoked),
            ][..],
        ),
        (
            Planning,
            &[(AcceptanceChange, Revoked), (DesignApproval, Expired)],
        ),
        (LookingUpPull, &[(AcceptanceChange, Revoked)]),
        (
            RefusedAsClean,
            &[
                (AcceptanceChange, Nothing),
                (AcceptanceChange, Revoked),
                (DesignApproval, Expired),
            ],
        ),
    ] {
        for &(action, lost) in cases {
            with_acceptance(&origin, action, async |rig: Rig| {
                let case = format!("{action} {lost:?} {step:?}");
                propose_acceptance(&rig, action, LaneState::Exited).await;
                let grant = acceptance_grant(action);
                rig.run_founder_command_and_due_work("authority.grant", grant)
                    .await;
                let head = rig.heads[0].clone();
                rig.publish_head(&head, true);
                let review = rig.github.state().check_runs[0].clone();
                rig.deliver_review(review.clone()).await;
                let passed = (json!("success"), true);
                assert_eq!(rig.gate_conclusion_and_delegation(), passed, "{case}");
                assert_eq!(rig.mutations(ENABLE_AUTO_MERGE), 0, "{case}");

                let attempt = insert_lane(&rig, 2, LaneState::Running).await;
                rig.script.lock().unwrap().already_clean = step == RefusedAsClean;
                let (core, clock) = (rig.daemon.core().clone(), rig.clock.clone());
                match step {
                    Triggered => end_grant_without_a_wake(lost, &core, &clock).await,
                    Planning => {
                        *rig.planner.0.lock().unwrap() = Some(Box::new(move || {
                            Box::pin(
                                async move { end_grant_without_a_wake(lost, &core, &clock).await },
                            )
                        }));
                    }
                    LookingUpPull => rig.end_grant_after_answers_to(lost, |call| {
                        matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("pullRequest(number: $number) { id }"))
                    }),
                    RefusedAsClean => rig.end_grant_after_answers_to(lost, |call| {
                        matches!(call, RecordedCall::GraphqlMutation { query, .. } if query.contains(ENABLE_AUTO_MERGE))
                    }),
                }
                rig.deliver_review(review).await;

                let kept = lost == Lost::Nothing;
                let enables = usize::from(kept || step == RefusedAsClean);
                let merges = usize::from(kept && step == RefusedAsClean);
                assert_eq!(rig.mutations(ENABLE_AUTO_MERGE), enables, "{case}");
                assert_eq!(rig.mutations(DIRECT_MERGE), merges, "{case}");
                let armed = kept && step != RefusedAsClean;
                assert_eq!(rig.is_armed().await, armed, "{case}");
                let store = &rig.daemon.core().store;
                let lane = store.get_lane(&attempt).await.unwrap().unwrap();
                assert_eq!(lane.state == LaneState::ParkedArmed, kept, "{case}");
                let owed = store.owed_follow_ups(REPO).await.unwrap();
                assert!(owed.is_empty(), "{case}: {owed:?}");
                rig.daemon.shutdown().await.unwrap();
            });
        }
    }
}

impl Rig {
    fn reasons(&self) -> Value {
        let classification = self.checks(CLASSIFICATION).pop().unwrap();
        let text = classification["output"]["text"].as_str().unwrap();
        let attestation: Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        let listed = attestation["reasons"].as_array().unwrap().iter();
        let listed: Vec<_> = listed.map(|reason| reason.as_str().unwrap()).collect();
        assert_eq!(classification["conclusion"], "neutral");
        assert_eq!(classification["output"]["summary"], listed.join(", "));
        attestation["reasons"].clone()
    }

    async fn move_base(
        &mut self,
        digit: &str,
        edit: impl FnOnce(&mut HashMap<String, Value>, &str),
    ) {
        self.base = digit.repeat(40);
        {
            let live = &mut self.script.lock().unwrap().live;
            live.extend(ui_evidence(&self.base));
            edit(live, &self.base);
        }
        let head = self.heads[0].clone();
        self.publish_head(&head, true);
        self.github.clear();
        self.deliver_pull("synchronize", &head).await;
    }

    async fn review_again(&self) {
        self.github.clear();
        let review = self.checks("Pair review").pop().unwrap();
        self.deliver_review(review).await;
    }

    fn tree_reads(&self) -> usize {
        let calls = self.github.calls();
        let reads = |call: &&RecordedCall| matches!(call, RecordedCall::GraphqlQuery(query, _) if query.contains("VisualQaTree"));
        calls.iter().filter(reads).count()
    }

    fn warned(&self, message: &str) -> Vec<String> {
        let warnings = self.warnings.lock().unwrap();
        let named = warnings.iter().filter(|(known, _)| known == message);
        named.map(|(_, reason)| reason.clone()).collect()
    }
}

const WITHHELD: &str = "Visual QA classification withheld";
const EVIDENCE_REJECTED: &str = "Visual QA evidence rejected";

fn edit_scenario(live: &mut HashMap<String, Value>, base: &str, field: &str, value: Value) {
    let key = format!("{base}:qa/designs/7-demo/header.json");
    let mut scenario: Value = serde_json::from_str(live[&key]["text"].as_str().unwrap()).unwrap();
    scenario["implementation"]["commit"] = json!("c".repeat(40));
    *scenario.pointer_mut(field).unwrap() = value;
    let text = json!({"text": scenario.to_string(), "isTruncated": false});
    live.insert(key, text);
}

fn crowd_scenarios(live: &mut HashMap<String, Value>, base: &str) {
    let entry = json!({"name": "a", "oid": base, "size": 0, "mode": 0o040000});
    let entries = json!({"entries": vec![entry; 2_001]});
    live.insert(format!("{base}:qa"), entries);
}

fn remove_scenarios(live: &mut HashMap<String, Value>, base: &str) {
    live.insert(format!("{base}:qa"), json!({"entries": []}));
}

#[test]
fn a_rejected_screen_names_its_code_once_per_head_in_the_classification() {
    for codes in [
        "missing_reference",
        "reference_sha_mismatch",
        "invalid_recipe_pin",
        "recipe_scenario_mismatch",
        "no_eligible_scenario, unsupported_scenario",
        "no_eligible_scenario",
        "evidence_limit_exceeded",
        "unverified_head_repository",
        "mixed_acceptance_inputs",
    ] {
        let mut changed = vec!["ui/header.ts"];
        let mut expected = vec!["ui_paths_touched"];
        if codes == "mixed_acceptance_inputs" {
            changed.insert(0, "generated.json");
            expected.push("acceptance_inputs_changed");
        }
        expected.extend(codes.split(", "));
        with_changes(changed, async |rig: Rig| {
            {
                let script = &mut *rig.script.lock().unwrap();
                script.fork = (codes == "unverified_head_repository").then_some(PR);
                let (live, base) = (&mut script.live, rig.base.as_str());
                let mut edit = |field, value: &str| edit_scenario(live, base, field, json!(value));
                match codes {
                    "reference_sha_mismatch" => edit("/reference/sha256", "0"),
                    "invalid_recipe_pin" => edit("/recipe/revision", "secret/branch"),
                    "recipe_scenario_mismatch" => edit("/fixture/identity", "other"),
                    "no_eligible_scenario, unsupported_scenario" => edit("/version", "2"),
                    "no_eligible_scenario" => remove_scenarios(live, base),
                    "evidence_limit_exceeded" => crowd_scenarios(live, base),
                    "missing_reference" => {
                        let key = format!("{base}:qa/designs/7-demo");
                        let listed = listing_only(live, &key, Some(&["header.json"]));
                        live.insert(key, listed);
                    }
                    _ => {}
                }
            }
            for (logged, head) in rig.heads.iter().enumerate() {
                rig.publish_head(head, true);
                rig.deliver_pull("synchronize", head).await;
                for _ in 0..3 {
                    rig.review_again().await;
                }
                assert_eq!(rig.reasons(), json!(expected));
                assert_eq!(rig.warned(WITHHELD), vec![codes; logged + 1]);
            }
            let detailed = rig.warned(EVIDENCE_REJECTED);
            assert!(detailed.len() <= codes.split(", ").count(), "{detailed:?}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_reference_captured_at_a_fractional_scale_is_assessed() {
    for (viewport, [width, height]) in [
        (
            json!({"width": 393, "height": 851, "scale": 2.75}),
            [1081_u32, 2340],
        ),
        (
            json!({"width": 800, "height": 800, "scale": 1.1}),
            [880, 880],
        ),
    ] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            let base64 = &base64::engine::general_purpose::STANDARD;
            let mut png = base64.decode(PNG).unwrap();
            png[16..20].copy_from_slice(&width.to_be_bytes());
            png[20..24].copy_from_slice(&height.to_be_bytes());
            {
                let live = &mut rig.script.lock().unwrap().live;
                let blob = format!("/repos/{REPO}/git/blobs/{}", "b".repeat(40));
                live.get_mut(&blob).unwrap()["content"] = json!(base64.encode(&png));
                let digest = json!(sha256_hex(&png));
                edit_scenario(live, &rig.base, "/reference/sha256", digest);
                edit_scenario(live, &rig.base, "/viewport", viewport.clone());
            }
            let head = rig.heads[0].clone();
            rig.publish_head(&head, true);
            rig.deliver_pull("opened", &head).await;
            let classification = rig.checks(CLASSIFICATION).pop().unwrap();
            assert_eq!(classification["conclusion"], "success", "{viewport}");
            assert_eq!(rig.assessment().await["head_sha"], head);
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn an_unchanged_historical_scenario_is_logged_once_however_often_the_base_moves() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        for (digit, text, logged) in [("1", "{", 1), ("2", "{", 1), ("3", "{", 1), ("4", "{ ", 2)] {
            let add_broken = |live: &mut HashMap<String, Value>, base: &str| {
                let root = format!("{base}:qa");
                add_file(live, &root, "old.json", text);
                let old = json!({"text": text, "isTruncated": false});
                live.insert(format!("{root}/old.json"), old);
            };
            rig.move_base(digit, add_broken).await;
            let classification = rig.checks(CLASSIFICATION).pop().unwrap();
            assert_eq!(classification["conclusion"], "success", "{digit}");
            let found = rig.warned(EVIDENCE_REJECTED);
            assert_eq!(found.len(), logged, "{digit}: {found:?}");
        }
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn a_rejection_that_recurs_after_a_recovery_is_logged_again() {
    for (failure, causes) in [("missing", 1), ("unsupported", 2), ("mismatch", 1)] {
        with_rig("ui/header.ts", async |mut rig: Rig| {
            for (base, logged) in "1234345".chars().zip([1, 1, 1, 2, 2, 3, 3]) {
                let edit = |live: &mut _, sha: &_| match failure {
                    _ if base == '3' => {}
                    "missing" => remove_scenarios(live, sha),
                    "unsupported" => edit_scenario(live, sha, "/version", json!(2)),
                    _ => edit_scenario(live, sha, "/reference/sha256", json!("0")),
                };
                rig.move_base(&base.to_string(), edit).await;
                let found = rig.warned(EVIDENCE_REJECTED);
                assert_eq!(found.len(), causes * logged, "{failure} {base}: {found:?}");
            }
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn oversized_evidence_is_read_again_only_after_its_backoff_or_for_another_base() {
    with_rig("ui/header.ts", async |mut rig: Rig| {
        rig.move_base("5", crowd_scenarios).await;
        for (elapsed, reads) in [(0, 0), (14, 0), (1, 1), (15, 0), (14, 0), (1, 1)] {
            rig.clock.advance(elapsed);
            rig.review_again().await;
            assert_eq!(rig.tree_reads(), reads, "after {elapsed} more seconds");
        }
        rig.move_base("4", crowd_scenarios).await;
        assert_eq!(rig.tree_reads(), 1);
        assert_eq!(rig.warned(WITHHELD), ["evidence_limit_exceeded"]);
        rig.daemon.shutdown().await.unwrap();
    });
}

#[test]
fn withheld_acceptance_names_a_code_and_never_a_path() {
    use AuthorityAction::{AcceptanceChange, DesignApproval};

    let origin = Origin::create();
    for code in [
        "unmatched_companion",
        "invalid_companion",
        "unmatched_path",
        "allowlist_modified",
        "outside_design_scope",
    ] {
        let (action, changed) = match code {
            "unmatched_companion" => (AcceptanceChange, "generated.json"),
            "invalid_companion" => (
                AcceptanceChange,
                "generated.json recipes/screen/checks.json",
            ),
            "unmatched_path" => (AcceptanceChange, "generated.json src/lib.rs"),
            "allowlist_modified" => (DesignApproval, ".github/foreman.yml"),
            _ => (DesignApproval, "qa/designs/9-other/header.json"),
        };
        let changed = changed.split(' ').collect();
        with_changes_at(&origin, changed, async |rig: Rig| {
            let head = rig.heads[0].clone();
            {
                let live = &mut rig.script.lock().unwrap().live;
                let root = format!("{head}:");
                live.insert(root.clone(), json!({"entries": []}));
                add_file(live, &root, "generated.json", "{");
            }
            propose_acceptance(&rig, action, LaneState::Running).await;
            let grant = acceptance_grant(action);
            rig.run_founder_command_and_due_work("authority.grant", grant)
                .await;
            rig.publish_head(&head, true);
            for _ in 0..3 {
                rig.review_again().await;
            }
            let reason = format!("acceptance_only: {code}");
            assert_eq!(rig.reasons(), json!(["acceptance_inputs_changed", reason]));
            assert_eq!(rig.warned(WITHHELD).len(), 1, "{code}");
            rig.daemon.shutdown().await.unwrap();
        });
    }
}

#[test]
fn a_held_defect_never_delays_a_change_of_authority_review_or_head() {
    let action = AuthorityAction::AcceptanceChange;
    with_acceptance(&Origin::create(), action, async |rig: Rig| {
        let heads = rig.heads.clone();
        {
            let live = &mut rig.script.lock().unwrap().live;
            for (head, companion) in heads.iter().zip(["{", "{}"]) {
                let root = format!("{head}:");
                live.insert(root.clone(), json!({"entries": []}));
                add_file(live, &root, "generated.json", companion);
            }
        }
        propose_acceptance(&rig, action, LaneState::Running).await;
        rig.publish_head(&heads[0], true);
        let uncovered = format!(
            "acceptance_only: acceptance-change authority does not cover issue #{}",
            PR + 100
        );
        let defect = "acceptance_only: invalid_companion".to_owned();
        let reasons = |last: &String| json!(["acceptance_inputs_changed", last]);
        rig.review_again().await;
        assert_eq!(rig.reasons(), reasons(&uncovered));

        let (grant, revoke) = (
            acceptance_grant(action),
            json!({"repo": REPO, "id": "acceptance"}),
        );
        rig.run_founder_command_and_due_work("authority.grant", grant)
            .await;
        assert_eq!(rig.reasons(), reasons(&defect));
        rig.review_again().await;
        assert_eq!(rig.tree_reads(), 0);
        rig.run_founder_command_and_due_work("authority.revoke", revoke)
            .await;
        assert_eq!(rig.reasons(), reasons(&uncovered));
        let conclude_review = |conclusion: &str| {
            let checks = &mut rig.github.state().check_runs;
            let review = checks
                .iter_mut()
                .find(|check| check["name"] == "Pair review");
            review.unwrap()["conclusion"] = json!(conclusion);
        };
        conclude_review("failure");
        let mut again = acceptance_grant(action);
        again["id"] = json!("again");
        rig.run_founder_command_and_due_work("authority.grant", again)
            .await;
        assert_eq!(rig.reasons(), json!(["acceptance_inputs_changed"]));
        conclude_review("success");
        rig.review_again().await;
        assert_eq!(rig.reasons(), reasons(&defect));

        rig.move_live_pull(&heads[1], true);
        let pushed = json!({"updated_at": foreman_store::format_rfc3339_utc(NOW + 60)});
        rig.deliver_changed_pull("synchronize", &heads[1], pushed)
            .await;
        rig.review_again().await;
        assert_eq!(
            rig.gate_conclusion_and_delegation(),
            (json!("success"), true)
        );
        rig.daemon.shutdown().await.unwrap();
    });
}
