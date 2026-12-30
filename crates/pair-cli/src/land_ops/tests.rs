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
        if k == "pr_merged" {
            let wait = PrWatchCtx {
                mode: WatchMode::WaitChecks,
                ..ctx
            };
            assert_eq!(
                evaluate_pr_chunk(&wait, &chunk).map(|o| o.exit),
                Some(exit),
                "wait-checks kind={k}"
            );
        }
    }
    for ignored in [
        r#"{"seq":1,"repo":"acme/app","event":{"type":"pr_opened","repo":"acme/app","pr_number":7,"head_sha":"old","ts_unix":1}}"#,
        r#"{"seq":2,"repo":"acme/app","event":{"type":"pr_conflict_detected","repo":"acme/app","pr_number":7,"base_sha":"1","head_sha":"old","ts_unix":1}}"#,
        r#"{"seq":3,"repo":"acme/app","event":{"type":"check_failed","repo":"acme/app","pr_number":7,"check_name":"ci","head_sha":"old","ts_unix":1}}"#,
    ] {
        let chunk: Value = serde_json::from_str(ignored).unwrap();
        assert!(evaluate_pr_chunk(&ctx, &chunk).is_none(), "chunk={ignored}");
    }
    let closed = Some(EXIT_CLOSED);
    for (expected_head, event_head, land_exit, wait_exit) in [
        (Some("2"), "2", closed, closed),
        (Some("2"), "", closed, None),
        (Some("2"), "9", None, None),
        (None, "", closed, closed),
    ] {
        let chunk = json!({"seq":1,"event":{"type":"pr_closed", "repo":"acme/app",
            "pr_number":7, "head_sha":event_head, "ts_unix":1}});
        for (mode, exit) in [(mode, land_exit), (WatchMode::WaitChecks, wait_exit)] {
            let ctx = PrWatchCtx {
                expected_head,
                mode,
                ..ctx
            };
            assert_eq!(
                evaluate_pr_chunk(&ctx, &chunk).map(|o| o.exit),
                exit,
                "expected head {expected_head:?}: {chunk}"
            );
            assert!(evaluate_pr_chunk(&PrWatchCtx { pr: 99, ..ctx }, &chunk).is_none());
        }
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

#[test]
fn stored_pull_status_settles_only_terminal_states_of_the_requested_head() {
    let gate = |name: &str, state: &str| {
        json!({"gate_id": VerificationGate::from_check_name(name).gate_id, "check_name": name,
            "head_sha": "2", "state": state, "lacks": []})
    };
    let pending = json!([gate("ci", "pending")]);
    let passed = json!([gate("ci", "passed"), gate("Visual QA", "waived")]);
    let failed = json!([gate("ci", "failed"), gate("lint", "pending")]);
    let qa_failed = json!([gate("ci", "passed"), gate("Visual QA", "failed")]);
    let review_failed = json!([gate("ci", "passed"), gate("Pair review", "failed")]);
    let none = json!([]);
    let head = Some("2");
    let land_checks = Some(("checks_failed", EXIT_CHECKS_FAILED));
    let wait_checks = Some(("checks_failed", EXIT_FINDINGS));
    let wait_passed = Some(("passed", EXIT_OK));
    let merged = Some(("merged", EXIT_OK));
    let closed = Some(("closed", EXIT_CLOSED));
    let land_moved = Some(("head_changed", EXIT_HEAD_CHANGED));
    let wait_moved = Some(("head_changed", EXIT_CONFLICTING));
    for (state, stored, expected, gates, land, wait) in [
        ("open", "2", head, &pending, None, None),
        ("open", "2", head, &none, None, None),
        ("open", "2", head, &passed, None, wait_passed),
        ("open", "2", None, &passed, None, wait_passed),
        ("open", "2", head, &failed, land_checks, wait_checks),
        ("open", "2", None, &failed, land_checks, wait_checks),
        (
            "open",
            "2",
            head,
            &qa_failed,
            Some(("qa_outstanding", EXIT_QA_OUTSTANDING)),
            wait_checks,
        ),
        ("open", "2", head, &review_failed, land_checks, None),
        ("open", "9", head, &failed, land_moved, wait_moved),
        ("open", "", head, &failed, None, None),
        ("closed", "2", head, &failed, closed, closed),
        ("closed", "2", None, &none, closed, closed),
        ("closed", "9", head, &none, land_moved, wait_moved),
        ("closed", "", head, &none, None, None),
        ("merged", "2", head, &failed, merged, wait_passed),
        ("merged", "2", None, &none, merged, wait_passed),
        ("merged", "9", head, &none, land_moved, wait_moved),
        ("merged", "", head, &none, None, None),
    ] {
        let mut response = json!({"found": true, "repo": "acme/app", "pr": 7, "event_cursor": 4,
            "state": state, "head_sha": stored, "gates": gates});
        for gate in response["gates"].as_array_mut().unwrap() {
            gate["head_sha"] = json!(stored);
        }
        let land_mode = WatchMode::Land {
            expected_base_ref: None,
        };
        for (mode, outcome) in [(land_mode, land), (WatchMode::WaitChecks, wait)] {
            let ctx = PrWatchCtx {
                repo: "acme/app",
                pr: 7,
                expected_head: expected,
                mode,
            };
            let status = PrStatus::parse(&ctx, &response).unwrap();
            assert_eq!(
                status.settled_outcome(&ctx).map(|o| (o.outcome, o.exit)),
                outcome,
                "expected head {expected:?}: {response}"
            );
        }
    }
}

#[test]
fn incomplete_or_mismatched_pull_status_is_rejected() {
    let ctx = PrWatchCtx {
        repo: "acme/app",
        pr: 7,
        expected_head: None,
        mode: WatchMode::WaitChecks,
    };
    let valid = json!({"found": true, "repo": "acme/app", "pr": 7, "event_cursor": 1,
        "state": "open", "head_sha": "a", "gates": []});
    assert!(PrStatus::parse(&ctx, &valid).is_ok());
    for field in valid.as_object().unwrap().keys() {
        let mut response = valid.clone();
        response.as_object_mut().unwrap().remove(field);
        assert!(PrStatus::parse(&ctx, &response).is_err(), "{response}");
    }
    for (field, value) in [
        ("state", json!("unknown")),
        ("gates", Value::Null),
        ("pr", json!(8)),
    ] {
        let mut response = valid.clone();
        response[field] = value;
        assert!(PrStatus::parse(&ctx, &response).is_err(), "{response}");
    }
    for (pull_head, gate_head, state, accepted) in [
        ("a", json!("A"), "passed", true),
        ("a", Value::Null, "pending", true),
        ("a", Value::Null, "waived", true),
        ("", Value::Null, "failed", true),
        ("", json!(""), "failed", true),
        ("a", json!("b"), "passed", false),
        ("a", json!("b"), "failed", false),
        ("a", json!(""), "failed", false),
        ("", json!("b"), "failed", false),
        ("a", Value::Null, "passed", false),
        ("a", Value::Null, "failed", false),
        ("a", Value::Null, "changes_requested", false),
        ("a", Value::Null, "blocked", false),
    ] {
        let mut response = valid.clone();
        response["head_sha"] = json!(pull_head);
        response["gates"] = json!([{"gate_id": "ci", "check_name": "ci",
            "head_sha": gate_head, "state": state, "lacks": []}]);
        assert_eq!(
            PrStatus::parse(&ctx, &response).is_ok(),
            accepted,
            "{response}"
        );
    }
}
