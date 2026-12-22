import { fileURLToPath } from "node:url";
import test from "node:test";
import assert from "node:assert/strict";
import {
  readFileSync,
  writeFileSync,
  mkdtempSync,
  mkdirSync,
  chmodSync,
  readdirSync,
  rmSync,
  statSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import Ajv2020 from "ajv/dist/2020.js";
import addFormats from "ajv-formats";
import {
  readClosedIssues,
  readLive,
  validateLiveSnapshot,
} from "../../skills/publish-backlog/scripts/lib/live.mjs";
import {
  project,
  toForeman,
} from "../../skills/publish-backlog/scripts/lib/projection.mjs";

import {
  MIN_FOREMAN,
  TESTED_CONTRACT,
  TESTED_SNAPSHOT_FORMAT,
} from "../../skills/publish-backlog/scripts/lib/foreman.mjs";

const root = resolve(import.meta.dirname, "../..");
const fixtures = join(root, "tests/publish-backlog/fixtures");
const examples = join(root, "docs/contracts/examples");
const entry = join(root, "skills/publish-backlog/scripts/publish-backlog.mjs");
const gh = join(fixtures, "fake-gh.mjs");
const foreman = join(fixtures, "fake-foreman.mjs");

const read = (file) => JSON.parse(readFileSync(file, "utf8"));

const base = () => read(join(fixtures, "live-snapshot.json"));

const manifest = () => read(join(examples, "mobile/manifest.json"));

chmodSync(gh, 0o755);
chmodSync(foreman, 0o755);

function runPreview(options = {}) {
  const dir = mkdtempSync(join(tmpdir(), "live-preview-test-"));
  const tmp = join(dir, "tmp");
  mkdirSync(tmp);
  const manifestFile = join(dir, "manifest.json"),
    snapshotFile = join(dir, "snapshot.json"),
    baselineFile = join(dir, "baseline.json"),
    projectedFile = join(dir, "projected.json"),
    pagesFile = join(dir, "pages.json"),
    log = join(dir, "commands.jsonl");
  writeFileSync(manifestFile, JSON.stringify(options.manifest ?? manifest()));
  writeFileSync(snapshotFile, JSON.stringify(options.snapshot ?? base()));
  writeFileSync(baselineFile, JSON.stringify(options.baseline ?? []));
  writeFileSync(projectedFile, JSON.stringify(options.projected ?? []));
  if (options.pages) writeFileSync(pagesFile, JSON.stringify(options.pages));
  const before = new Set(
    readdirSync(tmp).filter((name) => name.startsWith("publish-backlog-")),
  );
  const args = [
    entry,
    "preview",
    "--manifest",
    manifestFile,
    "--repository",
    options.repository ?? "synthetic-example/pocket-log",
    "--planning-home",
    examples,
    "--foreman",
    options.foreman ?? foreman,
    "--gh",
    options.gh ?? gh,
    "--json",
  ];
  if (options.reviewed) {
    const reviewedFile = join(dir, "reviewed.json");
    writeFileSync(reviewedFile, JSON.stringify(options.reviewed));
    args.push("--reviewed", reviewedFile);
  }
  if (options.save)
    args.push(
      "--save-snapshot",
      options.save === true ? join(dir, "private.json") : options.save,
    );
  const result = spawnSync(process.execPath, args, {
    encoding: "utf8",
    timeout: 20_000,
    env: {
      ...process.env,
      TMPDIR: tmp,
      TMP: tmp,
      TEMP: tmp,
      FAKE_COMMAND_LOG: log,
      FAKE_FOREMAN_SNAPSHOT: snapshotFile,
      FAKE_FOREMAN_BASELINE: baselineFile,
      FAKE_FOREMAN_PROJECTED: projectedFile,
      ...(options.pages && { FAKE_GH_PAGES: pagesFile }),
      ...options.env,
    },
  });
  const output = {
    code: result.status,
    report: result.stdout ? JSON.parse(result.stdout) : null,
    stderr: result.stderr,
    commands: statSafe(log)
      ? readFileSync(log, "utf8")
          .trim()
          .split("\n")
          .filter(Boolean)
          .map(JSON.parse)
      : [],
    saved: options.save === true ? join(dir, "private.json") : options.save,
    tempRoot: tmp,
    before,
    after: new Set(
      readdirSync(tmp).filter((name) => name.startsWith("publish-backlog-")),
    ),
  };
  if (output.saved && statSafe(output.saved))
    output.savedMode = statSync(output.saved).mode & 0o777;
  rmSync(dir, { recursive: true, force: true });

  return output;
}

function statSafe(file) {
  try {
    statSync(file);

    return true;
  } catch {
    return false;
  }
}

const page = (nodes, hasNextPage = false, endCursor = null) => ({
  data: {
    repository: { issues: { nodes, pageInfo: { hasNextPage, endCursor } } },
  },
});

test("live fixture is a versioned Foreman snapshot and preview invokes read-only commands", () => {
  const ajv = new Ajv2020();
  addFormats(ajv);
  const validate = ajv.compile(
    read(
      fileURLToPath(
        import.meta
          .resolve("@vulcancodehq/foreman-contract/schema/snapshot.schema.json"),
      ),
    ),
  );
  assert.equal(validate(base()), true, JSON.stringify(validate.errors));
  const result = runPreview();
  assert.equal(result.code, 0, result.stderr || JSON.stringify(result.report));
  assert.equal(result.report.status, "ok");
  assert.equal(result.report.facts.facts_version, 1);
  assert.deepEqual(result.before, result.after);
  const liveSnapshot = result.commands.find(
    ({ binary, args }) => binary === "foreman" && args[2] === "--save-snapshot",
  );
  const projectedSnapshot = result.commands.find(
    ({ binary, args }) => binary === "foreman" && args[1] === "--snapshot",
  );
  assert.ok(
    liveSnapshot.args[3].startsWith(join(result.tempRoot, "publish-backlog-")),
  );
  assert.ok(
    projectedSnapshot.args[2].startsWith(
      join(result.tempRoot, "publish-backlog-"),
    ),
  );
  for (const { binary, args } of result.commands) {
    if (binary === "gh") {
      if (args[0] === "api") {
        assert.deepEqual(args.slice(0, 3), ["api", "graphql", "-f"]);
        assert.equal(args.length, 8);
        assert.ok(
          args[3].startsWith("query=") && !args[3].includes("mutation"),
        );
        assert.deepEqual(args.slice(4), [
          "-f",
          "owner=synthetic-example",
          "-f",
          "name=pocket-log",
        ]);
      } else
        assert.ok(
          (args.length === 1 && args[0] === "--version") ||
            args.join(" ") === "auth status",
        );
    } else {
      assert.ok(
        args.join(" ") === "--version --json" ||
          (args.length === 5 &&
            args[0] === "lint" &&
            args[1] === "synthetic-example/pocket-log" &&
            args[2] === "--save-snapshot" &&
            args[4] === "--json") ||
          (args.length === 6 &&
            args[0] === "lint" &&
            args[1] === "--snapshot" &&
            args[3] === "--config" &&
            args[5] === "--json"),
      );
    }
  }
  assert.ok(
    result.commands.some(
      ({ binary, args }) =>
        binary === "foreman" && args[1] === "synthetic-example/pocket-log",
    ),
  );
});

test("closed issue GraphQL pages are complete, and partial pages fail closed", async () => {
  const calls = [];
  const pages = [
    page([{ number: 9, state: "CLOSED", title: "Done", body: "" }], true, "1"),
    page([{ number: 10, state: "CLOSED", title: "Older", body: "" }]),
  ];

  const run = async (_binary, args) => {
    calls.push(args);

    return {
      code: 0,
      stdout: JSON.stringify(pages[calls.length - 1]),
      stderr: "",
    };
  };

  const good = await readClosedIssues(
    "gh",
    "synthetic-example/pocket-log",
    run,
  );
  assert.deepEqual(
    good.issues.map((issue) => issue.number),
    [9, 10],
  );
  assert.ok(calls[1].includes("after=1"));
  for (const bad of [
    { errors: [{ type: "FORBIDDEN", message: "denied" }] },
    page([], true, null),
    { data: { repository: { issues: { nodes: [] } } } },
    { data: { repository: null } },
  ]) {
    const result = await readClosedIssues(
      "gh",
      "synthetic-example/pocket-log",
      async () => ({ code: 0, stdout: JSON.stringify(bad), stderr: "" }),
    );
    assert.equal(result.status, "capability-gap");
  }
});

test("unusable Foreman lint findings report a capability gap", async () => {
  const stderr = "unusable lint output";
  for (const [stdout, code] of [
    ["not json", 0],
    ["null", 0],
    ["{}", 1],
    ['{"findings":{}}', 0],
  ]) {
    const result = await readLive({
      repository: "synthetic-example/pocket-log",
      run: async (binary, args) => {
        if (binary === "gh") {
          assert.ok(
            args.join(" ") === "--version" || args.join(" ") === "auth status",
          );

          return { code: 0 };
        }
        if (args.join(" ") === "--version --json")
          return {
            code: 0,
            stdout: JSON.stringify({
              version: MIN_FOREMAN,
              contract: TESTED_CONTRACT,
              snapshotFormats: [TESTED_SNAPSHOT_FORMAT],
            }),
          };
        assert.deepEqual(args.slice(0, 3), [
          "lint",
          "synthetic-example/pocket-log",
          "--save-snapshot",
        ]);
        assert.equal(args[4], "--json");

        return { code, stdout, stderr };
      },
    });
    assert.equal(result.status, "capability-gap", stdout);
    assert.equal(
      result.message,
      `Foreman live lint returned unusable findings (exit ${code}): ${stderr}`,
      stdout,
    );
  }
});

test("missing auth or Foreman and incomplete snapshots block live preview", async () => {
  const missingGh = await readLive({
    repository: "synthetic-example/pocket-log",
    run: async () => ({ code: "ENOENT", error: { code: "ENOENT" } }),
  });
  assert.match(missingGh.message, /gh auth login/u);
  const auth = runPreview({ env: { FAKE_GH_UNAUTHENTICATED: "1" } });
  assert.equal(auth.code, 3);
  assert.match(auth.report.message, /gh auth login/u);
  assert.ok(!auth.commands.some(({ binary }) => binary === "foreman"));
  const old = runPreview({ env: { FAKE_FOREMAN_VERSION: "0.60.0" } });
  assert.equal(old.code, 3);
  const absent = runPreview({ foreman: "/missing/foreman" });
  assert.equal(absent.code, 3);
  for (const mutate of [
    (s) => {
      s.issues[0].hierarchyComplete = false;
    },
    (s) => {
      s.issues[0].selectionComplete = false;
    },
    (s) => {
      s.issues[0].blockedBy = Array.from({ length: 100 }, (_, i) => ({
        number: i + 2,
        state: "OPEN",
      }));
    },
    (s) => {
      s.milestones = Array.from({ length: 100 }, (_, i) => ({
        number: i + 1,
        title: `M${i}`,
        state: "OPEN",
      }));
    },
    (s) => {
      s.formatVersion = 2;
    },
  ]) {
    const snapshot = base();
    mutate(snapshot);
    assert.equal(
      validateLiveSnapshot(snapshot, snapshot.repo)?.status,
      "capability-gap",
    );
  }
});

test("repository and setup are checked before publication is claimed", () => {
  const mismatch = runPreview({ repository: "other/repo" });
  assert.equal(mismatch.code, 1);
  assert.ok(mismatch.report.errors.some((e) => e.path === "repository"));
  assert.equal(mismatch.commands.length, 0);
  const snapshot = base();
  snapshot.repo = "other/repo";
  const wrongSnapshot = runPreview({ snapshot });
  assert.equal(wrongSnapshot.code, 1);
  assert.ok(wrongSnapshot.report.errors.some((e) => e.path === "repository"));
  for (const rule of [
    "config-missing",
    "config-invalid",
    "issue-types-missing",
    "merge-check-not-required",
  ]) {
    const result = runPreview({
      baseline: [
        { rule, severity: "error", subject: "repository", message: "setup" },
      ],
    });
    assert.equal(result.code, 1);
    assert.equal(result.report.status, "setup-incomplete");
    assert.equal(result.report.setup[0].rule, rule);
  }
  const inaccessible = runPreview({ pages: [{ data: { repository: null } }] });
  assert.equal(inaccessible.code, 3);
  assert.match(inaccessible.report.message, /cannot read repository/u);
  const notFound = runPreview({
    pages: [{ errors: [{ type: "NOT_FOUND", message: "missing" }] }],
  });
  assert.equal(notFound.code, 3);
  assert.match(
    notFound.report.message,
    /current gh login cannot read repository/u,
  );
});

test("CLI requires one input source and saves only in live mode", () => {
  const common = [
    entry,
    "preview",
    "--manifest",
    join(examples, "mobile/manifest.json"),
    "--planning-home",
    examples,
  ];
  for (const extra of [
    [],
    [
      "--snapshot",
      join(fixtures, "mobile-snapshot.json"),
      "--repository",
      "synthetic-example/pocket-log",
    ],
    [
      "--snapshot",
      join(fixtures, "mobile-snapshot.json"),
      "--save-snapshot",
      "/tmp/private.json",
    ],
  ]) {
    const result = spawnSync(process.execPath, [...common, ...extra], {
      encoding: "utf8",
    });
    assert.equal(result.status, 2);
  }
  const badReview = spawnSync(
    process.execPath,
    [
      ...common,
      "--snapshot",
      join(fixtures, "mobile-snapshot.json"),
      "--foreman",
      foreman,
      "--reviewed",
      "/missing/reviewed.json",
      "--json",
    ],
    { encoding: "utf8" },
  );
  assert.equal(badReview.status, 1);
  const report = JSON.parse(badReview.stdout);
  assert.equal(report.status, "invalid");
  assert.equal(report.projection, undefined);
});

test("reviewed facts detect config and check changes without unrelated issue churn", () => {
  const first = runPreview();
  assert.equal(first.code, 0);
  const same = base();
  same.issues[0].title = "Unrelated title change";
  assert.equal(runPreview({ snapshot: same, reviewed: first.report }).code, 0);
  const config = base();
  config.config += "# changed\n";
  const changedConfig = runPreview({
    snapshot: config,
    reviewed: first.report,
  });
  assert.equal(changedConfig.report.status, "stale");
  assert.ok(
    changedConfig.report.stale.some((fact) => fact.path === "config_sha256"),
  );
  const checks = base();
  checks.requiredChecks = ["Pair review"];
  const changedChecks = runPreview({
    snapshot: checks,
    reviewed: first.report,
  });
  assert.ok(
    changedChecks.report.stale.some((fact) => fact.path === "required_checks"),
  );
  const unavailable = runPreview({
    snapshot: config,
    reviewed: first.report,
    env: { FAKE_FOREMAN_PROJECTED_EXIT: "2" },
  });
  assert.equal(unavailable.code, 3);
  assert.equal(unavailable.report.status, "incompatible");
  const setup = runPreview({
    reviewed: first.report,
    baseline: [
      {
        rule: "config-invalid",
        severity: "error",
        subject: "repository",
        message: "bad config",
      },
    ],
  });
  assert.equal(setup.report.status, "stale");
  assert.ok(setup.report.stale.some((fact) => fact.path === "baseline_errors"));
  assert.equal(
    runPreview({ reviewed: { facts: { facts_version: 99 } } }).report.status,
    "stale",
  );
});

test("Foreman's repository-level milestone warning blocks a batch milestone", () => {
  const m = manifest();
  const old = m.milestones[0].title;
  m.milestones[0].title = "Beta launch";
  for (const item of m.items)
    if (item.milestone === old) item.milestone = "Beta launch";
  const finding = {
    rule: "milestone-unordered",
    subject: "repo",
    message: 'milestone "Beta launch" does not match ^M\\d+',
    severity: "warning",
  };
  const result = runPreview({ manifest: m, projected: [finding] });
  assert.equal(result.code, 1);
  assert.equal(result.report.foreman.status, "errors");
});

test("existing references, collisions, held work and full-repository errors are visible", () => {
  const m = manifest();
  m.items[2].blocked_by.push({ issue: 9 });
  const closed = runPreview({
    manifest: m,
    pages: [
      page([
        { number: 9, state: "CLOSED", title: "Completed dependency", body: "" },
      ]),
    ],
  });
  assert.equal(closed.code, 0, JSON.stringify(closed.report));
  assert.ok(closed.report.projection.warnings.some((w) => w.includes("#9")));
  const missing = runPreview({ manifest: m });
  assert.equal(missing.code, 1);
  assert.ok(
    missing.report.errors.some((e) => e.message === "existing issue missing"),
  );
  const open = base();
  open.issues.push({
    ...open.issues[0],
    number: 9,
    title: "Active dependency",
  });
  assert.equal(runPreview({ manifest: m, snapshot: open }).code, 0);
  const marker = base();
  marker.issues[0].body =
    "<!-- publish-backlog:v1 batch=pocket-log-r1 item=x digest=x -->";
  assert.ok(
    runPreview({ snapshot: marker }).report.errors.some(
      (e) => e.message === "batch marker already exists",
    ),
  );
  const collision = runPreview({
    snapshot: marker,
    reviewed: runPreview().report,
  });
  assert.equal(collision.report.status, "stale");
  assert.ok(
    collision.report.stale.some((fact) => fact.path === "marker_collisions"),
  );
  const held = base();
  held.issues.push({
    ...held.issues[0],
    number: 7,
    title: "Unrelated held work",
    labels: ["area: app", "foreman: hold"],
  });
  const finding = {
    rule: "task-invalid",
    subject: "issue #7",
    message: "existing error",
    severity: "error",
  };
  const blocked = runPreview({
    snapshot: held,
    baseline: [finding],
    projected: [finding],
  });
  assert.equal(blocked.code, 1);
  assert.equal(blocked.report.foreman.findings[0].origin, "pre-existing");
  assert.match(
    blocked.report.message,
    /existing tracker error blocks publication/u,
  );
  assert.equal(
    blocked.report.projection.overlaps.some(
      (overlap) => overlap.existing === 7,
    ),
    false,
  );
});

test("live projection preserves fetched state, and private save refuses overwrite", () => {
  const snapshot = base();
  snapshot.issues[0].blockedBy = [
    { number: 3, state: "OPEN", repo: "other/repo" },
  ];
  snapshot.milestones.push({ number: 8, title: "M0 Earlier", state: "CLOSED" });
  const m = manifest();
  const projection = project(
    m,
    {
      repository: m.repository,
      config: { contract: 2, areas: ["app"] },
      labels: snapshot.labels,
      issue_types: snapshot.issueTypes,
      milestones: [{ title: "M0 Earlier", state: "CLOSED" }],
      issues: [
        {
          number: 1,
          state: "OPEN",
          title: "Foreman control",
          body: "",
          type: "Task",
          labels: ["area: app"],
          milestone: null,
          parent: null,
          blocked_by: [],
        },
      ],
    },
    readFileSync(join(examples, "mobile/specification.md"), "utf8"),
  );
  const projected = toForeman(
    m,
    {
      repository: m.repository,
      config: { contract: 2, areas: ["app"] },
      labels: snapshot.labels,
      issue_types: snapshot.issueTypes,
      milestones: [{ title: "M0 Earlier", state: "CLOSED" }],
      issues: [],
    },
    projection,
    snapshot,
  );
  assert.deepEqual(projected.snapshot.issues[0], snapshot.issues[0]);
  assert.equal(projected.snapshot.milestones.at(-1).number, 9);
  assert.equal(projected.snapshot.config, snapshot.config);
  const saved = runPreview({ save: true });
  assert.equal(saved.code, 0);
  assert.equal(saved.savedMode, 0o600);
  const dir = mkdtempSync(join(tmpdir(), "private-save-test-"));
  const target = join(dir, "existing.json");
  writeFileSync(target, "owned");
  const refused = runPreview({ save: target });
  assert.equal(refused.code, 3);
  assert.equal(readFileSync(target, "utf8"), "owned");
  rmSync(dir, { recursive: true, force: true });
});
