import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { listRegularFiles } from "../../packaging/native-bundle.ts";
import { sha256 } from "../../packaging/reviewed-notices.ts";
import { FIXTURE_REPO, ROUTED_ROUTE } from "../lib/fixture.ts";

const SOURCE = resolve(import.meta.dirname, "../fixture-repository");

export const CONTROL_ISSUE = 1;
export const CI_CHECK = "Fixture CI";
export const PR_CHECK = "Fixture PR check";
export const REQUIRED_CHECKS = ["Pair review", CI_CHECK];
export const FIXTURE_LABELS = [
  "area: app",
  "area: ui",
  "area: fixture",
  "priority: p0",
  "priority: p1",
  "priority: p2",
  "priority: p3",
  "needs: decision",
  "needs: human",
  "needs: approval",
  "spec: draft",
  "spec: ready",
  "foreman: hold",
  "foreman: paused",
];
export const DASHBOARD_SCENARIO = "qa/scenarios/dashboard/scenario.json";
export const DASHBOARD_PAGE = "app/public/index.html";
export const ACCEPTANCE_FILES = {
  change: "qa/scenarios/settings/acceptance.json",
  design: "qa/scenarios/settings/design.json",
} as const;

/** Text files that only one scenario step changes, so unrelated steps cannot conflict. */
export const TARGETS = {
  armed: "app/armed-target.txt",
  clean: "app/already-clean-target.txt",
  conflict: "app/conflict-target.txt",
  disjoint: "app/disjoint-target.txt",
  review: "app/review-race-target.txt",
  routed: "app/routed-target.txt",
} as const;

export const LOOPBACK_CONTRACT = `contract: 2
areas: [app, ui, fixture]
control_issue: ${String(CONTROL_ISSUE)}
milestones:
  pattern: '^v\\d+$'
lanes:
  max_parallel: 6
merge:
  method: squash
  auto: true
  required_checks: [${REQUIRED_CHECKS.join(", ")}]
pair:
  auto_merge: squash
  post_as: bot
implementer:
  skill: pair:implement
  fallbacks:
    - name: ${ROUTED_ROUTE}
      provider: openrouter
      harness: claude
      model: synthetic/scripted
      effort: medium
      min_credits_usd: 0
pr_check:
  name: ${PR_CHECK}
  setup: none
  commands:
    - [node, app/test.mjs]
design:
  skill: pair:design
visual_qa:
  scenario_dir: qa/scenarios
  ui_paths:
    - paths: [app/public/**]
      recipes: [skills/verify-sandbox-ui#dashboard-screen]
`;

export const VIEWPORT = { width: 1100, height: 720 };

export type Screen = "dashboard" | "settings";

export interface BrowserPins {
  playwright: string;
  browser: string;
}

const recipe = ({ playwright, browser }: BrowserPins) => {
  const script = (name: string, ...args: string[]) => ({
    argv: ["node", `skills/verify-sandbox-ui/${name}.mjs`, ...args],
  });

  const check = (screen: Screen, path: string) => ({
    id: `${screen}-screen`,
    feature: `features/${screen}.md`,
    credentials: [],
    drive: script("drive", screen),
    evidence: [`${screen}.png`],
    state: { scenario: screen, id: "default" },
    fixture: "fixture-tasks-v1",
    captures: [
      { op: "navigate", path },
      { op: "screenshot", name: screen },
    ],
  });

  return {
    version: 1,
    recipe: "verify-sandbox-ui",
    environment: "isolated",
    browser_profile: {
      locale: "en-US",
      timezone: "UTC",
      theme: "light",
      fonts: ["Arial"],
      playwright_version: playwright,
      browser_version: browser,
    },
    launch: { ...script("launch"), timeoutSeconds: 10 },
    doctor: script("doctor"),
    cleanup: script("cleanup"),
    checks: [check("dashboard", "/"), check("settings", "/settings")],
  };
};

const DETAILS: Readonly<Record<Screen, string>> = {
  dashboard: "Show the three fixture tasks with their status.",
  settings: "Show the reminder setting and the operational service status.",
};

const scenario = (screen: Screen, revision: string, png: Buffer) => ({
  version: 1,
  repository: FIXTURE_REPO,
  implementation: { commit: "1".repeat(40) },
  reference: {
    kind: "approved_design",
    revision,
    sha256: sha256(png),
    path: "screen.png",
    scope: "viewport",
  },
  state: { scenario: screen, id: "default" },
  viewport: { ...VIEWPORT, scale: 1 },
  fixture: { identity: "fixture-tasks-v1" },
  recipe: {
    reference: `skills/verify-sandbox-ui#${screen}-screen`,
    revision: "declaration",
  },
  acceptance: { details: [DETAILS[screen]], accepted_differences: [] },
});

const json = (value: unknown) =>
  Buffer.from(`${JSON.stringify(value, null, 2)}\n`);

/** Every file of the first commit. The screens are the approved references of Visual QA. */
export function fixtureRepositoryFiles(
  pins: BrowserPins,
  screens: Readonly<Record<Screen, Buffer>>,
): ReadonlyMap<string, Buffer> {
  const { dashboard, settings } = screens;

  return new Map([
    ...listRegularFiles(SOURCE).map(
      (path) => [path, readFileSync(join(SOURCE, path))] as const,
    ),
    ...Object.values(TARGETS).map(
      (path) => [path, Buffer.from("# Synthetic target\nunchanged\n")] as const,
    ),
    [".github/foreman.yml", Buffer.from(LOOPBACK_CONTRACT)],
    ["skills/verify-sandbox-ui/checks.json", json(recipe(pins))],
    [
      DASHBOARD_SCENARIO,
      json(scenario("dashboard", "fixture-dashboard-v1", dashboard)),
    ],
    ["qa/scenarios/dashboard/screen.png", dashboard],
    [
      ACCEPTANCE_FILES.change,
      json(scenario("settings", "fixture-settings-v1", settings)),
    ],
    [
      ACCEPTANCE_FILES.design,
      json(scenario("settings", "fixture-settings-design-v1", settings)),
    ],
    ["qa/scenarios/settings/screen.png", settings],
  ]);
}
