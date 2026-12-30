use std::future::pending;
use std::path::Path;
use std::sync::{Arc, Mutex};

use foreman_contract::config::CheckEntry;
use foreman_contract::health::{
    CheckIdentity, CheckPolicy, WatchCheck, WatchCommit, WorkflowFile, build_incident,
    classify_commit, incident_fingerprint,
};
use foreman_contract::schema::validate_watch_event;
use foreman_contract::snapshot::{MainCommit, SnapshotCheck};
use foreman_git::RepoSlug;
use foreman_protocol::{HealthStatus, PressureLevel, ReleaseLifecycleState, WatchEvent};
use foreman_runtime::{BoxFuture, StaticPressureProbe};
use foreman_store::test_support::{make_issue, make_repo};
use foreman_store::{IssueRecord, RepoRecord};
use foreman_test_support::{AtomicClock, rpc_ok};
use foremand::test_support::{WhClient, seed_repo_catalog, test_daemon_config};
use foremand::{
    DeltaFetchOutcome, DeltaIssue, DeltaPull, ForemandBuilder, ForemandDaemon, ForemandError,
    ForemandResult, HydratedRelations, InMemoryBrokerClient, RelationCompleteness,
    TrackerDeltaClient,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;

const REPO: &str = "acme/app";
const WEBHOOK_SECRET: &str = "health-announcements";
const ISSUER: &str = "status:ci-bot";
const PUBLISH: &str = "publish";
const PUBLISH_AND_SHIP: &str = "publish, ship";

/// Default-branch commits, newest first, each with its `name:STATE` checks.
type Window = &'static [(char, &'static str)];

#[derive(Clone, Copy)]
enum Step {
    Sync(Window),
    Restart,
}
use Step::{Restart, Sync};

fn sha(letter: char) -> String {
    letter.to_string().repeat(40)
}

fn main_commits(window: Window) -> Vec<MainCommit> {
    window
        .iter()
        .map(|&(letter, checks)| MainCommit {
            oid: sha(letter),
            checks: checks
                .split_whitespace()
                .map(|check| {
                    let (name, state) = check.split_once(':').unwrap();
                    SnapshotCheck {
                        name: name.into(),
                        state: state.into(),
                        issuer: Some(ISSUER.into()),
                        ..SnapshotCheck::default()
                    }
                })
                .collect(),
        })
        .collect()
}

#[derive(Default)]
struct MainBranch {
    commits: Mutex<Vec<MainCommit>>,
    head: Mutex<Option<String>>,
    /// What the next reads of the workflows return, or `None` for a failed read.
    workflow: Mutex<Option<&'static str>>,
    hold: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl MainBranch {
    fn set(&self, window: Window) {
        *self.commits.lock().unwrap() = main_commits(window);
    }

    /// Holds the next sync after it has read the commits.
    fn hold_next_read(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (read, has_read) = oneshot::channel();
        let (release, released) = oneshot::channel();
        *self.hold.lock().unwrap() = Some((read, released));
        (has_read, release)
    }
}

impl TrackerDeltaClient for MainBranch {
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
        Box::pin(async { Ok(self.head.lock().unwrap().clone()) })
    }

    fn fetch_workflow_files<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<WorkflowFile>>>> {
        Box::pin(async {
            let text = *self.workflow.lock().unwrap();
            let text = text.ok_or_else(|| ForemandError::InvalidParams("unreadable".into()))?;
            Ok(Some(vec![WorkflowFile {
                path: ".github/workflows/ci.yml".into(),
                text: text.into(),
            }]))
        })
    }

    fn fetch_issue_relations<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a [u64],
    ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
        Box::pin(async { Ok(HydratedRelations::complete(Vec::new())) })
    }

    fn fetch_default_branch_commits<'a>(
        &'a self,
        _: &'a RepoSlug,
        _: &'a str,
        _: usize,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<MainCommit>>>> {
        Box::pin(async {
            let commits = self.commits.lock().unwrap().clone();
            let hold = self.hold.lock().unwrap().take();
            if let Some((read, released)) = hold {
                read.send(()).unwrap();
                released.await.unwrap();
            }
            Ok(Some(commits))
        })
    }
}

async fn start(dir: &Path, branch: Arc<MainBranch>) -> ForemandDaemon {
    ForemandBuilder::new(test_daemon_config(dir, Some(WEBHOOK_SECRET)))
        .with_broker(Arc::new(InMemoryBrokerClient::new()))
        .with_clock(AtomicClock::arc(1_797_166_800))
        .with_pressure_probe(Arc::new(StaticPressureProbe::with_level(
            PressureLevel::Critical,
        )))
        .with_delta_client(branch)
        .start()
        .await
        .unwrap()
}

async fn start_with_repo(dir: &Path, branch: Arc<MainBranch>, release: &str) -> ForemandDaemon {
    let daemon = start(dir, branch).await;
    let mut repo = make_repo(REPO);
    repo.config_yaml = Some(format!(
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nrelease:\n  checks: [{release}]\n"
    ));
    daemon.core().store.upsert_repo(repo).await.unwrap();
    daemon
}

async fn sync(daemon: &ForemandDaemon) {
    let ctx = daemon.sync_context().unwrap();
    let syncer = daemon.delta_syncer().unwrap();
    syncer.sync_repo(ctx, REPO).await.unwrap();
}

/// The commit and check whose failure has this fingerprint, such as `b's CI`.
fn failure(fingerprint: &str) -> String {
    ('a'..='z')
        .flat_map(|commit| ["CI", "publish", "ship"].map(|check| (commit, check)))
        .find(|&(commit, check)| {
            let policy = CheckPolicy {
                checks: vec![CheckEntry::Name(check.into())],
                strict: false,
            };
            let failed = WatchCommit {
                oid: sha(commit),
                checks: vec![WatchCheck {
                    app_id: None,
                    name: check.into(),
                    state: "FAILURE".into(),
                    issuer: Some(ISSUER.into()),
                    run: None,
                    job: None,
                    url: None,
                }],
                pr: None,
            };
            let result = classify_commit(&failed, &policy);
            build_incident(REPO, &failed, &result).fingerprint == fingerprint
        })
        .map(|(commit, check)| format!("{commit}'s {check}"))
        .expect("a known failure")
}

async fn announced(daemon: &ForemandDaemon) -> Vec<String> {
    let store = &daemon.core().store;
    let rows = store.query_events_since(Some(REPO), 0, 100).await.unwrap();
    rows.into_iter()
        .filter_map(|row| {
            let (series, commit, passed, recovered) =
                match serde_json::from_str(&row.payload_json).unwrap() {
                    WatchEvent::HealthChanged {
                        status,
                        commit,
                        recovered,
                        ..
                    } => ("health", commit, status == HealthStatus::Passed, recovered),
                    WatchEvent::ReleaseChanged {
                        status,
                        commit,
                        recovered,
                        ..
                    } => (
                        "release",
                        commit,
                        status == ReleaseLifecycleState::Passed,
                        recovered,
                    ),
                    _ => return None,
                };
            let commit = commit.chars().next()?;
            let result = if passed { "passed" } else { "failed" };
            let ends = recovered.map_or_else(String::new, |f| format!(", ends {}", failure(&f)));
            Some(format!("{series} {commit} {result}{ends}"))
        })
        .collect()
}

async fn assert_announcements(release: &str, series: &str, cases: &[(&str, &[Step], &[&str])]) {
    for (case, steps, expected) in cases {
        let dir = TempDir::new().unwrap();
        let branch = Arc::new(MainBranch::default());
        let mut daemon = start_with_repo(dir.path(), branch.clone(), release).await;
        sync(&daemon).await;
        for step in *steps {
            match step {
                Sync(window) => {
                    branch.set(window);
                    sync(&daemon).await;
                }
                Restart => {
                    daemon.shutdown().await.unwrap();
                    daemon = start(dir.path(), branch.clone()).await;
                }
            }
        }
        let mut events = announced(&daemon).await;
        events.retain(|event| event.starts_with(series));
        assert_eq!(events, *expected, "{case}");
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn health_results_are_announced_once() {
    let cases: &[(&str, &[Step], &[&str])] = &[
        (
            "a commit leaves the window and comes back after a restart",
            &[
                Sync(&[('b', "CI:FAILURE"), ('a', "CI:SUCCESS")]),
                Sync(&[
                    ('c', "CI:SUCCESS publish:FAILURE"),
                    ('b', "CI:FAILURE"),
                    ('a', "CI:SUCCESS"),
                ]),
                Sync(&[('h', ""), ('g', ""), ('f', ""), ('e', ""), ('d', "")]),
                Restart,
                Sync(&[
                    ('d', ""),
                    ('c', "CI:SUCCESS publish:FAILURE"),
                    ('b', "CI:FAILURE"),
                    ('a', "CI:SUCCESS"),
                ]),
            ],
            &[
                "health a passed",
                "health b failed",
                "health c passed, ends b's CI",
                "release c failed",
            ],
        ),
        (
            "a rerun turns a failed commit green",
            &[
                Sync(&[('b', "CI:FAILURE")]),
                Sync(&[('b', "CI:PENDING")]),
                Sync(&[('b', "CI:SUCCESS publish:FAILURE")]),
                Sync(&[('b', "CI:SUCCESS publish:SUCCESS")]),
                Restart,
                Sync(&[('b', "CI:SUCCESS publish:SUCCESS")]),
                Sync(&[
                    ('c', "CI:SUCCESS publish:SUCCESS"),
                    ('b', "CI:SUCCESS publish:SUCCESS"),
                ]),
            ],
            &[
                "health b failed",
                "health b passed, ends b's CI",
                "release b failed",
                "release b passed, ends b's publish",
                "health c passed",
            ],
        ),
        (
            "a rerun turns a commit green after a newer commit ended its failure",
            &[
                Sync(&[('b', "CI:FAILURE")]),
                Sync(&[('c', "CI:SUCCESS"), ('b', "CI:FAILURE")]),
                Sync(&[('c', "CI:SUCCESS"), ('b', "CI:SUCCESS")]),
            ],
            &["health b failed", "health c passed, ends b's CI"],
        ),
        (
            "a rerun fails again after its commit had recovered",
            &[
                Sync(&[('b', "CI:FAILURE")]),
                Sync(&[('b', "CI:SUCCESS")]),
                Sync(&[('b', "CI:FAILURE")]),
                Sync(&[('b', "CI:SUCCESS")]),
            ],
            &[
                "health b failed",
                "health b passed, ends b's CI",
                "health b failed",
                "health b passed, ends b's CI",
            ],
        ),
        (
            "an older commit fails after the newer one passed",
            &[
                Sync(&[('c', "CI:SUCCESS"), ('b', "CI:PENDING")]),
                Sync(&[('c', "CI:SUCCESS"), ('b', "CI:FAILURE")]),
                Sync(&[
                    ('d', "CI:SUCCESS"),
                    ('c', "CI:SUCCESS"),
                    ('b', "CI:FAILURE"),
                ]),
            ],
            &[
                "health c passed",
                "health b failed",
                "health d passed, ends b's CI",
            ],
        ),
        (
            "a rerun skips the failed check",
            &[Sync(&[('b', "CI:FAILURE")]), Sync(&[('b', "CI:SKIPPED")])],
            &["health b failed"],
        ),
        (
            "a check fails again after a rerun skipped it",
            &[
                Sync(&[('b', "CI:FAILURE")]),
                Sync(&[('b', "CI:SKIPPED")]),
                Restart,
                Sync(&[('b', "CI:FAILURE")]),
                Sync(&[('b', "CI:SUCCESS")]),
            ],
            &["health b failed", "health b passed, ends b's CI"],
        ),
        (
            "a second rerun runs the check that the first one skipped",
            &[
                Sync(&[('b', "CI:FAILURE")]),
                Sync(&[('b', "CI:SKIPPED")]),
                Sync(&[('b', "CI:SUCCESS")]),
            ],
            &["health b failed", "health b passed, ends b's CI"],
        ),
        (
            "the newest of two failed commits is rerun",
            &[
                Sync(&[('c', "CI:FAILURE"), ('b', "CI:FAILURE")]),
                Sync(&[('c', "CI:SUCCESS"), ('b', "CI:FAILURE")]),
                Sync(&[('c', "CI:SUCCESS"), ('b', "CI:SUCCESS")]),
            ],
            &[
                "health b failed",
                "health c failed",
                "health c passed, ends c's CI",
            ],
        ),
    ];
    assert_announcements(PUBLISH, "", cases).await;
}

#[tokio::test]
async fn a_passing_release_is_announced_once_for_the_failure_it_ends() {
    const PUBLISHED: &str = "CI:SUCCESS publish:SUCCESS";
    const FAILED: &str = "CI:SUCCESS publish:FAILURE";
    const PENDING: &str = "CI:SUCCESS publish:PENDING";
    const SKIPPED: &str = "CI:SUCCESS publish:SKIPPED";
    let cases: &[(&str, &[Step], &[&str])] = &[
        (
            "releases with no failure to end",
            &[
                Sync(&[('b', PUBLISHED)]),
                Sync(&[('c', PUBLISHED), ('b', PUBLISHED)]),
            ],
            &[],
        ),
        (
            "later releases after the one that ended the failure",
            &[
                Sync(&[('b', FAILED)]),
                Sync(&[('c', PUBLISHED), ('b', FAILED)]),
                Restart,
                Sync(&[('d', PUBLISHED), ('c', PUBLISHED), ('b', FAILED)]),
            ],
            &["release b failed", "release c passed, ends b's publish"],
        ),
        (
            "one release ends two failures",
            &[
                Sync(&[('c', FAILED), ('b', FAILED)]),
                Sync(&[('d', PUBLISHED), ('c', FAILED), ('b', FAILED)]),
                Sync(&[('d', PUBLISHED), ('c', PENDING), ('b', FAILED)]),
            ],
            &[
                "release b failed",
                "release c failed",
                "release d passed, ends c's publish",
            ],
        ),
        (
            "a newer unfinished release keeps the failure open",
            &[
                Sync(&[('b', FAILED)]),
                Sync(&[('d', PENDING), ('c', PUBLISHED), ('b', FAILED)]),
                Sync(&[('d', PUBLISHED), ('c', PUBLISHED), ('b', FAILED)]),
            ],
            &["release b failed", "release d passed, ends b's publish"],
        ),
        (
            "a newer release is skipped, so the older one ends the failure",
            &[
                Sync(&[('b', FAILED)]),
                Sync(&[('d', PENDING), ('c', PUBLISHED), ('b', FAILED)]),
                Sync(&[('d', SKIPPED), ('c', PUBLISHED), ('b', FAILED)]),
            ],
            &["release b failed", "release c passed, ends b's publish"],
        ),
        (
            "an older release is rerun while the newer one is failed",
            &[
                Sync(&[('c', FAILED), ('b', FAILED)]),
                Sync(&[('c', FAILED), ('b', PUBLISHED)]),
                Sync(&[('c', PUBLISHED), ('b', PUBLISHED)]),
            ],
            &[
                "release b failed",
                "release c failed",
                "release c passed, ends c's publish",
            ],
        ),
        (
            "an older release is rerun while the newer one is unfinished",
            &[
                Sync(&[('b', FAILED)]),
                Sync(&[('c', PENDING), ('b', PUBLISHED)]),
                Restart,
                Sync(&[('c', PUBLISHED), ('b', PUBLISHED)]),
            ],
            &["release b failed", "release c passed, ends b's publish"],
        ),
        (
            "an older release passes and fails again while the newer one is unfinished",
            &[
                Sync(&[('b', FAILED)]),
                Sync(&[('c', PENDING), ('b', PUBLISHED)]),
                Restart,
                Sync(&[('c', PENDING), ('b', FAILED)]),
                Sync(&[('c', PUBLISHED), ('b', PUBLISHED)]),
            ],
            &["release b failed", "release c passed, ends b's publish"],
        ),
        (
            "the newest release is rerun below commits that release nothing",
            &[
                Sync(&[('b', FAILED)]),
                Sync(&[('d', ""), ('c', SKIPPED), ('b', PUBLISHED)]),
            ],
            &["release b failed", "release b passed, ends b's publish"],
        ),
        (
            "an older release fails after the newer one passed",
            &[
                Sync(&[('c', PUBLISHED), ('b', PENDING)]),
                Sync(&[('c', PUBLISHED), ('b', FAILED)]),
            ],
            &["release b failed", "release c passed, ends b's publish"],
        ),
    ];
    assert_announcements(PUBLISH, "release", cases).await;
}

#[tokio::test]
async fn a_release_ends_only_the_failures_whose_checks_succeed() {
    let cases: &[(&str, &[Step], &[&str])] = &[
        (
            "a second rerun runs the check that the first one skipped",
            &[
                Sync(&[('b', "CI:SUCCESS publish:FAILURE ship:SUCCESS")]),
                Sync(&[('b', "CI:SUCCESS publish:SKIPPED ship:SUCCESS")]),
                Sync(&[('b', "CI:SUCCESS publish:SUCCESS ship:SUCCESS")]),
            ],
            &["release b failed", "release b passed, ends b's publish"],
        ),
        (
            "a check fails again after a rerun skipped it",
            &[
                Sync(&[('b', "CI:SUCCESS publish:FAILURE ship:SUCCESS")]),
                Sync(&[('b', "CI:SUCCESS publish:SKIPPED ship:SUCCESS")]),
                Restart,
                Sync(&[('b', "CI:SUCCESS publish:FAILURE ship:SUCCESS")]),
                Sync(&[('b', "CI:SUCCESS publish:SUCCESS ship:SUCCESS")]),
            ],
            &["release b failed", "release b passed, ends b's publish"],
        ),
        (
            "a second check fails while the first one is skipped",
            &[
                Sync(&[('b', "CI:SUCCESS publish:FAILURE ship:PENDING")]),
                Sync(&[('b', "CI:SUCCESS publish:SKIPPED ship:FAILURE")]),
                Restart,
                Sync(&[('b', "CI:SUCCESS publish:SKIPPED ship:SUCCESS")]),
            ],
            &["release b failed"],
        ),
        (
            "both checks succeed after they failed one after the other",
            &[
                Sync(&[('b', "CI:SUCCESS publish:FAILURE ship:PENDING")]),
                Sync(&[('b', "CI:SUCCESS publish:SKIPPED ship:FAILURE")]),
                Sync(&[('b', "CI:SUCCESS publish:SKIPPED ship:SUCCESS")]),
                Sync(&[('b', "CI:SUCCESS publish:SUCCESS ship:SUCCESS")]),
            ],
            &["release b failed", "release b passed, ends b's publish"],
        ),
        (
            "a rerun ends an older failure only together with its own",
            &[
                Sync(&[
                    ('b', "CI:SUCCESS publish:SUCCESS ship:FAILURE"),
                    ('a', "CI:SUCCESS publish:FAILURE ship:SUCCESS"),
                ]),
                Sync(&[
                    ('b', "CI:SUCCESS publish:SUCCESS ship:SKIPPED"),
                    ('a', "CI:SUCCESS publish:FAILURE ship:SUCCESS"),
                ]),
                Restart,
                Sync(&[
                    ('b', "CI:SUCCESS publish:SUCCESS ship:SUCCESS"),
                    ('a', "CI:SUCCESS publish:FAILURE ship:SUCCESS"),
                ]),
            ],
            &[
                "release a failed",
                "release b failed",
                "release b passed, ends b's ship",
            ],
        ),
        (
            "a release proves one of two failures",
            &[
                Sync(&[
                    ('b', "CI:SUCCESS publish:SUCCESS ship:FAILURE"),
                    ('a', "CI:SUCCESS publish:FAILURE ship:SUCCESS"),
                ]),
                Sync(&[
                    ('c', "CI:SUCCESS publish:SKIPPED ship:SUCCESS"),
                    ('b', "CI:SUCCESS publish:SUCCESS ship:FAILURE"),
                    ('a', "CI:SUCCESS publish:FAILURE ship:SUCCESS"),
                ]),
                Restart,
                Sync(&[
                    ('d', "CI:SUCCESS publish:SUCCESS ship:SUCCESS"),
                    ('c', "CI:SUCCESS publish:SKIPPED ship:SUCCESS"),
                    ('b', "CI:SUCCESS publish:SUCCESS ship:FAILURE"),
                    ('a', "CI:SUCCESS publish:FAILURE ship:SUCCESS"),
                ]),
            ],
            &[
                "release a failed",
                "release b failed",
                "release c passed, ends b's ship",
                "release d passed, ends a's publish",
            ],
        ),
        (
            "another check fails before the release passes",
            &[
                Sync(&[('b', "CI:SUCCESS publish:FAILURE ship:PENDING")]),
                Sync(&[('b', "CI:SUCCESS publish:FAILURE ship:FAILURE")]),
                Sync(&[
                    ('c', "CI:SUCCESS publish:SUCCESS ship:SKIPPED"),
                    ('b', "CI:SUCCESS publish:FAILURE ship:FAILURE"),
                ]),
                Sync(&[
                    ('d', "CI:SUCCESS publish:SUCCESS ship:SUCCESS"),
                    ('c', "CI:SUCCESS publish:SUCCESS ship:SKIPPED"),
                    ('b', "CI:SUCCESS publish:FAILURE ship:FAILURE"),
                ]),
            ],
            &["release b failed", "release d passed, ends b's publish"],
        ),
    ];
    assert_announcements(PUBLISH_AND_SHIP, "release", cases).await;
}

#[tokio::test]
async fn an_undeclared_release_that_fails_is_announced_once_with_its_incident() {
    let dir = TempDir::new().unwrap();
    let branch = Arc::new(MainBranch::default());
    let daemon = start(dir.path(), branch.clone()).await;
    let mut repo = make_repo(REPO);
    repo.config_yaml = Some("contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\n".into());
    daemon.core().store.upsert_repo(repo).await.unwrap();
    *branch.workflow.lock().unwrap() = Some("on: push\njobs: {CI: {}, release: {}}");
    *branch.head.lock().unwrap() = Some(sha('a'));
    branch.set(&[('a', "CI:SUCCESS release:SUCCESS")]);
    sync(&daemon).await;

    *branch.workflow.lock().unwrap() = None;
    *branch.head.lock().unwrap() = Some(sha('b'));
    let mut commits = main_commits(&[
        ('b', "CI:SUCCESS release:FAILURE"),
        ('a', "CI:SUCCESS release:SUCCESS"),
    ]);
    let failed = &mut commits[0].checks[1];
    let url = "https://github.com/Acme/App/actions/runs/7/job/70";
    (failed.run, failed.job, failed.url) = (Some(7), Some(70), Some(url.into()));
    *branch.commits.lock().unwrap() = commits;
    sync(&daemon).await;
    daemon.shutdown().await.unwrap();
    let daemon = start(dir.path(), branch).await;
    sync(&daemon).await;

    let store = &daemon.core().store;
    let rows = store.query_events_since(Some(REPO), 0, 100).await.unwrap();
    let releases: Vec<serde_json::Value> = rows
        .iter()
        .filter(|row| row.payload_json.contains("release_changed"))
        .map(|row| serde_json::from_str(&row.payload_json).unwrap())
        .collect();
    assert_eq!(releases.len(), 1, "{releases:?}");
    validate_watch_event(&releases[0]).unwrap();
    assert_eq!(releases[0]["status"], "failed");
    assert_eq!(releases[0]["commit"], sha('b'));
    assert_eq!(
        releases[0]["incident"]["checks"],
        json!([{
            "name": "release", "issuer": ISSUER, "state": "FAILURE",
            "run": 7, "job": 70, "url": url,
        }])
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_upgrade_reads_the_failed_checks_from_the_commits_it_replaces() {
    let jobs = |failed: &str| -> Vec<SnapshotCheck> {
        (1..=16)
            .map(|job| SnapshotCheck {
                name: format!("job-{job}"),
                state: if job % 2 == 0 { failed } else { "SUCCESS" }.into(),
                issuer: Some(ISSUER.into()),
                ..SnapshotCheck::default()
            })
            .collect()
    };
    let commit = |failed: &str| MainCommit {
        oid: sha('b'),
        checks: jobs(failed),
    };
    let dir = TempDir::new().unwrap();
    let branch = Arc::new(MainBranch::default());
    let daemon = start_with_repo(dir.path(), branch.clone(), PUBLISH).await;
    let store = &daemon.core().store;
    let mut repo = store.get_repo(REPO).await.unwrap().unwrap();
    let names: Vec<_> = jobs("FAILURE").into_iter().map(|job| job.name).collect();
    repo.config_yaml = Some(format!(
        "contract: 2\nareas: [core]\nmerge:\n  required_checks: [{}]\n",
        names.join(", ")
    ));
    store.upsert_repo(repo).await.unwrap();
    sync(&daemon).await;
    *branch.commits.lock().unwrap() = vec![commit("FAILURE")];
    sync(&daemon).await;
    save_health_like_an_older_release(&daemon).await;
    let never_woken = RepoRecord {
        last_sync_at: None,
        ..store.get_repo(REPO).await.unwrap().unwrap()
    };
    store.upsert_repo(never_woken).await.unwrap();
    daemon.shutdown().await.unwrap();

    *branch.commits.lock().unwrap() = vec![commit("SUCCESS")];
    let daemon = start(dir.path(), branch).await;
    sync(&daemon).await;
    let rows = daemon.core().store.query_events_since(Some(REPO), 0, 10);
    let events: Vec<WatchEvent> = rows
        .await
        .unwrap()
        .iter()
        .map(|row| serde_json::from_str(&row.payload_json).unwrap())
        .collect();
    assert!(
        matches!(events.as_slice(), [
            WatchEvent::HealthChanged { incident: Some(incident), .. },
            WatchEvent::HealthChanged { status: HealthStatus::Passed, recovered: Some(ended), .. },
        ] if ended == &incident.fingerprint),
        "{events:?}"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_upgrade_recovers_failures_saved_with_the_former_issuer_of_creatorless_statuses() {
    for failing in ["CI", "publish"] {
        let commit = |state: &str| {
            let check = |name: &str| SnapshotCheck {
                name: name.into(),
                state: if name == failing { state } else { "SUCCESS" }.into(),
                ..SnapshotCheck::default()
            };
            vec![MainCommit {
                oid: sha('b'),
                checks: vec![check("CI"), check("publish")],
            }]
        };
        let dir = TempDir::new().unwrap();
        let branch = Arc::new(MainBranch::default());
        let daemon = start_with_repo(dir.path(), branch.clone(), PUBLISH).await;
        sync(&daemon).await;
        *branch.commits.lock().unwrap() = commit("FAILURE");
        sync(&daemon).await;
        edit_saved_health(&daemon, |health| {
            let saved = health.to_string();
            let former = saved.replace(r#""issuer":"unknown""#, r#""issuer":"status:github""#);
            assert_ne!(former, saved);
            *health = serde_json::from_str(&former).unwrap();
        })
        .await;
        daemon.shutdown().await.unwrap();

        *branch.commits.lock().unwrap() = commit("SUCCESS");
        let daemon = start(dir.path(), branch).await;
        sync(&daemon).await;
        let store = &daemon.core().store;
        let rows = store.query_events_since(Some(REPO), 0, 10).await.unwrap();
        let (mut failed, mut recovered) = (Vec::new(), Vec::new());
        for row in rows {
            if let WatchEvent::HealthChanged {
                incident,
                recovered: ended,
                ..
            }
            | WatchEvent::ReleaseChanged {
                incident,
                recovered: ended,
                ..
            } = serde_json::from_str(&row.payload_json).unwrap()
            {
                failed.extend(incident.map(|incident| incident.fingerprint));
                recovered.extend(ended);
            }
        }
        assert_eq!(failed.len(), 1, "{failing}");
        assert_eq!(recovered, failed, "{failing}");
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_recovery_acknowledges_exactly_the_advisories_of_the_failures_it_ends() {
    let fingerprint = |commit, name: &str| {
        let (name, issuer) = (name.into(), ISSUER.into());
        incident_fingerprint(REPO, &sha(commit), &[CheckIdentity { name, issuer }])
    };
    let ci = |commit| Some(fingerprint(commit, "CI"));
    let publish = |commit| Some(fingerprint(commit, "publish"));
    let main = "main-ci-advisory";
    let notices = [
        ("a's CI", main, None, ci('a')),
        ("b's CI with its commit", main, Some(sha('b')), ci('b')),
        ("c's commit", main, Some(sha('c')), None),
        ("a's release", main, None, publish('a')),
        ("d's release", main, None, publish('d')),
        (
            "d's release with its commit",
            main,
            Some(sha('d')),
            publish('d'),
        ),
        ("d's commit", main, Some(sha('d')), None),
        ("another failure", main, None, ci('z')),
        ("another cause", "pr-clean-disarmed", None, ci('a')),
    ];
    let failing: Window = &[
        ('d', "CI:SUCCESS publish:FAILURE"),
        ('c', "CI:FAILURE"),
        ('b', "CI:FAILURE"),
        ('a', "CI:FAILURE"),
    ];
    let released: Window = &[
        ('f', "CI:SUCCESS publish:SUCCESS"),
        ('d', "CI:SUCCESS publish:FAILURE"),
    ];
    let dir = TempDir::new().unwrap();
    let branch = Arc::new(MainBranch::default());
    let daemon = start_with_repo(dir.path(), branch.clone(), PUBLISH).await;
    sync(&daemon).await;
    let store = &daemon.core().store;
    let release = json!({"repo": REPO, "kind": "release", "message": "a release notice"});
    rpc_ok(daemon.socket_path(), "notify", release).await;
    for (message, cause, head, subject) in notices {
        let notice = json!({
            "repo": REPO, "cause": cause, "message": message, "head": head, "subject": subject,
        });
        rpc_ok(daemon.socket_path(), "founder_notice.record", notice).await;
    }
    let open = || async {
        let rows = store.list_notices(Some(REPO), false).await.unwrap();
        let mut open: Vec<_> = rows.into_iter().map(|notice| notice.message).collect();
        open.sort_unstable();
        open
    };
    let all = open().await;
    assert_eq!(all.len(), 10);

    branch.set(&failing[1..]);
    sync(&daemon).await;
    assert_eq!(open().await, all);
    branch.set(failing);
    sync(&daemon).await;
    let mut left = all;
    left.retain(|message| {
        !["a's CI", "b's CI with its commit", "c's commit"].contains(&&**message)
    });
    assert_eq!(open().await, left);
    branch.set(released);
    sync(&daemon).await;
    left.retain(|message| !message.starts_with("d's release"));
    assert_eq!(open().await, left);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failure_persisted_before_startup_shows_in_status_and_leaves_planning_open() {
    let dir = TempDir::new().unwrap();
    let branch = Arc::new(MainBranch::default());
    let daemon = start_with_repo(dir.path(), branch.clone(), PUBLISH).await;
    let store = &daemon.core().store;
    let record = RepoRecord {
        default_sha: Some(sha('a')),
        ..store.get_repo(REPO).await.unwrap().unwrap()
    };
    let config_yaml = record.config_yaml.clone();
    store.upsert_repo(record).await.unwrap();
    let issue = IssueRecord {
        body: format!(
            "## Goal\nShip\n\n## Done when\n- [ ] Ok\n\n## Out of scope\nNone\n\n## Choices made\nDefault\n\n## Foreman\n```yaml\nlane:\n  base: {}\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [src/ready.rs]\n```\n",
            sha('a')
        ),
        labels: ["area: core", "priority: p1", "spec: ready"]
            .map(String::from)
            .into(),
        milestone: Some("v1".into()),
        foreman_block_json: None,
        ..make_issue(REPO, 4, "open")
    };
    store.upsert_issue(issue).await.unwrap();
    branch.set(&[
        ('c', "CI:PENDING"),
        ('b', "CI:FAILURE"),
        ('a', "CI:SUCCESS publish:SUCCESS"),
    ]);
    sync(&daemon).await;
    daemon.shutdown().await.unwrap();

    let daemon = start(dir.path(), branch).await;
    sync(&daemon).await;
    assert_eq!(announced(&daemon).await, Vec::<String>::new());
    let status = rpc_ok(daemon.socket_path(), "status", json!({})).await;
    let health = &status["repos"][0]["main_health"];
    assert_eq!(
        health["latest"],
        json!({"commit": sha('c'), "status": "pending"})
    );
    let failed = &health["last_completed"];
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["commit"], sha('b'));
    assert_eq!(
        failure(failed["incident"]["fingerprint"].as_str().unwrap()),
        "b's CI"
    );
    assert_eq!(
        health["release"]["last_completed"],
        json!({
            "commit": sha('a'), "status": "passed", "kind": "release",
            "incident": null, "recovered": null,
        })
    );

    let core = daemon.core();
    seed_repo_catalog(core, REPO, "main", config_yaml.as_deref());
    core.set_relation_completeness(REPO, RelationCompleteness::complete());
    let plan = rpc_ok(daemon.socket_path(), "plan", json!({"repo": REPO})).await["plan"].clone();
    assert_eq!(plan["batch"], json!([4]), "{plan}");
    daemon.shutdown().await.unwrap();
}

async fn save_health_like_an_older_release(daemon: &ForemandDaemon) {
    edit_saved_health(daemon, |health| {
        let health = health.as_object_mut().unwrap();
        health.remove("commits");
        for series in ["source", "release"] {
            for result in health[series].as_object_mut().unwrap().values_mut() {
                let result = result.as_object_mut().unwrap();
                result.retain(|field, _| field == "status" || field == "fingerprint");
            }
        }
    })
    .await;
}

async fn edit_saved_health(daemon: &ForemandDaemon, edit: fn(&mut serde_json::Value)) {
    let update = daemon.core().store.write_tx(move |tx| {
        let read = "SELECT state_json FROM repo_watch_state WHERE repo = ?1";
        let saved: String = tx.query_row(read, [REPO], |row| row.get(0))?;
        let mut state: serde_json::Value = serde_json::from_str(&saved)?;
        edit(&mut state["health"]);
        let write = "UPDATE repo_watch_state SET state_json = ?1 WHERE repo = ?2";
        tx.execute(write, [&state.to_string(), REPO])?;
        Ok(())
    });
    update.await.unwrap();
}

enum Webhook {
    Check(char, &'static str),
    Push(char),
    ForcedPush(char),
}
use Webhook::{Check, ForcedPush, Push};

struct Race {
    case: &'static str,
    before: Window,
    fetched: Window,
    webhooks: &'static [Webhook],
    /// What GitHub answers after the webhooks.
    now: Window,
    announced: &'static [&'static str],
}

#[tokio::test]
async fn a_late_sync_never_undoes_what_webhooks_recorded_while_it_was_reading() {
    let races = [
        Race {
            case: "a rerun and a push",
            before: &[('b', "CI:FAILURE"), ('a', "")],
            fetched: &[('b', "CI:FAILURE"), ('a', "")],
            webhooks: &[Check('b', "success"), Push('c')],
            now: &[('c', ""), ('b', "CI:SUCCESS"), ('a', "")],
            announced: &["health b failed", "health b passed, ends b's CI"],
        },
        Race {
            case: "a check fails again after a green rerun",
            before: &[('b', "CI:FAILURE")],
            fetched: &[('b', "CI:SUCCESS")],
            webhooks: &[Check('b', "success"), Check('b', "failure")],
            now: &[('b', "CI:FAILURE")],
            announced: &[
                "health b failed",
                "health b passed, ends b's CI",
                "health b failed",
            ],
        },
        Race {
            case: "a forced push drops the commit that the sync read",
            before: &[('a', "")],
            fetched: &[('c', "CI:FAILURE"), ('b', ""), ('a', "")],
            webhooks: &[ForcedPush('b')],
            now: &[('b', ""), ('a', "")],
            announced: &[],
        },
        Race {
            case: "the sync read the first of two pushes",
            before: &[('a', "")],
            fetched: &[('b', "CI:FAILURE"), ('a', "")],
            webhooks: &[Push('b'), Push('c')],
            now: &[('c', ""), ('b', "CI:FAILURE"), ('a', "")],
            announced: &["health b failed"],
        },
        Race {
            case: "five pushes, and the sync read a sixth",
            before: &[('a', "")],
            fetched: &[
                ('g', "CI:FAILURE"),
                ('f', ""),
                ('e', ""),
                ('d', ""),
                ('c', ""),
            ],
            webhooks: &[Push('b'), Push('c'), Push('d'), Push('e'), Push('f')],
            now: &[
                ('g', "CI:FAILURE"),
                ('f', ""),
                ('e', ""),
                ('d', ""),
                ('c', ""),
            ],
            announced: &["health g failed"],
        },
    ];
    for race in races {
        let case = race.case;
        let dir = TempDir::new().unwrap();
        let branch = Arc::new(MainBranch::default());
        let daemon = start_with_repo(dir.path(), branch.clone(), PUBLISH).await;
        sync(&daemon).await;
        branch.set(race.before);
        sync(&daemon).await;

        branch.set(race.fetched);
        let (has_read, release) = branch.hold_next_read();
        let webhooks = async {
            has_read.await.unwrap();
            branch.set(race.now);
            for (delivery, webhook) in race.webhooks.iter().enumerate() {
                deliver(&daemon, delivery, webhook).await;
            }
            release.send(()).unwrap();
        };
        tokio::join!(sync(&daemon), webhooks);

        assert_eq!(stored(&daemon).await, main_commits(race.now), "{case}");
        assert_eq!(announced(&daemon).await, race.announced, "{case}");
        sync(&daemon).await;
        assert_eq!(
            announced(&daemon).await,
            race.announced,
            "{case}: next sync"
        );
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_sync_gives_up_rereading_when_every_read_meets_a_push() {
    let dir = TempDir::new().unwrap();
    let branch = Arc::new(MainBranch::default());
    let daemon = start_with_repo(dir.path(), branch.clone(), PUBLISH).await;
    branch.set(&[('a', "")]);
    let (mut has_read, mut release) = branch.hold_next_read();
    let pushes = async {
        for (delivery, commit) in ['b', 'c', 'd'].into_iter().enumerate() {
            has_read.await.unwrap();
            deliver(&daemon, delivery, &Push(commit)).await;
            let next = branch.hold_next_read();
            release.send(()).unwrap();
            (has_read, release) = next;
        }
        pending::<()>().await;
    };
    tokio::select! {
        () = sync(&daemon) => {}
        () = pushes => {}
    }
    let pushed: Window = &[('d', ""), ('c', ""), ('b', ""), ('a', "")];
    assert_eq!(stored(&daemon).await, main_commits(pushed));
    daemon.shutdown().await.unwrap();
}

async fn stored(daemon: &ForemandDaemon) -> Vec<MainCommit> {
    let commits = daemon.core().store.list_main_health_commits(REPO).await;
    let commits = commits.unwrap().unwrap().into_iter();
    commits
        .map(|commit| MainCommit {
            oid: commit.oid,
            checks: commit
                .checks
                .into_iter()
                .map(|check| SnapshotCheck {
                    name: check.name,
                    state: check.state,
                    issuer: check.issuer,
                    run: check.run,
                    job: check.job,
                    url: check.url,
                })
                .collect(),
        })
        .collect()
}

async fn deliver(daemon: &ForemandDaemon, delivery: usize, webhook: &Webhook) {
    let client = WhClient::new(daemon.webhook_addr().unwrap(), Some(WEBHOOK_SECRET));
    let repository = json!({"full_name": REPO});
    let (event, body) = match *webhook {
        Check(commit, state) => (
            "status",
            json!({"repository": repository, "sha": sha(commit), "context": "CI", "state": state, "sender": {"login": "ci-bot"}}),
        ),
        Push(commit) | ForcedPush(commit) => (
            "push",
            json!({
                "repository": repository,
                "ref": "refs/heads/main",
                "after": sha(commit),
                "forced": matches!(webhook, ForcedPush(_)),
            }),
        ),
    };
    client.ok(event, &delivery.to_string(), body).await;
}
