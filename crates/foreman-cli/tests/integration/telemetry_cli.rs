use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use foreman_protocol::observability::ERR_PAGE_TOO_SMALL;
use foreman_protocol::{ERR_FORBIDDEN, EXIT_OK, EXIT_USAGE_OR_ERROR, RpcError};
use foreman_test_support::MockUnixRpcServer;
use serde_json::{Value, json};

use crate::history_support::{
    ATTEMPT, Host, JOB, OTHER_ATTEMPT, assessment, generation, job, page, unknown_op,
};

const JOB_LOW: &str = "6fa459ea-ee8a-4ca4-894e-db77e1603550";

fn listing(
    op: &'static str,
    field: &'static str,
    order: &'static str,
    rows: Vec<Value>,
) -> impl Fn(&str, &Value) -> Result<Value, RpcError> + Send + Sync + 'static {
    move |called, params| {
        if called != op {
            return unknown_op(called);
        }
        let since = params["since_ms"].as_i64().unwrap_or(i64::MIN);
        let wanted = |row: &&Value| {
            (params["repo"].is_null() || params["repo"] == row["repo"])
                && row[order].as_i64().unwrap() >= since
        };
        let rows: Vec<_> = rows.iter().filter(wanted).cloned().collect();
        Ok(page(field, &rows, params, 2))
    }
}

fn host(lanes: Vec<Value>, jobs: Vec<Value>, assessments: Vec<Value>) -> Host {
    Host::new()
        .foremand(foremand(lanes, Vec::new()))
        .reviewer(listing("reviewer.list_jobs", "jobs", "order_ts_ms", jobs))
        .qa(listing(
            "qa.list_assessments",
            "assessments",
            "started_at_ms",
            assessments,
        ))
}

fn attempt(changes: Value) -> Value {
    let mut row = json!({
        "attempt_id": ATTEMPT, "repo": "acme/app", "issue": 7, "body_revision": "leak-revision",
        "started_at_ms": 500, "finished_at_ms": 530, "outcome": "refused_gaps",
        "failure_code": "draft_gaps", "preview_ms": 30, "apply_ms": null, "total_ms": 30,
        "dry_run": true, "gap_count": 2, "warning_count": 1,
    });
    let changes = changes.as_object().unwrap().clone();
    row.as_object_mut().unwrap().extend(changes);
    row
}

fn foremand(
    lanes: Vec<Value>,
    attempts: Vec<Value>,
) -> impl Fn(&str, &Value) -> Result<Value, RpcError> + Send + Sync + 'static {
    let lanes = listing(
        "observability.list_generations",
        "generations",
        "started_at_ms",
        lanes,
    );
    let op = "observability.list_refine_attempts";
    let attempts = listing(op, "attempts", "started_at_ms", attempts);
    move |called, params| match called {
        "observability.list_closure_reviews" => Ok(page("reviews", &[], params, 2)),
        "observability.list_closure_followups" => Ok(page("followups", &[], params, 2)),
        _ if called == op => attempts(called, params),
        _ => lanes(called, params),
    }
}

#[test]
fn refinement_attempts_are_merged_filtered_and_scrubbed() {
    let host = Host::new().foremand(foremand(
        vec![generation(json!({"started_at_ms": 3_000}))],
        vec![
            attempt(json!({"started_at_ms": 4_000, "repo": "acme/web"})),
            attempt(json!({"started_at_ms": 3_000, "outcome": "applied", "failure_code": null})),
            attempt(json!({})),
        ],
    ));
    let export = |args: &[&str]| {
        let (status, out, err) = host.run(&[&["telemetry", "export"][..], args].concat());
        assert_eq!(status, Some(EXIT_OK), "{err}");
        assert!(!out.contains("leak"), "{out}");
        records(&out)
    };
    let kinds = |rows: &[Value]| -> Vec<bool> {
        rows.iter()
            .map(|row| row["kind"] == "refine_attempt")
            .collect()
    };
    let all = export(&[]);
    assert_eq!(kinds(&all), [true, false, true, true]);
    let expected = json!({
        "schema_version": 1, "kind": "refine_attempt", "repo": "acme/app", "issue": 7,
        "attempt_id": ATTEMPT, "dry_run": true, "outcome": "refused_gaps",
        "failure_code": "draft_gaps", "started_at_ms": 500, "ended_at_ms": 530,
        "duration_ms": 30, "phases_ms": {"preview_ms": 30, "apply_ms": null}, "gap_count": 2,
        "warning_count": 1,
    });
    assert_eq!(all[3], expected);
    assert_eq!(kinds(&export(&["--last", "1"])), [true]);
    assert_eq!(kinds(&export(&["--repo", "acme/web"])), [true]);
    let since = export(&["--since", "1970-01-01T00:00:03Z"]);
    assert_eq!(kinds(&since), [true, false, true]);
    let scrubbed = export(&["--scrub-repo-names"]);
    assert!(scrubbed.iter().all(|row| !row.to_string().contains("acme")));
}

#[test]
fn closure_records_are_merged_and_scrubbed() {
    let review = json!({
        "review_id": ATTEMPT, "repo": "acme/app", "source_issue": 2, "source_kind": "epic",
        "reviewed_leaves": 3, "has_rfc": true, "product_gaps": 0, "production_items": 1,
        "created_at_ms": 2_000,
    });
    let followup = json!({
        "repo": "acme/app", "source_issue": 2, "followup_issue": 9, "wave": 1,
        "resolution": "reused", "gap_kind": "sibling_parity", "leaked_stage": "post_deploy",
        "created_at_ms": 4_000,
    });
    let lanes = foremand(
        vec![generation(json!({"started_at_ms": 3_000}))],
        Vec::new(),
    );
    let rows = |op, field, row: &Value| listing(op, field, "created_at_ms", vec![row.clone()]);
    let reviews = rows("observability.list_closure_reviews", "reviews", &review);
    let followups = rows(
        "observability.list_closure_followups",
        "followups",
        &followup,
    );
    let host = Host::new().foremand(move |op, params| match op {
        "observability.list_closure_reviews" => reviews(op, params),
        "observability.list_closure_followups" => followups(op, params),
        _ => lanes(op, params),
    });
    let export = |args: &[&str]| {
        let (status, out, err) = host.run(&[&["telemetry", "export"][..], args].concat());
        assert_eq!(status, Some(EXIT_OK), "{err}");
        records(&out)
    };
    let exported = |row: &Value, kind: &str| {
        let mut row = row.clone();
        row["schema_version"] = json!(1);
        row["kind"] = json!(kind);
        row
    };
    let all = export(&[]);
    assert_eq!(all.len(), 3);
    assert_eq!(all[0], exported(&followup, "closure_followup"));
    assert_eq!(all[1]["kind"], "lane_generation");
    assert_eq!(all[2], exported(&review, "closure_review"));
    let scrubbed = export(&["--scrub-repo-names"]);
    assert_eq!(scrubbed.len(), 3);
    assert!(scrubbed.iter().all(|row| !row.to_string().contains("acme")));
}

#[test]
fn closure_attribution_flags_need_each_other_and_a_followup() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let server = MockUnixRpcServer::start("daemon.sock", move |op, params| {
        seen.lock().unwrap().push(params["op"].clone());
        unknown_op(op)
    });
    let mut host = Host::new();
    host.set("FOREMAN_SOCKET", server.socket_path.display().to_string());
    let (kind, stage) = (["--gap-kind", "hygiene"], ["--leaked-stage", "refiner"]);
    let both = [kind, stage].concat();
    let attach = ["2", "--add-sub-issue", "6"];
    for args in [
        [&attach[..], &kind].concat(),
        [&attach[..], &stage].concat(),
        [&["2"][..], &both].concat(),
        [&attach[..], &both, &["--close", "--completed-epic"]].concat(),
        [&attach[..], &["--gap-kind", "other"], &stage].concat(),
    ] {
        let (status, _, err) = host.run(&[&["issue-write", "acme/app"][..], &args].concat());
        assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{args:?}: {err}");
    }
    assert!(requests.lock().unwrap().is_empty());
    host.run(&[&["issue-write", "acme/app"][..], &attach, &both].concat());
    let sent = requests.lock().unwrap();
    assert_eq!(
        (&sent[0]["gap_kind"], &sent[0]["leaked_stage"]),
        (&json!("hygiene"), &json!("refiner"))
    );
}

#[test]
fn an_older_foremand_exports_without_refinement_attempts_or_closure_records() {
    let lanes = vec![generation(json!({}))];
    let host = Host::new().foremand(listing(
        "observability.list_generations",
        "generations",
        "started_at_ms",
        lanes,
    ));
    let (status, out, err) = host.run(&["telemetry", "export"]);
    assert_eq!((status, records(&out).len()), (Some(EXIT_OK), 1), "{err}");
    for missing in [
        "refinement attempts",
        "closure reviews",
        "closure follow-ups",
    ] {
        assert!(err.contains(missing), "{err}");
    }
}

fn records(output: &str) -> Vec<Value> {
    let parse = |line| serde_json::from_str(line).unwrap();
    output.lines().map(parse).collect()
}

fn order(records: &[Value]) -> Vec<(String, u64)> {
    records
        .iter()
        .map(|row| {
            let part = row["generation"].as_u64().or(row["round"].as_u64());
            (row["kind"].as_str().unwrap().to_owned(), part.unwrap_or(0))
        })
        .collect()
}

fn busy_host() -> Host {
    let lane = |at: i64, generation_number: u32, attempt: &str| {
        generation(json!({
            "started_at_ms": at, "generation": generation_number, "attempt_id": attempt,
        }))
    };
    let review = |at: i64, round: u32, id: &str| {
        job(json!({
            "order_ts_ms": at, "round": round, "job_id": id, "admitted_at_ms": null,
            "started_at_ms": null, "repo": "acme/web",
        }))
    };
    host(
        vec![
            lane(5_000, 1, OTHER_ATTEMPT),
            lane(3_000, 10, ATTEMPT),
            lane(3_000, 9, ATTEMPT),
            lane(3_000, 2, ATTEMPT),
            lane(1_000, 1, ATTEMPT),
        ],
        vec![
            review(6_000, 5, JOB),
            review(3_000, 4, JOB),
            review(3_000, 3, JOB_LOW),
        ],
        vec![
            assessment(json!({"started_at_ms": 4_000})),
            assessment(json!({"started_at_ms": 3_000})),
        ],
    )
}

#[test]
fn three_paged_listings_are_merged_newest_first() {
    let host = busy_host();
    let expected = [
        ("review_job", 5),
        ("lane_generation", 1),
        ("qa_assessment", 0),
        ("lane_generation", 10),
        ("lane_generation", 9),
        ("lane_generation", 2),
        ("qa_assessment", 0),
        ("review_job", 4),
        ("review_job", 3),
        ("lane_generation", 1),
    ]
    .map(|(kind, part)| (kind.to_owned(), part));
    for (args, range) in [
        (&[][..], 0..10),
        (&["--last", "5"], 0..5),
        (&["--last", "500"], 0..10),
        (&["--since", "1970-01-01T00:00:03Z"], 0..9),
        (&["--since", "1970-01-01T02:00:04+02:00"], 0..3),
        (&["--since", "1970-01-01"], 0..10),
        (&["--since", "1970-01-02"], 0..0),
    ] {
        let (status, out, err) = host.run(&[&["telemetry", "export"][..], args].concat());
        assert_eq!((status, err.as_str()), (Some(EXIT_OK), ""), "{args:?}");
        assert_eq!(order(&records(&out)), expected[range], "{args:?}");
    }
    let (_, out, _) = host.run(&["telemetry", "export", "--repo", "Acme/Web"]);
    let rows = records(&out);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row["repo"] == "acme/web"));
    assert!(rows.iter().all(|row| row["started_at_ms"].is_null()));
    for bad in [["--since", "yesterday"], ["--last", "0"], ["--repo", "x"]] {
        let (status, out, _) = host.run(&[&["telemetry", "export"][..], &bad].concat());
        assert_eq!(
            (status, out.as_str()),
            (Some(EXIT_USAGE_OR_ERROR), ""),
            "{bad:?}"
        );
    }
}

#[test]
fn stored_text_never_leaves_the_host() {
    let marked = |name: &str| format!("leak-{name}");
    let url = "https://leak.example/v1/model";
    let host = host(
        vec![generation(json!({
            "started_at_ms": 9_000, "skill": marked("skill"), "model": url,
            "effort": marked("effort"), "exit_cause": marked("cause"), "log_file": marked("file"),
        }))],
        vec![
            job(json!({
                "order_ts_ms": 8_000, "reviewer_id": marked("reviewer"), "model": marked("model"),
                "error_code": marked("error"), "state": marked("state"), "scope": marked("scope"),
                "kind": marked("kind"), "verdict": marked("verdict"), "loop_id": marked("loop"),
                "head_sha": marked("sha"), "corr_attempt_id": marked("attempt"),
            })),
            job(
                json!({"order_ts_ms": 7_000, "reviewer_id": "leak-second", "error_code": "timeout"}),
            ),
            job(json!({"order_ts_ms": 6_000, "reviewer_id": marked("reviewer")})),
            job(json!({"order_ts_ms": 5_000, "job_id": marked("id")})),
        ],
        vec![assessment(json!({
            "started_at_ms": 4_000, "error_code": marked("qa"), "model": "Opus",
            "request_task_id": marked("task"), "effort": null, "harness": null,
        }))],
    );
    let (status, out, err) = host.run(&["telemetry", "export"]);
    assert_eq!(status, Some(EXIT_OK), "{err}");
    for text in ["leak", "https", "Opus"] {
        assert!(
            !out.contains(text) && !err.contains(text),
            "{text}: {out}{err}"
        );
    }
    let rows = records(&out);
    let kept: Vec<_> = rows
        .iter()
        .map(|row| ["model", "effort", "error_code"].map(|name| row[name].clone()))
        .collect();
    let expected = [
        json!(["custom", null, null]),
        json!(["custom", "high", "other"]),
        json!(["gemini-4-neon", "high", "timeout"]),
        json!(["gemini-4-neon", "high", null]),
        json!(["custom", null, "other"]),
    ];
    assert_eq!(json!(kept), json!(expected));
    let [first, second, again] = [1, 2, 3].map(|at| rows[at]["reviewer_id"].as_str().unwrap());
    assert_eq!(first, again);
    assert_ne!(first, second);
    assert!(first.starts_with("secondary-") && second.starts_with("secondary-"));
    assert_eq!(rows[0]["skill"], "custom");
    let lost = ["head_sha", "loop_id", "corr_attempt_id"].map(|name| &rows[1][name]);
    assert_eq!(lost, [&Value::Null; 3]);
    let other = ["job_kind", "scope", "state", "verdict"].map(|name| &rows[1][name]);
    assert_eq!(other, [&json!("other"); 4]);
}

#[test]
fn records_have_the_documented_fields_only() {
    let host = host(
        vec![
            generation(json!({
                "started_at_ms": 2_000, "harness": null, "model": null,
                "peak_input_tokens": 1, "context_window_tokens": 2, "auto_compact_tokens": 3,
                "compaction_count": 0, "uncached_input_tokens": 5, "cached_input_tokens": 6,
                "cache_creation_input_tokens": 7, "output_tokens": 8,
            })),
            generation(
                json!({"provision_ms": 118, "rounds_reported": 0, "skill": null,
                "park_disposition": "auto_parked"}),
            ),
        ],
        vec![job(
            json!({"completed_at_ms": 2_000, "phases_ms": {"backend_ms": 5}}),
        )],
        vec![assessment(json!({}))],
    );
    let (_, out, _) = host.run(&["telemetry", "export"]);
    let rows = records(&out);
    assert_eq!(rows[0]["harness"], "explicit");
    let lane = json!({
        "schema_version": 1, "kind": "lane_generation", "repo": "acme/app", "issue": 7, "pr": 9,
        "attempt_id": ATTEMPT, "attempt_num": 1, "generation": 1, "role": "implementer",
        "skill": null, "route": "primary", "account": "primary", "provider": null,
        "harness": "claude", "model": "opus", "effort": "xhigh", "started_at_ms": 1_000, "ended_at_ms": null,
        "duration_ms": null,
        "phases_ms": {"provision_ms": 118, "spawn_ms": null, "first_observed_pr_ms": null},
        "current_lane_state": "exited", "outcome": "completed", "exit_code": "zero",
        "park_disposition": "auto_parked",
        "rounds_reported": 0, "followups_count": null, "peak_input_tokens": null,
        "context_window_tokens": null, "auto_compact_tokens": null, "compaction_count": null,
        "uncached_input_tokens": null, "cached_input_tokens": null,
        "cache_creation_input_tokens": null, "output_tokens": null, "capture_status": "complete",
        "bytes_captured": null, "bytes_dropped": null,
    });
    assert_eq!(rows[1], lane);
    let measured = [
        "peak_input_tokens",
        "context_window_tokens",
        "auto_compact_tokens",
        "compaction_count",
        "uncached_input_tokens",
        "cached_input_tokens",
        "cache_creation_input_tokens",
        "output_tokens",
    ]
    .map(|name| rows[0][name].as_u64());
    assert_eq!(measured, [1, 2, 3, 0, 5, 6, 7, 8].map(Some));
    let review = &rows[3];
    assert_eq!(review["ended_at_ms"], 2_000);
    assert_eq!(
        (&review["admitted_at_ms"], &review["started_at_ms"]),
        (&json!(1_000), &json!(1_500))
    );
    assert_eq!(review["phases_ms"]["verify_ms"], Value::Null);
    assert_eq!(review["findings_by_severity"], Value::Null);
}

#[test]
fn only_a_valid_provider_is_exported() {
    let cases = [
        ("routed", json!("opencode"), json!("opencode")),
        ("routed", json!(null), json!(null)),
        ("routed", json!("../secret"), json!(null)),
        ("routed", json!("open-weights"), json!(null)),
        ("primary", json!("opencode"), json!(null)),
    ];
    let lanes = cases
        .iter()
        .zip([5_000, 4_000, 3_000, 2_000, 1_000])
        .map(|((account, stored, _), at)| {
            generation(json!({
                "started_at_ms": at, "route": account, "account": account, "provider": stored,
            }))
        })
        .collect();
    let (status, out, err) = host(lanes, vec![], vec![]).run(&["telemetry", "export"]);
    assert_eq!(status, Some(EXIT_OK), "{err}");
    let shown: Vec<_> = records(&out)
        .iter()
        .map(|row| row.get("provider").cloned())
        .collect();
    let expected = cases.map(|(_, _, exported)| Some(exported));
    assert_eq!(shown, expected);
}

#[test]
fn repository_names_are_replaced_by_stable_pseudonyms() {
    let host = busy_host();
    let args = ["telemetry", "export", "--scrub-repo-names"];
    let (status, out, _) = host.run(&args);
    assert_eq!(status, Some(EXIT_OK));
    assert!(!out.contains("acme"), "{out}");
    let rows = records(&out);
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["repo"].as_str().unwrap())
        .collect();
    let digest = foreman_protocol::sha256_hex(b"acme/app");
    assert_eq!(names[1], format!("repo-{}", &digest[..12]));
    assert_eq!((names[0], names[1]), (names[7], names[2]));
    assert_ne!(names[0], names[1]);
    assert_eq!(host.run(&args).1, out);
}

#[test]
fn an_export_file_is_new_and_private() {
    let host = busy_host();
    let target = host.home.join("export.jsonl");
    let target_arg = target.to_str().unwrap();
    let export = |path: &str| host.run(&["--json", "telemetry", "export", "--out", path]);
    let (status, _, _) = host.run(&["telemetry", "export", "--out", target_arg, "--last", "x"]);
    assert_eq!(
        (status, target.exists()),
        (Some(EXIT_USAGE_OR_ERROR), false)
    );

    let (status, out, err) = export(target_arg);
    assert_eq!(status, Some(EXIT_OK), "{err}");
    let summary: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (&summary["records"], &summary["unavailable"]),
        (&json!(10), &json!([]))
    );
    let mode = fs::metadata(&target).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let written = fs::read_to_string(&target).unwrap();
    assert_eq!(records(&written).len(), 10);

    let link = host.home.join("link.jsonl");
    symlink(host.home.join("elsewhere.jsonl"), &link).unwrap();
    for path in [&target, &link] {
        let (status, _, _) = export(path.to_str().unwrap());
        assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{path:?}");
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), written);
    assert!(!host.home.join("elsewhere.jsonl").exists());
}

#[test]
fn an_export_file_is_never_created_through_a_link() {
    let host = busy_host();
    let target = host.link_dir("linked");
    for out in [
        "linked/e.jsonl",
        "linked/inner/e.jsonl",
        "linked/../e.jsonl",
    ] {
        let absolute = host.home.join(out);
        for out in [out, absolute.to_str().unwrap()] {
            let (status, _, err) = host.run(&["telemetry", "export", "--out", out]);
            assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{out}: {err}");
        }
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    assert_eq!(fs::read_dir(target.join("inner")).unwrap().count(), 0);
    assert!(!host.home.join("e.jsonl").exists());

    let system = crate::history_support::system_temp_dir();
    let absolute = system.path().join("e.jsonl");
    for out in [absolute.to_str().unwrap(), "behind-linked/../e.jsonl"] {
        let (status, _, err) = host.run(&["telemetry", "export", "--out", out]);
        assert_eq!(status, Some(EXIT_OK), "{out}: {err}");
    }
    assert!(absolute.exists() && host.home.join("e.jsonl").exists());
}

#[test]
fn a_path_that_names_a_directory_is_no_export_file() {
    let host = busy_host();
    let sub = host.home.join("sub");
    fs::create_dir(&sub).unwrap();
    let absolute = host.home.join("result/");
    for out in [
        "result/",
        "result//",
        "result/.",
        "result/./",
        "result/..",
        "sub/result/",
        "sub/result/.",
        "sub/",
        "sub/.",
        ".",
        "..",
        "/",
        "",
        absolute.to_str().unwrap(),
    ] {
        let (status, stdout, err) = host.run(&["telemetry", "export", "--out", out]);
        assert_eq!(
            (status, stdout.as_str()),
            (Some(EXIT_USAGE_OR_ERROR), ""),
            "{out:?}: {err}"
        );
        assert!(!host.home.join("result").exists(), "{out:?}");
        assert_eq!(fs::read_dir(&sub).unwrap().count(), 0, "{out:?}");
    }
    for out in [
        "result",
        "./dotted",
        "sub/./nested",
        "sub//double",
        "sub/../up",
        "end.",
    ] {
        let (status, _, err) = host.run(&["telemetry", "export", "--out", out]);
        assert_eq!(status, Some(EXIT_OK), "{out}: {err}");
        assert!(host.home.join(out).is_file(), "{out}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn an_export_file_that_inherits_an_acl_is_removed_again() {
    let host = busy_host();
    let out = crate::history_support::dir_with_inherited_acl(&host).join("e.jsonl");
    let (status, _, err) = host.run(&["telemetry", "export", "--out", out.to_str().unwrap()]);
    assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{err}");
    assert!(!out.exists());
}

#[test]
fn an_export_goes_on_only_without_a_daemon_that_is_not_there() {
    let uid = foreman_ipc::current_euid();
    let refusal = |code: &'static str| move || Err(RpcError::new(code, "no"));
    let unsorted = || {
        let rows = [1_000, 2_000].map(|at| job(json!({"order_ts_ms": at})));
        Ok(json!({"cutoff_ms": 0, "jobs": rows, "next_cursor": null}))
    };
    let empty = || Ok(json!({"cutoff_ms": 0, "jobs": [], "next_cursor": null}));
    type Answer = Box<dyn Fn() -> Result<Value, RpcError> + Send + Sync>;
    let cases: [(&str, Option<String>, Answer); 6] = [
        (
            "another account",
            Some((uid + 1).to_string()),
            Box::new(empty),
        ),
        ("invalid UID", Some("not-a-uid".to_owned()), Box::new(empty)),
        ("too small", None, Box::new(refusal(ERR_PAGE_TOO_SMALL))),
        ("forbidden", None, Box::new(refusal(ERR_FORBIDDEN))),
        ("unsorted", None, Box::new(unsorted)),
        ("malformed", None, Box::new(|| Ok(json!({"jobs": 1})))),
    ];
    let lanes = || {
        Host::new().foremand(listing(
            "observability.list_generations",
            "generations",
            "started_at_ms",
            vec![generation(json!({}))],
        ))
    };
    for (name, uid, answer) in cases {
        let mut host = lanes().reviewer(move |_, _| answer());
        if let Some(uid) = uid {
            host.set("PAIR_REVIEWER_UID", uid);
        }
        let file = host.home.join("e.jsonl");
        for args in [&[][..], &["--out", file.to_str().unwrap()]] {
            let (status, out, err) = host.run(&[&["telemetry", "export"][..], args].concat());
            assert_eq!(
                (status, out.as_str()),
                (Some(EXIT_USAGE_OR_ERROR), ""),
                "{name}: {err}"
            );
            assert!(err.contains("reviewerd"), "{name}: {err}");
        }
        assert!(!file.exists(), "{name}");
    }

    let mut host = lanes();
    let abandoned = host.home.join("r.sock");
    drop(UnixListener::bind(&abandoned).unwrap());
    host.set("PAIR_REVIEWER_SOCKET", abandoned.display().to_string());
    let (status, out, err) = host.run(&["telemetry", "export"]);
    assert_eq!((status, records(&out).len()), (Some(EXIT_OK), 1), "{err}");
    assert!(err.contains("reviewerd") && err.contains("qad"), "{err}");
}

#[test]
fn a_missing_daemon_is_named_and_only_all_of_them_missing_fails() {
    let qa_only = Host::new().qa(listing(
        "qa.list_assessments",
        "assessments",
        "started_at_ms",
        vec![assessment(json!({}))],
    ));
    let (status, out, err) = qa_only.run(&["telemetry", "export"]);
    assert_eq!((status, records(&out).len()), (Some(EXIT_OK), 1));
    assert!(
        err.contains("foremand") && err.contains("reviewerd"),
        "{err}"
    );

    let file = qa_only.home.join("none.jsonl");
    let (status, out, _) =
        Host::new().run(&["telemetry", "export", "--out", file.to_str().unwrap()]);
    assert_eq!((status, out.as_str()), (Some(EXIT_USAGE_OR_ERROR), ""));
    assert!(!file.exists());
}

#[test]
fn a_listing_that_breaks_off_or_repeats_itself_fails_the_export() {
    let row = |at: i64| generation(json!({"started_at_ms": at}));
    let next = |cursor: &str, rows: Value| json!({"cutoff_ms": 0, "generations": rows, "next_cursor": cursor});
    for name in ["refused", "repeated", "empty"] {
        let host =
            Host::new().foremand(move |op, params| match (params["cursor"].as_str(), name) {
                _ if op != "observability.list_generations" => unknown_op(op),
                (None, _) => Ok(next("1", json!([row(5_000)]))),
                (_, "refused") => Err(RpcError::new("internal_error", "no")),
                (_, "repeated") => Ok(next("1", json!([row(5_000)]))),
                _ => Ok(next("2", json!([]))),
            });
        let file = host.home.join("partial.jsonl");
        let args = ["telemetry", "export", "--out", file.to_str().unwrap()];
        let (status, _, err) = host.run(&args);
        assert_eq!(status, Some(EXIT_USAGE_OR_ERROR), "{name}: {err}");
        assert!(err.contains("is incomplete"), "{name}: {err}");
    }
}
