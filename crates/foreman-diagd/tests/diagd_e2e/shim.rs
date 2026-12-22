use std::os::unix::fs::DirBuilderExt;

use super::*;

fn expression_step(expression: &str) -> BrowserStep {
    serde_json::from_value(json!({"action": "measurement", "expression": expression})).unwrap()
}

#[tokio::test]
async fn os_playwright_shim_driver_multiplexes_and_respawns_after_crash() {
    let tmp = TempDir::new().unwrap();
    let fake_shim = tmp.path().join("fake-shim.mjs");
    fs::write(
        &fake_shim,
        r#"import { writeFileSync } from "node:fs";
import { createInterface } from "node:readline";
let n = 0;
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  const m = JSON.parse(line);
  if (m.op === "init") {
    writeFileSync(new URL("./playwright-package.json", import.meta.url), JSON.stringify(m.params.playwright_package_path));
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { playwright_version: "1.52.0", browser_version: "136.0", pid: process.pid } }) + "\n");
  } else if (m.op === "ping") {
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { pong: true, pid: process.pid } }) + "\n");
  } else if (m.op === "open_tab") {
    const tab_id = m.params.tab_id || `t-${++n}`;
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { tab_id } }) + "\n");
  } else if (m.op === "step") {
    if (m.params.step.expression === "CRASH") process.exit(1);
    if (m.params.step.expression === "HANG_TAB") return;
    if (m.params.step.expression === "LARGE") {
      process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { screenshot_png_b64: "A".repeat(17 * 1024 * 1024) } }) + "\n");
      return;
    }
    if (m.params.step.expression === "HUGE") { process.stdout.write("x".repeat(65 * 1024 * 1024) + "\n"); return; }
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { measurement: { tab: m.params.tab_id, pid: process.pid } } }) + "\n");
  } else if (m.op === "close_tab") {
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { closed: true } }) + "\n");
  } else if (m.op === "shutdown") {
    process.stdout.write(JSON.stringify({ id: m.id, ok: true, value: { shutdown: true } }) + "\n");
    process.exit(0);
  }
});"#,
    )
    .unwrap();

    let mut cfg = DiagConfig::for_testing(tmp.path(), tmp.path().join("s.sock"), UidRoleMap::new());
    cfg.shim_path = fake_shim;
    let drv =
        OsPlaywrightShimDriver::from_config(&cfg).with_rpc_timeout(Duration::from_millis(600));
    let prof = BrowserProfile {
        locale: "en-US".into(),
        timezone: "UTC".into(),
        theme: BrowserTheme::Light,
        fonts: vec!["Inter".into()],
        playwright_version: "1.52.0".into(),
        browser_version: "136.0".into(),
    };
    let received_package =
        || j(&fs::read_to_string(tmp.path().join("playwright-package.json")).unwrap());
    let info1 = drv.ensure_warm(&prof).await.unwrap();
    assert!(drv.is_warm());
    assert_eq!(received_package(), Value::Null);

    let mk_req = |tab_id: Option<&str>| OpenTabRequest {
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
    };
    let (t1, t2) = tokio::try_join!(
        drv.open_tab(mk_req(Some("client-tab-1"))),
        drv.open_tab(mk_req(Some("client-tab-2")))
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

    let t3 = drv.open_tab(mk_req(None)).await.unwrap();
    let huge_err = drv.step(&t3.tab_id, &expression_step("HUGE")).await;
    assert!(matches!(huge_err, Err(BrowserError::Closed(_))));
    let info3 = drv.ensure_warm(&prof).await.unwrap();
    assert_ne!(info2.pid, info3.pid);
    drv.shutdown().await.unwrap();
    assert!(!drv.is_warm());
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
