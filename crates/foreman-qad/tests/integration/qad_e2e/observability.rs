use foreman_protocol::observability::{ERR_PAGE_TOO_SMALL, MIN_OBSERVABILITY_RESPONSE_BYTES};
use foreman_store::{
    AssessmentOutcome, NewQaAssessment, NewQaAssessmentScreen, QaAssessmentEnd, QaRunVerdict,
    ScreenResult,
};

use super::*;

const NOW_MS: i64 = 1_700_000_200_000;
const DAY_MS: i64 = 86_400_000;

impl TestRig {
    async fn founder(&self, op: &str, params: Value) -> Value {
        rpc_ok(&self.cfg.founder_socket_path, op, params).await
    }

    async fn listed(&self, filter: Value) -> Vec<Value> {
        let page = self.founder("qa.list_assessments", filter).await;
        page["assessments"].as_array().unwrap().clone()
    }

    async fn detail(&self, assessment: &Value) -> Value {
        let params = json!({"assessment_id": assessment["assessment_id"]});
        self.founder("qa.assessment_detail", params).await
    }

    async fn records(&self, assessment: &Value) -> Vec<Value> {
        let id = &assessment["assessment_id"];
        let params = json!({"assessment_id": id, "mode": "head", "max_lines": 2000});
        let page = self.founder("qa.transcript", params).await;
        assert_eq!(page["status"], "eof");
        let lines = page["lines"].as_array().unwrap().iter();
        lines
            .map(|line| serde_json::from_str(line.as_str().unwrap()).unwrap())
            .collect()
    }

    fn transcript_path(&self, id: &str) -> PathBuf {
        let state = self.cfg.state_db_path.parent().unwrap();
        state.join("transcripts").join(format!("{id}.jsonl"))
    }

    async fn stop(self) {
        self.tx.send(true).unwrap();
        self.task.await.unwrap().unwrap();
        self.svc.store().shutdown().await.unwrap();
    }
}

fn event<'a>(records: &'a [Value], name: &str) -> &'a Value {
    let found = records.iter().find(|record| record["event"] == name);
    found.unwrap_or_else(|| panic!("no {name} in {records:?}"))
}

struct Rig {
    rig: TestRig,
    gh: MockServer,
    png: Vec<u8>,
    _dir: tempfile::TempDir,
}

async fn rig(configure: impl FnOnce(&mut MockCapture), harness: Option<VisionBackend>) -> Rig {
    let dir = tempdir().unwrap();
    let gh = MockServer::start().await;
    let png = make_png(32, 32, [8, 24, 32, 255], None);
    let mut capture = MockCapture::new(BTreeMap::from([("header".to_owned(), png.clone())]));
    configure(&mut capture);
    let layer = qad_system_layer(dir.path(), &gh.uri());
    let rig = spawn_qad_with_backends(
        QadConfig::from_layers(layer, None, dir.path()).unwrap(),
        Store::open(dir.path().join("qad.db")).unwrap(),
        (capture, "", harness),
        (UID_FOUNDER, Default::default()),
    );
    Rig {
        rig,
        gh,
        png,
        _dir: dir,
    }
}

#[tokio::test]
async fn the_history_is_refused_everywhere_but_to_the_founder_on_the_founder_channel() {
    let Rig { rig, _dir, .. } = rig(|_| {}, None).await;
    let id = Uuid::new_v4();
    for (op, params) in [
        ("qa.list_assessments", json!({})),
        ("qa.assessment_detail", json!({"assessment_id": id})),
        ("qa.assessment_detail", json!({"assessment_id": "../x"})),
        (
            "qa.transcript",
            json!({"assessment_id": id, "mode": "head"}),
        ),
        ("qa.transcript", json!({"unknown": 1})),
    ] {
        for (channel, role) in [
            (QaChannel::Lane, PeerRole::Founder),
            (QaChannel::Lane, PeerRole::LanePrimary),
            (QaChannel::Lane, PeerRole::LaneRouted),
            (QaChannel::Founder, PeerRole::LanePrimary),
            (QaChannel::Founder, PeerRole::LaneRouted),
        ] {
            let request = RpcRequest::new(op, params.clone());
            let refused = rig.svc.handle_request(channel, Some(role), request).await;
            assert_eq!(refused.error().unwrap().code, ERR_FORBIDDEN, "{op}");
        }
    }
    let lane = &rig.cfg.lane_socket_path;
    let refused = rpc_raw(lane, "qa.list_assessments", json!({})).await;
    assert_eq!(refused.error().unwrap().code, ERR_FORBIDDEN);

    let founder = &rig.cfg.founder_socket_path;
    let simple = id.simple().to_string();
    for (op, params, code) in [
        (
            "qa.assessment_detail",
            json!({"assessment_id": id}),
            ERR_NOT_FOUND,
        ),
        (
            "qa.transcript",
            json!({"assessment_id": id, "mode": "head"}),
            ERR_NOT_FOUND,
        ),
        (
            "qa.transcript",
            json!({"assessment_id": "../../qad", "mode": "head"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "qa.transcript",
            json!({"assessment_id": simple, "mode": "head"}),
            ERR_INVALID_PARAMS,
        ),
        (
            "qa.assessment_detail",
            json!({"assessment_id": simple}),
            ERR_INVALID_PARAMS,
        ),
        (
            "qa.list_assessments",
            json!({"assessment_id": simple}),
            ERR_INVALID_PARAMS,
        ),
        (
            "qa.list_assessments",
            json!({"limit": 201}),
            ERR_INVALID_PARAMS,
        ),
    ] {
        let refused = rpc_raw(founder, op, params.clone()).await;
        assert_eq!(refused.error().unwrap().code, code, "{op} {params}");
    }
    rig.stop().await;
}

#[tokio::test]
async fn an_early_failure_stays_in_the_history_after_a_successful_retry() {
    let merge = hex_n('c', 40);
    let Rig { rig, gh, png, _dir } = rig(
        |capture| capture.stdout_summary = format!("{PRIVATE_CAPTION} with ghs_qa"),
        None,
    )
    .await;
    mock_default_branch_check(&gh, &merge, 1).await;
    let mut params = managed_assessment(42, &merge, &hex_n('b', 40), &png);
    params["target"] = json!("default_branch");
    params["screens"][0]["private_contents"] = json!({"caption": PRIVATE_CAPTION});
    let attempt = Uuid::new_v4();
    params["corr_issue"] = json!(0);
    let founder = &rig.cfg.founder_socket_path;
    let refused = rpc_raw(founder, "qa.assess", params.clone()).await;
    assert_eq!(refused.error().unwrap().code, ERR_INVALID_PARAMS);
    params["corr_issue"] = json!(41);
    params["corr_attempt_id"] = json!(attempt);

    let broken = BrokerClientError::Io(std::io::ErrorKind::ConnectionRefused.into());
    *rig.broker.qa_token_error.lock().unwrap() = Some(broken);
    let refused = rpc_raw(founder, "qa.assess", params.clone()).await;
    assert_eq!(refused.error().unwrap().code, ERR_BROKER_ERROR);
    let [failed] = rig.listed(json!({})).await.try_into().unwrap();
    let before = rig.detail(&failed).await;
    rig.founder("qa.assess", params).await;

    let both = rig.listed(json!({"scenario_id": "header"})).await;
    assert_eq!(both.len(), 2);
    assert_eq!(rig.detail(&failed).await, before);
    assert_eq!(before["assessment"]["status"], "failed");
    assert_eq!(before["assessment"]["error_code"], ERR_BROKER_ERROR);
    assert_eq!(before["screens"][0]["status"], "skipped");

    let passed = both
        .iter()
        .find(|row| row["status"] == "completed")
        .unwrap();
    for (field, expected) in [
        ("request_task_id", json!("managed-42")),
        ("target_kind", json!("default_branch")),
        ("pr", json!(42)),
        ("corr_issue", json!(41)),
        ("corr_attempt_id", json!(attempt)),
        ("corr_source", json!("founder_hint")),
        ("harness", json!("claude")),
        ("model", json!("sonnet")),
        ("screens_total", json!(1)),
        ("screens_passed", json!(1)),
        ("vision_invoked", json!(1)),
        ("started_at_ms", json!(NOW_MS)),
        ("ended_at_ms", json!(NOW_MS)),
        ("capture_status", json!("complete")),
        ("bytes_dropped", json!(0)),
        ("error_code", Value::Null),
    ] {
        assert_eq!(passed[field], expected, "{field}");
    }
    assert!(passed.get("screens").is_none());
    assert!(passed["duration_ms"].is_u64());
    for (phase, ran) in [
        ("capture", true),
        ("baseline", false),
        ("vision", true),
        ("publish", true),
    ] {
        let ms = &passed["phases_ms"][format!("{phase}_ms")];
        assert_eq!(ms.is_u64(), ran, "{phase}");
    }
    let screen = &rig.detail(passed).await["screens"][0];
    assert_eq!(screen["verdict"], "passed");
    assert_eq!(screen["linked_run_id"], Value::Null);
    let records = rig.records(passed).await;
    let texts: Vec<_> = records.iter().filter_map(|r| r["text"].as_str()).collect();
    assert_eq!(texts, ["[REDACTED] with [REDACTED]"]);
    assert_eq!(event(&records, "assessment_end")["outcome"], "finished");

    std::fs::remove_file(rig.transcript_path(failed["assessment_id"].as_str().unwrap())).unwrap();
    let read = json!({"assessment_id": failed["assessment_id"], "mode": "tail"});
    let gone = rig.founder("qa.transcript", read).await;
    assert_eq!(gone["status"], "unavailable");
    assert_eq!(rig.listed(json!({"scenario_id": "header"})).await.len(), 2);
    rig.stop().await;
}

#[tokio::test]
async fn results_that_cannot_be_published_keep_their_verdicts_and_runs() {
    let Rig { rig, png, _dir, .. } = rig(|_| {}, None).await;
    let mut params = managed_assessment(42, &hex_n('a', 40), &hex_n('b', 40), &png);
    params.as_object_mut().unwrap().remove("run_id");
    params["screens"][0]["reference_is_passing_baseline"] = json!(true);
    let founder = &rig.cfg.founder_socket_path;
    let refused = rpc_raw(founder, "qa.assess", params).await;
    assert_eq!(refused.error().unwrap().code, ERR_GITHUB_ERROR);
    let [row] = rig.listed(json!({"pr": 42})).await.try_into().unwrap();
    assert_eq!(row["status"], "failed");
    assert_eq!(row["error_code"], ERR_GITHUB_ERROR);
    assert_eq!(row["screens_passed"], 1);
    assert_eq!(row["vision_invoked"], 0);
    let screen = &rig.detail(&row).await["screens"][0];
    assert_eq!(screen["verdict"], "passed");
    assert_eq!(screen["failing_phase"], "publish");
    let run = screen["linked_run_id"].as_str().unwrap();
    let head = hex_n('a', 40);
    let store = rig.svc.store();
    let runs = store.list_qa_runs_for_pr_head("acme/app", 42, &head).await;
    assert_eq!(runs.unwrap()[0].run_id, run);
    let records = rig.records(&row).await;
    assert_eq!(event(&records, "assessment_end")["publishing"], true);
    rig.stop().await;
}

#[tokio::test]
async fn a_cancelled_assessment_records_why_and_claims_no_output() {
    let Rig { rig, png, _dir, .. } = rig(|_| {}, None).await;
    let (active, _release) = rig.broker.gate_token();
    let founder = rig.cfg.founder_socket_path.clone();
    let params = managed_assessment(42, &hex_n('a', 40), &hex_n('b', 40), &png);
    let run = tokio::spawn(async move { rpc_raw(&founder, "qa.assess", params).await });
    active.await.unwrap();
    let [live] = rig.listed(json!({})).await.try_into().unwrap();
    assert_eq!(live["status"], "running");
    assert_eq!(live["capture_status"], "active");
    assert_eq!(rig.detail(&live).await["screens"][0]["status"], "pending");
    let cancel = json!({"run_id": "managed-42", "reason": "superseded"});
    rig.founder("qa.cancel", cancel).await;
    let refused = run.await.unwrap();
    assert_eq!(refused.error().unwrap().code, ERR_CANCELLED);
    let [row] = rig.listed(json!({})).await.try_into().unwrap();
    assert_eq!(row["status"], "cancelled");
    assert_eq!(row["error_code"], ERR_CANCELLED);
    assert_eq!(row["capture_status"], "unavailable");
    assert_eq!(row["bytes_dropped"], Value::Null);
    assert_eq!(rig.detail(&row).await["screens"][0]["status"], "skipped");
    let records = rig.records(&row).await;
    let end = event(&records, "assessment_end");
    assert_eq!(
        (&end["outcome"], &end["reason"]),
        (&json!("cancelled"), &json!("superseded"))
    );
    assert_eq!(end["error_code"], ERR_CANCELLED);
    rig.stop().await;
}

#[tokio::test]
async fn a_failed_vision_model_leaves_only_scrubbed_complete_output() {
    const VISION_TOKEN: &str = "synthetic-opaque-vision-credential";
    const DISCARDED: &str = "unterminated-model-fragment";
    for target in ["default_branch", "pull"] {
        let home = tempdir().unwrap();
        let harness = VisionBackend::new(VisionBackendConfig {
            command: None,
            qa_home: home.path().to_path_buf(),
            vision_tmp_dir: None,
            timeout: Duration::from_secs(5),
            credential_env: HashMap::from([(
                "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
                SecretString::from(VISION_TOKEN),
            )]),
        })
        .with_session_transport(Arc::new(FailedVisionTransport(format!(
            "refused {VISION_TOKEN}\n{DISCARDED}"
        ))));
        let merge = hex_n('c', 40);
        let Rig { rig, gh, png, _dir } = rig(|_| {}, Some(harness)).await;
        let checks = u64::from(target == "default_branch");
        mock_default_branch_check(&gh, &merge, checks).await;
        let mut params = managed_assessment(42, &merge, &hex_n('b', 40), &png);
        params["target"] = json!(target);
        params.as_object_mut().unwrap().remove("run_id");
        let answer = rpc_raw(&rig.cfg.founder_socket_path, "qa.assess", params).await;
        let outcome = if target == "pull" {
            let refused = answer.error().unwrap();
            assert_eq!(refused.code, ERR_QA_ERROR);
            assert!(refused.message.contains(DISCARDED));
            "failed"
        } else {
            assert_eq!(answer.result().unwrap()["verdict"], "blocked");
            "finished"
        };
        let [row] = rig.listed(json!({})).await.try_into().unwrap();
        assert_eq!(
            (&row["status"], &row["screens_failed"]),
            (&json!("failed"), &json!(1))
        );
        let screen = &rig.detail(&row).await["screens"][0];
        assert_eq!(screen["error_code"], "vision_failed");
        assert_eq!(screen["failing_phase"], "vision");
        assert_eq!(screen["vision_invoked"], true);
        let records = rig.records(&row).await;
        let stderr = records.iter().find(|r| r["stream"] == "stderr").unwrap();
        assert_eq!(stderr["text"], "refused [REDACTED]");
        assert_eq!(
            (&stderr["phase"], &stderr["scenario_id"]),
            (&json!("vision"), &json!("header"))
        );
        for record in &records {
            assert!(!record.to_string().contains(DISCARDED), "{record}");
        }
        event(&records, "fragment_discarded");
        assert_eq!(event(&records, "invocation_start")["harness"], "claude");
        let end = event(&records, "invocation_end");
        assert_eq!(
            (&end["answered"], &end["outcome"], &end["exit_code"]),
            (&json!(false), &json!("nonzero_exit"), &json!(1))
        );
        assert_eq!(event(&records, "screen_end")["error_code"], "vision_failed");
        assert_eq!(event(&records, "assessment_end")["outcome"], outcome);
        rig.stop().await;
    }
}

#[tokio::test]
async fn a_transcript_exists_only_beside_its_assessment_and_outlives_a_full_directory() {
    let Rig { rig, png, _dir, .. } = rig(|_| {}, None).await;
    let founder = rig.cfg.founder_socket_path.clone();
    let transcripts = rig.transcript_path("any").parent().unwrap().to_owned();
    let trigger = |body: &str| format!("CREATE TRIGGER refuse BEFORE INSERT ON {body}");
    for table in ["qa_assessments", "qa_assessment_screens"] {
        let refuse = trigger(&format!(
            "{table} BEGIN SELECT RAISE(ABORT, 'refused'); END"
        ));
        let store = rig.svc.store();
        let created = store.write_tx(move |tx| Ok(tx.execute_batch(&refuse)?));
        created.await.unwrap();
        let params = managed_assessment(42, &hex_n('a', 40), &hex_n('b', 40), &png);
        let refused = rpc_raw(&founder, "qa.assess", params).await;
        assert_eq!(refused.error().unwrap().code, ERR_STORE_ERROR, "{table}");
        let files = std::fs::read_dir(&transcripts).map_or(0, Iterator::count);
        assert_eq!(files, 0, "{table}");
        let dropped = store.write_tx(|tx| Ok(tx.execute_batch("DROP TRIGGER refuse")?));
        dropped.await.unwrap();
    }

    let (active, _release) = rig.broker.gate_token();
    let params = managed_assessment(42, &hex_n('a', 40), &hex_n('b', 40), &png);
    let run = tokio::spawn(async move { rpc_raw(&founder, "qa.assess", params).await });
    active.await.unwrap();
    let [live] = rig.listed(json!({})).await.try_into().unwrap();
    let live_path = rig.transcript_path(live["assessment_id"].as_str().unwrap());
    let open = |path: &PathBuf| std::fs::OpenOptions::new().write(true).open(path).unwrap();
    open(&live_path).set_len(2 << 30).unwrap();
    let orphan = Uuid::new_v4();
    let dir = foreman_ipc::transcript::TranscriptDir::new(transcripts);
    drop(dir.open(orphan).unwrap());
    rig.svc.prune_observability().await;
    assert!(live_path.exists());
    assert!(!rig.transcript_path(&orphan.to_string()).exists());
    open(&live_path).set_len(0).unwrap();

    let cancel = json!({"run_id": "managed-42", "reason": "superseded"});
    rig.founder("qa.cancel", cancel).await;
    run.await.unwrap();
    rig.stop().await;
}

fn stored(started_at_ms: i64, scenarios: &[String]) -> NewQaAssessment {
    NewQaAssessment {
        assessment_id: Uuid::new_v4().to_string(),
        request_task_id: "task".into(),
        repo: "acme/app".into(),
        pr: 9,
        head_sha: hex_n('a', 40),
        base_sha: hex_n('b', 40),
        target_kind: foreman_protocol::observability::AssessmentTargetKind::PrScreens,
        corr_issue: None,
        corr_attempt_id: None,
        harness: None,
        model: None,
        effort: None,
        started_at_ms,
        screens: scenarios
            .iter()
            .map(|scenario| NewQaAssessmentScreen {
                scenario_id: scenario.clone(),
                review_id: hex_n('e', 64),
                run_name: "run".into(),
                viewport_key: "desktop".into(),
            })
            .collect(),
    }
}

fn ended(ended_at_ms: i64) -> QaAssessmentEnd {
    QaAssessmentEnd {
        outcome: AssessmentOutcome::Finished,
        ended_at_ms,
        duration_ms: Some(1),
        phases: Default::default(),
        capture_status: foreman_protocol::observability::CaptureStatus::Complete,
        transcript_bytes: Some(3),
        bytes_dropped: Some(0),
    }
}

#[tokio::test]
async fn pages_and_details_fit_the_callers_budget() {
    let Rig { rig, _dir, .. } = rig(|_| {}, None).await;
    let store = rig.svc.store();
    let scenarios: Vec<_> = (0..21).map(|n| format!("scenario-{n}-é")).collect();
    let mut expected = Vec::new();
    for offset in [5, 1, 3, 3, 3] {
        let new = stored(NOW_MS - 1000 + offset, &scenarios);
        expected.push((offset, new.assessment_id.clone()));
        store.insert_qa_assessment(new).await.unwrap();
    }
    expected.sort_unstable();
    expected.reverse();
    let expected: Vec<_> = expected.into_iter().map(|(_, id)| id).collect();
    let ask = async |op: &str, params: &Value| {
        let request = RpcRequest::new(op, params.clone());
        let founder = Some(PeerRole::Founder);
        let response = rig
            .svc
            .handle_request(QaChannel::Founder, founder, request)
            .await;
        (serde_json::to_vec(&response).unwrap().len(), response)
    };
    for (limit, budget) in [(200, 32 * 1024), (2, 32 * 1024), (200, 2000)] {
        let mut params = json!({"limit": limit, "max_response_bytes": budget});
        let mut seen = Vec::new();
        loop {
            let (size, response) = ask("qa.list_assessments", &params).await;
            assert!(size <= budget, "{size}");
            let page = response.result().unwrap();
            for row in page["assessments"].as_array().unwrap() {
                assert_eq!(row["screens_total"], 21);
                seen.push(row["assessment_id"].as_str().unwrap().to_owned());
            }
            if page["next_cursor"].is_null() {
                break;
            }
            params["cursor"] = page["next_cursor"].clone();
        }
        assert_eq!(seen, expected, "{limit} {budget}");
    }
    let id = &expected[0];
    let detail = json!({"assessment_id": id, "max_response_bytes": 32 * 1024});
    let (size, response) = ask("qa.assessment_detail", &detail).await;
    assert!(size <= 32 * 1024);
    let screens = response.result().unwrap()["screens"].as_array().unwrap();
    assert_eq!(screens.len(), 21);
    for budget in [size - 1, MIN_OBSERVABILITY_RESPONSE_BYTES] {
        let detail = json!({"assessment_id": id, "max_response_bytes": budget});
        let list = json!({"max_response_bytes": MIN_OBSERVABILITY_RESPONSE_BYTES});
        for (op, params) in [
            ("qa.assessment_detail", detail),
            ("qa.list_assessments", list),
        ] {
            let (size, response) = ask(op, &params).await;
            assert_eq!(response.error().unwrap().code, ERR_PAGE_TOO_SMALL, "{op}");
            assert!(size <= MIN_OBSERVABILITY_RESPONSE_BYTES);
        }
    }
    rig.stop().await;
}

#[tokio::test]
async fn a_restart_interrupts_assessments_beside_the_existing_recovery() {
    let Rig { rig, _dir, .. } = rig(|_| {}, None).await;
    let store = rig.svc.store();
    let scenarios = ["done", "running", "pending"].map(ToOwned::to_owned);
    let new = stored(NOW_MS, &scenarios);
    let id = new.assessment_id.clone();
    store.insert_qa_assessment(new).await.unwrap();
    for index in 0..2 {
        store.start_qa_screen(&id, index).await.unwrap();
    }
    let passed = ScreenResult::Assessed(QaRunVerdict::Passed);
    store.finish_qa_screen(&id, 0, passed, true).await.unwrap();
    let recovery = rig.svc.recover_on_startup().await.unwrap();
    assert_eq!(recovery.interrupted_assessments, 1);
    let again = rig.svc.recover_on_startup().await.unwrap();
    assert_eq!(again, QadStartupRecovery::default());
    let detail = rig.detail(&json!({"assessment_id": id})).await;
    assert_eq!(detail["assessment"]["status"], "interrupted");
    assert_eq!(detail["assessment"]["capture_status"], "interrupted");
    assert_eq!(detail["assessment"]["duration_ms"], Value::Null);
    let statuses = detail["screens"].as_array().unwrap().iter();
    let statuses: Vec<_> = statuses.map(|screen| screen["status"].clone()).collect();
    assert_eq!(statuses, ["completed", "interrupted", "cancelled"]);
    rig.stop().await;
}

#[tokio::test]
async fn retention_expires_transcripts_before_assessments_and_spares_running_ones() {
    let Rig { rig, _dir, .. } = rig(|_| {}, None).await;
    let store = rig.svc.store();
    let transcripts = foreman_ipc::transcript::TranscriptDir::new(
        rig.cfg.state_db_path.with_file_name("transcripts"),
    );
    let scenarios = ["home".to_owned()];
    let mut ids = Vec::new();
    for (age_ms, runs) in [
        (14 * DAY_MS - 1, false),
        (14 * DAY_MS, false),
        (90 * DAY_MS, false),
        (90 * DAY_MS, true),
    ] {
        let new = stored(NOW_MS - age_ms, &scenarios);
        let id = new.assessment_id.clone();
        store.insert_qa_assessment(new).await.unwrap();
        if !runs {
            let end = ended(NOW_MS - age_ms);
            store.finish_qa_assessment(&id, end).await.unwrap();
        }
        let file = transcripts.open(id.parse().unwrap());
        file.unwrap().append(b"{}\n").unwrap();
        ids.push(id);
    }
    rig.svc.prune_observability().await;
    let kept: Vec<_> = ids
        .iter()
        .map(|id| rig.transcript_path(id).exists())
        .collect();
    assert_eq!(kept, [true, false, false, true]);
    let mut left: Vec<_> = rig.listed(json!({"scenario_id": "home"})).await;
    left.sort_by_key(|row| -row["started_at_ms"].as_i64().unwrap());
    let left: Vec<_> = left
        .iter()
        .map(|row| {
            let id = row["assessment_id"].as_str().unwrap().to_owned();
            (id, row["capture_status"].as_str().unwrap().to_owned())
        })
        .collect();
    let expected = [(0, "complete"), (1, "pruned"), (3, "active")]
        .map(|(n, status): (usize, &str)| (ids[n].clone(), status.to_owned()));
    assert_eq!(left, expected);
    let read = json!({"assessment_id": ids[1], "mode": "head"});
    assert_eq!(rig.founder("qa.transcript", read).await["status"], "pruned");
    rig.stop().await;
}
