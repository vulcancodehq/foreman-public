import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";

import {
  ShimError,
  STEPS,
  closeTab,
  interceptRoute,
} from "./capture-steps.mjs";

const require = createRequire(import.meta.url);
const tabs = new Map();
const cancelledTabs = new Set();
let browser = null;
let browserInfo = null;
let closePromise = null;
let tabCounter = 0;

const send = (p) =>
  !process.stdout.writableEnded &&
  !process.stdout.destroyed &&
  process.stdout.write(`${JSON.stringify(p)}\n`);

const sendErr = (id, code, message) =>
  send({ id, ok: false, error: { code, message } });

function normalizeOrigin(raw) {
  let u;
  try {
    u = new URL(String(raw));
  } catch {
    throw new ShimError("invalid_param", `invalid url: ${raw}`);
  }
  if (u.protocol !== "http:" && u.protocol !== "https:")
    throw new ShimError("invalid_param", `bad scheme: ${u.protocol}`);

  return u.origin;
}

function isAllowedWs(url, appHost) {
  try {
    const u = new URL(url);

    return (
      (u.protocol === "ws:" || u.protocol === "wss:") && u.host === appHost
    );
  } catch {
    return false;
  }
}

const verOk = (got, want) =>
  !want || got === want || got.startsWith(`${want}.`);

async function readPwVersion(packagePath) {
  try {
    const manifest = packagePath
      ? JSON.parse(await readFile(join(packagePath, "package.json"), "utf8"))
      : require("playwright/package.json");

    return String(manifest.version || "unknown");
  } catch {
    return "unknown";
  }
}

async function handleInit(p) {
  if (browser) return browserInfo;
  const packagePath = p.playwright_package_path;
  const pwVer = await readPwVersion(packagePath);
  const wantPw = p.playwright_version ? String(p.playwright_version) : "";
  if (!verOk(pwVer, wantPw))
    throw new ShimError("version_mismatch", `pw ${pwVer} !== ${wantPw}`);
  const { chromium } = await import(
    packagePath
      ? pathToFileURL(join(packagePath, "index.mjs")).href
      : "playwright"
  );
  const launched = await chromium.launch({ headless: true });
  const brVer = launched.version();
  const wantBr = p.browser_version ? String(p.browser_version) : "";
  if (!verOk(brVer, wantBr)) {
    await launched.close();
    throw new ShimError("version_mismatch", `browser ${brVer} !== ${wantBr}`);
  }
  launched.on("disconnected", () => {
    browser = browserInfo = null;
    cancelledTabs.clear();
    void exitCleanly();
  });
  browser = launched;
  browserInfo = {
    playwright_version: pwVer,
    browser_version: brVer,
    pid: process.pid,
  };

  return browserInfo;
}

const ctxOpts = (p) => ({
  viewport: {
    width: Number(p.viewport_width || 1280),
    height: Number(p.viewport_height || 720),
  },
  deviceScaleFactor: Number(p.device_scale_factor || 1),
  locale: String(p.locale || "en-US"),
  timezoneId: String(p.timezone || "UTC"),
  colorScheme: String(p.color_scheme || "light"),
  reducedMotion: String(p.reduced_motion || "reduce"),
  serviceWorkers: String(p.service_workers || "block"),
});

function allocateTabId(p) {
  const requestedId =
    typeof p.tab_id === "string" && p.tab_id.trim() ? p.tab_id.trim() : null;
  const id = requestedId ?? `tab-${++tabCounter}`;
  if (tabs.has(id)) {
    throw new ShimError("duplicate_tab", `tab_id already active: ${id}`);
  }
  if (cancelledTabs.delete(id)) {
    throw new ShimError("cancelled", `tab cancelled before open: ${id}`);
  }

  return id;
}

async function handleOpenTab(p) {
  if (!browser) throw new ShimError("not_initialized", "call init first");
  const appOrigin = normalizeOrigin(p.app_origin);
  const appHost = new URL(appOrigin).host;
  const id = allocateTabId(p);
  const context = await browser.newContext(ctxOpts(p));
  try {
    const iso = String(p.fixed_clock_iso || "2026-01-01T12:00:00.000Z");
    await context.clock?.install?.({ time: new Date(iso) });
    const routes = new Map();
    await context.route("**/*", (route) =>
      interceptRoute(route, appOrigin, routes),
    );
    await context.routeWebSocket?.("**/*", (ws) =>
      isAllowedWs(ws.url(), appHost)
        ? ws.connectToServer()
        : ws.close({ code: 1008, reason: "cross-origin" }),
    );
    const page = await context.newPage();
    if (cancelledTabs.delete(id)) {
      throw new ShimError("cancelled", `tab cancelled during open: ${id}`);
    }
    tabs.set(id, {
      context,
      page,
      appOrigin,
      routes,
      restoreScroll: null,
    });

    return { tab_id: id };
  } catch (err) {
    await context.close().catch(() => {});
    throw err;
  }
}

function closeAll() {
  closePromise ??= (async () => {
    const open = [...tabs.values()];
    tabs.clear();
    await Promise.all(open.map(closeTab));
    const active = browser;
    browser = browserInfo = null;
    if (active) await active.close().catch(() => {});
  })();

  return closePromise;
}

const OPS = {
  init: handleInit,
  ping: async () => ({ ok: true, tabs: tabs.size }),
  open_tab: handleOpenTab,
  step: async (p) => {
    const id = typeof p.tab_id === "string" ? p.tab_id.trim() : "";
    const tab = tabs.get(id);
    if (!tab) throw new ShimError("unknown_tab", "tab not found");
    const fn =
      p.step && typeof p.step === "object" ? STEPS[p.step.action] : null;
    if (!fn) throw new ShimError("unknown_step", "unsupported step action");

    return fn(tab, p.step);
  },
  close_tab: async (p) => {
    const id = typeof p.tab_id === "string" ? p.tab_id.trim() : "";
    const tab = tabs.get(id);
    if (tab) {
      tabs.delete(id);
      await closeTab(tab);
    } else if (id) {
      cancelledTabs.add(id);
      if (cancelledTabs.size > 1024) {
        const oldest = cancelledTabs.values().next().value;
        if (oldest !== undefined) cancelledTabs.delete(oldest);
      }
    }

    return { closed: true };
  },
};

async function dispatch(msg) {
  if (!msg || typeof msg.id !== "number")
    return sendErr(0, "invalid_request", "numeric id required");
  try {
    if (msg.op === "shutdown") {
      await closeAll();
      send({ id: msg.id, ok: true, value: { shutdown: true } });
      rl.close();

      return;
    }
    const fn = OPS[msg.op];
    if (!fn) throw new ShimError("unknown_op", `unknown op: ${msg.op}`);
    send({ id: msg.id, ok: true, value: await fn(msg.params || {}) });
  } catch (err) {
    const code = err instanceof ShimError ? err.code : "shim_error";
    sendErr(msg.id, code, err instanceof Error ? err.message : String(err));
  }
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on("line", (line) => {
  if (!line.trim()) return;
  try {
    void dispatch(JSON.parse(line));
  } catch {
    sendErr(0, "invalid_json", "invalid JSON line");
  }
});

const exitCleanly = async () => {
  await closeAll();
  process.exit(0);
};

process.stdout.on("error", () => void exitCleanly());
for (const ev of ["SIGTERM", "SIGINT"])
  process.on(ev, () => void exitCleanly());
rl.on("close", () => void exitCleanly());
