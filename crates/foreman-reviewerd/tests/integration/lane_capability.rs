use std::sync::{Arc, Mutex};

use foreman_protocol::{
    CapClaims, ERR_CAPABILITY_REVOKED, ERR_UNAUTHORIZED_CAPABILITY, LaneAccount,
    MeasureIssueDecision, MeasureVerdictKind, PeerRole, RpcRequest, RpcResponse,
};
use foreman_reviewerd::AdmitOutcome;
use foreman_reviewerd::backend::BackendError;
use foreman_reviewerd::rpc::{
    ERR_BROKER_ERROR, ERR_FORBIDDEN, ERR_GITHUB_ERROR, ERR_INVALID_PARAMS, ERR_STALE_PR,
};
use foreman_reviewerd::service::ReviewerService;
use foreman_reviewerd::store::{
    FindingCategory, FindingSeverity, JobCompletionUpdate, JobOrigin, JobState, ReviewAdmission,
    ReviewFinding, ReviewRoundRecord, ReviewScope, ReviewTrackKey, ReviewVerdict,
};
use foreman_test_support::{AtomicClock, FakeCapabilityBroker, TestGitRepo, lane_claims};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Semaphore;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::reviewerd_e2e::{
    ScriptedBackend, StubBroker, build_service_with_config, passed_performance_issue,
    performance_decision, performance_decision_summary, test_config,
};

const NOW: i64 = 1_700_000_000;
const REPO: &str = "acme/lanes";
const OTHER_REPO: &str = "acme/other";
const ISSUE: u64 = 12;
const SIBLING: u64 = 13;

const OWN_PR: u64 = 12;
const SIBLING_PR: u64 = 13;
const FORK_PR: u64 = 14;
const DELETED_FORK_PR: u64 = 15;
const MISSING_PR: u64 = 16;
const REFUSED_PR: u64 = 17;

struct Lanes {
    svc: Arc<ReviewerService>,
    github: MockServer,
    head_on_github: Arc<Mutex<Option<String>>>,
    broker: Arc<FakeCapabilityBroker>,
    clock: Arc<AtomicClock>,
    sessions: Arc<Semaphore>,
    base: String,
    head: String,
    _repo: TestGitRepo,
    _tmp: TempDir,
}

struct Job {
    id: String,
    loop_id: String,
}

impl Lanes {
    async fn start() -> Self {
        let (repo, base, head) = TestGitRepo::with_pr_branch(
            "acme",
            "lanes",
            "feat/12-own",
            &[("a.txt", b"v1\n")],
            &[("a.txt", b"v2\n")],
        );
        let head_on_github = Arc::new(Mutex::new(Some(head.clone())));
        let github = mock_github(&base, Arc::clone(&head_on_github)).await;
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(
            tmp.path().join("state"),
            tmp.path().join("reviewer.sock"),
            tmp.path().join("broker.sock"),
            Url::parse(&github.uri()).unwrap(),
            repo.git_base_url.clone(),
        );
        let stub = StubBroker::with_openai();
        let broker = Arc::clone(&stub.capabilities);
        let clock = Arc::new(AtomicClock::new(NOW));
        let sessions = Arc::new(Semaphore::new(0));
        let entered = Arc::clone(&sessions);
        let backend = ScriptedBackend(Arc::new(move |_, mut cancel| {
            entered.add_permits(1);
            Box::pin(async move {
                let _ = cancel.wait_for(Option::is_some).await;
                Err(BackendError::Cancelled)
            })
        }));
        let svc = build_service_with_config(cfg, Arc::new(stub), Arc::new(backend), clock.clone());
        Self {
            svc,
            github,
            head_on_github,
            broker,
            clock,
            sessions,
            base,
            head,
            _repo: repo,
            _tmp: tmp,
        }
    }

    async fn call(&self, role: PeerRole, op: &str, params: Value) -> RpcResponse {
        self.svc
            .handle_request(Some(role), RpcRequest::new(op, params))
            .await
    }

    async fn lane_error_code(&self, claims: &CapClaims, op: &str, params: Value) -> Option<String> {
        let role = match claims.account {
            LaneAccount::Primary => PeerRole::LanePrimary,
            LaneAccount::Routed => PeerRole::LaneRouted,
        };
        let params = with_capability(params, json!(self.broker.sign(claims)));
        let response = self.call(role, op, params).await;
        response.error().map(|error| error.code.clone())
    }

    async fn finished_job(&self, repo: &str, pr: u64, origin: Option<&CapClaims>) -> Job {
        let origin = origin.map(JobOrigin::from);
        let store = self.svc.store();
        let admitted = store
            .admit_review_job(ReviewAdmission {
                track: ReviewTrackKey::primary(repo, pr),
                scope: ReviewScope::NewLoop,
                loop_id: None,
                head_sha: &self.head,
                base_sha: &self.base,
                base_ref_name: "main",
                max_rounds: 5,
                now: NOW,
                origin: origin.as_ref(),
                facts: Default::default(),
            })
            .await
            .unwrap();
        let AdmitOutcome::Admitted(job) = admitted else {
            panic!("{admitted:?}")
        };
        store
            .complete_job(JobCompletionUpdate {
                job_id: job.job_id.clone(),
                state: JobState::Completed,
                verdict: Some(ReviewVerdict::RequestChanges),
                summary: Some("secret summary".into()),
                review_url: None,
                check_run_id: None,
                error_code: None,
                error_message: None,
                payload_json: None,
                updated_at: NOW,
                completed_at: Some(NOW),
                timing: Default::default(),
            })
            .await
            .unwrap();
        Job {
            id: job.job_id,
            loop_id: job.loop_id,
        }
    }

    async fn record_open_finding(&self, job: &Job) {
        self.svc
            .store()
            .insert_round(ReviewRoundRecord {
                loop_id: job.loop_id.clone(),
                round: 1,
                job_id: job.id.clone(),
                head_sha: self.head.clone(),
                base_sha: self.base.clone(),
                base_ref_name: "main".into(),
                merge_base_sha: self.base.clone(),
                verdict: ReviewVerdict::RequestChanges,
                findings: vec![ReviewFinding {
                    id: "1.1".into(),
                    severity: FindingSeverity::High,
                    category: FindingCategory::Defect,
                    path: None,
                    line: None,
                    title: "title".into(),
                    body: "body".into(),
                    previous: None,
                }],
                review_url: None,
                session_id: None,
                created_at: NOW,
            })
            .await
            .unwrap();
    }

    fn pull_calls(&self, repo: &str, pr: u64, loop_id: &str) -> [(&'static str, Value); 5] {
        let finding = |field: &str| {
            json!({
                "repo": repo, "pr": pr, "loop_id": loop_id, "round": 1, "finding_id": "1.1",
                (field): "text"
            })
        };
        [
            ("reviewer.review", self.review(repo, pr, &self.head)),
            ("reviewer.discuss", finding("message")),
            ("reviewer.respond", finding("response")),
            (
                "reviewer.merge_plan",
                json!({
                    "repo": repo, "pr": pr, "head_sha": self.head, "base_sha": self.base,
                    "base_ref_name": "main", "default_branch": "main",
                    "declaration_identity": "c".repeat(64)
                }),
            ),
            ("reviewer.cancel", json!({ "repo": repo, "pr": pr })),
        ]
    }

    fn review(&self, repo: &str, pr: u64, head: &str) -> Value {
        json!({
            "repo": repo, "pr": pr, "head_sha": head, "base_sha": self.base,
            "base_ref_name": "main"
        })
    }

    async fn performance(&self, issues: Value, hint: Option<&String>) -> Value {
        let mut params = json!({
            "repo": REPO, "pr": OWN_PR, "head_sha": self.head, "base_sha": self.base,
            "base_ref_name": "main", "default_branch": "main", "issues": issues
        });
        if let Some(hint) = hint {
            params["declaration_identity"] = json!(hint);
        }
        let plan = self
            .call(PeerRole::Founder, "reviewer.merge_plan", params)
            .await;
        plan.result().unwrap()["performance"].clone()
    }

    fn performance_run(
        &self,
        declaration: &str,
        verdict: MeasureVerdictKind,
        issues: Vec<MeasureIssueDecision>,
    ) -> Value {
        let decision =
            performance_decision((REPO, OWN_PR, &self.head), declaration, verdict, issues);
        json!({
            "id": 1, "name": "Performance evidence", "head_sha": self.head,
            "status": "completed", "conclusion": "success", "app": { "id": 999 },
            "output": { "summary": performance_decision_summary(&decision) }
        })
    }

    fn stored_rows(&self) -> Vec<String> {
        let db = rusqlite::Connection::open(self.svc.config().db_path()).unwrap();
        let mut rows = Vec::new();
        for sql in [
            "SELECT job_id || state || updated_at || COALESCE(origin_issue, '') FROM review_jobs",
            "SELECT loop_id || updated_at FROM review_loops",
            "SELECT loop_id || round FROM review_rounds",
            "SELECT discussion_id FROM review_discussions",
            "SELECT repo || pr_number FROM performance_decisions",
        ] {
            let mut statement = db.prepare(sql).unwrap();
            let found = statement.query_map([], |row| row.get(0)).unwrap();
            rows.extend(found.map(Result::unwrap));
        }
        rows
    }

    fn move_head(&self, head: Option<&str>) {
        *self.head_on_github.lock().unwrap() = head.map(ToOwned::to_owned);
    }

    async fn github_calls(&self) -> usize {
        self.github.received_requests().await.unwrap().len()
    }

    async fn stop(self) {
        self.svc.shutdown_active_jobs().await;
        self.svc.store().shutdown().await.unwrap();
    }
}

async fn mock_github(base: &str, head: Arc<Mutex<Option<String>>>) -> MockServer {
    let github = MockServer::start().await;
    let same_repo = json!({ "full_name": "Acme/Lanes" });
    for (pr, branch, repo) in [
        (OWN_PR, "feat/12-own", same_repo.clone()),
        (SIBLING_PR, "feat/13-sibling", same_repo),
        (
            FORK_PR,
            "feat/12-fork",
            json!({ "full_name": "fork/lanes" }),
        ),
        (DELETED_FORK_PR, "feat/12-gone", Value::Null),
    ] {
        Mock::given(method("GET"))
            .and(path_regex(format!(
                "^/repos/acme/(lanes|other)/pulls/{pr}$"
            )))
            .respond_with({
                let (base, head) = (base.to_owned(), Arc::clone(&head));
                move |_: &Request| match &*head.lock().unwrap() {
                    Some(head) => ResponseTemplate::new(200).set_body_json(json!({
                        "head": { "sha": head, "ref": branch, "repo": repo },
                        "base": { "sha": base, "ref": "main", "repo": { "full_name": REPO } },
                        "body": ""
                    })),
                    None => ResponseTemplate::new(404).set_body_json(json!({ "message": "no" })),
                }
            })
            .mount(&github)
            .await;
    }
    for (pr, status) in [(MISSING_PR, 404), (REFUSED_PR, 422)] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/{REPO}/pulls/{pr}")))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "message": "no" })))
            .mount(&github)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "repository": { "pullRequest": {
                "title": "t", "body": "b",
                "closingIssuesReferences": { "totalCount": 0, "nodes": [] }
            } }
        } })))
        .mount(&github)
        .await;
    Mock::given(path_regex(format!("^/repos/{REPO}/check-runs")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": 5 })))
        .mount(&github)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("/commits/[0-9a-f]+/check-runs$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "check_runs": [] })))
        .mount(&github)
        .await;
    github
}

fn with_capability(mut params: Value, capability: Value) -> Value {
    params["capability"] = capability;
    params
}

fn job_calls(job: &Job) -> [(&'static str, Value); 4] {
    [
        "reviewer.status",
        "reviewer.result",
        "reviewer.wait",
        "reviewer.cancel",
    ]
    .map(|op| (op, json!({ "job_id": job.id })))
}

fn lane(issue: u64) -> CapClaims {
    lane_claims(REPO, issue, LaneAccount::Primary, NOW + 3600)
}

#[tokio::test]
async fn every_operation_refuses_an_unproven_lane_before_it_reads_or_changes_anything() {
    let lanes = Lanes::start().await;
    let own = lane(ISSUE);
    let job = lanes.finished_job(REPO, OWN_PR, Some(&own)).await;
    lanes.record_open_finding(&job).await;
    let calls: Vec<_> = lanes
        .pull_calls(REPO, OWN_PR, &job.loop_id)
        .into_iter()
        .chain(job_calls(&job))
        .collect();
    let sign = |claims: CapClaims| json!(lanes.broker.sign(&claims));
    let valid = sign(own.clone());
    let revoked = lane(ISSUE);
    lanes.broker.revoke(revoked.cap_id);
    let forged = FakeCapabilityBroker::arc().sign(&own);
    let unauthorized = ERR_UNAUTHORIZED_CAPABILITY;
    let routed = LaneAccount::Routed;
    let cases = [
        ("missing", None, unauthorized),
        ("empty", Some(json!("")), unauthorized),
        ("malformed", Some(json!("v1.a.b")), unauthorized),
        ("number", Some(json!(5)), ERR_INVALID_PARAMS),
        ("null", Some(Value::Null), ERR_INVALID_PARAMS),
        ("forged", Some(json!(forged)), unauthorized),
        (
            "expired",
            Some(sign(CapClaims {
                exp_unix: NOW,
                ..own.clone()
            })),
            unauthorized,
        ),
        (
            "other account",
            Some(sign(CapClaims {
                account: routed,
                ..own.clone()
            })),
            unauthorized,
        ),
        ("revoked", Some(sign(revoked)), ERR_CAPABILITY_REVOKED),
    ];
    let stored = lanes.stored_rows();
    let refuse = async |name: &str, capability: Option<Value>, code: &str| {
        for (op, params) in calls.clone() {
            let params = match &capability {
                Some(capability) => with_capability(params, capability.clone()),
                None => params,
            };
            let response = lanes.call(PeerRole::LanePrimary, op, params).await;
            let error = response
                .error()
                .unwrap_or_else(|| panic!("{name}: {op} passed"));
            assert_eq!(error.code, code, "{name}: {op}");
        }
    };
    for (name, capability, code) in cases {
        refuse(name, capability, code).await;
    }
    lanes.broker.set_reachable(false);
    refuse("broker down", Some(valid.clone()), ERR_BROKER_ERROR).await;
    lanes.broker.set_reachable(true);
    lanes.broker.restart();
    refuse("broker restarted", Some(valid), unauthorized).await;

    assert_eq!(lanes.stored_rows(), stored);
    assert_eq!(lanes.github_calls().await, 0);
    lanes.stop().await;
}

#[tokio::test]
async fn a_lane_job_is_linked_to_the_verified_lane_and_never_to_a_hint() {
    let lanes = Lanes::start().await;
    let own = lane(ISSUE);
    let review = lanes.review(REPO, OWN_PR, &lanes.head);
    let stored = lanes.stored_rows();
    for (hint, value) in [
        ("corr_issue", json!(ISSUE)),
        ("corr_attempt_id", json!(own.attempt_id)),
    ] {
        let mut params = review.clone();
        params[hint] = value;
        let code = lanes.lane_error_code(&own, "reviewer.review", params).await;
        assert_eq!(code.as_deref(), Some(ERR_FORBIDDEN), "{hint}");
    }
    assert_eq!(lanes.stored_rows(), stored);

    let code = lanes.lane_error_code(&own, "reviewer.review", review).await;
    assert_eq!(code, None);
    let issue = json!({ "issue": ISSUE, "attempt_id": own.attempt_id });
    let listed = lanes
        .call(PeerRole::Founder, "reviewer.list_jobs", issue)
        .await;
    let job = &listed.result().unwrap()["jobs"][0];
    for field in ["origin", "corr"] {
        assert_eq!(job[format!("{field}_issue")], ISSUE);
        assert_eq!(job[format!("{field}_attempt_id")], json!(own.attempt_id));
    }
    assert_eq!(job["corr_source"], "cap_claims");
    lanes.stop().await;
}

#[tokio::test]
async fn an_expiring_capability_stops_working_and_ping_never_needs_one() {
    let lanes = Lanes::start().await;
    let own = lane(ISSUE);
    let job = lanes.finished_job(REPO, OWN_PR, Some(&own)).await;
    let status = json!({ "job_id": job.id });
    let code = lanes
        .lane_error_code(&own, "reviewer.status", status.clone())
        .await;
    assert_eq!(code, None);
    lanes.clock.set(own.exp_unix);
    let code = lanes.lane_error_code(&own, "reviewer.status", status).await;
    assert_eq!(code.as_deref(), Some(ERR_UNAUTHORIZED_CAPABILITY));
    for role in [
        PeerRole::LanePrimary,
        PeerRole::LaneRouted,
        PeerRole::Founder,
    ] {
        let ping = lanes.call(role, "reviewer.ping", json!({})).await;
        assert_eq!(ping.result().unwrap()["workflow_claims_supported"], true);
        let params = json!({ "capability": lanes.broker.sign(&own) });
        let refused = lanes.call(role, "reviewer.ping", params).await;
        assert_eq!(refused.error().unwrap().code, ERR_INVALID_PARAMS);
    }
    lanes.stop().await;
}

#[tokio::test]
async fn a_lane_reaches_only_the_jobs_of_its_issue() {
    let lanes = Lanes::start().await;
    let (own, sibling) = (lane(ISSUE), lane(SIBLING));
    let elsewhere = lane_claims(OTHER_REPO, ISSUE, LaneAccount::Primary, NOW + 3600);
    let cases = [
        ("own", REPO, OWN_PR, Some(&own), None),
        (
            "sibling",
            REPO,
            SIBLING_PR,
            Some(&sibling),
            Some(ERR_FORBIDDEN),
        ),
        (
            "same issue elsewhere",
            OTHER_REPO,
            OWN_PR,
            Some(&elsewhere),
            Some(ERR_FORBIDDEN),
        ),
        ("founder on the own PR", REPO, OWN_PR, None, None),
        (
            "founder on a sibling PR",
            REPO,
            SIBLING_PR,
            None,
            Some(ERR_FORBIDDEN),
        ),
        (
            "founder on a fork PR",
            REPO,
            FORK_PR,
            None,
            Some(ERR_FORBIDDEN),
        ),
        (
            "founder on a deleted fork",
            REPO,
            DELETED_FORK_PR,
            None,
            Some(ERR_FORBIDDEN),
        ),
        (
            "founder on a missing PR",
            REPO,
            MISSING_PR,
            None,
            Some(ERR_FORBIDDEN),
        ),
        (
            "founder, GitHub refuses",
            REPO,
            REFUSED_PR,
            None,
            Some(ERR_GITHUB_ERROR),
        ),
    ];
    let resumed = lane_claims("Acme/Lanes", ISSUE, LaneAccount::Routed, NOW + 3600);
    for (name, repo, pr, origin, refusal) in cases {
        let job = lanes.finished_job(repo, pr, origin).await;
        for (op, params) in job_calls(&job) {
            for claims in [&own, &resumed] {
                let code = lanes.lane_error_code(claims, op, params.clone()).await;
                assert_eq!(code.as_deref(), refusal, "{name}: {op}");
            }
            let founder = lanes.call(PeerRole::Founder, op, params).await;
            assert!(founder.is_ok(), "{name}: {op}: {founder:?}");
        }
    }
    lanes.stop().await;
}

#[tokio::test]
async fn a_lane_acts_only_on_pull_requests_of_its_issue() {
    let lanes = Lanes::start().await;
    let own = lane(ISSUE);
    let job = lanes.finished_job(REPO, SIBLING_PR, None).await;
    lanes.record_open_finding(&job).await;
    let stored = lanes.stored_rows();
    let refused = async |claims: &CapClaims, repo: &str, pr: u64, expected: &str| {
        for (op, params) in lanes.pull_calls(repo, pr, &job.loop_id) {
            let code = lanes.lane_error_code(claims, op, params).await;
            assert_eq!(code.as_deref(), Some(expected), "{repo}#{pr}: {op}");
        }
    };
    refused(&own, OTHER_REPO, OWN_PR, ERR_UNAUTHORIZED_CAPABILITY).await;
    assert_eq!(lanes.github_calls().await, 0);
    for (pr, code) in [
        (SIBLING_PR, ERR_FORBIDDEN),
        (FORK_PR, ERR_FORBIDDEN),
        (DELETED_FORK_PR, ERR_FORBIDDEN),
        (MISSING_PR, ERR_FORBIDDEN),
        (REFUSED_PR, ERR_GITHUB_ERROR),
    ] {
        refused(&own, REPO, pr, code).await;
    }
    refused(&lane(SIBLING), REPO, OWN_PR, ERR_FORBIDDEN).await;

    let stale = lanes.review(REPO, OWN_PR, &"d".repeat(40));
    let cancel = json!({ "repo": REPO, "pr": OWN_PR });
    for (op, params, expected) in [
        ("reviewer.review", stale.clone(), Some(ERR_STALE_PR)),
        ("reviewer.cancel", cancel.clone(), None),
        ("reviewer.review", stale, Some(ERR_STALE_PR)),
        (
            "reviewer.review",
            lanes.review(REPO, SIBLING_PR, &lanes.head),
            Some(ERR_FORBIDDEN),
        ),
    ] {
        let code = lanes.lane_error_code(&own, op, params).await;
        assert_eq!(code.as_deref(), expected, "{op}");
    }
    let before = lanes.github_calls().await;
    let resumed = lane_claims(REPO, ISSUE, LaneAccount::Routed, NOW + 3600);
    for claims in [&own, &resumed] {
        assert_eq!(
            lanes
                .lane_error_code(claims, "reviewer.cancel", cancel.clone())
                .await,
            None
        );
    }
    assert_eq!(
        lanes.github_calls().await,
        before,
        "a confirmed owner is cached"
    );
    assert_eq!(lanes.stored_rows(), stored);
    lanes.stop().await;
}

#[tokio::test]
async fn a_displaced_head_is_stale_however_the_daemon_learned_of_its_successor() {
    let lanes = Lanes::start().await;
    let (own, sibling) = (lane(ISSUE), lane(SIBLING));
    let displaced = lanes.head.clone();
    let (current, unknown) = ("b".repeat(40), "d".repeat(40));
    let review = |head: &str| ("reviewer.review", lanes.review(REPO, OWN_PR, head));
    let [.., (merge_plan, merge_displaced), _] = lanes.pull_calls(REPO, OWN_PR, "");
    let call = async |claims: &CapClaims, (op, params): (&str, Value)| {
        lanes.lane_error_code(claims, op, params).await
    };
    let stale = Some(ERR_STALE_PR.to_owned());

    for observer in ["another lookup", "a sibling lane", "a merge plan", "a job"] {
        lanes.move_head(Some(&displaced));
        assert_eq!(call(&own, review(&unknown)).await, stale, "{observer}");
        lanes.move_head(Some(&current));
        match observer {
            "another lookup" => assert_eq!(call(&own, review(&unknown)).await, stale),
            "a sibling lane" => assert_eq!(
                call(&sibling, review(&current)).await.as_deref(),
                Some(ERR_FORBIDDEN)
            ),
            "a merge plan" => assert_eq!(
                call(&own, (merge_plan, merge_displaced.clone())).await,
                stale
            ),
            _ => {
                let (op, params) = review(&displaced);
                let params = with_capability(params, json!(lanes.broker.sign(&own)));
                let started = lanes.call(PeerRole::LanePrimary, op, params).await;
                let id = started.result().unwrap()["job_id"].clone();
                let wait = ("reviewer.wait", json!({ "job_id": id }));
                assert_eq!(call(&own, wait).await, stale);
            }
        }
        let stored = lanes.stored_rows();
        assert_eq!(call(&own, review(&displaced)).await, stale, "{observer}");
        assert_eq!(lanes.stored_rows(), stored, "{observer}");
    }

    lanes.move_head(None);
    assert_eq!(call(&own, review(&current)).await, None);
    lanes.stop().await;
}

#[tokio::test]
async fn a_running_job_keeps_its_origin_and_ignores_sibling_lanes() {
    let lanes = Lanes::start().await;
    let (own, sibling) = (lane(ISSUE), lane(SIBLING));
    let origin = async |job_id: &str| {
        let job = lanes.svc.store().get_job(job_id).await.unwrap().unwrap();
        (job.state, job.origin)
    };
    let previous = lanes.finished_job(REPO, OWN_PR, None).await;
    lanes.record_open_finding(&previous).await;
    let discuss = json!({
        "repo": REPO, "pr": OWN_PR, "loop_id": previous.loop_id, "round": 1,
        "finding_id": "1.1", "message": "why"
    });
    let review = lanes.review(REPO, OWN_PR, &lanes.head);
    for (op, params) in [
        ("reviewer.discuss", discuss),
        ("reviewer.review", review.clone()),
    ] {
        let params = with_capability(params, json!(lanes.broker.sign(&own)));
        let started = lanes.call(PeerRole::LanePrimary, op, params).await;
        let started = started
            .result()
            .unwrap_or_else(|| panic!("{op}: {started:?}"));
        let job = Job {
            id: started["job_id"].as_str().unwrap().to_owned(),
            loop_id: String::new(),
        };
        lanes.sessions.acquire().await.unwrap().forget();
        let running = (JobState::Running, Some(JobOrigin::from(&own)));
        assert_eq!(origin(&job.id).await, running, "{op}");

        let by_pull = ("reviewer.cancel", json!({ "repo": REPO, "pr": OWN_PR }));
        for (sibling_op, params) in job_calls(&job).into_iter().chain([by_pull]) {
            let code = lanes.lane_error_code(&sibling, sibling_op, params).await;
            assert_eq!(code.as_deref(), Some(ERR_FORBIDDEN), "{op}: {sibling_op}");
        }
        assert_eq!(origin(&job.id).await, running, "{op}");

        let resumed = lane_claims(REPO, ISSUE, LaneAccount::Routed, NOW + 3600);
        let id = json!({ "job_id": job.id });
        let (waited, cancelled) = tokio::join!(
            lanes.lane_error_code(&own, "reviewer.wait", id.clone()),
            lanes.lane_error_code(&resumed, "reviewer.cancel", id.clone()),
        );
        assert_eq!((waited, cancelled), (None, None), "{op}");
        let settled = (JobState::Cancelled, Some(JobOrigin::from(&own)));
        assert_eq!(origin(&job.id).await, settled, "{op}");
    }

    let params = with_capability(review, json!(lanes.broker.sign(&own)));
    let founder = lanes
        .call(PeerRole::Founder, "reviewer.review", params)
        .await;
    let id = founder.result().unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(origin(&id).await.1, None);
    lanes.stop().await;
}

#[tokio::test]
async fn a_founder_capability_must_still_be_a_string() {
    let lanes = Lanes::start().await;
    let status = json!({ "job_id": Uuid::nil(), "capability": 5 });
    let refused = lanes
        .call(PeerRole::Founder, "reviewer.status", status)
        .await;
    assert_eq!(refused.error().unwrap().code, ERR_INVALID_PARAMS);
    lanes.stop().await;
}

fn performance_checks(runs: &[Value]) -> Mock {
    Mock::given(method("GET"))
        .and(path_regex("/commits/[0-9a-f]+/check-runs$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": runs.len(), "check_runs": runs
        })))
        .with_priority(1)
}

#[tokio::test]
async fn merge_plan_arms_performance_only_on_the_newest_trusted_run_for_the_exact_head() {
    let yaml = "contract: 2\nareas: [core]\n";
    let trusted = foreman_contract::sha256::sha256_hex(yaml.as_bytes());
    let digest = "d".repeat(64);
    let lanes = Lanes::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "repository": { "object": { "text": yaml } }
        } })))
        .with_priority(1)
        .mount(&lanes.github)
        .await;
    let passing = lanes.performance_run(
        &trusted,
        MeasureVerdictKind::Passed,
        vec![passed_performance_issue(ISSUE, &digest)],
    );
    let with = |field: &str, value: Value| {
        let mut run = passing.clone();
        run[field] = value;
        run
    };
    let mut newer_failure = with("id", json!(2));
    newer_failure["conclusion"] = json!("failure");
    let mut no_sha = passing.clone();
    no_sha.as_object_mut().unwrap().remove("head_sha");
    let blocked = |reason: &str| Some(json!({ "status": "blocked", "reasons": [reason] }));
    let rows = [
        (
            "spoofed issuer",
            vec![with("app", json!({ "id": 1 }))],
            blocked("no-decision"),
        ),
        (
            "no issuer",
            vec![with("app", Value::Null)],
            blocked("no-decision"),
        ),
        (
            "another head",
            vec![with("head_sha", json!("c".repeat(40)))],
            blocked("no-decision"),
        ),
        (
            "superseded run",
            vec![newer_failure, passing.clone()],
            blocked("decision-not-success"),
        ),
        ("missing sha", vec![no_sha], None),
        (
            "trusted run",
            vec![passing.clone()],
            Some(json!({ "status": "allowed", "verdict": "passed", "source": "check_run" })),
        ),
    ];
    for (case, runs, expected) in rows {
        performance_checks(&runs)
            .up_to_n_times(1)
            .mount(&lanes.github)
            .await;
        let params = json!({
            "repo": REPO, "pr": OWN_PR, "head_sha": lanes.head, "base_sha": lanes.base,
            "base_ref_name": "main", "default_branch": "main",
            "issues": [{ "number": ISSUE, "block_digest": digest, "has_bullet": true }]
        });
        let plan = lanes
            .call(PeerRole::Founder, "reviewer.merge_plan", params)
            .await;
        match expected {
            Some(expected) => assert_eq!(plan.result().unwrap()["performance"], expected, "{case}"),
            None => assert_eq!(plan.error().unwrap().code, ERR_GITHUB_ERROR, "{case}"),
        }
    }
    lanes.stop().await;
}

#[tokio::test]
async fn merge_plan_judges_performance_by_the_trusted_declaration_and_never_by_the_hint() {
    let yaml = "contract: 2\r\nareas: [core]\r\n";
    let trusted = foreman_contract::sha256::sha256_hex(b"contract: 2\nareas: [core]\n");
    let (stale, digest) = ("c".repeat(64), "d".repeat(64));
    let differs = json!({ "status": "blocked", "reasons": ["declaration-differs"] });
    for (case, file, decided, hint, allowed) in [
        ("omitted", Some(yaml), &trusted, None, true),
        ("current", Some(yaml), &trusted, Some(&trusted), true),
        ("stale hint", Some(yaml), &trusted, Some(&stale), false),
        ("stale decision", Some(yaml), &stale, None, false),
        ("stale pair", Some(yaml), &stale, Some(&stale), false),
        ("unreadable", None, &trusted, Some(&trusted), false),
    ] {
        let lanes = Lanes::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
                "repository": { "object": file.map(|text| json!({ "text": text })) }
            } })))
            .with_priority(1)
            .mount(&lanes.github)
            .await;
        let run = lanes.performance_run(
            decided,
            MeasureVerdictKind::Passed,
            vec![passed_performance_issue(ISSUE, &digest)],
        );
        performance_checks(&[run]).mount(&lanes.github).await;
        let issues = json!([{ "number": ISSUE, "block_digest": digest, "has_bullet": true }]);
        let performance = lanes.performance(issues, hint).await;
        if allowed {
            assert_eq!(performance["status"], "allowed", "{case}: {performance}");
        } else {
            assert_eq!(performance, differs, "{case}");
        }
        lanes.stop().await;
    }
}

#[tokio::test]
async fn merge_plan_finds_a_stored_performance_decision_without_a_declaration_hint() {
    let yaml = "contract: 2\nareas: [core]\n";
    let trusted = foreman_contract::sha256::sha256_hex(yaml.as_bytes());
    let stale = "c".repeat(64);
    let lanes = Lanes::start().await;
    let served = Arc::new(Mutex::new(Some(yaml)));
    let shown = Arc::clone(&served);
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains(".github/foreman.yml"))
        .respond_with(move |_: &Request| {
            let object = shown.lock().unwrap().map(|text| json!({ "text": text }));
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "repository": { "object": object } } }))
        })
        .with_priority(1)
        .mount(&lanes.github)
        .await;
    let plan = async |hint| lanes.performance(json!([]), hint).await;
    let allowed =
        |source: &str| json!({ "status": "allowed", "verdict": "none", "source": source });
    let blocked = |reason: &str| json!({ "status": "blocked", "reasons": [reason] });

    for hint in [None, Some(&trusted), Some(&stale)] {
        assert_eq!(plan(hint).await, allowed("not_required"), "{hint:?}");
    }
    let requests = lanes.github.received_requests().await.unwrap();
    assert!(
        !requests.iter().any(|request| {
            String::from_utf8_lossy(&request.body).contains(".github/foreman.yml")
        })
    );

    let run = lanes.performance_run(&trusted, MeasureVerdictKind::None, vec![]);
    performance_checks(&[run])
        .up_to_n_times(1)
        .mount(&lanes.github)
        .await;
    for (hint, source) in [
        (None, "check_run"),
        (Some(&trusted), "local_store"),
        (None, "local_store"),
    ] {
        assert_eq!(plan(hint).await, allowed(source), "{hint:?}");
    }
    assert_eq!(plan(Some(&stale)).await, blocked("declaration-differs"));

    let moved = "contract: 2\nareas: [core, web]\n";
    let current = foreman_contract::sha256::sha256_hex(moved.as_bytes());
    for (file, hint) in [
        (Some(moved), None),
        (Some(moved), Some(&trusted)),
        (Some(moved), Some(&current)),
        (None, None),
    ] {
        *served.lock().unwrap() = file;
        let performance = plan(hint).await;
        assert_eq!(
            performance,
            blocked("declaration-differs"),
            "{file:?} {hint:?}"
        );
    }

    *served.lock().unwrap() = Some(yaml);
    let db = rusqlite::Connection::open(lanes.svc.config().db_path()).unwrap();
    db.execute(
        "INSERT INTO performance_decisions
         SELECT repo, pr_number, head_sha, ?1, block_digest, 'failed', issues_json,
                decided_at + 1, recorded_at + 1 FROM performance_decisions",
        [&stale],
    )
    .unwrap();
    assert_eq!(plan(None).await, allowed("local_store"));
    db.execute("UPDATE performance_decisions SET verdict = 'failed'", [])
        .unwrap();
    assert_eq!(plan(None).await, blocked("decision-not-success"));
    lanes.stop().await;
}
