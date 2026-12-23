import { isDeepStrictEqual } from "node:util";
import { rows, text, type Fields } from "../../packaging/json-fields.ts";
import { SIDECARS, USERS, type LaneAccount } from "./accounts.ts";
import { readGhCalls, type GhCall, type ServedCall } from "./fake-gh.ts";
import { FIXTURE_REPO } from "./fixture.ts";
import { privilegedForeman } from "./foreman.ts";
import { upgradeEnvironment, type Host } from "./host.ts";
import { PREFIX, founderPaths } from "./layout.ts";
import { releaseAssets } from "./prepared.ts";
import type { Check } from "./summary.ts";

interface UpgradeStep {
  step: string;
  status: string;
  detail: string;
}

export interface UpgradeReport {
  code: number;
  output: Fields;
  steps: UpgradeStep[];
  calls: GhCall[];
}

export async function upgrade(
  host: Host,
  version: string,
  flags: readonly string[] = [],
): Promise<UpgradeReport> {
  const before = readGhCalls(host.gh).length;
  const { code, output } = await privilegedForeman(
    [
      "upgrade",
      "--release",
      version,
      "--repo",
      FIXTURE_REPO,
      "--prefix",
      PREFIX,
      "--releases-dir",
      founderPaths().releases,
      "--skip-doctor",
      ...flags,
    ],
    { env: upgradeEnvironment(host) },
  );
  const steps =
    output.steps === undefined
      ? []
      : rows(output, "steps").map((step) => ({
          step: text(step, "step"),
          status: text(step, "status"),
          detail: String(step.detail),
        }));

  return { code, output, steps, calls: readGhCalls(host.gh).slice(before) };
}

export const stepOf = ({ steps }: UpgradeReport, name: string) =>
  steps.find(({ step }) => step === name);

export type UpgradeMode = "install" | "force" | "converge" | "preview";

/** `foreman upgrade` downloads a release only when it installs one. */
export function expectedCalls(
  version: string,
  mode: UpgradeMode,
): ServedCall[] {
  const tag = `v${version}`;
  const assets = releaseAssets(version).all;
  const repo = `--repo=${FIXTURE_REPO}`;
  const view: ServedCall = {
    command: "view",
    exit_code: 0,
    tag,
    assets: [...assets].sort(),
    argv: ["release", "view", tag, repo, "--json", "tagName,isDraft,assets"],
  };
  const patterns = assets.flatMap((asset) => ["--pattern", asset]);
  const download: ServedCall = {
    command: "download",
    exit_code: 0,
    tag,
    assets,
    argv: ["release", "download", tag, repo, "--dir", "<dir>", ...patterns],
  };

  return mode === "install" || mode === "force" ? [view, download] : [view];
}

type Steps = Readonly<Record<string, string>>;

const all = (names: readonly string[], status: string): Steps =>
  Object.fromEntries(names.map((name) => [name, status]));

const hostPlugins = (suffix: string, claude: string): Steps => ({
  [`plugin-claude${suffix}`]: claude,
  ...all([`plugin-codex${suffix}`, `plugin-agy${suffix}`], "skipped"),
});

function laneSteps(lanes: readonly LaneAccount[]): Steps {
  const present = lanes.flatMap((lane) =>
    Object.entries({
      ...hostPlugins(`@${USERS[lane]}`, "ok"),
      [`gh-wrapper@${USERS[lane]}`]: "ok",
    }),
  );
  const absent = [`lane-plugins@${USERS.routed}`, `gh-wrapper@${USERS.routed}`];

  return {
    ...(lanes.includes("routed") ? {} : all(absent, "skipped")),
    ...Object.fromEntries(present),
  };
}

const PLISTS = SIDECARS.map(({ name }) => `plist-${name}`);
const SERVICES = [
  ...SIDECARS.map(({ name }) => `service-${name}`),
  "service-foremand",
];
const ROOT_ASSETS = ["roles-helper", "rundir-helper", "rundir", ...PLISTS];
const DISTRIBUTION = ["foreman-skills", "distribution-verify", "link-skills"];
const DOWNLOAD = ["download", "verify-checksums", "verify-archives"];

const MODE_STEPS: Readonly<Record<UpgradeMode, Steps>> = {
  install: {
    "active-lanes": "ok",
    ...all([...DOWNLOAD, "install-binaries", "distribution-extract"], "ok"),
    ...all([...ROOT_ASSETS, ...DISTRIBUTION, ...SERVICES], "ok"),
    ...hostPlugins("", "ok"),
  },
  force: {
    "active-lanes": "skipped",
    ...all([...DOWNLOAD, "install-binaries", "distribution-extract"], "ok"),
    ...all([...ROOT_ASSETS, ...DISTRIBUTION, ...SERVICES], "ok"),
    ...hostPlugins("", "ok"),
  },
  converge: {
    "active-lanes": "ok",
    apply: "skipped",
    ...all([...ROOT_ASSETS, ...DISTRIBUTION, ...SERVICES], "ok"),
  },
  preview: {
    "version-check": "up-to-date",
    ...all([...ROOT_ASSETS, "refresh-service-foremand"], "planned"),
    ...all([...DISTRIBUTION, "distribution-extract"], "planned"),
    ...all(SERVICES, "planned"),
    ...hostPlugins("", "planned"),
  },
};

/** Every step that `foreman upgrade --skip-doctor` reports on this host, with its status. */
export const expectedSteps = (
  mode: UpgradeMode,
  lanes: readonly LaneAccount[],
): Steps => ({
  release: "ok",
  ...MODE_STEPS[mode],
  ...laneSteps(lanes),
  doctor: "skipped",
});

interface UpgradeExpectation {
  report: UpgradeReport;
  version: string;
  mode: UpgradeMode;
  lanes: readonly LaneAccount[];
}

export function checkUpgrade(
  check: Check,
  phase: string,
  { report, version, mode, lanes }: UpgradeExpectation,
): void {
  check(
    `${phase}: foreman upgrade succeeds`,
    report.code === 0 && report.output.target_version === version,
    report.output,
  );
  check(
    `${phase}: the fake gh served exactly the expected calls`,
    isDeepStrictEqual(report.calls, expectedCalls(version, mode)),
    report.calls,
  );
  const reported = report.steps.map(({ step, status }) => `${step} ${status}`);
  const expected = Object.entries(expectedSteps(mode, lanes)).map(
    ([step, status]) => `${step} ${status}`,
  );
  check(
    `${phase}: every expected step ran once and no other`,
    isDeepStrictEqual(reported.sort(), expected.sort()),
    { reported, expected },
  );
}
