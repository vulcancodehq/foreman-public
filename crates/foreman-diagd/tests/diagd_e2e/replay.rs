use super::*;

#[tokio::test]
async fn replay_reuses_readonly_commit_cow_parallel_tabs_qad_wire_and_shutdown() {
    let br = Arc::new(MockBrowser {
        barrier: Some((Arc::new(Barrier::new(2)), 2)),
        ..Default::default()
    });
    let env = TestEnv::start(Arc::clone(&br) as Arc<dyn BrowserShimDriver>, UID_QA, 2, 2);
    let repo = RepoFixture::new("vulcancodehq/replay-app");
    let cj = checks_json(&["node", "r.mjs"], "{}");
    let files = [
        (
            "package.json",
            r#"{"name":"r","dependencies":{"ui":"1.0.0"}}"#,
        ),
        ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ("checks.json", cj.as_str()),
    ];
    let sha = repo.commit(&files, "replay");
    repo.sync(env.ws.mirrors()).await;

    let l1 = env
        .ws
        .acquire_commit_workspace(&repo.slug, &sha)
        .await
        .unwrap();
    let l2 = env
        .ws
        .acquire_commit_workspace(&repo.slug, &sha)
        .await
        .unwrap();
    assert_eq!(l1.path(), l2.path());
    assert_eq!(fs::symlink_metadata(l1.path()).unwrap().mode() & 0o222, 0);
    let manifest = l1.dep_manifest_hash().unwrap().to_owned();
    let shared = l1.path().to_path_buf();
    drop(l1);
    env.ws.reaper().drain().await.unwrap();
    assert_eq!(fs::symlink_metadata(&shared).unwrap().mode() & 0o777, 0o555);
    drop(l2);
    env.ws.reaper().drain().await.unwrap();
    assert!(!shared.exists());
    let trash_root = env.ws.reaper().trash_root();
    assert_eq!(fs::read_dir(trash_root).unwrap().count(), 0);

    let batch: Vec<Value> = (1..=4)
        .map(|i| j(&format!(r#"{{"scenario_id":"s-{i}","viewport_key":"desktop","viewport_width":1440,"viewport_height":900,"device_scale_factor":2.0,"steps":[{{"action":"navigate","url":"/s-{i}"}},{{"action":"measurement","expression":"document.title"}},{{"action":"screenshot","full_page":true}}]}}"#)))
        .collect();
    let req1 = json!({ "repo": "vulcancodehq/replay-app", "pr": 7, "commit_sha": sha, "recipe_path": "checks.json", "app_origin": "http://127.0.0.1:4173", "scenarios": batch });
    let r1: ReplayResponse = rpc_ok(&env.sock, "diag.replay", req1).await;
    assert_eq!((r1.exit_code, r1.scenarios.len()), (0, 4));
    assert_eq!(r1.dep_manifest_hash.as_deref(), Some(manifest.as_str()));
    assert!(r1.screenshot_png_b64.is_none());
    assert_eq!(
        r1.scenarios[0].screenshot_png_b64.as_deref(),
        Some("iVBORw0KGgo=")
    );
    {
        let s = br.st.lock().unwrap();
        assert_eq!((s.inits, s.peak, s.opens, s.closes), (1, 2, 4, 4));
        let oq = s.last_open.as_ref().unwrap();
        assert_eq!(
            (
                oq.locale.as_str(),
                oq.timezone.as_str(),
                oq.color_scheme.as_str()
            ),
            ("en-GB", "Europe/London", "dark")
        );
        assert_eq!(
            (
                oq.reduced_motion.as_str(),
                oq.service_workers.as_str(),
                oq.fixed_clock_iso.as_str()
            ),
            ("reduce", "block", DEFAULT_FIXED_CLOCK_ISO)
        );
    }
    assert!(
        rpc_ok::<PingResponse>(&env.sock, "diag.ping", json!({}))
            .await
            .warm_browser
    );

    let qad_replay = j(&format!(
        r#"{{"repo":"vulcancodehq/replay-app","pr":7,"commit_sha":"{sha}","recipe_path":"checks.json","app_origin":"http://127.0.0.1:4173","scenario_id":"home","viewport_key":"desktop","work_kind":"screen_head","timeout_secs":30}}"#
    ));
    let r2: ReplayResponse = rpc_ok(&env.sock, "diag.replay", qad_replay).await;
    assert_eq!((r2.exit_code, br.st.lock().unwrap().inits), (0, 1));
    assert_eq!(r2.screenshot_png_b64.as_deref(), Some("iVBORw0KGgo="));
    assert!(r2.scenarios.is_empty());

    for bad_req in [
        format!(
            r#"{{"repo":"vulcancodehq/replay-app","commit_sha":"{sha}","app_origin":"http://127.0.0.1:4173","scenario_id":"bad","steps":[{{"action":"navigate","url":"https://evil.example/x"}}]}}"#
        ),
        format!(
            r#"{{"repo":"vulcancodehq/replay-app","commit_sha":"{sha}","app_origin":"https://external.example","scenario_id":"ext"}}"#
        ),
        format!(
            r#"{{"repo":"vulcancodehq/replay-app","commit_sha":"{sha}","app_origin":"http://127.0.0.1:4173","scenario_id":"clk","fixed_clock_iso":"not-rfc3339"}}"#
        ),
        format!(
            r#"{{"repo":"vulcancodehq/replay-app","commit_sha":"{sha}","app_origin":"http://127.0.0.1:4173","scenario_id":"wt","steps":[{{"action":"wait","timeout_ms":9999999}}]}}"#
        ),
        format!(
            r#"{{"repo":"vulcancodehq/replay-app","commit_sha":"{sha}","app_origin":"http://127.0.0.1:4173","scenario_id":"rt","steps":[{{"action":"route","url_pattern":"/**","status":999}}]}}"#
        ),
    ] {
        assert!(err_code(rpc(&env.sock, "diag.replay", j(&bad_req)).await).is_some());
    }
    assert!(validate_same_origin_target("http://127.0.0.1:4173", "//evil.example/x").is_err());
    assert!(validate_same_origin_target("http://127.0.0.1:4173", "javascript:alert(1)").is_err());
    assert!(validate_same_origin_target("http://127.0.0.1:4173", "/ok\\..\\bad").is_err());
    assert!(validate_same_origin_target("http://127.0.0.1:4173", " /leading").is_err());

    let sock_path = env.sock.clone();
    env.stop().await;
    assert!(br.st.lock().unwrap().shut_down && !sock_path.exists());
}

#[tokio::test]
async fn recipe_launch_budget_outlasts_a_short_replay_request() {
    let env = TestEnv::start(Arc::new(MockBrowser::default()), UID_QA, 1, 1);
    let repo = RepoFixture::new("acme/replay-budget");
    let started = env.tmp.path().join("launched.json");
    let cleaned = env.tmp.path().join("cleaned.json");
    let gate_path = env.tmp.path().join("doctor.sock");
    let gate = tokio::net::UnixListener::bind(&gate_path).unwrap();
    let mut recipe = j(&checks_json(&["node", "--version"], "{}"));
    recipe["launch"] = json!({"argv": ["node", "launch.mjs", started], "timeoutSeconds": 10});
    recipe["doctor"]["argv"] = json!(["node", "doctor.mjs", gate_path]);
    recipe["cleanup"]["argv"] = json!(["node", "cleanup.mjs", cleaned]);
    let doctor = [
        REPLAY_DOCTOR,
        r#"
import { createConnection } from 'node:net';
const gate = createConnection(process.argv[2]);
gate.once('data', () => gate.end());
"#,
    ]
    .concat();
    let sha = repo.commit(
        &[
            ("checks.json", &recipe.to_string()),
            ("launch.mjs", REPLAY_LAUNCH),
            ("doctor.mjs", &doctor),
            ("cleanup.mjs", REPLAY_CLEANUP),
        ],
        "reviewed recipe",
    );
    repo.sync(env.ws.mirrors()).await;
    let socket = env.sock.clone();
    let replay = rpc(
        &socket,
        "diag.replay",
        json!({
            "repo": repo.slug.as_str(), "commit_sha": sha, "recipe_path": "checks.json",
            "scenario_id": "home", "timeout_secs": 1,
        }),
    );
    tokio::pin!(replay);
    let (mut doctor, _) = tokio::select! {
        response = &mut replay => panic!("replay ended before doctor connected: {:?}", response.error()),
        connection = tokio::time::timeout(Duration::from_secs(8), gate.accept()) => connection.unwrap().unwrap(),
    };
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    let _ = doctor.write_all(b"ready").await;
    drop(doctor);
    let response = tokio::time::timeout(Duration::from_secs(8), replay)
        .await
        .unwrap();
    assert_eq!(
        response.result().map(|value| &value["exit_code"]),
        Some(&json!(0)),
        "{:?}",
        response.error()
    );
    assert!(cleaned.is_file());
    env.stop().await;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AfterDrive {
    Capture,
    Cancel,
    Disconnect,
    Timeout,
    FailDrive,
    ExitLaunch,
}

struct LiveAppBrowser {
    behavior: AfterDrive,
    entered: tokio::sync::mpsc::UnboundedSender<u32>,
    seen: Mutex<Vec<BrowserStep>>,
    mock: MockBrowser,
}

impl BrowserShimDriver for LiveAppBrowser {
    fn ensure_warm<'a>(
        &'a self,
        profile: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmBrowserInfo, BrowserError>> {
        self.mock.ensure_warm(profile)
    }

    fn open_tab(&self, req: OpenTabRequest) -> BoxFuture<'_, Result<TabHandle, BrowserError>> {
        Box::pin(async move {
            let port = req
                .app_origin
                .strip_prefix("http://127.0.0.1:")
                .unwrap()
                .parse::<u16>()
                .unwrap();
            let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
            socket
                .write_all(b"GET /state HTTP/1.0\r\nConnection: close\r\n\r\n")
                .await?;
            let mut reply = String::new();
            tokio::io::AsyncReadExt::read_to_string(&mut socket, &mut reply).await?;
            let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200"));
            let state: Value = serde_json::from_str(body).unwrap();
            assert_eq!(state["scenario"], "Fixture");
            assert_eq!(state["id"], "ready");
            assert_eq!(state["origin"], req.app_origin);
            let pid = state["pid"].as_u64().unwrap() as u32;
            self.entered.send(pid).unwrap();
            match self.behavior {
                AfterDrive::Cancel | AfterDrive::Disconnect => std::future::pending().await,
                AfterDrive::Timeout => Err(BrowserError::Timeout(Duration::ZERO)),
                _ => self.mock.open_tab(req).await,
            }
        })
    }

    fn step<'a>(
        &'a self,
        tab: &'a str,
        step: &'a BrowserStep,
    ) -> BoxFuture<'a, Result<BrowserStepResult, BrowserError>> {
        self.seen.lock().unwrap().push(step.clone());
        self.mock.step(tab, step)
    }

    fn close_tab<'a>(&'a self, tab: &'a str) -> BoxFuture<'a, Result<(), BrowserError>> {
        if matches!(self.behavior, AfterDrive::Capture) {
            self.mock.close_tab(tab)
        } else {
            Box::pin(async { Ok(()) })
        }
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), BrowserError>> {
        self.mock.shutdown()
    }
    fn is_warm(&self) -> bool {
        self.mock.is_warm()
    }
}

const REPLAY_LAUNCH: &str = r#"
import { createServer } from 'node:http';
import { readFileSync, statSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const { QA_DATA_DIR: data, QA_PORT: port, QA_ORIGIN: origin, HOME: home, TMPDIR: tmp } = process.env;
if ((statSync(data).mode & 0o777) !== 0o700 || !home.startsWith(data + '/') || !tmp.startsWith(data + '/')) process.exit(11);
writeFileSync('workspace-writable', 'yes');
writeFileSync(join(data, 'launched'), 'yes');
writeFileSync(process.argv[2], JSON.stringify({ data, origin, pid: process.pid }));
createServer((req, res) => {
  if (req.url === '/quit') {
    process.stderr.write('x'.repeat(32768) + '\nfixture launch exited\n', () => process.exit(12));
    return;
  }
  if (req.url === '/state') {
    const state = JSON.parse(readFileSync(join(data, 'state'), 'utf8'));
    res.end(JSON.stringify({ ...state, origin, pid: process.pid }));
    return;
  }
  res.end('ready');
}).listen(Number(port), '127.0.0.1');
"#;

const REPLAY_DOCTOR: &str = r#"
const path = process.argv[2] === 'exit' ? '/quit' : '/';
for (;;) {
  try { if ((await fetch(process.env.QA_ORIGIN + path)).ok) break; } catch {}
  await new Promise((resolve) => setImmediate(resolve));
}
"#;

const REPLAY_DRIVE: &str = r#"
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const { QA_ORIGIN: origin, QA_PORT: port, QA_SCENARIO: scenario, QA_STATE: id, QA_DATA_DIR: data, QA_FIXTURE: fixture, FIXTURE_MODE: mode } = process.env;
if (new URL(origin).port !== port || scenario !== 'Fixture' || id !== 'ready' || fixture !== 'synthetic' || mode !== 'synthetic') process.exit(21);
if (readFileSync(join(data, 'launched'), 'utf8') !== 'yes' || !(await fetch(origin)).ok) process.exit(22);
if (process.argv[2] === 'fail') process.exit(23);
const state = JSON.stringify({ scenario, id });
writeFileSync(join(data, 'state'), state);
console.log(state);
"#;

const REPLAY_CLEANUP: &str = r#"
import { existsSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const { QA_ORIGIN: origin, QA_DATA_DIR: data } = process.env;
if (!existsSync('workspace-writable') || !existsSync(join(data, 'launched'))) process.exit(31);
const running = await fetch(origin).then(() => true, () => false);
if (running) process.exit(32);
writeFileSync(process.argv[2], JSON.stringify({ origin, data }), { flag: 'wx' });
"#;

#[tokio::test]
async fn pr_check_and_replay_provide_utf8_locale_to_recipe_commands() {
    let tmp = TempDir::new().unwrap();
    let config = DiagConfig::for_testing(
        tmp.path(),
        tmp.path().join("diag.sock"),
        test_uid_role_map(),
    );
    let service = Arc::new(
        DiagService::with_system_defaults(config, Arc::new(MockBrowser::default()))
            .unwrap()
            .with_base_env(HashMap::from([(
                "PATH".into(),
                std::env::var("PATH").unwrap(),
            )])),
    );
    let repo = RepoFixture::new("acme/locale");
    let script = r#"
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
const [step, expected] = process.argv.slice(2);
assert.equal(process.env.LC_ALL, expected, step);
if (step === 'setup') writeFileSync('setup-locale', process.env.LC_ALL);
if (step === 'launch') {
  assert.equal(readFileSync('setup-locale', 'utf8'), expected);
  createServer((_, res) => res.end('ready')).listen(Number(process.env.QA_PORT), '127.0.0.1');
}
if (step === 'doctor') {
  for (;;) {
    try { if ((await fetch(process.env.QA_ORIGIN)).ok) break; } catch {}
    await new Promise((resolve) => setImmediate(resolve));
  }
}
"#;
    let command = |step, locale| json!(["node", "locale.mjs", step, locale]);
    let check = |id, lc_all, expected| {
        json!({
            "id": id, "feature": "fixture.md", "env": {"LC_ALL": lc_all},
            "drive": {"argv": command("drive", expected)}, "evidence": ["screen.png"]
        })
    };
    let recipe = json!({
        "version": 1, "recipe": "locale", "environment": "isolated",
        "profile": {"locale": "en-GB", "timezone": "UTC", "theme": "light", "fonts": ["Inter"], "playwright_version": "1.52.0", "browser_version": "136.0"},
        "launch": {"argv": command("launch", DEFAULT_UTF8_LC_ALL), "timeoutSeconds": 10},
        "doctor": {"argv": command("doctor", DEFAULT_UTF8_LC_ALL)},
        "cleanup": {"argv": command("cleanup", DEFAULT_UTF8_LC_ALL)},
        "checks": [check("blank", " \t ", DEFAULT_UTF8_LC_ALL), check("explicit", "C", "C")],
    });
    let package = json!({
        "name": "fixture", "version": "1.0.0",
        "scripts": {"preinstall": format!("node locale.mjs setup {DEFAULT_UTF8_LC_ALL}")},
    });
    let sha = repo.commit(
        &[
            ("checks.json", &recipe.to_string()),
            ("locale.mjs", script),
            ("package.json", &package.to_string()),
            (
                "package-lock.json",
                r#"{"name":"fixture","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fixture","version":"1.0.0"}}}"#,
            ),
            (".npmrc", "offline=true\naudit=false\nfund=false\n"),
        ],
        "locale fixture",
    );
    repo.sync(service.workspaces().mirrors()).await;

    let scenarios = ["blank", "explicit"]
        .map(|id| json!({"scenario_id": id, "check_id": id, "steps": [{"action": "screenshot"}]}));
    for (operation, params) in [
        (
            "diag.pr_check",
            json!({
                "repo": "acme/locale", "commit_sha": sha,
                "command": command("pr-check", DEFAULT_UTF8_LC_ALL),
            }),
        ),
        (
            "diag.replay",
            json!({
                "repo": "acme/locale", "commit_sha": sha, "recipe_path": "checks.json",
                "scenarios": scenarios,
            }),
        ),
    ] {
        let response = service
            .handle_request(
                foreman_ipc::PeerCredentials {
                    uid: UID_QA,
                    gid: 0,
                    pid: None,
                },
                RpcRequest::new(operation, params),
            )
            .await;
        let result = response
            .result()
            .unwrap_or_else(|| panic!("{operation}: {:?}", response.error()));
        assert_eq!(result["exit_code"], 0, "{operation}: {result}");
    }
    service.shutdown().await;
}

#[tokio::test]
async fn recipe_replay_runs_the_app_and_always_cleans_up() {
    for behavior in [
        AfterDrive::Capture,
        AfterDrive::FailDrive,
        AfterDrive::ExitLaunch,
        AfterDrive::Cancel,
        AfterDrive::Disconnect,
        AfterDrive::Timeout,
    ] {
        let (entered, mut open) = tokio::sync::mpsc::unbounded_channel();
        let browser = Arc::new(LiveAppBrowser {
            behavior,
            entered,
            seen: Mutex::default(),
            mock: MockBrowser::default(),
        });
        let env = TestEnv::start(
            Arc::clone(&browser) as Arc<dyn BrowserShimDriver>,
            UID_QA,
            1,
            1,
        );
        let launched = env.tmp.path().join("launched.json");
        let cleaned = env.tmp.path().join("cleaned.json");
        let repo = RepoFixture::new("acme/replay");
        let recipe = json!({
            "version": 1, "recipe": "synthetic", "environment": "isolated",
            "profile": {"locale": "en-US", "timezone": "UTC", "theme": "light", "fonts": ["Inter"], "playwright_version": "1.52.0", "browser_version": "136.0"},
            "launch": {"argv": ["node", "qa/launch.mjs", launched], "timeoutSeconds": 15},
            "doctor": {"argv": ["node", "qa/doctor.mjs", if behavior == AfterDrive::ExitLaunch { "exit" } else { "ready" }]},
            "cleanup": {"argv": ["node", "qa/cleanup.mjs", cleaned]},
            "checks": [{"id": "fixture", "feature": "feature.md", "state": {"scenario": "Fallback", "id": "fallback"}, "fixture": "synthetic", "evidence": ["screen.png"],
                "drive": {"argv": ["node", "qa/drive.mjs", if behavior == AfterDrive::FailDrive { "fail" } else { "pass" }]}, "env": {"FIXTURE_MODE": "synthetic"}}],
        }).to_string();
        let mut files = vec![
            ("qa/checks.json", recipe.as_str()),
            ("qa/launch.mjs", REPLAY_LAUNCH),
            ("qa/doctor.mjs", REPLAY_DOCTOR),
            ("qa/drive.mjs", REPLAY_DRIVE),
            ("qa/cleanup.mjs", REPLAY_CLEANUP),
            ("qa/body.txt", "pinned mock body"),
        ];
        if behavior == AfterDrive::Capture {
            files.extend([
                ("package.json", r#"{"name":"fixture","version":"1.0.0","scripts":{"preinstall":"node setup.cjs"}}"#),
                ("package-lock.json", r#"{"name":"fixture","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"fixture","version":"1.0.0"}}}"#),
                ("setup.cjs", r#"
const {mkdirSync, writeFileSync} = require('node:fs');
const {join} = require('node:path');
const {HOME: home, QA_DATA_DIR: data, npm_config_cache: cache} = process.env;
if (!home.startsWith(data + '/') || !cache) process.exit(41);
mkdirSync(cache, {recursive: true});
writeFileSync(join(cache, 'fixture-marker'), 'setup ran');
"#),
            ]);
        }
        let pinned = repo.commit(&files, "reviewed recipe");
        let head = repo.commit(
            &[
                ("qa/checks.json", "{}"),
                ("qa/body.txt", "unreviewed response"),
            ],
            "app head",
        );
        repo.sync(env.ws.mirrors()).await;
        let params = json!({"job_id": "recipe", "repo": "acme/replay", "commit_sha": head,
            "recipe_path": "qa/checks.json", "recipe_revision": pinned,
            "scenario_id": "home", "check_id": "fixture", "state": {"scenario": "Fixture", "id": "ready"},
            "steps": [{"action": "route", "url_pattern": "/mock", "body_file": "body.txt"},
                {"action": "navigate", "url": "/"}, {"action": "screenshot"}]
        });
        let connected = async {
            if behavior == AfterDrive::Disconnect {
                let mut stream = tokio::net::UnixStream::connect(&env.sock).await.unwrap();
                foreman_protocol::write_json_frame(
                    &mut stream,
                    &RpcRequest::new("diag.replay", params),
                    MAX_AF,
                )
                .await
                .unwrap();
                let pid = open.recv().await.unwrap();
                let identity = process_live_start_time_ns(pid).unwrap();
                drop(stream);
                while !cleaned.exists()
                    || env
                        .svc
                        .config()
                        .diag_home
                        .join("tmp/replay-data-recipe")
                        .exists()
                {
                    tokio::task::yield_now().await;
                }
                assert_ne!(process_live_start_time_ns(pid).ok(), Some(identity));
                return;
            }
            let replay = rpc(&env.sock, "diag.replay", params);
            let response = if behavior == AfterDrive::Cancel {
                let result = async {
                    let pid = open.recv().await.unwrap();
                    let identity = process_live_start_time_ns(pid).unwrap();
                    let cancelled: CancelResponse =
                        rpc_ok(&env.sock, "diag.cancel", json!({"job_id": "recipe"})).await;
                    assert!(cancelled.cancelled);
                    (pid, identity)
                };
                let ((pid, identity), response) = tokio::join!(result, replay);
                assert_ne!(process_live_start_time_ns(pid).ok(), Some(identity));
                response
            } else {
                replay.await
            };
            match behavior {
                AfterDrive::Capture | AfterDrive::Timeout => {
                    let result: ReplayResponse = serde_json::from_value(
                        response
                            .result()
                            .unwrap_or_else(|| panic!("{behavior:?}: {:?}", response.error()))
                            .clone(),
                    )
                    .unwrap();
                    if behavior == AfterDrive::Capture {
                        assert_eq!(result.exit_code, 0);
                        assert_eq!(result.screenshot_png_b64.as_deref(), Some("iVBORw0KGgo="));
                        assert!(matches!(&browser.seen.lock().unwrap()[..],
                            [BrowserStep::Route { body: Some(body), content_type: Some(content_type), body_file: None, .. }, BrowserStep::Navigate { .. }, BrowserStep::Screenshot { .. }]
                            if body == "pinned mock body" && content_type == "text/plain"));
                    } else {
                        assert_eq!((result.exit_code, result.timed_out), (-1, true));
                    }
                }
                AfterDrive::Cancel => {
                    assert_eq!(err_code(response).as_deref(), Some(ERR_CANCELLED))
                }
                AfterDrive::FailDrive => {
                    assert_eq!(err_code(response).as_deref(), Some(ERR_WORKSPACE_ERROR))
                }
                AfterDrive::ExitLaunch => {
                    let RpcPayload::Err { error } = response.payload else {
                        panic!("expected launch failure");
                    };
                    assert_eq!(error.code, ERR_WORKSPACE_ERROR);
                    assert!(
                        error.message.contains("fixture launch exited"),
                        "{}",
                        error.message
                    );
                }
                AfterDrive::Disconnect => unreachable!(),
            }
        };
        tokio::time::timeout(Duration::from_secs(8), connected)
            .await
            .unwrap_or_else(|_| panic!("{behavior:?} did not finish"));
        let launch: Value = serde_json::from_slice(&fs::read(&launched).unwrap()).unwrap();
        let cleanup: Value = serde_json::from_slice(&fs::read(&cleaned).unwrap()).unwrap();
        assert_eq!(cleanup["origin"], launch["origin"], "{behavior:?}");
        assert!(
            !Path::new(cleanup["data"].as_str().unwrap()).exists(),
            "{behavior:?}"
        );
        let port = cleanup["origin"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .parse::<u16>()
            .unwrap();
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
        );
        if behavior == AfterDrive::Capture {
            let marker = env.svc.config().diag_home.join(".npm/fixture-marker");
            assert_eq!(fs::read_to_string(marker).unwrap(), "setup ran");
        }
        env.stop().await;
    }
}
