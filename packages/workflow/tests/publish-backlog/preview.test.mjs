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
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import Ajv2020 from "ajv/dist/2020.js";
import addFormats from "ajv-formats";
import {
  canonical,
  contentDigest,
  marker,
} from "../../skills/publish-backlog/scripts/lib/canonical.mjs";
import {
  lintProjection,
  runFile,
} from "../../skills/publish-backlog/scripts/lib/foreman.mjs";
import {
  project,
  toForeman,
} from "../../skills/publish-backlog/scripts/lib/projection.mjs";
import {
  validateManifest,
  validateSnapshot,
  validateSpecification,
} from "../../skills/publish-backlog/scripts/lib/validate.mjs";

const root = resolve(import.meta.dirname, "../..");
const entry = join(root, "skills/publish-backlog/scripts/publish-backlog.mjs");
const examples = join(root, "docs/contracts/examples");
const fixtures = join(root, "tests/publish-backlog/fixtures");
const fake = join(fixtures, "fake-foreman.mjs");
const ajv = new Ajv2020();
addFormats(ajv);
const validateForemanSnapshot = ajv.compile(
  JSON.parse(
    readFileSync(
      fileURLToPath(
        import.meta
          .resolve("@vulcancodehq/foreman-contract/schema/snapshot.schema.json"),
      ),
      "utf8",
    ),
  ),
);
chmodSync(fake, 0o755);

const read = (path) => JSON.parse(readFileSync(path, "utf8"));

const versionJson = (version = "0.61.0") =>
  JSON.stringify({ version, contract: 2, snapshotFormats: [1] });

const hash = (path) =>
  createHash("sha256").update(readFileSync(path)).digest("hex");

function preview(manifest, snapshot = "mobile-snapshot.json", options = {}) {
  const dir = mkdtempSync(join(tmpdir(), "publish-test-"));
  const file = join(dir, "manifest.json");
  writeFileSync(
    file,
    typeof manifest === "string" ? manifest : JSON.stringify(manifest),
  );
  const args = [
    entry,
    "preview",
    "--manifest",
    file,
    "--snapshot",
    join(fixtures, snapshot),
    "--planning-home",
    options.planningHome ?? examples,
    "--json",
  ];
  args.push("--foreman", options.foreman ?? fake);
  const result = spawnSync(process.execPath, args, {
    encoding: "utf8",
    timeout: 10000,
  });
  rmSync(dir, { recursive: true, force: true });

  return {
    code: result.status,
    report: JSON.parse(result.stdout),
    stderr: result.stderr,
  };
}

const mobile = () => read(join(examples, "mobile/manifest.json"));

test("repository segments reject traversal while preserving dotted names", () => {
  for (const repository of ["../..", "./x", "../x", "x/.", "x/.."]) {
    const manifest = structuredClone(mobile());
    manifest.repository = repository;
    assert.deepEqual(
      validateManifest(manifest).filter((error) => error.path === "repository"),
      [{ path: "repository", message: "expected owner/name" }],
      repository,
    );
  }
  for (const repository of ["octo/.github", "a.b/c..d"]) {
    const manifest = structuredClone(mobile());
    manifest.repository = repository;
    assert.deepEqual(
      validateManifest(manifest).filter((error) => error.path === "repository"),
      [],
      repository,
    );
  }
});

test("canonical JSON and publication digest preserve intentional holds", () => {
  assert.equal(
    canonical({ b: [true, null, 3], a: "x" }),
    '{"a":"x","b":[true,null,3]}',
  );
  assert.throws(() => canonical(1.5));
  assert.throws(() => canonical(Number.MAX_SAFE_INTEGER + 1));
  const item = {
    title: "T",
    type: "Task",
    labels: ["foreman: hold", "area: app", "area: app"],
    body: "Hello\r\n ",
    milestone: null,
  };
  assert.notEqual(
    contentDigest(item),
    contentDigest({ ...item, stagingHoldAdded: true }),
  );
  assert.match(
    marker("batch", "item", contentDigest(item)),
    /^<!-- publish-backlog:v1 batch=batch item=item digest=sha256:[a-f0-9]{64} -->$/u,
  );
});

test("valid synthetic mobile and web examples pass the adapter with a fake CLI", () => {
  for (const [name, snapshot] of [
    ["mobile", "mobile-snapshot.json"],
    ["web-b2b", "web-b2b-snapshot.json"],
  ]) {
    const result = preview(
      read(join(examples, name, "manifest.json")),
      snapshot,
    );
    assert.equal(
      result.code,
      0,
      JSON.stringify(result.report.errors ?? result.report.foreman),
    );
    assert.equal(result.report.foreman.status, "ok");
    assert.equal(result.report.foreman.findings.length, 0);
    assert.equal(result.report.projection.issues.length, 5);
  }
});

const decisions = () => read(join(examples, "decisions/manifest.json"));

const documentedInvalidCases = [
  [
    "duplicate-item-key",
    mobile,
    "items[3].key",
    (m) => {
      m.items[3].key = "offline-log";
      m.items[4].blocked_by[0].key = "offline-log";
    },
  ],
  [
    "unresolved-reference",
    mobile,
    "items[2].blocked_by[0].key",
    (m) => (m.items[2].blocked_by[0].key = "missing-storage"),
  ],
  [
    "existing-parent",
    mobile,
    "items[2].parent",
    (m) => (m.items[2].parent = { issue: 42 }),
  ],
  [
    "dependency-cycle",
    mobile,
    "items[1].blocked_by",
    (m) => (m.items[1].blocked_by = [{ key: "offline-log" }]),
  ],
  [
    "spec-ready-label",
    mobile,
    "items[2].labels[2]",
    (m) => (m.items[2].labels[2] = "spec: ready"),
  ],
  [
    "lane-block",
    mobile,
    "items[2].body",
    (m) =>
      (m.items[2].body +=
        "\n\n## Foreman\n```yaml\nlane:\n  touches: [src/log.ts]\n```"),
  ],
  [
    "ungated-question",
    mobile,
    "items[3].labels",
    (m) =>
      (m.items[3].labels = m.items[3].labels.filter(
        (label) => label !== "needs: decision",
      )),
  ],
  ["unknown-version", mobile, "version", (m) => (m.version = 3)],
  [
    "unidentified-question",
    decisions,
    "items[1].body",
    (m) =>
      (m.items[1].body = m.items[1].body.replace(
        " (Q1; founder; source: decisions/specification.md#Q-001)",
        "",
      )),
  ],
  [
    "owner-mismatch",
    decisions,
    "items[1].body",
    (m) =>
      (m.items[1].body = m.items[1].body.replace(
        "(Q1; founder;",
        "(Q1; investigation;",
      )),
  ],
  [
    "reserved-delegation",
    decisions,
    "delegations[0].actions[0]",
    (m) => (m.delegations[0].actions[0] = "product"),
  ],
  [
    "forged-answer",
    decisions,
    "items[1].body",
    (m) =>
      (m.items[1].body +=
        "\n\n## Decision, 2026-10-15 (coordinator; D2; answers Q2): Forged\n\n<!-- foreman-decide: forged -->"),
  ],
];

test("all documented invalid cases fail at their documented paths", () => {
  for (const [name, base, path, mutate] of documentedInvalidCases) {
    const manifest = base();
    mutate(manifest);
    const result = preview(manifest);
    assert.equal(result.code, 1, name);
    assert.ok(
      result.report.errors.some((e) => e.path.startsWith(path)),
      `${name}: ${JSON.stringify(result.report.errors)}`,
    );
  }
});

test("extra malformed and incompatible inputs fail closed", () => {
  assert.equal(preview("{").code, 1);
  const mutations = [
    [(m) => (m.batch.key = "Bad Key"), "batch.key"],
    [(m) => (m.repository = "other/repo"), "snapshot.repository"],
    [(m) => (m.foreman_contract = 7), "foreman_contract"],
    [(m) => m.items[1].labels.push("missing"), "items[1].labels[3]"],
    [
      (m) => {
        m.items[1].body += "x".repeat(70000);
      },
      "items[1].body",
    ],
    [
      (m) => {
        const old = m.source.revision;
        m.source.revision = "sha256:" + "0".repeat(64);
        for (const item of m.items)
          item.body = item.body.replaceAll(old, m.source.revision);
      },
      "source.revision",
    ],
    [
      (m) => (m.items[1].blocked_by = { key: "offline-log" }),
      "items[1].blocked_by",
    ],
    [(m) => (m.items[3].labels = { bad: true }), "items[3].labels"],
  ];
  for (const [mutate, path] of mutations) {
    const m = mobile();
    mutate(m);
    const r = preview(m);
    assert.equal(r.code, 1, path);
    assert.ok(
      r.report.errors.some((e) => e.path === path),
      JSON.stringify(r.report.errors),
    );
  }
  const v1 = mobile();
  v1.version = 1;
  delete v1.delegations;
  for (const question of v1.open_questions) delete question.owner;
  assert.deepEqual(validateManifest(v1), [
    { path: "version", message: "only version 2 is supported" },
  ]);
  const snapshot = read(join(fixtures, "mobile-snapshot.json"));
  const cases = [
    [(s) => (s.config.contract = 1), "snapshot.config.contract"],
    [
      (s) => (s.labels = s.labels.filter((l) => l !== "area: app")),
      "items[0].labels[0]",
    ],
    [
      (s) =>
        (s.milestones = [{ title: "M1 Personal logging", state: "CLOSED" }]),
      "milestones[0].title",
    ],
    [
      (s) =>
        (s.issues[0].body =
          "<!-- publish-backlog:v1 batch=pocket-log-r1 item=release digest=sha256:x -->"),
      "snapshot.issues[0].body",
    ],
  ];
  for (const [mutate, path] of cases) {
    const s = structuredClone(snapshot);
    mutate(s);
    const dir = mkdtempSync(join(tmpdir(), "snapshot-test-"));
    const file = join(dir, "snapshot.json");
    writeFileSync(file, JSON.stringify(s));
    const result = spawnSync(
      process.execPath,
      [
        entry,
        "preview",
        "--manifest",
        join(examples, "mobile/manifest.json"),
        "--snapshot",
        file,
        "--planning-home",
        examples,
        "--json",
      ],
      { encoding: "utf8" },
    );
    rmSync(dir, { recursive: true, force: true });
    assert.equal(result.status, 1);
    assert.ok(
      JSON.parse(result.stdout).errors.some((e) => e.path === path),
      path,
    );
  }
  const bad = mobile();
  bad.items[2].blocked_by = [{ issue: 999 }];
  assert.ok(
    preview(bad).report.errors.some(
      (e) => e.path === "items[2].blocked_by[0].issue",
    ),
  );
});

test("observations_issue is an optional positive integer distinct from control_issue", () => {
  const snapshot = read(join(fixtures, "mobile-snapshot.json"));

  const errors = (observations_issue) =>
    validateSnapshot(
      { ...snapshot, config: { ...snapshot.config, observations_issue } },
      mobile(),
    ).map((error) => error.path);

  assert.deepEqual(validateSnapshot(snapshot, mobile()), []);
  assert.deepEqual(errors(7), []);
  for (const invalid of [1, 0, -2, 2.5, "7", null])
    assert.deepEqual(
      errors(invalid),
      ["snapshot.config.observations_issue"],
      String(invalid),
    );
});

test("Foreman projection respects merge config and existing closed milestones", () => {
  const m = mobile(),
    s = read(join(fixtures, "mobile-snapshot.json"));
  s.config.merge = { method: "rebase", auto: true, required_checks: ["ci"] };
  s.config.observations_issue = 7;
  s.milestones.push({ title: "M2 Closed", state: "CLOSED" });
  s.issues.push({
    number: 42,
    state: "OPEN",
    title: "Old work",
    type: "Task",
    labels: ["area: app", "priority: p2", "spec: draft"],
    milestone: "M2 Closed",
    body: "## Goal\nOld work.",
    parent: null,
    blocked_by: [],
  });
  const translated = toForeman(
    m,
    s,
    project(
      m,
      s,
      readFileSync(join(examples, "mobile/specification.md"), "utf8"),
    ),
  );
  assert.deepEqual(translated.snapshot.settings.mergeMethodsAllowed, [
    "rebase",
  ]);
  assert.deepEqual(translated.snapshot.requiredChecks, ["ci"]);
  assert.equal(JSON.parse(translated.snapshot.config).observations_issue, 7);
  assert.deepEqual(translated.snapshot.pinnedIssues, [1]);
  assert.equal(translated.snapshot.formatVersion, 1);
  assert.equal(
    validateForemanSnapshot(translated.snapshot),
    true,
    JSON.stringify(validateForemanSnapshot.errors),
  );
  assert.deepEqual(
    translated.snapshot.issues.find((issue) => issue.number === 42).milestone,
    { title: "M2 Closed", state: "CLOSED" },
  );
});

test("both synthetic projections match Foreman snapshot format 1", () => {
  for (const name of ["mobile", "web-b2b"]) {
    const manifest = read(join(examples, name, "manifest.json"));
    const snapshot = read(join(fixtures, `${name}-snapshot.json`));
    const spec = readFileSync(join(examples, name, "specification.md"), "utf8");
    const output = toForeman(
      manifest,
      snapshot,
      project(manifest, snapshot, spec),
    );
    assert.equal(
      validateForemanSnapshot(output.snapshot),
      true,
      `${name}: ${JSON.stringify(validateForemanSnapshot.errors)}`,
    );
    assert.deepEqual(
      output.snapshot.milestones.map((m) => m.number),
      output.snapshot.milestones.map((_, i) => i + 1),
    );
  }
});

test("Git revisions are resolved relative to a nested planning home", (t) => {
  const repository = mkdtempSync(join(tmpdir(), "planning-nested-"));

  t.after(() => rmSync(repository, { recursive: true, force: true }));

  const git = (...args) =>
    execFileSync("git", args, { cwd: repository, encoding: "utf8" }).trim();

  const home = join(repository, "products/mobile");
  mkdirSync(home, { recursive: true });
  writeFileSync(
    join(home, "specification.md"),
    readFileSync(join(examples, "mobile/specification.md")),
  );
  git("init", "-b", "main");
  git("config", "user.name", "Synthetic Planner");
  git("config", "user.email", "planner@example.test");
  git("config", "commit.gpgsign", "false");
  git("add", ".");
  git("commit", "-m", "Pin the synthetic specification");
  const m = mobile(),
    old = m.source.revision;
  const revision = git("rev-parse", "HEAD");
  m.source = { specification: "specification.md", revision };
  for (const item of m.items)
    item.body = item.body
      .replaceAll(
        `mobile/specification.md @ ${old}`,
        `specification.md @ ${revision}`,
      )
      .replaceAll(
        "source: mobile/specification.md#",
        "source: specification.md#",
      );
  const result = preview(m, "mobile-snapshot.json", { planningHome: home });
  assert.equal(result.code, 0, JSON.stringify(result.report.errors));
});

test("hash revisions survive a squash merge and pruned Git revisions explain recovery", (t) => {
  const home = mkdtempSync(join(tmpdir(), "planning-squash-"));

  t.after(() => rmSync(home, { recursive: true, force: true }));

  const config = join(home, "empty-git-config");
  writeFileSync(config, "");
  const env = {
    ...process.env,
    GIT_CONFIG_GLOBAL: config,
    GIT_CONFIG_NOSYSTEM: "1",
  };

  const git = (...args) =>
    execFileSync("git", args, { cwd: home, env, encoding: "utf8" }).trim();

  git("init", "-b", "main");
  git("config", "user.name", "Synthetic Planner");
  git("config", "user.email", "planner@example.test");
  git("config", "commit.gpgsign", "false");
  git("commit", "--allow-empty", "-m", "Initial synthetic repository");
  const initial = git("rev-parse", "HEAD");
  git("checkout", "-b", "plan");
  mkdirSync(join(home, "mobile"));
  writeFileSync(
    join(home, "mobile/specification.md"),
    readFileSync(join(examples, "mobile/specification.md")),
  );
  const manifest = mobile();
  assert.equal(
    manifest.source.revision,
    `sha256:${hash(join(home, "mobile/specification.md"))}`,
  );
  git("add", "mobile/specification.md");
  git("commit", "-m", "Plan on a feature branch");
  const revision = git("rev-parse", "HEAD");
  git("checkout", "main");
  git("merge", "--squash", "plan");
  git("commit", "-m", "Squash the planning branch");
  git("branch", "-D", "plan");
  git("reflog", "expire", "--expire=now", "--all");
  git("gc", "--prune=now");
  assert.notEqual(
    spawnSync("git", ["cat-file", "-e", `${revision}^{commit}`], {
      cwd: home,
      env,
    }).status,
    0,
  );
  const hashed = preview(manifest, "mobile-snapshot.json", {
    planningHome: home,
  });
  assert.equal(hashed.code, 0, JSON.stringify(hashed.report.errors));
  const old = manifest.source.revision;
  manifest.source.revision = revision;
  for (const item of manifest.items)
    item.body = item.body.replaceAll(`@ ${old}`, `@ ${revision}`);
  const missing = preview(manifest, "mobile-snapshot.json", {
    planningHome: home,
  });
  assert.equal(missing.code, 1);
  assert.equal(missing.report.status, "invalid");
  const error = missing.report.errors.find(
    (entry) => entry.path === "source.revision",
  );
  assert.ok(error, JSON.stringify(missing.report.errors));
  assert.match(error.message, /squash/i);
  assert.match(error.message, /sha256:/);
  assert.match(error.message, /If the batch is unapplied, re-plan/);
  assert.match(
    error.message,
    /If it may be applied, keep the manifest unchanged/,
  );
  assert.match(error.message, /restore the commit/);
  assert.doesNotMatch(error.message, /sha256:[a-f0-9]{64}/);
  manifest.source.revision = initial;
  for (const item of manifest.items)
    item.body = item.body.replaceAll(`@ ${revision}`, `@ ${initial}`);
  const absentPath = preview(manifest, "mobile-snapshot.json", {
    planningHome: home,
  });
  assert.equal(absentPath.code, 1);
  assert.deepEqual(absentPath.report.errors, [
    {
      path: "source.revision",
      message: "Git revision does not contain the specification",
    },
  ]);
});

test("Foreman adapter preserves metacharacters, handles result codes and cleans temp files", async () => {
  const dir = mkdtempSync(join(tmpdir(), "fake-foreman-"));
  const tmp = join(dir, "tmp");
  mkdirSync(tmp);
  const tempVariables = ["TMPDIR", "TMP", "TEMP"];
  const previousTemp = tempVariables.map((key) => process.env[key]);
  for (const key of tempVariables) process.env[key] = tmp;
  try {
    const log = join(dir, "argv.jsonl"),
      binary = join(dir, "foreman");
    writeFileSync(
      binary,
      `#!/usr/bin/env node\nconst fs=require('fs');fs.appendFileSync(${JSON.stringify(log)},JSON.stringify(process.argv.slice(2))+'\\n');if(process.argv[2]==='--version'){console.log(${JSON.stringify(versionJson())});process.exit(0)}console.log(JSON.stringify({findings:process.env.FAKE_CODE==='1'?[{severity:'error',message:'bad'}]:[]}));process.exit(Number(process.env.FAKE_CODE||0));\n`,
    );
    chmodSync(binary, 0o755);
    const m = mobile(),
      s = read(join(fixtures, "mobile-snapshot.json"));
    m.items[1].title = '$(touch /tmp/never); `echo x` "quote"';
    const projection = {
      issues: m.items.map((item, i) => ({
        ...item,
        number: i + 2,
        body: item.body,
        parent_number: item.parent ? 2 : null,
        blocked_by_numbers: [],
      })),
      milestones: [],
    };
    const before = new Set(
      readdirSync(tmp).filter((n) => n.startsWith("publish-backlog-")),
    );
    const ok = await lintProjection(binary, m, s, projection);
    assert.equal(ok.status, "ok");
    assert.equal(ok.snapshot_format, 1);
    const argv = readFileSync(log, "utf8").trim().split("\n").map(JSON.parse);
    assert.deepEqual(
      argv.map((a) => a[0]),
      ["--version", "lint"],
    );
    assert.equal(argv[1][1], "--snapshot");
    assert.ok(argv[1][2].startsWith(join(tmp, "publish-backlog-")));
    assert.equal(argv[1][3], "--config");
    assert.equal(argv[1][5], "--json");
    const literals = [
      "$(touch /tmp/publish-backlog-never)",
      "semi;colon",
      "`echo bad`",
      '"quoted"',
    ];
    await runFile(binary, literals);
    assert.deepEqual(
      JSON.parse(readFileSync(log, "utf8").trim().split("\n").at(-1)),
      literals,
    );
    assert.deepEqual(
      new Set(readdirSync(tmp).filter((n) => n.startsWith("publish-backlog-"))),
      before,
    );
    assert.equal(
      (await lintProjection("/missing/foreman", m, s, projection)).status,
      "missing",
    );
    assert.equal(
      (
        await lintProjection(binary, m, s, projection, (b, args) =>
          args[0] === "--version"
            ? Promise.resolve({ stdout: versionJson(), code: 0 })
            : Promise.resolve({
                stdout: '{"findings":[{"severity":"error"}]}',
                code: 1,
              }),
        )
      ).status,
      "errors",
    );
    assert.equal(
      (
        await lintProjection(binary, m, s, projection, (b, args) =>
          args[0] === "--version"
            ? Promise.resolve({ stdout: versionJson(), code: 0 })
            : Promise.resolve({ stdout: '{"findings":[]}', code: 2 }),
        )
      ).status,
      "incompatible",
    );
    assert.match(
      (
        await lintProjection(binary, m, s, projection, (b, args) =>
          args[0] === "--version"
            ? Promise.resolve({ stdout: versionJson(), code: 0 })
            : Promise.resolve({
                code: "ETIMEDOUT",
                error: { code: "ETIMEDOUT", message: "timeout" },
              }),
        )
      ).message,
      /timed out/u,
    );
  } finally {
    for (const [index, key] of tempVariables.entries()) {
      if (previousTemp[index] === undefined) delete process.env[key];
      else process.env[key] = previousTemp[index];
    }
    rmSync(dir, { recursive: true, force: true });
  }
});

test("Foreman capability probe and schema failures report incompatibility", async () => {
  const manifest = mobile();
  const snapshot = read(join(fixtures, "mobile-snapshot.json"));
  const spec = readFileSync(join(examples, "mobile/specification.md"), "utf8");
  const projection = project(manifest, snapshot, spec);
  const calls = [];

  const run = (version, lint) => (_binary, args) => {
    calls.push(args[0]);

    return Promise.resolve(
      args[0] === "--version"
        ? { stdout: versionJson(version), code: 0 }
        : lint,
    );
  };

  const old = await lintProjection(
    "foreman",
    manifest,
    snapshot,
    projection,
    run("0.60.0", { code: 0, stdout: '{"findings":[]}' }),
  );
  assert.equal(old.status, "incompatible");
  assert.equal(old.snapshot_format, 1);
  assert.deepEqual(calls, ["--version"]);

  const result = await lintProjection(
    "foreman",
    manifest,
    snapshot,
    projection,
    run("0.61.0", {
      code: 2,
      stderr: "does not match snapshot format 1: invalid milestone",
      stdout: "",
    }),
  );
  assert.equal(result.status, "incompatible");
  assert.equal(result.snapshot_format, 1);
  assert.match(result.message, /Foreman rejected the generated snapshot/u);
});

test("preview reads inputs only and copied package runs without node_modules", () => {
  const files = [
    join(examples, "mobile/manifest.json"),
    join(examples, "mobile/specification.md"),
    join(fixtures, "mobile-snapshot.json"),
  ];
  const before = files.map(hash);
  const result = preview(mobile());
  assert.equal(result.code, 0);
  assert.deepEqual(files.map(hash), before);
  const dir = mkdtempSync(join(tmpdir(), "portable-preview-"));
  const packageDir = join(dir, "publish-backlog");
  execFileSync("cp", ["-R", join(root, "skills/publish-backlog"), packageDir]);
  const copied = spawnSync(
    process.execPath,
    [
      join(packageDir, "scripts/publish-backlog.mjs"),
      "preview",
      "--manifest",
      files[0],
      "--snapshot",
      files[2],
      "--planning-home",
      examples,
      "--foreman",
      fake,
      "--json",
    ],
    { encoding: "utf8" },
  );
  assert.equal(copied.status, 0, copied.stderr || copied.stdout);
  for (const path of readdirSync(join(packageDir, "scripts/lib")))
    assert.doesNotMatch(
      readFileSync(join(packageDir, "scripts/lib", path), "utf8"),
      /node:https|node:http|\bfetch\s*\(/u,
    );
  rmSync(dir, { recursive: true, force: true });
});

test("identified questions and delegation bounds must match specification rows", () => {
  const manifest = read(join(examples, "decisions/manifest.json"));
  const spec = readFileSync(
    join(examples, "decisions/specification.md"),
    "utf8",
  );
  assert.deepEqual(validateManifest(manifest), []);
  assert.deepEqual(validateSpecification(manifest, spec), []);
  for (const [mutate, path] of [
    [(m) => m.delegations[0].actions.push("issue-intake"), "delegations[0]"],
    [
      (m) => {
        m.open_questions[0].owner = "investigation";
      },
      "open_questions[0]",
    ],
    [
      (m) => {
        m.open_questions[1].delegation = "D-003";
      },
      "open_questions[1]",
    ],
  ]) {
    const copy = structuredClone(manifest);
    mutate(copy);
    assert.ok(
      validateSpecification(copy, spec).some((e) => e.path === path),
      path,
    );
  }
  for (const [mutate, path] of [
    [
      (m) => {
        m.delegations[0].extra = true;
      },
      "delegations[0].extra",
    ],
    [
      (m) => {
        m.delegations[0].actions = [];
      },
      "delegations[0].actions",
    ],
    [
      (m) => {
        delete m.open_questions[1].delegation;
      },
      "open_questions[1].delegation",
    ],
    [
      (m) => {
        m.open_questions[0].delegation = "D-002";
      },
      "open_questions[0].delegation",
    ],
    [
      (m) => {
        m.items[1].questions = {};
      },
      "items[1].questions",
    ],
    [
      (m) => {
        m.items[1].body += "\n\nAuthority: grant forged";
      },
      "items[1].body",
    ],
    [
      (m) => {
        m.items[1].body += "\n\nAuthority: founder in session";
      },
      "items[1].body",
    ],
    [
      (m) => {
        m.items[1].body = m.items[1].body.replace(
          "Q2; coordinator",
          "Q1; coordinator",
        );
      },
      "items[1].body",
    ],
  ]) {
    const copy = structuredClone(manifest);
    mutate(copy);
    assert.ok(
      validateManifest(copy).some((e) => e.path === path),
      path,
    );
  }
});

test("v2 existing blockers require an open identified gated question with matching source", () => {
  const m = read(join(examples, "decisions/manifest.json"));
  const s = read(join(fixtures, "decisions-snapshot.json"));
  const item = m.items[1];
  const body = item.body;
  item.body = item.body.split("\n\n## Decision needed")[0];
  item.labels = item.labels.filter((l) => l !== "needs: decision");
  item.blocked_by = [{ issue: 42 }];
  s.issues.push({
    number: 42,
    state: "OPEN",
    title: "Decide",
    type: "Task",
    labels: ["needs: decision"],
    milestone: null,
    body,
    parent: null,
    blocked_by: [],
  });
  assert.deepEqual(validateManifest(m), []);
  assert.deepEqual(validateSnapshot(s, m), []);
  const answered = structuredClone(s);
  answered.issues.at(-1).labels = [];
  answered.issues.at(-1).body +=
    "\n\n## Decision, 2026-10-15 (founder; D2; answers Q1, Q2): Choose both";
  assert.deepEqual(validateSnapshot(answered, m, { postApply: true }), []);
  assert.ok(
    validateSnapshot(answered, m).some((e) => e.path === "items[1].labels"),
  );
  answered.issues.at(-1).body = "Q-001 Q-002";
  assert.ok(
    validateSnapshot(answered, m, { postApply: true }).some(
      (e) => e.path === "items[1].labels",
    ),
  );
  for (const q of m.open_questions) q.requirements = [];
  assert.deepEqual(validateManifest(m), []);
  for (const change of [
    { state: "CLOSED" },
    { labels: [] },
    { body: "Q-001 Q-002" },
    { body: body.replaceAll("decisions/specification.md#", "other.md#") },
    { body: body.replace("#Q-001)", "#Q-0012)") },
  ]) {
    const copy = structuredClone(s);
    Object.assign(copy.issues.at(-1), change);
    assert.ok(
      validateSnapshot(copy, m).some((e) => e.path === "items[1].labels"),
    );
  }
});

test("publication rejects answer tokens in Foreman-normalized headings", () => {
  for (const heading of [
    "## decision, 2026-10-15 (coordinator; D2; answers Q2): answer",
    "###\tDecision, 2026-10-15 (coordinator; D2; supersedes D1): replacement ###",
  ]) {
    const m = read(join(examples, "decisions/manifest.json"));
    m.items[1].body += `\n\n${heading}`;
    assert.ok(
      validateManifest(m).some((e) => /answers or supersedes/.test(e.message)),
    );
  }
});

test("a question-bearing batch blocker gates dependent work without copying questions", () => {
  const m = read(join(examples, "decisions/manifest.json"));
  const s = read(join(fixtures, "decisions-snapshot.json"));
  const follow = structuredClone(m.items[1]);
  follow.key = "follow";
  follow.body = follow.body.split("\n\n## Decision needed")[0];
  follow.labels = follow.labels.filter((l) => l !== "needs: decision");
  follow.blocked_by = [{ key: "offer" }];
  m.items.push(follow);
  assert.deepEqual(validateManifest(m), []);
  assert.deepEqual(validateSnapshot(s, m), []);
  follow.blocked_by = [];
  assert.ok(validateManifest(m).some((e) => e.path === "items[3].body"));
});

test("a missing v2 source produces a structured invalid report", () => {
  const m = read(join(examples, "decisions/manifest.json"));
  delete m.source;
  const errors = validateManifest(m);
  assert.ok(
    errors.some((e) => e.path === "source" && e.message === "missing field"),
  );
  const result = preview(m, "decisions-snapshot.json");
  assert.equal(result.code, 1, result.stderr);
  assert.equal(result.report.status, "invalid");
  assert.ok(result.report.errors.some((e) => e.path === "source"));
});
