use super::*;
use serde_json::json;

#[test]
fn land_and_wait_checks_evaluator_maps_all_frozen_exit_codes() {
    let rows: &[(&str, &str, i32)] = &[
        ("pr_merged", r#","merge_sha":"a""#, EXIT_OK),
        (
            "pr_conflict_detected",
            r#","base_sha":"1","head_sha":"2""#,
            EXIT_CONFLICTING,
        ),
        (
            "check_failed",
            r#","check_name":"ci","head_sha":"2""#,
            EXIT_CHECKS_FAILED,
        ),
        (
            "check_failed",
            r#","check_name":"ci","head_sha":"""#,
            EXIT_CHECKS_FAILED,
        ),
        (
            "pr_head_changed",
            r#","previous_head_sha":"2","head_sha":"9""#,
            EXIT_HEAD_CHANGED,
        ),
        (
            "check_failed",
            r#","check_name":"Visual QA","head_sha":"2""#,
            EXIT_QA_OUTSTANDING,
        ),
        (
            "check_failed",
            r#","check_name":"visual_qa","head_sha":"2""#,
            EXIT_CHECKS_FAILED,
        ),
        (
            "pr_attention_changed",
            r#","reason":"disarmed""#,
            EXIT_DISARMED,
        ),
        (
            "pr_attention_changed",
            r#","reason":"review-blocked""#,
            EXIT_DISARMED,
        ),
        (
            "pr_attention_changed",
            r#","reason":"required-check-missing""#,
            EXIT_CHECKS_FAILED,
        ),
        ("review_changes_requested", r#","round":2"#, EXIT_DISARMED),
        (
            "review_changes_requested",
            r#","round":2,"changed_lines":9,"oscillation_warning":{"consecutive_heads":2,"granularity":"file","finding_ids":[],"paths":[],"reason":"r"}"#,
            EXIT_DISARMED,
        ),
        ("pr_closed", r#","head_sha":"2""#, EXIT_CLOSED),
        ("pr_base_changed", r#","base_ref":"rel""#, EXIT_BASE_CHANGED),
        (
            "pr_behind",
            r#","head_sha":"2","base_sha":"3""#,
            EXIT_BEHIND,
        ),
    ];
    let mode = WatchMode::Land {
        expected_base_ref: Some("main"),
    };
    let ctx = PrWatchCtx {
        repo: "acme/app",
        pr: 7,
        expected_head: Some("2"),
        mode,
    };
    for &(k, e, exit) in rows {
        let s = format!(
            r#"{{"seq":1,"repo":"acme/app","event":{{"type":"{k}","repo":"acme/app","pr_number":7,"ts_unix":1{e}}}}}"#
        );
        let chunk: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(
            evaluate_pr_chunk(&ctx, &chunk).unwrap().exit,
            exit,
            "kind={k}"
        );
        assert!(evaluate_pr_chunk(&PrWatchCtx { pr: 99, ..ctx }, &chunk).is_none());
    }
    for ignored in [
        r#"{"seq":1,"repo":"acme/app","event":{"type":"pr_opened","repo":"acme/app","pr_number":7,"head_sha":"old","ts_unix":1}}"#,
        r#"{"seq":2,"repo":"acme/app","event":{"type":"pr_conflict_detected","repo":"acme/app","pr_number":7,"base_sha":"1","head_sha":"old","ts_unix":1}}"#,
        r#"{"seq":3,"repo":"acme/app","event":{"type":"check_failed","repo":"acme/app","pr_number":7,"check_name":"ci","head_sha":"old","ts_unix":1}}"#,
    ] {
        let chunk: Value = serde_json::from_str(ignored).unwrap();
        assert!(evaluate_pr_chunk(&ctx, &chunk).is_none(), "chunk={ignored}");
    }
}

#[test]
fn watch_checks_evaluate_all_gates_for_the_current_head() {
    let mut gates = [
        legacy_failed_gate("Pair review", "2"),
        legacy_failed_gate("Visual QA", "2"),
        GateStatus {
            gate: VerificationGate {
                gate_id: "accessibility".into(),
                check_name: "Accessibility".into(),
            },
            ..legacy_failed_gate("Accessibility", "2")
        },
    ];
    gates[0].state = GateState::Passed;
    gates[1].state = GateState::Waived;
    let wait = PrWatchCtx {
        repo: "acme/app",
        pr: 7,
        expected_head: Some("2"),
        mode: WatchMode::WaitChecks,
    };
    let land = PrWatchCtx {
        mode: WatchMode::Land {
            expected_base_ref: None,
        },
        ..wait
    };
    for (state, head, passed) in [
        (GateState::Passed, Some("2"), true),
        (GateState::Waived, Some("2"), true),
        (GateState::Passed, Some("stale"), false),
        (GateState::Passed, Some(""), false),
        (GateState::Passed, None, false),
        (GateState::Waived, Some(""), false),
        (GateState::Waived, None, true),
        (GateState::Pending, Some("2"), false),
        (GateState::Failed, Some("2"), false),
        (GateState::ChangesRequested, Some("2"), false),
        (GateState::Blocked, Some("2"), false),
    ] {
        gates[2].state = state;
        gates[2].head_sha = head.map(ToOwned::to_owned);
        let chunk = json!({"seq":9,"event":{
            "type":"checks_passed", "repo":"acme/app", "pr_number":7,
            "head_sha":"2", "ts_unix":1, "gates":gates,
        }});
        assert_eq!(
            evaluate_pr_chunk(&wait, &chunk).map(|o| o.exit),
            passed.then_some(EXIT_OK),
            "{state:?} on {head:?}"
        );
        assert!(evaluate_pr_chunk(&land, &chunk).is_none());
    }

    gates[0].state = GateState::Failed;
    gates[2].state = GateState::Failed;
    let chunk = json!({"seq":10,"event":{
        "type":"check_failed", "repo":"acme/app", "pr_number":7, "head_sha":"2",
        "ts_unix":1, "check_name":"Pair review", "gates":gates,
    }});
    for (ctx, exit, failed_check) in [
        (wait, EXIT_FINDINGS, "Accessibility"),
        (land, EXIT_CHECKS_FAILED, "Pair review"),
    ] {
        let output = serde_json::to_value(evaluate_pr_chunk(&ctx, &chunk).unwrap()).unwrap();
        assert_eq!(
            output,
            json!({"outcome":"checks_failed", "exit":exit, "repo":"acme/app", "pr":7,
                "seq":10, "head":"2", "failed_check":failed_check, "reason":format!("check {failed_check:?} failed"),
            })
        );
    }
}

#[test]
fn legacy_check_outcomes_require_absent_or_empty_gate_lists() {
    let wait = PrWatchCtx {
        repo: "acme/app",
        pr: 7,
        expected_head: Some("2"),
        mode: WatchMode::WaitChecks,
    };
    let land = PrWatchCtx {
        mode: WatchMode::Land {
            expected_base_ref: None,
        },
        ..wait
    };
    for (kind, ctx, exit) in [
        ("check_failed", land, EXIT_CHECKS_FAILED),
        ("check_failed", wait, EXIT_FINDINGS),
        ("checks_passed", wait, EXIT_OK),
    ] {
        let mut event = json!({
            "type":kind, "repo":"acme/app", "pr_number":7,
            "head_sha":"2", "ts_unix":1, "check_name":"ci",
        });
        let legacy = evaluate_pr_chunk(&ctx, &event).unwrap();
        assert_eq!(legacy.exit, exit);
        event["gates"] = json!([]);
        assert_eq!(evaluate_pr_chunk(&ctx, &event), Some(legacy));
        for gates in [
            Value::Null,
            json!({"gate_id":"ci"}),
            json!([{"gate_id":"ci","head_sha":"2","state":"failed","lacks":[]}]),
            json!([{"gate_id":"ci","check_name":"ci","head_sha":"2","state":"expired","lacks":[]}]),
        ] {
            event["gates"] = gates;
            assert!(evaluate_pr_chunk(&ctx, &event).is_none(), "{event}");
        }
    }
}

#[test]
fn failed_checks_route_by_typed_gate_id() {
    let wait = PrWatchCtx {
        repo: "acme/app",
        pr: 7,
        expected_head: Some("2"),
        mode: WatchMode::WaitChecks,
    };
    let land = PrWatchCtx {
        mode: WatchMode::Land {
            expected_base_ref: None,
        },
        ..wait
    };
    let gate = |id, name, state| json!({"gate_id":id,"check_name":name,"head_sha":"2","state":state,"lacks":[]});
    let visual_qa = gate(GATE_VISUAL_QA, "Visual QA", "failed");
    let ci = gate("check:ci", "ci", "failed");
    let qa_first = json!([visual_qa, ci]);
    let ci_first = json!([ci, visual_qa]);
    for (ctx, check_name, statuses, expected) in [
        (
            land,
            "unit-tests",
            json!([gate(GATE_VISUAL_QA, "Visual QA", "passed")]),
            None,
        ),
        (wait, "Pair review", json!([]), None),
        (
            land,
            "Visual QA",
            json!([gate("other", "Visual QA", "failed")]),
            Some((EXIT_CHECKS_FAILED, "Visual QA")),
        ),
        (
            wait,
            "Pair review",
            json!([gate("other", "Pair review", "failed")]),
            Some((EXIT_FINDINGS, "Pair review")),
        ),
        (
            land,
            "legacy-context",
            json!([gate(GATE_VISUAL_QA, "Screenshots", "failed")]),
            Some((EXIT_QA_OUTSTANDING, "Screenshots")),
        ),
        (
            wait,
            "legacy-context",
            json!([gate(GATE_CODE_REVIEW, "Review App", "failed")]),
            None,
        ),
        (
            land,
            "ci",
            qa_first.clone(),
            Some((EXIT_CHECKS_FAILED, "ci")),
        ),
        (wait, "ci", qa_first, Some((EXIT_FINDINGS, "ci"))),
        (
            land,
            "ci",
            ci_first.clone(),
            Some((EXIT_CHECKS_FAILED, "ci")),
        ),
        (wait, "ci", ci_first, Some((EXIT_FINDINGS, "ci"))),
    ] {
        let event = json!({
            "type":"check_failed", "repo":"acme/app", "pr_number":7, "head_sha":"2",
            "ts_unix":1, "check_name":check_name, "gates":statuses,
        });
        let outcome = evaluate_pr_chunk(&ctx, &event);
        assert_eq!(
            outcome
                .as_ref()
                .and_then(|o| Some((o.exit, o.failed_check.as_deref()?))),
            expected,
            "{event}"
        );
    }
}
