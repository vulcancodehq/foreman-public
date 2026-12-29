use foreman_ipc::transcript::{CapturedOutput, CapturedStream, OutputEnd};
use foreman_protocol::observability::{ERR_PAGE_TOO_SMALL, MIN_OBSERVABILITY_RESPONSE_BYTES};
use foreman_protocol::{ERR_FORBIDDEN, ERR_NOT_FOUND};
use foreman_test_support::HANG_GUARD;

use super::*;

const NOW: i64 = 1_700_000_000;
const DAY: i64 = 86_400;

fn exited<'a>(stdout: &'a str, stderr: &'a str) -> CapturedOutput<'a> {
    let stream = |text: &'a str| CapturedStream {
        bytes: text.as_bytes(),
        truncated: false,
    };
    CapturedOutput {
        stdout: stream(stdout),
        stderr: stream(stderr),
        end: OutputEnd::Exited,
    }
}

impl LoopHarness {
    async fn ask(&self, role: PeerRole, op: &str, params: Value) -> RpcResponse {
        self.svc
            .handle_request(Some(role), RpcRequest::new(op, params))
            .await
    }

    async fn error_code(&self, op: &str, params: Value) -> String {
        let response = self.ask(PeerRole::Founder, op, params).await;
        response.error().expect("a refusal").code.clone()
    }

    async fn summary(&self, job_id: &Value) -> Value {
        let page = self
            .call("reviewer.list_jobs", json!({"job_id": job_id}))
            .await;
        assert_eq!(page["jobs"].as_array().unwrap().len(), 1);
        page["jobs"][0].clone()
    }

    async fn transcript(&self, job_id: &Value) -> Vec<Value> {
        let mut params = json!({"job_id": job_id, "mode": "head", "max_lines": 3});
        let mut records = Vec::new();
        loop {
            let page = self.call("reviewer.transcript", params.clone()).await;
            for line in page["lines"].as_array().unwrap() {
                records.push(serde_json::from_str(line.as_str().unwrap()).unwrap());
            }
            if page["has_more"] == false {
                assert_eq!(page["status"], "eof");
                return records;
            }
            params["mode"] = json!("after");
            params["cursor"] = page["next_cursor"].clone();
        }
    }

    /// Admits a job that no service runs, and completes it unless `live`.
    async fn stored_job(&self, pr: u64, admitted_at_ms: i64, live: bool) -> String {
        let store = self.svc.store();
        let admitted = store.admit_review_job(ReviewAdmission {
            track: ReviewTrackKey::primary("acme/stored", pr),
            scope: ReviewScope::Full,
            loop_id: None,
            head_sha: "head",
            base_sha: "base",
            base_ref_name: "main",
            max_rounds: 5,
            now: admitted_at_ms / 1000,
            origin: None,
            facts: foreman_reviewerd::store::AdmissionFacts {
                admitted_at_ms: Some(admitted_at_ms),
                ..Default::default()
            },
        });
        let foreman_reviewerd::AdmitOutcome::Admitted(job) = admitted.await.unwrap() else {
            panic!("expected admission");
        };
        if !live {
            let done = JobCompletionUpdate {
                job_id: job.job_id.clone(),
                state: JobState::Failed,
                verdict: None,
                summary: None,
                review_url: None,
                check_run_id: None,
                error_code: None,
                error_message: None,
                payload_json: None,
                updated_at: NOW,
                completed_at: Some(NOW),
                timing: Default::default(),
            };
            store.complete_job(done).await.unwrap();
        }
        job.job_id
    }
}

fn texts<'a>(records: &'a [Value], subtask: &str, stream: &str) -> Vec<&'a str> {
    records
        .iter()
        .filter(|r| r["subtask"] == subtask && r["stream"] == stream)
        .map(|r| r["text"].as_str().unwrap())
        .collect()
}

fn events<'a>(records: &'a [Value], event: &str) -> Vec<&'a Value> {
    records.iter().filter(|r| r["event"] == event).collect()
}

#[tokio::test]
async fn a_split_review_keeps_one_scrubbed_transcript_and_a_measured_summary() {
    let h = LoopHarness::with_backend_gate(
        create_pr_repo("acme", "loop"),
        |cfg| cfg.review_mode = ReviewMode::Split,
        |req| {
            let role = req.job_id.rsplit('-').next().unwrap();
            let secret =
                format!("{role} {STUB_OPENAI_KEY} ghs_test_token\n{{\"role\":\"{role}\"}}");
            let stderr = match role {
                "security" => concat!("-----BE", "GIN PRIVATE KEY-----\na2V5\n"),
                _ => "plain\n",
            };
            req.transcript.output(exited(&secret, stderr));
            async {}
        },
    )
    .await;
    let verified = ReviewBackendOutput {
        answer: ReviewerAnswer::Verification {
            summary: "verified".into(),
            findings: vec![blocking("Lost write")],
            verification: vec![
                decided("correctness.1", CandidateDecision::Kept, Some(1)),
                decided("security.1", CandidateDecision::Rejected, None),
            ],
        },
        session_id: None,
    };
    let changes = |title| {
        let findings = vec![blocking(title)];
        Ok(reviewed(ReviewVerdict::RequestChanges, "c", findings))
    };
    h.roles.lock().unwrap().extend([
        ("correctness", changes("Lost write")),
        ("security", changes("Token in log")),
        (
            "compatibility",
            Ok(reviewed(ReviewVerdict::Approve, "fine", vec![])),
        ),
        ("verifier", Ok(verified)),
    ]);
    let done = h.review("full", None).await;
    assert_eq!(done["state"], "completed", "{done}");

    let records = h.transcript(&done["job_id"]).await;
    let mut invocations = HashSet::new();
    for role in ["correctness", "security", "compatibility", "verifier"] {
        let redacted = format!("{role} [REDACTED] [REDACTED]");
        let answer = format!("{{\"role\":\"{role}\"}}");
        assert_eq!(texts(&records, role, "stdout"), [&redacted, &answer]);
        let stderr = if role == "security" {
            "[REDACTED_PEM_BLOCK]"
        } else {
            "plain"
        };
        assert_eq!(texts(&records, role, "stderr"), [stderr], "{role}");
        let ids: HashSet<_> = records
            .iter()
            .filter(|r| r["subtask"] == role)
            .map(|r| r["invocation_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 1);
        invocations.extend(ids);
    }
    assert_eq!(invocations.len(), 4);
    let phases: Vec<_> = events(&records, "phase")
        .iter()
        .map(|r| r["phase"].as_str().unwrap().to_owned())
        .collect();
    let order = [
        "context_fetch",
        "workspace_prep",
        "context_fetch",
        "workspace_prep",
        "backend",
        "split_verify",
        "publish",
    ];
    assert_eq!(phases, order);
    assert_eq!(events(&records, "job_end")[0]["state"], "completed");

    let summary = h.summary(&done["job_id"]).await;
    for (field, expected) in [
        ("state", json!("completed")),
        ("verdict", json!("request_changes")),
        ("kind", json!("review")),
        ("harness", json!("codex")),
        ("model", json!("gpt-6.2-sol")),
        ("effort", json!("high")),
        ("admitted_at_ms", json!(NOW * 1000)),
        ("order_ts_ms", json!(NOW * 1000)),
        ("started_at_ms", json!(NOW * 1000)),
        ("completed_at_ms", json!(NOW * 1000)),
        ("current_phase", Value::Null),
        ("corr_issue", Value::Null),
        ("corr_source", Value::Null),
        ("origin_issue", Value::Null),
        (
            "findings_by_severity",
            json!({"low": 0, "medium": 0, "high": 1, "blocker": 0}),
        ),
        (
            "verifier_decisions",
            json!({"kept": 1, "rejected": 1, "duplicate": 0}),
        ),
        ("discussion_exchanges", json!(0)),
        ("capture_status", json!("partial")),
        ("bytes_dropped", json!(5)),
    ] {
        assert_eq!(summary[field], expected, "{field}");
    }
    assert!(summary["duration_ms"].is_u64());
    for phase in ["context", "workspace", "backend", "verify", "publish"] {
        let ms = &summary["phases_ms"][format!("{phase}_ms")];
        assert!(ms.is_u64(), "{phase}: {ms}");
    }
    let path = h.svc.config().state_dir.join("transcripts");
    let stored = path.join(format!("{}.jsonl", done["job_id"].as_str().unwrap()));
    let size = fs::metadata(stored).unwrap().len();
    assert_eq!(summary["transcript_bytes"], size);
    h.svc.shutdown().await;
}

#[tokio::test]
async fn a_split_review_without_candidates_says_that_no_verifier_ran() {
    let h = LoopHarness::configured(create_pr_repo("acme", "loop"), |cfg| {
        cfg.review_mode = ReviewMode::Split;
    })
    .await;
    let fine = || Ok(reviewed(ReviewVerdict::Approve, "fine", vec![]));
    let roles = ["correctness", "security", "compatibility"];
    h.roles
        .lock()
        .unwrap()
        .extend(roles.map(|role| (role, fine())));
    let done = h.review("full", None).await;
    let records = h.transcript(&done["job_id"]).await;
    assert_eq!(events(&records, "verifier_skipped").len(), 1);
    let summary = h.summary(&done["job_id"]).await;
    assert_eq!(summary["phases_ms"]["verify_ms"], Value::Null);
    let none = json!({"kept": 0, "rejected": 0, "duplicate": 0});
    assert_eq!(summary["verifier_decisions"], none);
    h.svc.shutdown().await;
}

#[tokio::test]
async fn a_retried_discussion_records_each_session_on_its_own() {
    let h = LoopHarness::with_backend_gate(
        create_pr_repo("acme", "loop"),
        |_| {},
        |req| {
            let resumed = req.resume_session_id.is_some();
            let text = format!("resumed={resumed}\n");
            req.transcript.output(exited(&text, ""));
            async {}
        },
    )
    .await;
    let mut answer = reviewed(
        ReviewVerdict::RequestChanges,
        "no",
        vec![blocking("Lost write")],
    );
    answer.session_id = Some("s-1".into());
    let review = h.review("full", Some(answer)).await;
    let lost = Err(BackendError::NonZeroExit {
        status: Some(1),
        stderr: "gone".into(),
    });
    let kept = Ok(discussed(FindingDisposition::Maintained, "still", "s-2"));
    let params = json!({
        "repo": "acme/loop", "pr": 5, "loop_id": review["loop_id"], "round": 1,
        "finding_id": "1.1", "message": "why", "corr_issue": 41,
    });
    let done = h.job("reviewer.discuss", params, vec![lost, kept]).await;
    assert_eq!(done["state"], "completed", "{done}");

    let records = h.transcript(&done["job_id"]).await;
    let sessions = texts(&records, "discussion", "stdout");
    assert_eq!(sessions, ["resumed=true", "resumed=false"]);
    let ends = events(&records, "invocation_end");
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0]["outcome"], "nonzero_exit");
    assert_eq!(ends[1]["outcome"], "answered");
    assert_ne!(ends[0]["invocation_id"], ends[1]["invocation_id"]);
    let summary = h.summary(&done["job_id"]).await;
    assert_eq!(summary["kind"], "discuss");
    assert_eq!(summary["resolutions_by_disposition"]["maintained"], 1);
    assert_eq!(summary["verifier_decisions"], Value::Null);
    assert_eq!(summary["corr_issue"], 41);
    assert_eq!(summary["corr_source"], "founder_hint");
    for id in [&done["job_id"], &review["job_id"]] {
        assert_eq!(h.summary(id).await["discussion_exchanges"], 1);
    }
    h.svc.shutdown().await;
}

#[tokio::test]
async fn a_job_that_was_cut_off_never_claims_a_complete_transcript() {
    for (output, answer, state, error, capture) in [
        (
            None,
            BackendError::Cancelled,
            "cancelled",
            "cancelled",
            "unavailable",
        ),
        (
            Some("one\n"),
            BackendError::Cancelled,
            "cancelled",
            "cancelled",
            "partial",
        ),
        (
            None,
            BackendError::Timeout(Duration::from_secs(1)),
            "failed",
            "timeout",
            "unavailable",
        ),
        (
            Some("one\n"),
            BackendError::Timeout(Duration::from_secs(1)),
            "failed",
            "timeout",
            "partial",
        ),
    ] {
        let (started, mut sessions) = unbounded_channel();
        let h = LoopHarness::with_backend_gate(
            create_pr_repo("acme", "loop"),
            |_| {},
            move |req| {
                if let Some(output) = output {
                    req.transcript.output(exited(output, ""));
                }
                let (release, wait) = oneshot::channel();
                started.send(release).unwrap();
                async move {
                    let _ = wait.await;
                }
            },
        )
        .await;
        h.answers.lock().unwrap().push_back(Err(answer));
        let (head, base) = h.pull.lock().unwrap().clone();
        let params = json!({
            "repo": "acme/loop", "pr": 5, "head_sha": head, "base_sha": base,
            "base_ref_name": "main"
        });
        let job = h.call("reviewer.review", params).await["job_id"].clone();
        let release = sessions.recv().await.unwrap();
        let live = h.summary(&job).await;
        assert_eq!(live["current_phase"], "backend");
        assert_eq!(live["capture_status"], "active");
        assert_eq!(live["findings_by_severity"], Value::Null);
        assert_eq!(live["duration_ms"], Value::Null);
        if state == "cancelled" {
            let reason = format!("stop {STUB_OPENAI_KEY}");
            let cancel = json!({"job_id": job, "reason": reason});
            let reply = h.call("reviewer.cancel", cancel);
            if output.is_some() {
                let mut stop = h.calls.lock().unwrap().last().unwrap().cancel.clone();
                tokio::time::timeout(HANG_GUARD, async {
                    tokio::join!(reply, async {
                        stop.wait_for(Option::is_some).await.unwrap();
                        release.send(()).unwrap();
                    })
                })
                .await
                .expect("cancellation should wake the gated backend");
            } else {
                assert_eq!(reply.await["state"], "cancelling");
                release.send(()).unwrap();
            }
        } else {
            release.send(()).unwrap();
        }
        h.call("reviewer.wait", json!({"job_id": job})).await;

        let summary = h.summary(&job).await;
        assert_eq!(summary["state"], state);
        assert_eq!(summary["error_code"], error);
        assert_eq!(summary["current_phase"], "backend");
        assert_eq!(summary["capture_status"], capture, "{state} {output:?}");
        assert_eq!(summary["bytes_dropped"], Value::Null);
        assert_eq!(summary["findings_by_severity"], Value::Null);
        let records = h.transcript(&job).await;
        let end = events(&records, "job_end")[0];
        assert_eq!(
            (&end["state"], &end["phase"]),
            (&json!(state), &json!("backend"))
        );
        assert_eq!(end["error_code"], error);
        let invocation = events(&records, "invocation_end")[0];
        if state == "cancelled" {
            assert_eq!(end["reason"], "stop [REDACTED]");
        } else {
            assert_eq!(invocation["outcome"], "timed_out");
        }
        h.svc.shutdown().await;
    }
}

#[tokio::test]
async fn output_that_the_scrubber_discarded_stays_out_of_the_metadata() {
    const DISCARDED: &str = "unterminated-model-fragment";
    let failed = || {
        Err(BackendError::NonZeroExit {
            status: Some(3),
            stderr: format!("failed\n{DISCARDED}"),
        })
    };
    let changes = || {
        let findings = vec![blocking("Lost write")];
        Ok(reviewed(ReviewVerdict::RequestChanges, "c", findings))
    };
    let invalid = || {
        Err(BackendError::InvalidOutput {
            detail: format!("unknown field `{DISCARDED}`"),
        })
    };
    let concerns = ["correctness", "security", "compatibility"];
    for (whole, roles, outcome) in [
        (Some(failed()), vec![], "nonzero_exit"),
        (Some(invalid()), vec![], "invalid_output"),
        (
            None,
            concerns.map(|role| (role, failed())).into(),
            "nonzero_exit",
        ),
        (
            None,
            concerns
                .map(|role| (role, changes()))
                .into_iter()
                .chain([("verifier", failed())])
                .collect(),
            "nonzero_exit",
        ),
    ] {
        let split = whole.is_none();
        let h = LoopHarness::with_backend_gate(
            create_pr_repo("acme", "loop"),
            move |cfg| {
                if split {
                    cfg.review_mode = ReviewMode::Split;
                }
            },
            |req| {
                let stderr = format!("failed\n{DISCARDED}");
                req.transcript.output(exited("", &stderr));
                async {}
            },
        )
        .await;
        h.answers.lock().unwrap().extend(whole);
        h.roles.lock().unwrap().extend(roles);
        let done = h.review("full", None).await;
        assert_eq!(done["error_code"], "backend_error", "{done}");
        assert!(done["error_message"].as_str().unwrap().contains(DISCARDED));

        let records = h.transcript(&done["job_id"]).await;
        for record in &records {
            assert!(!record.to_string().contains(DISCARDED), "{record}");
        }
        assert!(!events(&records, "fragment_discarded").is_empty());
        let ends = events(&records, "invocation_end");
        let end = ends.iter().find(|end| end["outcome"] == outcome).unwrap();
        let exit_code = (outcome == "nonzero_exit").then_some(3);
        assert_eq!(end.get("exit_code"), exit_code.map(Value::from).as_ref());
        let end = events(&records, "job_end")[0];
        assert_eq!(
            (&end["state"], &end["error_code"], &end["reason"]),
            (&json!("failed"), &json!("backend_error"), &Value::Null)
        );
        h.svc.shutdown().await;
    }
}

#[tokio::test]
async fn only_the_founder_reads_jobs_and_transcripts() {
    let h = LoopHarness::start().await;
    let job = h.stored_job(1, NOW * 1000, false).await;
    let requests = [
        ("reviewer.list_jobs", json!({})),
        ("reviewer.list_jobs", json!({"unknown": 1})),
        (
            "reviewer.transcript",
            json!({"job_id": job, "mode": "head"}),
        ),
        (
            "reviewer.transcript",
            json!({"job_id": "../x", "mode": "head"}),
        ),
    ];
    for role in [PeerRole::LanePrimary, PeerRole::LaneRouted] {
        for (op, params) in &requests {
            for capability in [None, Some("v1.any")] {
                let mut params = params.clone();
                if let Some(capability) = capability {
                    params["capability"] = json!(capability);
                }
                let refused = h.ask(role, op, params).await;
                assert_eq!(refused.error().unwrap().code, ERR_FORBIDDEN, "{op}");
            }
        }
    }
    let unknown = Uuid::new_v4().to_string();
    for (op, params, code) in [
        (
            "reviewer.transcript",
            json!({"job_id": unknown, "mode": "head"}),
            ERR_NOT_FOUND,
        ),
        (
            "reviewer.transcript",
            json!({"job_id": job.to_uppercase(), "mode": "head"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.transcript",
            json!({"job_id": "../../reviewerd", "mode": "head"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.transcript",
            json!({"job_id": job, "mode": "after"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.list_jobs",
            json!({"capability": "v1.any"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.list_jobs",
            json!({"kind": "x"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.list_jobs",
            json!({"limit": 0}),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.list_jobs",
            json!({"limit": 201}),
            ERR_INVALID_PARAMS,
        ),
        (
            "reviewer.list_jobs",
            json!({"cursor": "x"}),
            ERR_INVALID_PARAMS,
        ),
    ] {
        assert_eq!(h.error_code(op, params.clone()).await, code, "{params}");
    }
    let page = h
        .call(
            "reviewer.transcript",
            json!({"job_id": job, "mode": "tail"}),
        )
        .await;
    assert_eq!(page["status"], "unavailable");
    h.svc.shutdown().await;
}

#[tokio::test]
async fn job_pages_fit_the_callers_budget_and_skip_jobs_admitted_after_the_first() {
    let h = LoopHarness::start().await;
    let base_ms = NOW * 1000 - 100_000;
    let mut expected = Vec::new();
    for (pr, offset) in [(1, 30), (2, 10), (3, 20), (4, 20), (5, 20)] {
        let id = h.stored_job(pr, base_ms + offset, false).await;
        expected.push((base_ms + offset, id));
    }
    expected.sort_unstable();
    expected.reverse();
    let expected: Vec<_> = expected.into_iter().map(|(_, id)| id).collect();

    for (limit, max_response_bytes) in [(200, 960 * 1024), (2, 960 * 1024), (200, 3000)] {
        let mut params = json!({"limit": limit, "max_response_bytes": max_response_bytes});
        let (mut seen, mut pages) = (Vec::new(), 0);
        loop {
            let request = RpcRequest::new("reviewer.list_jobs", params.clone());
            let response = h.svc.handle_request(Some(PeerRole::Founder), request).await;
            assert!(serde_json::to_vec(&response).unwrap().len() <= max_response_bytes);
            let page = response.result().unwrap();
            let jobs = page["jobs"].as_array().unwrap();
            seen.extend(
                jobs.iter()
                    .map(|job| job["job_id"].as_str().unwrap().to_owned()),
            );
            pages += 1;
            if pages == 1 {
                let later = NOW * 1000 + limit + max_response_bytes as i64;
                let pr = 100 + limit as u64 + max_response_bytes as u64;
                h.stored_job(pr, later, false).await;
            }
            if page["next_cursor"].is_null() {
                break;
            }
            params["cursor"] = page["next_cursor"].clone();
        }
        assert_eq!(seen, expected, "{limit} {max_response_bytes}");
        assert_eq!(pages > 1, limit == 2 || max_response_bytes == 3000);
    }
    for (op, params) in [
        ("reviewer.list_jobs", json!({"max_response_bytes": 128})),
        (
            "reviewer.list_jobs",
            json!({"max_response_bytes": 128, "kind": "k".repeat(200)}),
        ),
    ] {
        let refused = h.ask(PeerRole::Founder, op, params).await;
        let code = &refused.error().unwrap().code;
        assert!([ERR_PAGE_TOO_SMALL, ERR_INVALID_PARAMS].contains(&code.as_str()));
        let size = serde_json::to_vec(&refused).unwrap().len();
        assert!(size <= MIN_OBSERVABILITY_RESPONSE_BYTES, "{size}");
    }
    h.svc.shutdown().await;
}

#[tokio::test]
async fn retention_removes_transcripts_and_phase_times_but_never_a_job() {
    let h = LoopHarness::start().await;
    let done = h
        .review("full", Some(reviewed(ReviewVerdict::Approve, "ok", vec![])))
        .await;
    let job = &done["job_id"];
    let live = h.stored_job(9, NOW * 1000, true).await;
    let dir = h.svc.config().state_dir.join("transcripts");
    let orphan = dir.join(format!("{}.jsonl", Uuid::new_v4()));
    let live_file = dir.join(format!("{live}.jsonl"));
    for path in [&orphan, &live_file] {
        fs::write(path, "{}\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let read = json!({"job_id": job, "mode": "tail", "max_lines": 1});

    h.clock.advance(14 * DAY - 1);
    h.svc.prune_observability().await;
    let page = h.call("reviewer.transcript", read.clone()).await;
    assert_eq!(page["status"], "eof");
    let cursor = page["next_cursor"].clone();

    h.clock.advance(1);
    h.svc.prune_observability().await;
    let after = json!({"job_id": job, "mode": "after", "cursor": cursor});
    for params in [read, after] {
        let page = h.call("reviewer.transcript", params).await;
        assert_eq!(page["status"], "pruned");
        assert_eq!(page["capture_status"], "pruned");
    }
    let summary = h.summary(job).await;
    assert_eq!(summary["capture_status"], "pruned");
    assert!(summary["phases_ms"].is_object());
    assert!(live_file.exists());

    h.clock.advance(76 * DAY);
    h.svc.prune_observability().await;
    let summary = h.summary(job).await;
    assert_eq!(summary["phases_ms"], Value::Null);
    assert!(summary["duration_ms"].is_u64());
    let result = h.call("reviewer.result", json!({"job_id": job})).await;
    assert_eq!(result["verdict"], "approve");
    assert!(live_file.exists());
    h.svc.shutdown().await;
}

#[tokio::test]
async fn startup_and_maintenance_bound_the_base_trees_of_a_repository() {
    let h = LoopHarness::start().await;
    let repo = h.svc.config().state_dir.join("bases/acme/loop");
    let tree = |digit: char| repo.join(digit.to_string().repeat(40));
    let seal = |digit: char, mode| {
        fs::set_permissions(tree(digit), fs::Permissions::from_mode(mode)).unwrap();
    };
    let plant = |digits: &str| {
        for digit in digits.chars() {
            fs::create_dir_all(tree(digit)).unwrap();
            fs::write(tree(digit).join("file"), b"sealed").unwrap();
            let age = Duration::from_secs(digit.to_digit(10).unwrap().into());
            let dir = fs::File::open(tree(digit)).unwrap();
            dir.set_modified(std::time::UNIX_EPOCH + age).unwrap();
            seal(digit, 0o555);
        }
    };
    let retained = || -> String { ('1'..='7').filter(|&digit| tree(digit).exists()).collect() };

    plant("12345");
    h.svc.recover_orphaned_jobs().await.unwrap();
    let after_startup = retained();
    plant("67");
    h.svc.prune_observability().await;
    let after_maintenance = retained();
    after_maintenance
        .chars()
        .for_each(|digit| seal(digit, 0o755));
    assert_eq!([after_startup, after_maintenance], ["345", "567"]);
    h.svc.shutdown().await;
}

#[tokio::test]
async fn a_founder_can_name_the_lane_of_a_review_but_not_invent_one() {
    let h = LoopHarness::start().await;
    let (head, base) = h.pull.lock().unwrap().clone();
    let attempt = Uuid::new_v4();
    let mut params = json!({
        "repo": "acme/loop", "pr": 5, "head_sha": head, "base_sha": base,
        "base_ref_name": "main", "corr_issue": 0, "corr_attempt_id": attempt,
    });
    let code = h.error_code("reviewer.review", params.clone()).await;
    assert_eq!(code, ERR_INVALID_PARAMS);
    params["corr_issue"] = json!(12);
    let approve = Ok(reviewed(ReviewVerdict::Approve, "ok", vec![]));
    let done = h.job("reviewer.review", params, vec![approve]).await;
    let summary = h.summary(&done["job_id"]).await;
    assert_eq!(summary["corr_issue"], 12);
    assert_eq!(summary["corr_attempt_id"], json!(attempt));
    assert_eq!(summary["corr_source"], "founder_hint");
    assert_eq!(summary["origin_issue"], Value::Null);
    for (filter, found) in [
        (json!({"issue": 12}), 1),
        (json!({"attempt_id": attempt}), 1),
        (json!({"issue": 13}), 0),
        (json!({"repo": "Acme/Loop", "pr": 5, "round": 1}), 1),
        (json!({"kind": "discuss"}), 0),
        (json!({"reviewer_id": "secondary"}), 0),
        (json!({"since_ms": NOW * 1000}), 1),
        (json!({"since_ms": NOW * 1000 + 1}), 0),
    ] {
        let page = h.call("reviewer.list_jobs", filter.clone()).await;
        assert_eq!(page["jobs"].as_array().unwrap().len(), found, "{filter}");
    }
    h.svc.shutdown().await;
}
