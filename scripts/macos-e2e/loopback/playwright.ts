import { mkdirSync, readFileSync } from "node:fs";
import { isAbsolute, join, relative } from "node:path";
import { readJsonRecord } from "../../distribution/json.ts";
import { matching, rows } from "../../packaging/json-fields.ts";
import { withoutCredentials } from "../lib/environment.ts";
import { PublicFailure } from "../lib/failure.ts";
import { run } from "../lib/process.ts";
import {
  VIEWPORT,
  type BrowserPins,
  type Screen,
} from "./fixture-repository.ts";

export const PLAYWRIGHT_VERSION = "1.63.0";
const TIMEOUT_MS = 10 * 60_000;
const VERSION_RE = /^\d+(?:\.\d+)+$/;
/** Directories that a runner or a user shares between runs. */
const SHARED_CACHE_RE =
  /(?:^|\/)(?:\.cache|\.npm|Library\/Caches|hostedtoolcache|ms-playwright|actions-cache)(?:\/|$)/;

export const playwrightPaths = (root: string) => ({
  package: join(root, "node_modules/playwright"),
  browsers: join(root, "browsers"),
});

const inside = (root: string, path: string) => {
  const below = relative(root, path);

  return below !== "" && !below.startsWith("..") && !isAbsolute(below);
};

export interface InstallPlan {
  /** Receives the package and the browser. */
  root: string;
  /** A fresh directory for everything that the installers would otherwise share. */
  scratch: string;
}

/**
 * The environment of both installers. A fresh home moves every default cache into `scratch`, so
 * neither can reuse a file from the runner or from an earlier run.
 */
export function installEnvironment(
  source: Readonly<Record<string, string | undefined>>,
  { root, scratch }: InstallPlan,
): NodeJS.ProcessEnv {
  for (const path of [root, scratch])
    if (!isAbsolute(path) || SHARED_CACHE_RE.test(path))
      throw new PublicFailure("Playwright needs a directory without a cache");
  if (inside(root, scratch) || root === scratch)
    throw new PublicFailure("The caches must stay outside the Playwright root");
  const kept = Object.entries(withoutCredentials(source)).filter(
    ([key]) => !/^(?:npm_|PLAYWRIGHT_|XDG_|RUNNER_TOOL_CACHE)/i.test(key),
  );

  return {
    ...Object.fromEntries(kept),
    HOME: join(scratch, "home"),
    npm_config_cache: join(scratch, "npm"),
    PLAYWRIGHT_BROWSERS_PATH: playwrightPaths(root).browsers,
  };
}

/** Installs the pinned package and its headless browser from the network. */
export async function installPlaywright(plan: InstallPlan): Promise<void> {
  const { root, scratch } = plan;
  const options = {
    cwd: root,
    env: installEnvironment(process.env, plan),
    timeoutMs: TIMEOUT_MS,
  };
  for (const path of [root, join(scratch, "home")])
    mkdirSync(path, { recursive: true, mode: 0o755 });
  await run(
    "npm",
    [
      "install",
      "--prefix",
      root,
      "--ignore-scripts",
      "--no-bin-links",
      "--no-audit",
      "--no-fund",
      "--save-exact",
      `playwright@${PLAYWRIGHT_VERSION}`,
    ],
    options,
  );
  const installer = join(playwrightPaths(root).package, "cli.js");
  await run(
    process.execPath,
    [installer, "install", "--only-shell", "chromium"],
    options,
  );
}

/** The versions that the recipe must pin, read from the installed package. */
export function browserPins(root: string): BrowserPins {
  const modules = join(root, "node_modules");
  const manifest = readJsonRecord(join(modules, "playwright/package.json"));
  const browsers = readJsonRecord(
    join(modules, "playwright-core/browsers.json"),
  );
  const shell = rows(browsers, "browsers").find(
    ({ name }) => name === "chromium-headless-shell",
  );
  if (!shell) throw new PublicFailure("Playwright names no headless browser");

  return {
    playwright: matching(manifest, "version", VERSION_RE),
    browser: matching(shell, "browserVersion", VERSION_RE),
  };
}

export async function captureScreens(
  root: string,
  output: string,
): Promise<Record<Screen, Buffer>> {
  const suite = join(import.meta.dirname, "..");
  const paths = playwrightPaths(root);
  await run(
    process.execPath,
    [
      join(suite, "drivers/capture-screens.mjs"),
      paths.package,
      join(suite, "fixture-repository/app/server.mjs"),
      output,
      String(VIEWPORT.width),
      String(VIEWPORT.height),
    ],
    {
      timeoutMs: 120_000,
      env: {
        ...withoutCredentials(process.env),
        PLAYWRIGHT_BROWSERS_PATH: paths.browsers,
      },
    },
  );

  const read = (screen: Screen) => readFileSync(join(output, `${screen}.png`));

  return { dashboard: read("dashboard"), settings: read("settings") };
}
