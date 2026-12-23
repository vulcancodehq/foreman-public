import assert from "node:assert/strict";
import { spawnSync, type SpawnSyncReturns } from "node:child_process";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { test, type TestContext } from "node:test";
import {
  GH_FIXTURE_ENV,
  readGhCalls,
  runFakeGh,
  setCorruptChecksums,
} from "../scripts/macos-e2e/lib/fake-gh.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { ROLES_FILE } from "../scripts/macos-e2e/lib/layout.ts";
import { releaseAssets } from "../scripts/macos-e2e/lib/prepared.ts";
import { explainsRoute, type Route } from "../scripts/macos-e2e/lib/routes.ts";
import {
  checkUpgrade,
  expectedCalls,
  expectedSteps,
  type UpgradeMode,
  type UpgradeReport,
} from "../scripts/macos-e2e/lib/upgrade.ts";
import { ghFixture, temporaryDirectory } from "./support/macos-e2e.ts";

const FAKE_GH = resolve(
  import.meta.dirname,
  "../scripts/macos-e2e/lib/fake-gh.ts",
);
const REPO_FLAG = `--repo=${FIXTURE_REPO}`;
const VIEW = [REPO_FLAG, "--json", "tagName,isDraft,assets"];
const CURRENT = "0.320.1";

const downloadArgs = (tag: string, directory: string, rest: string[]) => [
  "release",
  "download",
  tag,
  REPO_FLAG,
  "--dir",
  directory,
  ...rest,
];

test("the fake gh serves and records the calls that foreman upgrade makes", (t) => {
  const fixture = ghFixture(t, ["0.1.0", CURRENT]);
  const target = temporaryDirectory(t);
  const latest = runFakeGh(["release", "view", ...VIEW], fixture);
  assert.partialDeepStrictEqual(JSON.parse(latest.stdout), {
    tagName: `v${CURRENT}`,
    isDraft: false,
  });
  const { all, native } = releaseAssets("0.1.0");
  const patterns = all.flatMap((name) => ["--pattern", name]);
  for (const argv of [
    ["release", "view", "v0.1.0", ...VIEW],
    downloadArgs("v0.1.0", target, patterns),
  ])
    assert.equal(runFakeGh(argv, fixture).exitCode, 0);
  assert.equal(readFileSync(join(target, native), "utf8"), native);
  const served = readGhCalls(fixture);
  assert.deepEqual(served.slice(1), expectedCalls("0.1.0", "install"));
  assert.deepEqual(
    served.map(({ command, exit_code }) => [command, exit_code]),
    [
      ["view", 0],
      ["view", 0],
      ["download", 0],
    ],
  );
});

test("the fake gh corrupts only the served checksums of a faulted release", (t) => {
  const fixture = ghFixture(t, ["0.1.0", CURRENT]);
  const { native } = releaseAssets(CURRENT);
  const checksum = `${native}.sha256`;
  const stored = join(fixture, `releases/v${CURRENT}`, checksum);

  const serve = () => {
    const target = temporaryDirectory(t);
    const argv = downloadArgs(`v${CURRENT}`, target, ["--pattern", checksum]);
    assert.equal(runFakeGh(argv, fixture).exitCode, 0);

    return readFileSync(join(target, checksum), "utf8");
  };

  const valid = readFileSync(stored, "utf8");
  setCorruptChecksums(fixture, [`v${CURRENT}`]);
  const corrupt = serve();
  assert.notEqual(corrupt, valid);
  assert.match(corrupt, new RegExp(`^[0-9a-f]{64}  ${native}\n$`));
  assert.equal(readFileSync(stored, "utf8"), valid);
  setCorruptChecksums(fixture, []);
  assert.equal(serve(), valid);
});

const SECRETS = [
  `ghp_${"a1B2".repeat(9)}`,
  "ghp_split\n0123456789",
  "line one\nline two",
];

function refusedCases(t: TestContext): [string, string[]][] {
  const directory = temporaryDirectory(t);
  const asset = releaseAssets("0.1.0").native;
  const pattern = ["--pattern", asset];

  const download = (...rest: string[]) =>
    downloadArgs("v0.1.0", directory, rest);

  return [
    ["unknown-subcommand", []],
    ["unknown-subcommand", ["api", "/user"]],
    ["unknown-subcommand", ["auth", "token"]],
    ["unknown-subcommand", ["release", "list", REPO_FLAG]],
    ...SECRETS.map((secret): [string, string[]] => [
      "unknown-subcommand",
      ["auth", "login", "--with-token", secret],
    ]),
    [
      "wrong-repo",
      ["release", "view", "v0.1.0", "--repo=a/b", ...VIEW.slice(1)],
    ],
    [
      "wrong-repo",
      ["release", "download", "v0.1.0", "--repo=a/b", ...download().slice(4)],
    ],
    [
      "invalid-flag",
      ["release", "view", "v0.1.0", REPO_FLAG, "--json", "body"],
    ],
    ["invalid-flag", ["release", "view", "v0.1.0", ...VIEW, "--web"]],
    ["invalid-flag", download("--clobber", asset)],
    ["invalid-tag", ["release", "view", "latest", ...VIEW]],
    ["invalid-tag", ["release", "view", "v9.9.9", ...VIEW]],
    ["invalid-tag", ["release", "view", "../v0.1.0", ...VIEW]],
    ["invalid-pattern", download()],
    ["invalid-pattern", download("--pattern")],
    ["invalid-pattern", download("--pattern", "*")],
    ["invalid-pattern", download("--pattern", `../v0.1.0/${asset}`)],
    ["invalid-pattern", download(...pattern, ...pattern)],
    ["invalid-dir", downloadArgs("v0.1.0", "relative", pattern)],
    ["invalid-dir", downloadArgs("v0.1.0", `${directory}/../x`, pattern)],
    ["invalid-dir", downloadArgs("v0.1.0", join(directory, "no"), pattern)],
  ];
}

test("the fake gh refuses every other invocation and records only a reason", (t) => {
  const fixture = ghFixture(t, ["0.1.0"]);
  const cases = refusedCases(t);
  for (const [reason, argv] of cases)
    assert.deepEqual(runFakeGh(argv, fixture), {
      exitCode: 2,
      stdout: "",
      stderr: `fake gh: ${reason}\n`,
    });
  assert.deepEqual(
    readGhCalls(fixture),
    cases.map(([reason]) => ({ command: "refused", exit_code: 2, reason })),
  );
});

test("the fake gh executable exits with 2 and leaves no argument behind", (t) => {
  const fixture = ghFixture(t, ["0.1.0"]);
  const result: SpawnSyncReturns<string> = spawnSync(
    process.execPath,
    [FAKE_GH, "auth", "login", ...SECRETS],
    { encoding: "utf8", env: { [GH_FIXTURE_ENV]: fixture } },
  );
  assert.equal(result.status, 2);
  assert.equal(result.stdout, "");
  assert.equal(result.stderr, "fake gh: unknown-subcommand\n");
  assert.equal(
    readFileSync(join(fixture, "calls.ndjson"), "utf8"),
    '{"command":"refused","exit_code":2,"reason":"unknown-subcommand"}\n',
  );
});

const MODES: readonly UpgradeMode[] = [
  "install",
  "force",
  "converge",
  "preview",
];

function upgradeReport(mode: UpgradeMode): UpgradeReport {
  return {
    code: 0,
    output: { target_version: CURRENT },
    steps: Object.entries(expectedSteps(mode, ["primary"])).map(
      ([step, status]) => ({ step, status, detail: "" }),
    ),
    calls: expectedCalls(CURRENT, mode),
  };
}

function evaluate(mode: UpgradeMode, report: UpgradeReport): void {
  checkUpgrade(
    (id, ok) => {
      assert.ok(ok, id);
    },
    "synthetic",
    { report, version: CURRENT, mode, lanes: ["primary"] },
  );
}

test("an upgrade must report exactly the steps of its mode", () => {
  for (const mode of MODES) {
    const report = upgradeReport(mode);
    evaluate(mode, report);
    for (const [index, step] of report.steps.entries())
      for (const steps of [
        report.steps.toSpliced(index, 1),
        report.steps.toSpliced(index, 1, { ...step, status: "failed" }),
        [...report.steps, step],
      ])
        assert.throws(() => {
          evaluate(mode, { ...report, steps });
        }, `${mode} ${step.step}`);
    const changes: Partial<UpgradeReport>[] = [
      { code: 1 },
      { output: { target_version: "0.1.0" } },
      { calls: [] },
      { calls: expectedCalls("0.1.0", mode) },
      { calls: [...report.calls, ...report.calls] },
      { calls: [{ command: "refused", exit_code: 2, reason: "wrong-repo" }] },
    ];
    for (const change of changes)
      assert.throws(
        () => {
          evaluate(mode, { ...report, ...change });
        },
        `${mode} ${JSON.stringify(change)}`,
      );
  }
});

const words = (text: string) => text.trim().split(/\s+/);

const SIDECARS = ["brokerd", "relayd", "reviewerd", "qad", "diagd"];
const PLISTS = SIDECARS.map((name) => `plist-${name}`).join(" ");
const SERVICES = SIDECARS.map((name) => `service-${name}`).join(" ");
const PRIMARY = {
  ok: "plugin-claude@foreman-lane gh-wrapper@foreman-lane",
  skipped: "plugin-codex@foreman-lane plugin-agy@foreman-lane",
};
const NO_ROUTED = "lane-plugins@foreman-routed gh-wrapper@foreman-routed";
const ROUTED = {
  ok: "plugin-claude@foreman-routed gh-wrapper@foreman-routed",
  skipped: "plugin-codex@foreman-routed plugin-agy@foreman-routed",
};
const INSTALLED = `
  release download verify-checksums verify-archives install-binaries
  roles-helper rundir-helper rundir ${PLISTS} foreman-skills
  distribution-extract distribution-verify link-skills plugin-claude
  ${SERVICES} service-foremand`;
const CONVERGED = `
  active-lanes release roles-helper rundir-helper rundir ${PLISTS}
  foreman-skills distribution-verify link-skills ${SERVICES} service-foremand`;
const OTHER_HOSTS = "plugin-codex plugin-agy";

const INVENTORIES: [
  UpgradeMode,
  ("primary" | "routed")[],
  Record<string, string>,
][] = [
  [
    "install",
    ["primary"],
    {
      ok: `active-lanes ${INSTALLED} ${PRIMARY.ok}`,
      skipped: `${OTHER_HOSTS} ${PRIMARY.skipped} ${NO_ROUTED} doctor`,
    },
  ],
  [
    "converge",
    ["primary"],
    {
      ok: `${CONVERGED} ${PRIMARY.ok}`,
      skipped: `apply ${PRIMARY.skipped} ${NO_ROUTED} doctor`,
    },
  ],
  [
    "converge",
    ["primary", "routed"],
    {
      ok: `${CONVERGED} ${PRIMARY.ok} ${ROUTED.ok}`,
      skipped: `apply ${PRIMARY.skipped} ${ROUTED.skipped} doctor`,
    },
  ],
  [
    "force",
    ["primary", "routed"],
    {
      ok: `${INSTALLED} ${PRIMARY.ok} ${ROUTED.ok}`,
      skipped: `active-lanes ${OTHER_HOSTS} ${PRIMARY.skipped} ${ROUTED.skipped} doctor`,
    },
  ],
  [
    "preview",
    ["primary", "routed"],
    {
      ok: `release ${PRIMARY.ok} ${ROUTED.ok}`,
      "up-to-date": "version-check",
      planned: `
        roles-helper rundir-helper rundir ${PLISTS} refresh-service-foremand
        foreman-skills distribution-extract distribution-verify link-skills
        plugin-claude ${SERVICES} service-foremand`,
      skipped: `${OTHER_HOSTS} ${PRIMARY.skipped} ${ROUTED.skipped} doctor`,
    },
  ],
];

test("each mode expects the steps that the upgrade command emits", () => {
  for (const [mode, lanes, inventory] of INVENTORIES) {
    const steps = Object.entries(inventory).flatMap(([status, names]) =>
      words(names).map((step) => [step, status]),
    );
    assert.equal(new Map(steps.map(([step]) => [step, 1])).size, steps.length);
    assert.deepEqual(
      expectedSteps(mode, lanes),
      Object.fromEntries(steps),
      `${mode} ${lanes.join(" ")}`,
    );
  }
});

const claude = { harness: "claude", model: "sonnet", effort: "high" };
const codex = { harness: "codex", model: "gpt-6.1-sol", effort: "medium" };

const explained = (values: (string | null)[], error?: string) =>
  ["route", "model", "effort"].map((name, index) => ({
    key: `implementer.${name}`,
    value: values[index],
    source: ROLES_FILE,
    ...(error === undefined
      ? {}
      : { error: `roles file ${ROLES_FILE} ${error}` }),
  }));

test("an offline default route is ambiguous between two harnesses", () => {
  const none = [null, null, null];
  const ambiguous = explained(
    none,
    "has multiple implementer harnesses. Pass --route <harness>",
  );
  const unset = explained(none, "does not set implementer for codex");
  const sonnet = explained(["claude", "sonnet", "high"]);
  const sol = explained(["codex", "gpt-6.1-sol", "medium"]);
  const cases: [Route, (typeof claude)[], typeof sonnet, typeof sonnet][] = [
    ["default", [claude], sonnet, ambiguous],
    ["default", [claude, codex], ambiguous, sonnet],
    ["claude", [claude, codex], sonnet, sol],
    ["codex", [claude, codex], sol, sonnet],
    ["codex", [claude], unset, ambiguous],
  ];
  for (const [route, entries, right, wrong] of cases) {
    assert.ok(explainsRoute(right, route, entries), route);
    assert.ok(!explainsRoute(wrong, route, entries), route);
    assert.ok(!explainsRoute(right.slice(1), route, entries), route);
    assert.ok(!explainsRoute([], route, entries), route);
  }
});
