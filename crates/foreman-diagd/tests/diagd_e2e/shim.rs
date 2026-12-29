use std::os::unix::fs::DirBuilderExt;

use super::*;

fn expression_step(expression: &str) -> BrowserStep {
    serde_json::from_value(json!({"action": "measurement", "expression": expression})).unwrap()
}

const FAKE_SHIM: &str = r#"import { writeFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { spawn } from "node:child_process";
let n = 0;
let held;
let heldOpen;
let forgotten = false;
const tabs = new Set();
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  const m = JSON.parse(line);
  if (m.op === "step" || m.op === "close_tab") m.params.tab_id = m.params.tab_id.trim();
  if (m.op === "init") {
    writeFileSync(new URL("./playwright-package.json", import.meta.url), JSON.stringify(m.params.playwright_package_path));
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { playwright_version: m.params.playwright_version, browser_version: m.params.browser_version, pid: process.pid } }) + "\n");
  } else if (m.op === "ping") {
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { pong: true, pid: process.pid } }) + "\n");
  } else if (m.op === "open_tab") {
    if (m.params.locale === "HANG_OPEN") { heldOpen = m; return; }
    const tab_id = m.params.tab_id?.trim() || `t-${++n}`;
    if (tabs.has(tab_id)) {
      process.stdout.write(JSON.stringify({ id: m.id, ok: false, error: { code: "duplicate_tab", message: tab_id } }) + "\n");
      return;
    }
    tabs.add(tab_id);
    const returned = m.params.locale.startsWith("REMAP:") ? m.params.locale.slice(6) : tab_id;
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { tab_id: returned } }) + "\n");
  } else if ((m.op === "step" || (m.op === "close_tab" && forgotten)) && !tabs.has(m.params.tab_id)) {
    process.stdout.write(JSON.stringify({ id: m.id, ok: false, error: { code: "unknown_tab", message: m.params.tab_id } }) + "\n");
  } else if (m.op === "step") {
    if (m.params.step.expression.startsWith("EXIT")) {
      if (m.params.step.expression === "EXIT_HOLDING_STDOUT") spawn("/usr/bin/tail", ["-f", "/dev/null"], { stdio: ["ignore", "inherit", "ignore"] });
      process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: {} }) + "\n", () => process.exit(0)); return; }
    if (m.params.step.expression === "FORGET") forgotten = tabs.delete(m.params.tab_id);
    if (m.params.step.expression === "HOLD") { held = m; return; }
    if (m.params.step.expression === "RELEASE") process.stdout.write(JSON.stringify({ id: held.id, ok: true, value: { measurement: { tab: held.params.tab_id, pid: process.pid } } }) + "\n");
    if (m.params.step.expression === "FINISH_OPEN") {
      tabs.add(heldOpen.params.tab_id);
      process.stdout.write(JSON.stringify({ id: heldOpen.id, ok: true, value: { tab_id: heldOpen.params.tab_id } }) + "\n");
    }
    if (m.params.step.expression === "CRASH") process.exit(1);
    if (m.params.step.expression === "HANG_TAB") return;
    if (m.params.step.expression === "LARGE") {
      process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { screenshot_png_b64: "A".repeat(17 * 1024 * 1024) } }) + "\n");
      return;
    }
    if (m.params.step.expression === "HUGE") { process.stdout.write("x".repeat(65 * 1024 * 1024) + "\n"); return; }
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { measurement: { tab: m.params.tab_id, pid: process.pid } } }) + "\n");
  } else if (m.op === "close_tab") {
    tabs.delete(m.params.tab_id);
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { closed: true } }) + "\n");
  } else if (m.op === "shutdown") {
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { shutdown: true } }) + "\n");
    process.exit(0);
  }
});"#;

fn fake_shim_driver(root: &Path) -> OsPlaywrightShimDriver {
    let mut cfg = DiagConfig::for_testing(root, root.join("s.sock"), UidRoleMap::new());
    cfg.shim_path = root.join("fake-shim.mjs");
    fs::write(&cfg.shim_path, FAKE_SHIM).unwrap();
    OsPlaywrightShimDriver::from_config(&cfg).with_rpc_timeout(Duration::from_millis(600))
}

fn shim_profile(playwright_version: &str) -> BrowserProfile {
    BrowserProfile {
        locale: "en-US".into(),
        timezone: "UTC".into(),
        theme: BrowserTheme::Light,
        fonts: vec!["Inter".into()],
        playwright_version: playwright_version.into(),
        browser_version: "136.0".into(),
    }
}

fn tab_request(tab_id: Option<&str>) -> OpenTabRequest {
    OpenTabRequest {
        tab_id: tab_id.map(str::to_owned),
        app_origin: "http://127.0.0.1:4173".into(),
        viewport_width: 1280,
        viewport_height: 720,
        device_scale_factor: 1.0,
        locale: "en-US".into(),
        timezone: "UTC".into(),
        color_scheme: "light".into(),
        reduced_motion: "reduce".into(),
        service_workers: "block".into(),
        fixed_clock_iso: DEFAULT_FIXED_CLOCK_ISO.into(),
    }
}

#[tokio::test]
async fn os_playwright_shim_driver_multiplexes_and_respawns_after_crash() {
    let tmp = TempDir::new().unwrap();
    let drv = fake_shim_driver(tmp.path());
    let prof = shim_profile("1.52.0");
    let received_package =
        || j(&fs::read_to_string(tmp.path().join("playwright-package.json")).unwrap());
    let info1 = drv.ensure_warm(&prof).await.unwrap();
    assert!(drv.is_warm());
    assert_eq!(received_package(), Value::Null);

    let (t1, t2) = tokio::try_join!(
        drv.open_tab(tab_request(Some("client-tab-1"))),
        drv.open_tab(tab_request(Some("client-tab-2")))
    )
    .unwrap();
    assert_eq!(t1.tab_id, "client-tab-1");
    assert_eq!(t2.tab_id, "client-tab-2");
    let step_ok = expression_step("ok");
    let (r1, r2) = tokio::try_join!(
        drv.step(&t1.tab_id, &step_ok),
        drv.step(&t2.tab_id, &step_ok)
    )
    .unwrap();
    assert_eq!(r1.measurement.unwrap()["tab"], json!(t1.tab_id));
    assert_eq!(r2.measurement.unwrap()["tab"], json!(t2.tab_id));

    let large = drv
        .step(&t1.tab_id, &expression_step("LARGE"))
        .await
        .unwrap();
    assert_eq!(
        large.screenshot_png_b64.as_deref().map(str::len),
        Some(17 * 1024 * 1024)
    );

    let hang_err = drv.step(&t1.tab_id, &expression_step("HANG_TAB")).await;
    assert!(matches!(hang_err, Err(BrowserError::Timeout(_))));
    assert!(
        drv.is_warm(),
        "healthy shim must stay warm after single-tab timeout"
    );
    let r2_after = drv.step(&t2.tab_id, &step_ok).await.unwrap();
    assert_eq!(
        r2_after.measurement.unwrap()["pid"],
        json!(info1.pid.unwrap())
    );

    let crash_err = drv.step(&t2.tab_id, &expression_step("CRASH")).await;
    assert!(matches!(crash_err, Err(BrowserError::Closed(_))));
    assert!(!drv.is_warm());

    let package = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("playwright/pw-1.52.0/node_modules/playwright");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&package)
        .unwrap();
    for (name, contents) in [
        ("package.json", r#"{"version":"1.52.0"}"#),
        ("index.mjs", ""),
    ] {
        let path = package.join(name);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let info2 = drv.ensure_warm(&prof).await.unwrap();
    assert_ne!(info1.pid, info2.pid);
    assert_eq!(received_package(), json!(package));

    let t3 = drv.open_tab(tab_request(None)).await.unwrap();
    let huge_err = drv.step(&t3.tab_id, &expression_step("HUGE")).await;
    assert!(matches!(huge_err, Err(BrowserError::Closed(_))));
    let info3 = drv.ensure_warm(&prof).await.unwrap();
    assert_ne!(info2.pid, info3.pid);
    drv.shutdown().await.unwrap();
    assert!(!drv.is_warm());
}

#[tokio::test]
async fn shim_version_switch_waits_for_overlapping_replay_tabs() {
    let tmp = TempDir::new().unwrap();
    let drv = fake_shim_driver(tmp.path()).with_rpc_timeout(Duration::from_secs(30));
    let (current, next) = (shim_profile("1.52.0"), shim_profile("1.53.0"));
    let warm = drv.ensure_warm(&current).await.unwrap();
    drv.open_tab(tab_request(Some("held"))).await.unwrap();
    drv.open_tab(tab_request(Some("gate"))).await.unwrap();

    let (hold, release, ok) = (
        expression_step("HOLD"),
        expression_step("RELEASE"),
        expression_step("ok"),
    );
    let held_replay = async {
        let result = drv.step("held", &hold).await?;
        drv.close_tab("held").await?;
        Ok::<_, BrowserError>(result.measurement.unwrap()["pid"].clone())
    };
    let switching_replay = async {
        let info = drv.ensure_warm(&next).await?;
        drv.open_tab(tab_request(Some("next"))).await?;
        let result = drv.step("next", &ok).await?;
        drv.close_tab("next").await?;
        Ok::<_, BrowserError>((info, result.measurement.unwrap()["pid"].clone()))
    };
    let release_held = async {
        drv.step("gate", &release).await?;
        drv.close_tab("gate").await
    };
    let (held, switched, released) = tokio::join!(held_replay, switching_replay, release_held);

    assert_eq!(held.unwrap(), json!(warm.pid));
    released.unwrap();
    let (info, pid) = switched.unwrap();
    assert_eq!(info.playwright_version, "1.53.0");
    assert_eq!(pid, json!(info.pid));
    assert_ne!(info.pid, warm.pid);
    drv.shutdown().await.unwrap();
}

async fn assert_blocked<T>(work: &mut (impl Future<Output = T> + Unpin)) {
    tokio::select! {
        biased;
        _ = work => panic!("request finished while the shim was in use"),
        () = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn shim_version_switch_resumes_however_active_usage_ends() {
    let tmp = TempDir::new().unwrap();
    let drv = fake_shim_driver(tmp.path()).with_rpc_timeout(Duration::from_secs(30));
    let (current, next) = (shim_profile("1.52.0"), shim_profile("1.53.0"));
    for ending in [
        "lease",
        "HANG_OPEN",
        "HANG_TAB",
        "FORGET",
        "CRASH",
        "EXIT",
        "EXIT_HOLDING_STDOUT",
        "ambiguous tab id",
        "duplicate open",
        "release",
    ] {
        let lease = drv.lease_warm(&current).await.unwrap();
        let mut open = drv.open_tab(OpenTabRequest {
            locale: ending.into(),
            ..tab_request(Some("tab"))
        });
        match ending {
            "lease" => {}
            "HANG_OPEN" => assert_blocked(&mut open).await,
            _ => drop((&mut open).await.unwrap()),
        }
        let lease = (ending == "lease").then_some(lease);
        let mut switch = drv.ensure_warm(&next);
        assert_blocked(&mut switch).await;

        let step = expression_step(ending);
        match ending {
            "lease" => drop(lease),
            "HANG_OPEN" => drop(open),
            "HANG_TAB" => {
                let mut hung = drv.step("tab", &step);
                assert_blocked(&mut hung).await;
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(31)).await;
                tokio::time::resume();
                assert!(matches!(hung.await, Err(BrowserError::Timeout(_))));
            }
            "EXIT" | "EXIT_HOLDING_STDOUT" => drop(drv.step("tab", &step).await.unwrap()),
            "ambiguous tab id" => {
                for tab_id in [" tab ", "\u{feff}tab"] {
                    for refused in [
                        drv.open_tab(tab_request(Some(tab_id))).await.map(drop),
                        drv.step(tab_id, &step).await.map(drop),
                        drv.close_tab(tab_id).await,
                    ] {
                        assert!(matches!(refused, Err(BrowserError::InvalidParam(_))));
                    }
                }
                drv.close_tab("tab").await.unwrap();
            }
            "duplicate open" => {
                let duplicate = drv.open_tab(tab_request(Some("tab"))).await;
                assert!(matches!(duplicate, Err(BrowserError::ShimRpc(..))));
                tokio::select! {
                    biased;
                    _ = &mut switch => panic!("duplicate open released the original tab"),
                    closed = drv.close_tab("tab") => closed.unwrap(),
                }
            }
            "FORGET" => {
                drv.step("tab", &step).await.unwrap();
                assert!(matches!(
                    drv.close_tab("tab").await,
                    Err(BrowserError::ShimRpc(..))
                ));
            }
            "CRASH" => assert!(matches!(
                drv.step("tab", &step).await,
                Err(BrowserError::Closed(_))
            )),
            _ => drv.release_tab("tab"),
        }
        if !ending.starts_with("EXIT") {
            assert_blocked(&mut switch).await;
            assert!(!drv.is_warm(), "{ending} left the switch blocked");
        }
        assert_eq!(
            switch.await.unwrap().playwright_version,
            "1.53.0",
            "{ending}"
        );
    }
    drv.shutdown().await.unwrap();
}

#[tokio::test]
async fn late_tab_cleanup_never_releases_another_tab_with_its_id() {
    let tmp = TempDir::new().unwrap();
    let drv = fake_shim_driver(tmp.path()).with_rpc_timeout(Duration::from_secs(30));
    let (current, next) = (shim_profile("1.52.0"), shim_profile("1.53.0"));
    drv.ensure_warm(&current).await.unwrap();
    let mut abandoned = drv.open_tab(OpenTabRequest {
        locale: "HANG_OPEN".into(),
        ..tab_request(Some("reused"))
    });
    assert_blocked(&mut abandoned).await;

    let hang = expression_step("HANG_TAB");
    drv.open_tab(tab_request(Some("hung"))).await.unwrap();
    let mut hung = drv.step("hung", &hang);
    assert_blocked(&mut hung).await;
    drv.close_tab("hung").await.unwrap();
    for (locale, tab_id) in [("en-US", "hung"), ("REMAP:hung", "other")] {
        let reused = drv
            .open_tab(OpenTabRequest {
                locale: locale.into(),
                ..tab_request(Some(tab_id))
            })
            .await;
        assert!(
            matches!(reused, Err(BrowserError::ShimRpc(..))),
            "{locale}: {reused:?}"
        );
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    assert!(matches!(hung.await, Err(BrowserError::Timeout(_))));
    drv.open_tab(tab_request(Some("hung"))).await.unwrap();

    drv.open_tab(tab_request(Some("crash"))).await.unwrap();
    let crash = drv.step("crash", &expression_step("CRASH")).await;
    assert!(matches!(crash, Err(BrowserError::Closed(_))));
    drv.ensure_warm(&current).await.unwrap();
    drv.open_tab(tab_request(Some("reused"))).await.unwrap();
    drop(abandoned);

    let mut switch = drv.ensure_warm(&next);
    tokio::select! {
        biased;
        _ = &mut switch => panic!("switched with a live tab"),
        closed = drv.close_tab("reused") => closed.unwrap(),
    }
    switch.await.unwrap();
    drv.shutdown().await.unwrap();
}

#[tokio::test]
async fn abandoned_open_reserves_its_tab_id_until_the_shim_answers() {
    let tmp = TempDir::new().unwrap();
    let drv = fake_shim_driver(tmp.path()).with_rpc_timeout(Duration::from_secs(30));
    drv.ensure_warm(&shim_profile("1.52.0")).await.unwrap();
    drv.open_tab(tab_request(Some("gate"))).await.unwrap();
    for abandoned_by in ["drop", "timeout"] {
        let mut open = drv.open_tab(OpenTabRequest {
            locale: "HANG_OPEN".into(),
            ..tab_request(Some("tab"))
        });
        assert_blocked(&mut open).await;
        if abandoned_by == "timeout" {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
            tokio::time::resume();
            assert!(matches!(open.await, Err(BrowserError::Timeout(_))));
        } else {
            drop(open);
        }

        let retried = drv.open_tab(tab_request(Some("tab"))).await;
        assert!(
            matches!(retried, Err(BrowserError::ShimRpc(..))),
            "{abandoned_by}: {retried:?}"
        );
        drv.step("gate", &expression_step("FINISH_OPEN"))
            .await
            .unwrap();
        drv.close_tab("tab").await.unwrap();
        drv.open_tab(tab_request(Some("tab"))).await.unwrap();
        drv.close_tab("tab").await.unwrap();
    }
    drv.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiting_shim_version_switch_is_not_starved_and_yields_on_cancel_or_shutdown() {
    let tmp = TempDir::new().unwrap();
    let drv = fake_shim_driver(tmp.path());
    let (current, next) = (shim_profile("1.52.0"), shim_profile("1.53.0"));
    let warm = drv.ensure_warm(&current).await.unwrap();
    let _lease = drv.lease_warm(&current).await.unwrap();

    let mut switch = drv.ensure_warm(&next);
    assert_blocked(&mut switch).await;
    let mut same_version = drv.ensure_warm(&current);
    assert_blocked(&mut same_version).await;
    drop(switch);
    assert_eq!(same_version.await.unwrap().pid, warm.pid);

    let mut switch = drv.ensure_warm(&next);
    assert_blocked(&mut switch).await;
    drv.shutdown().await.unwrap();
    assert!(matches!(switch.await, Err(BrowserError::Closed(_))));
    assert!(!drv.is_warm());
}

struct GatedBrowser {
    inner: OsPlaywrightShimDriver,
    warming: tokio::sync::mpsc::UnboundedSender<String>,
    open_gate: tokio::sync::Semaphore,
}

impl BrowserShimDriver for GatedBrowser {
    fn ensure_warm<'a>(
        &'a self,
        profile: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmBrowserInfo, BrowserError>> {
        self.inner.ensure_warm(profile)
    }
    fn lease_warm<'a>(
        &'a self,
        profile: &'a BrowserProfile,
    ) -> BoxFuture<'a, Result<WarmShimLease, BrowserError>> {
        self.warming
            .send(profile.playwright_version.clone())
            .unwrap();
        self.inner.lease_warm(profile)
    }
    fn open_tab(&self, req: OpenTabRequest) -> BoxFuture<'_, Result<TabHandle, BrowserError>> {
        Box::pin(async move {
            self.warming.send("open_tab".into()).unwrap();
            let _open = self.open_gate.acquire().await.unwrap();
            self.inner.open_tab(req).await
        })
    }
    fn step<'a>(
        &'a self,
        tab_id: &'a str,
        step: &'a BrowserStep,
    ) -> BoxFuture<'a, Result<BrowserStepResult, BrowserError>> {
        self.inner.step(tab_id, step)
    }
    fn close_tab<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<(), BrowserError>> {
        self.inner.close_tab(tab_id)
    }
    fn release_tab(&self, tab_id: &str) {
        self.inner.release_tab(tab_id);
    }
    fn shutdown(&self) -> BoxFuture<'_, Result<(), BrowserError>> {
        self.inner.shutdown()
    }
    fn is_warm(&self) -> bool {
        self.inner.is_warm()
    }
}

#[tokio::test]
async fn overlapping_replays_with_distinct_versions_complete_or_cancel_cleanly() {
    let shim_dir = TempDir::new().unwrap();
    let (warming, mut events) = tokio::sync::mpsc::unbounded_channel();
    let browser = Arc::new(GatedBrowser {
        inner: fake_shim_driver(shim_dir.path()).with_rpc_timeout(Duration::from_secs(30)),
        warming,
        open_gate: tokio::sync::Semaphore::new(0),
    });
    let env = TestEnv::start(
        Arc::clone(&browser) as Arc<dyn BrowserShimDriver>,
        UID_QA,
        2,
        2,
    );
    let repo = RepoFixture::new("acme/overlap");
    let sha = repo.commit(&[("index.html", "app")], "app");
    repo.sync(env.ws.mirrors()).await;
    let replay = |job: &str, version: &str| {
        let params = json!({
            "job_id": job, "repo": "acme/overlap", "commit_sha": sha,
            "app_origin": "http://127.0.0.1:4173", "browser_profile": shim_profile(version),
            "scenario_id": "home", "timeout_secs": 30,
            "steps": [{"action": "measurement", "expression": "ok"}],
        });
        let sock = env.sock.clone();
        tokio::spawn(async move { rpc(&sock, "diag.replay", params).await })
    };

    let held = replay("held", "1.52.0");
    assert_eq!(events.recv().await.unwrap(), "1.52.0");
    assert_eq!(events.recv().await.unwrap(), "open_tab");
    let cancelled = replay("cancelled", "1.53.0");
    assert_eq!(events.recv().await.unwrap(), "1.53.0");
    let _: CancelResponse = rpc_ok(&env.sock, "diag.cancel", json!({"job_id": "cancelled"})).await;
    assert_eq!(
        err_code(cancelled.await.unwrap()).as_deref(),
        Some(ERR_CANCELLED)
    );
    let switching = replay("switching", "1.53.0");
    assert_eq!(events.recv().await.unwrap(), "1.53.0");
    browser.open_gate.add_permits(1);

    for (job, response) in [("held", held), ("switching", switching)] {
        let response = response.await.unwrap();
        let result = response
            .result()
            .unwrap_or_else(|| panic!("{job}: {:?}", response.error()));
        assert_eq!(result["exit_code"], 0, "{job}: {result}");
    }
    env.stop().await;
}

#[tokio::test]
async fn capture_shim_mjs_handles_ndjson_rpc_and_clean_shutdown() {
    let shim = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/qa/capture-shim.mjs");
    let mut child = TokioCommand::new("node")
        .arg(shim)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let msgs = "{\"id\":1,\"op\":\"unknown_op\",\"params\":{}}\n{\"id\":2,\"op\":\"open_tab\",\"params\":{\"app_origin\":\"http://127.0.0.1:4173\"}}\n{\"id\":3,\"op\":\"shutdown\",\"params\":{}}\n";
    stdin.write_all(msgs.as_bytes()).await.unwrap();
    stdin.flush().await.unwrap();

    let mut resps = HashMap::new();
    for _ in 0..3 {
        let l = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await;
        let v = j(&l.unwrap().unwrap().unwrap());
        resps.insert(v["id"].as_u64().unwrap(), v);
    }
    assert_eq!(resps[&1]["error"]["code"], json!("unknown_op"));
    assert_eq!(resps[&2]["error"]["code"], json!("not_initialized"));
    assert_eq!(resps[&3]["value"]["shutdown"], json!(true));
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn installed_capture_shim_resolves_playwright_and_releases_held_requests() {
    let tmp = TempDir::new().unwrap();
    let package = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("installed playwright");
    fs::create_dir(&package).unwrap();
    fs::write(package.join("package.json"), r#"{"version":"1.52.0"}"#).unwrap();
    fs::write(package.join("index.mjs"), r#"
function browserContext() {
  const routes = new Map();
  const requests = {};
  const active = [];
  let guard;
  let origin;
  let clicked = false;
  const dispatch = (name, url) => {
    const parsed = new URL(url);
    const matched = [...routes].find(([match]) => typeof match === 'function' && match(parsed));
    requests[name] = 'pending';
    active.push((matched?.[1] ?? guard)({
      request: () => ({ url: () => url }),
      abort: async (reason) => { requests[name] = reason; },
      fetch: async () => ({ headers: () => ({}), status: () => 200 }),
      fulfill: async (opts) => { requests[name] = opts.response ? 'released' : opts.body; },
    }));
  };
  const page = {
    route: async (match, handle) => { routes.set(match, handle); },
    unroute: async (match) => { routes.delete(match); },
    goto: async (url) => {
      origin = new URL(url).origin;
      dispatch('same', origin + '/api/summary?sort=asc');
      dispatch('cross', 'https://other.invalid/api/summary');
    },
    url: () => origin,
    locator: (selector) => {
      if (selector !== '#panel') throw new Error('unexpected selector');
      return {
        click: async () => { clicked = true; },
        first: () => ({ evaluate: async (fn, property) => fn({ getBoundingClientRect: () => ({ width: clicked ? 42 : 10 }) }, property) }),
      };
    },
    evaluate: async (expression) => {
      if (expression === 'settled') await Promise.all(active);
      return requests;
    },
  };
  return {
    route: async (_pattern, handler) => { guard = handler; },
    newPage: async () => page,
    close: async () => { await Promise.all(active); },
  };
}
export const chromium = {
  launch: async () => ({ version: () => '136.0', on: () => {}, newContext: async () => browserContext(), close: async () => {} }),
};
"#).unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mut cfg = DiagConfig::for_testing(&root, root.join("diag.sock"), UidRoleMap::new());
    cfg.playwright_package_path = Some(package);
    cfg.shim_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/qa/capture-shim.mjs");
    let driver = OsPlaywrightShimDriver::from_config(&cfg).with_rpc_timeout(Duration::from_secs(3));
    let profile = BrowserProfile {
        locale: "en-US".into(),
        timezone: "UTC".into(),
        theme: BrowserTheme::Light,
        fonts: vec!["Inter".into()],
        playwright_version: "1.52.0".into(),
        browser_version: "136.0".into(),
    };
    let warm = driver.ensure_warm(&profile).await.unwrap();
    assert_eq!(warm.playwright_version, "1.52.0");
    let req = OpenTabRequest {
        tab_id: None,
        app_origin: "http://127.0.0.1:53210".into(),
        viewport_width: 800,
        viewport_height: 600,
        device_scale_factor: 1.0,
        locale: profile.locale,
        timezone: profile.timezone,
        color_scheme: "light".into(),
        reduced_motion: "reduce".into(),
        service_workers: "block".into(),
        fixed_clock_iso: DEFAULT_FIXED_CLOCK_ISO.into(),
    };
    for (pattern, close) in [
        ("/api/summary", "release"),
        ("/api/", "close"),
        ("**/api/summary", "shutdown"),
    ] {
        let tab = driver.open_tab(req.clone()).await.unwrap();
        let step = |raw| {
            let step = serde_json::from_value(raw).unwrap();
            let tab_id = tab.tab_id.as_str();
            let driver = &driver;
            async move { driver.step(tab_id, &step).await.unwrap().measurement }
        };
        step(json!({"action": "route", "url_pattern": pattern, "hold": true})).await;
        step(json!({"action": "navigate", "url": "/"})).await;
        assert_eq!(
            step(json!({"action": "measurement", "expression": "request status"}))
                .await
                .unwrap(),
            json!({"same": "pending", "cross": "blockedbyclient"})
        );
        step(json!({"action": "click", "selector": "#panel"})).await;
        assert_eq!(step(json!({"action": "measurement", "selector": "#panel", "property": "width", "expression": "should not run"})).await, Some(json!(42)));
        match close {
            "release" => {
                step(json!({"action": "release", "url_pattern": pattern})).await;
                assert_eq!(
                    step(json!({"action": "measurement", "expression": "settled"}))
                        .await
                        .unwrap()["same"],
                    "released"
                );
                driver.close_tab(&tab.tab_id).await.unwrap();
            }
            "close" => driver.close_tab(&tab.tab_id).await.unwrap(),
            _ => driver.shutdown().await.unwrap(),
        }
    }
}
