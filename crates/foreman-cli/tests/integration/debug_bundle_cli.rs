use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use foreman_protocol::{ERR_FORBIDDEN, EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR, RpcError};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::history_support::{
    ASSESSMENT, ATTEMPT, Host, JOB, OTHER_ATTEMPT, assessment, generation, job, lane_detail,
    no_transcript, page, screen, text_record, transcript, unknown_op,
};

const SECRET: &str = "ghp_0123456789abcdefghijABCDEFGHIJ012345";

fn foremand(op: &str, params: &Value) -> Result<Value, RpcError> {
    let rows = [
        generation(json!({})),
        generation(json!({"started_at_ms": 500})),
    ];
    match op {
        "observability.list_generations" if params["pr"] == 404 => {
            Ok(page("generations", &[], params, 5))
        }
        "observability.list_generations" => Ok(page("generations", &rows[..1], params, 5)),
        "observability.lane_detail" if params["attempt_id"] == ATTEMPT => {
            Ok(lane_detail(&rows[..1]))
        }
        "observability.lane_detail" => Err(RpcError::new("not_found", "lane not found")),
        "status" => Ok(json!({"repos": []})),
        _ => unknown_op(op),
    }
}

fn reviewer(
    rows: Vec<Value>,
    lines: Vec<String>,
) -> impl Fn(&str, &Value) -> Result<Value, RpcError> + Send + Sync + 'static {
    move |op, params| match op {
        "reviewer.list_jobs" if params["pr"] == 404 => Ok(page("jobs", &[], params, 1)),
        "reviewer.list_jobs" => Ok(page("jobs", &rows, params, 1)),
        "reviewer.transcript" => Ok(transcript(&lines, params, 2)),
        _ => unknown_op(op),
    }
}

fn qa(op: &str, params: &Value) -> Result<Value, RpcError> {
    match op {
        "qa.list_assessments" if params["pr"] == 404 => Ok(page("assessments", &[], params, 5)),
        "qa.list_assessments" => Ok(page("assessments", &[assessment(json!({}))], params, 5)),
        "qa.assessment_detail" => Ok(json!({
            "assessment": assessment(json!({})), "screens": [screen(0, "home")],
        })),
        "qa.transcript" => Ok(no_transcript("pruned", "pruned")),
        _ => unknown_op(op),
    }
}

fn hostile_lines() -> Vec<String> {
    let mut lines: Vec<_> = (0..5)
        .map(|n| text_record(json!({}), &format!("line {n} {SECRET} \u{202e}")))
        .collect();
    lines.push(format!("not json {SECRET}"));
    lines
}

fn full_host() -> Host {
    let host = Host::new()
        .foremand(foremand)
        .reviewer(reviewer(vec![job(json!({}))], hostile_lines()))
        .qa(qa);
    host.write_lane_log(ATTEMPT, &hostile_lines());
    host
}

fn contents(dir: &Path) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let mode = meta.permissions().mode() & 0o777;
            if meta.is_dir() {
                assert_eq!(mode, 0o700, "{path:?}");
                pending.push(path);
            } else {
                assert_eq!((mode, meta.nlink()), (0o600, 1), "{path:?}");
                let name = path.strip_prefix(dir).unwrap().display().to_string();
                found.insert(name, fs::read_to_string(&path).unwrap());
            }
        }
    }
    found
}

fn bundle(host: &Host, args: &[&str]) -> (Option<i32>, BTreeMap<String, String>, String) {
    let dir = host.home.join("bundle");
    let _ = fs::remove_dir_all(&dir);
    let out = ["--json", "debug-bundle", "--out", dir.to_str().unwrap()];
    let (status, stdout, stderr) = host.run(&[&out[..], args].concat());
    let files = if dir.exists() {
        contents(&dir)
    } else {
        BTreeMap::new()
    };
    (status, files, stdout + &stderr)
}

fn manifest(files: &BTreeMap<String, String>) -> Value {
    serde_json::from_str(&files["manifest.json"]).unwrap()
}

#[test]
fn a_bundle_holds_every_record_scrubbed_in_private_files() {
    let host = full_host();
    for (selector, status) in [(ATTEMPT, "exact"), ("issue:7", "exact"), ("pr:9", "exact")] {
        let (code, files, output) = bundle(&host, &[selector]);
        assert_eq!(code, Some(EXIT_OK), "{selector}: {output}");
        let names: Vec<_> = files.keys().cloned().collect();
        let expected = [
            format!("lane/{ATTEMPT}.jsonl"),
            "lane/generations.json".into(),
            "lane/summary.json".into(),
            "manifest.json".into(),
            "qa/assessments.json".into(),
            format!("qa/screens/{ASSESSMENT}.json"),
            format!("reviews/{JOB}.jsonl"),
            "reviews/jobs.json".into(),
        ];
        assert_eq!(names, expected, "{selector}");
        for (name, content) in &files {
            assert!(!content.contains(SECRET), "{name}");
            assert!(!content.contains('\u{202e}'), "{name}");
        }
        for name in [&expected[0], &expected[6]] {
            let lines: Vec<Value> = files[name]
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(lines.len(), 6, "{name}");
            assert!(lines[5]["text"].as_str().unwrap().starts_with("not json"));
        }
        let detail: Value = serde_json::from_str(&files[&expected[5]]).unwrap();
        assert_eq!(detail["screens"][0]["scenario_id"], "home");
        let jobs: Value = serde_json::from_str(&files["reviews/jobs.json"]).unwrap();
        assert_eq!(jobs[0]["job_id"], JOB);

        let manifest = manifest(&files);
        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(
            manifest["sensitivity"],
            "local_founder_only_contains_free_text"
        );
        assert_eq!(
            (&manifest["selector"], &manifest["repo"]),
            (&json!(selector), &json!("acme/app"))
        );
        assert_eq!(manifest["correlation"]["status"], status);
        assert_eq!(manifest["truncated"], false);
        let total: usize = files.values().map(String::len).sum();
        assert_eq!(manifest["bytes_written"], total);
        let warnings = manifest["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            (&warnings[0]["code"], &warnings[0]["id"]),
            (&json!("pruned"), &json!(ASSESSMENT))
        );
    }
}

#[test]
fn a_bundle_never_exceeds_its_limit_and_names_what_is_missing() {
    let lines: Vec<_> = (0..400)
        .map(|n| text_record(json!({}), &format!("line {n} {}", "x".repeat(200))))
        .collect();
    let host = Host::new()
        .foremand(foremand)
        .reviewer(reviewer(vec![job(json!({}))], lines.clone()))
        .qa(qa);
    host.write_lane_log(ATTEMPT, &lines);
    for limit in [4_096_u64, 5_000, 20_000, 150_000, 190_000] {
        let (code, files, output) = bundle(&host, &["pr:9", "--max-bytes", &limit.to_string()]);
        assert_eq!(code, Some(EXIT_OK), "{limit}: {output}");
        let total: usize = files.values().map(String::len).sum();
        assert!(total as u64 <= limit, "{limit}: {total}");
        let manifest = manifest(&files);
        assert_eq!(manifest["bytes_written"], total, "{limit}");
        assert_eq!(manifest["truncated"], true, "{limit}");
        for (name, content) in &files {
            if name.ends_with(".jsonl") {
                assert!(content.ends_with('\n'), "{limit}: {name}");
            } else {
                assert!(
                    serde_json::from_str::<Value>(content).is_ok(),
                    "{limit}: {name}"
                );
            }
        }
        let missing = manifest["omitted_or_truncated_files"].as_array().unwrap();
        assert!(
            missing.contains(&json!(format!("lane/{ATTEMPT}.jsonl"))),
            "{limit}"
        );
    }
    let (code, files, _) = bundle(&host, &["pr:9", "--max-bytes", "100"]);
    assert_eq!((code, files.len()), (Some(EXIT_USAGE_OR_ERROR), 0));
}

#[test]
fn a_bundle_refuses_any_existing_path() {
    let host = full_host();
    let (dir, file, link) = ("dir", "file", "link");
    fs::create_dir(host.home.join(dir)).unwrap();
    fs::write(host.home.join(file), "kept").unwrap();
    symlink(host.home.join("target"), host.home.join(link)).unwrap();
    for out in [dir, file, link, "link/", "..", "/", "absent/child"] {
        let (code, _, err) = host.run(&["debug-bundle", ATTEMPT, "--out", out]);
        assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{out}: {err}");
    }
    assert_eq!(fs::read_dir(host.home.join(dir)).unwrap().count(), 0);
    assert_eq!(fs::read_to_string(host.home.join(file)).unwrap(), "kept");
    assert!(!host.home.join("target").exists());
}

#[test]
fn an_id_from_a_sidecar_never_becomes_a_path() {
    let rows = vec![
        job(json!({"order_ts_ms": 3_000, "job_id": "../../escaped"})),
        job(json!({"order_ts_ms": 2_000})),
        job(json!({"order_ts_ms": 1_000})),
    ];
    let host = Host::new()
        .foremand(foremand)
        .reviewer(reviewer(rows, hostile_lines()))
        .qa(qa);
    let (code, files, output) = bundle(&host, &["pr:9"]);
    assert_eq!(code, Some(EXIT_OK), "{output}");
    let reviews: Vec<_> = files
        .keys()
        .filter(|name| name.starts_with("reviews/"))
        .collect();
    assert_eq!(
        reviews,
        [&format!("reviews/{JOB}.jsonl"), "reviews/jobs.json"]
    );
    let around = fs::read_dir(&host.home).unwrap();
    let escaped = around.filter(|entry| {
        let name = entry.as_ref().unwrap().file_name();
        name.to_string_lossy().contains("escaped")
    });
    assert_eq!(escaped.count(), 0);
    let warnings = &manifest(&files)["warnings"];
    assert_eq!(warnings[0]["code"], "invalid_id", "{warnings}");
}

#[test]
fn a_bundle_goes_on_without_the_daemons_that_do_not_answer() {
    let sources = |files: &BTreeMap<String, String>| -> Vec<String> {
        let manifest = manifest(files);
        let warnings = manifest["warnings"].as_array().unwrap().iter();
        warnings
            .map(|warning| warning["source"].as_str().unwrap().to_owned())
            .collect()
    };
    let lanes_only = Host::new().foremand(foremand);
    lanes_only.write_lane_log(ATTEMPT, &hostile_lines());
    let (code, files, output) = bundle(&lanes_only, &["pr:9"]);
    assert_eq!(code, Some(EXIT_OK), "{output}");
    assert_eq!(sources(&files), ["reviewerd", "qad"]);
    assert_eq!(manifest(&files)["correlation"]["status"], "unknown");
    assert!(!files.contains_key("reviews/jobs.json"));

    let reviews_only = Host::new().reviewer(reviewer(vec![job(json!({}))], hostile_lines()));
    let (code, files, output) = bundle(&reviews_only, &["pr:9", "--repo", "acme/app"]);
    assert_eq!(code, Some(EXIT_OK), "{output}");
    assert_eq!(sources(&files), ["foremand", "qad"]);
    assert!(files.contains_key(&format!("reviews/{JOB}.jsonl")));

    let (code, files, _) = bundle(&Host::new(), &[ATTEMPT]);
    assert_eq!((code, files.len()), (Some(EXIT_USAGE_OR_ERROR), 0));
}

#[test]
fn a_daemon_that_stops_answering_or_a_full_bundle_ends_the_reads() {
    let ids = [JOB, ASSESSMENT, OTHER_ATTEMPT];
    let rows: Vec<_> = (0..)
        .zip(ids)
        .map(|(n, id)| job(json!({"job_id": id, "order_ts_ms": 100 - n})))
        .collect();
    let long = vec![text_record(json!({}), &"x".repeat(9_000))];
    for (answers, limit) in [(false, "100000"), (true, "8000")] {
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let serve = reviewer(rows.clone(), long.clone());
        let host = Host::new().foremand(foremand).reviewer(move |op, params| {
            if op == "reviewer.transcript" {
                counted.fetch_add(1, Ordering::SeqCst);
                assert!(answers, "the daemon breaks off");
            }
            serve(op, params)
        });
        let (code, files, output) = bundle(&host, &["pr:9", "--max-bytes", limit]);
        assert_eq!(code, Some(EXIT_OK), "{output}");
        assert_eq!(reads.load(Ordering::SeqCst), 1, "{limit}");
        let manifest = manifest(&files);
        let missing = manifest["omitted_or_truncated_files"].as_array().unwrap();
        for id in &ids[1..] {
            assert!(
                missing.contains(&json!(format!("reviews/{id}.jsonl"))),
                "{limit}"
            );
        }
    }
}

#[test]
fn a_bundle_says_when_records_do_not_name_one_attempt() {
    let other = json!({
        "origin_attempt_id": OTHER_ATTEMPT, "corr_attempt_id": OTHER_ATTEMPT,
    });
    let unnamed = json!({"origin_attempt_id": null, "corr_attempt_id": null});
    for (changes, status, unlinked) in [
        (json!({}), "exact", 0),
        (other, "ambiguous", 0),
        (unnamed, "unknown", 1),
    ] {
        let host = Host::new()
            .foremand(foremand)
            .reviewer(reviewer(vec![job(changes)], hostile_lines()))
            .qa(qa);
        let (_, files, output) = bundle(&host, &["pr:9"]);
        let correlation = &manifest(&files)["correlation"];
        assert_eq!(correlation["status"], status, "{output}");
        assert_eq!(correlation["unlinked_records"], unlinked, "{status}");
    }
}

#[test]
fn nothing_is_written_when_nothing_is_recorded() {
    let host = full_host();
    for args in [
        &["pr:404", "--repo", "acme/app"][..],
        &["pr:404"],
        &[ATTEMPT, "--repo", "acme/web"],
    ] {
        let (code, files, output) = bundle(&host, args);
        assert_eq!(
            (code, files.len()),
            (Some(EXIT_FINDINGS), 0),
            "{args:?}: {output}"
        );
    }
    let (code, files, _) = bundle(&host, &["9"]);
    assert_eq!((code, files.len()), (Some(EXIT_USAGE_OR_ERROR), 0));
}

fn repo_host([lanes, jobs, assessments]: [&[&str]; 3]) -> Host {
    let rows = |repos: &[&str], row: fn(Value) -> Value| -> Vec<Value> {
        let newest_first = (1..=1_000).rev().zip(repos);
        newest_first
            .map(|(at, repo)| row(json!({"repo": repo, "order_ts_ms": at})))
            .collect()
    };
    let list = |field: &'static str, rows: Vec<Value>, params: &Value| {
        let wanted = |row: &&Value| params["repo"].is_null() || params["repo"] == row["repo"];
        let rows: Vec<_> = rows.iter().filter(wanted).cloned().collect();
        Ok(page(field, &rows, params, 1))
    };
    let lanes = rows(lanes, |changes| {
        let id = if changes["repo"] == "acme/app" {
            ATTEMPT
        } else {
            OTHER_ATTEMPT
        };
        let mut row = generation(changes);
        row["attempt_id"] = json!(id);
        row
    });
    let (jobs, assessments) = (rows(jobs, job), rows(assessments, assessment));
    Host::new()
        .foremand(move |op, params| match op {
            "observability.list_generations" => list("generations", lanes.clone(), params),
            _ => foremand(op, params),
        })
        .reviewer(move |op, params| match op {
            "reviewer.list_jobs" => list("jobs", jobs.clone(), params),
            _ => Ok(no_transcript("pruned", "pruned")),
        })
        .qa(move |op, params| match op {
            "qa.list_assessments" => list("assessments", assessments.clone(), params),
            _ => qa(op, params),
        })
}

#[test]
fn the_repository_is_the_only_one_that_any_daemon_names() {
    let (app, web, none) = (&["acme/app"][..], &["acme/web"][..], &[][..]);
    for (repos, expected) in [
        ([none, web, none], Ok("acme/web")),
        ([none, none, web], Ok("acme/web")),
        ([none, web, web], Ok("acme/web")),
        ([app, none, none], Ok("acme/app")),
        ([none, &["Acme/Web"], web], Ok("acme/web")),
        ([app, web, none], Err(EXIT_USAGE_OR_ERROR)),
        ([app, none, web], Err(EXIT_USAGE_OR_ERROR)),
        ([none, app, web], Err(EXIT_USAGE_OR_ERROR)),
        (
            [none, &["acme/web", "acme/app"], none],
            Err(EXIT_USAGE_OR_ERROR),
        ),
        ([none, none, none], Err(EXIT_FINDINGS)),
    ] {
        let host = repo_host(repos);
        for selector in ["pr:9", "issue:7"] {
            let (code, files, output) = bundle(&host, &[selector]);
            match expected {
                Ok(repo) => {
                    assert_eq!(code, Some(EXIT_OK), "{repos:?}: {output}");
                    assert_eq!(manifest(&files)["repo"], repo, "{repos:?}");
                }
                Err(status) => {
                    assert_eq!(
                        (code, files.len()),
                        (Some(status), 0),
                        "{repos:?}: {output}"
                    );
                    let named = output.contains("acme/app, acme/web");
                    assert_eq!(named, status == EXIT_USAGE_OR_ERROR, "{repos:?}: {output}");
                }
            }
        }
    }
    let (code, files, output) = bundle(
        &repo_host([app, web, none]),
        &["pr:9", "--repo", "acme/web"],
    );
    assert_eq!(code, Some(EXIT_OK), "{output}");
    assert!(files.contains_key("reviews/jobs.json"));
    assert_eq!(files["lane/summary.json"], "[]\n");
}

#[test]
fn the_repository_is_found_while_foremand_is_offline() {
    let host = Host::new().reviewer(reviewer(vec![job(json!({}))], hostile_lines()));
    let (code, files, output) = bundle(&host, &["pr:9"]);
    assert_eq!(code, Some(EXIT_OK), "{output}");
    assert_eq!(manifest(&files)["repo"], "acme/app");
    assert!(files.contains_key(&format!("reviews/{JOB}.jsonl")));
    let (code, files, output) = bundle(&host, &["pr:404"]);
    assert_eq!(
        (code, files.len()),
        (Some(EXIT_USAGE_OR_ERROR), 0),
        "{output}"
    );
}

#[test]
fn an_attempt_counts_only_when_foremand_or_its_log_confirms_it() {
    let sidecars = |host: Host, jobs: Vec<Value>| {
        host.reviewer(reviewer(jobs, Vec::new()))
            .qa(|op, params| match op {
                "qa.list_assessments" => Ok(page("assessments", &[], params, 5)),
                _ => unknown_op(op),
            })
    };
    let not_found = |op: &str, _: &Value| Err(RpcError::new("not_found", op));
    let start = |repo: &str| {
        vec![
            json!({"v": 1, "stream": "meta", "event": "generation_start", "repo": repo})
                .to_string(),
        ]
    };
    let log = format!("lane/{ATTEMPT}.jsonl");

    let offline = sidecars(Host::new(), Vec::new());
    let (code, files, output) = bundle(&offline, &[ATTEMPT]);
    assert_eq!(
        (code, files.len()),
        (Some(EXIT_USAGE_OR_ERROR), 0),
        "{output}"
    );
    let unknown = sidecars(Host::new().foremand(not_found), Vec::new());
    let (code, files, output) = bundle(&unknown, &[ATTEMPT]);
    assert_eq!((code, files.len()), (Some(EXIT_FINDINGS), 0), "{output}");

    for host in [&offline, &unknown] {
        host.write_lane_log(ATTEMPT, &start("acme/app"));
        let (code, files, output) = bundle(host, &[ATTEMPT, "--repo", "acme/app"]);
        assert_eq!(code, Some(EXIT_OK), "{output}");
        assert_eq!(files[&log].lines().count(), 1);
        let manifest = manifest(&files);
        assert_eq!(manifest["correlation"]["attempts"], json!([ATTEMPT]));
        assert_eq!(manifest["truncated"], false);
        let summary: Value = serde_json::from_str(output.lines().next().unwrap()).unwrap();
        assert_eq!(summary["lanes"], 1);
        let (code, files, output) = bundle(host, &[ATTEMPT, "--repo", "acme/web"]);
        assert_eq!((code, files.len()), (Some(EXIT_FINDINGS), 0), "{output}");

        let file = host
            .home
            .join(foreman_protocol::observability::LANE_LOG_DIR);
        let file = file.join(format!("{ATTEMPT}.jsonl"));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let (code, files, output) = bundle(host, &[ATTEMPT]);
        assert_eq!(
            (code, files.len()),
            (Some(EXIT_USAGE_OR_ERROR), 0),
            "{output}"
        );
    }

    let unnamed = json!({"origin_attempt_id": null, "corr_attempt_id": null});
    let reviewed = sidecars(Host::new(), vec![job(unnamed)]);
    let (code, files, output) = bundle(&reviewed, &[ATTEMPT]);
    assert_eq!(code, Some(EXIT_OK), "{output}");
    assert_eq!(manifest(&files)["correlation"]["attempts"], json!([]));
    let summary: Value = serde_json::from_str(output.lines().next().unwrap()).unwrap();
    assert_eq!(
        (&summary["lanes"], &summary["reviews"]),
        (&json!(0), &json!(1))
    );
}

#[test]
fn a_daemon_of_another_account_or_an_invalid_uid_fails_the_bundle() {
    let uid = foreman_ipc::current_euid();
    for selector in [ATTEMPT, "pr:9"] {
        for (variable, value) in [
            ("PAIR_REVIEWER_UID", (uid + 1).to_string()),
            ("PAIR_REVIEWER_UID", "not-a-uid".to_owned()),
            ("PAIR_QA_UID", (uid + 1).to_string()),
            ("PAIR_QA_UID", String::new()),
        ] {
            let mut host = full_host();
            host.set(variable, value.clone());
            for args in [&[selector][..], &[selector, "--repo", "acme/app"]] {
                let (code, files, output) = bundle(&host, args);
                assert_eq!(
                    (code, files.len()),
                    (Some(EXIT_USAGE_OR_ERROR), 0),
                    "{variable}={value}: {output}"
                );
            }
        }
    }
    let host = Host::new()
        .foremand(foremand)
        .reviewer(|_, _| Err(RpcError::new(ERR_FORBIDDEN, "no")))
        .qa(qa);
    let (code, files, output) = bundle(&host, &["pr:9"]);
    assert_eq!(code, Some(EXIT_OK), "{output}");
    assert_eq!(manifest(&files)["warnings"][0]["code"], "refused");
}

#[test]
fn a_bundle_is_never_created_through_a_link() {
    let host = full_host();
    let target = host.link_dir("linked");
    for out in ["linked/new", "linked/inner/new", "linked/../new"] {
        let absolute = host.home.join(out);
        for out in [out, absolute.to_str().unwrap()] {
            let (code, _, err) = host.run(&["debug-bundle", ATTEMPT, "--out", out]);
            assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{out}: {err}");
        }
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    assert_eq!(fs::read_dir(target.join("inner")).unwrap().count(), 0);
    assert!(!host.home.join("new").exists());

    let system = TempDir::new_in("/tmp").unwrap();
    let absolute = system.path().join("new");
    for out in [
        absolute.to_str().unwrap(),
        "behind-linked/../new",
        "slash/",
        "dot/.",
    ] {
        let (code, _, err) = host.run(&["debug-bundle", ATTEMPT, "--out", out]);
        assert_eq!(code, Some(EXIT_OK), "{out}: {err}");
    }
    assert!(contents(&absolute).contains_key("manifest.json"));
    for dir in ["new", "slash", "dot"] {
        assert!(contents(&host.home.join(dir)).contains_key("manifest.json"));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_bundle_that_inherits_an_acl_is_removed_again() {
    let host = full_host();
    let out = crate::history_support::dir_with_inherited_acl(&host).join("new");
    let (code, _, err) = host.run(&["debug-bundle", ATTEMPT, "--out", out.to_str().unwrap()]);
    assert_eq!(code, Some(EXIT_USAGE_OR_ERROR), "{err}");
    assert!(!out.exists());
}
