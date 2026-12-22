import test from "node:test";
import assert from "node:assert/strict";
import {
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import {
  applyBatch,
  filterOwnedLive,
} from "../../skills/publish-backlog/scripts/lib/apply.mjs";
import { runFile } from "../../skills/publish-backlog/scripts/lib/foreman.mjs";
import { receiptDirectory } from "../../skills/publish-backlog/scripts/lib/receipt.mjs";

const root = resolve(import.meta.dirname, "../..");
const example = join(root, "docs/contracts/examples/mobile/manifest.json");
const manifest = JSON.parse(readFileSync(example, "utf8"));

const copy = (value) => structuredClone(value);

function harness() {
  const dir = mkdtempSync(join(tmpdir(), "apply-test-"));
  const state = join(dir, "state");
  const facts = {
    facts_version: 1,
    milestones: { [manifest.milestones[0].title]: "MISSING" },
  };
  const values = {
    manifest: join(dir, "manifest.json"),
    reviewed: join(dir, "reviewed.json"),
    "planning-home": join(root, "docs/contracts/examples"),
    repository: manifest.repository,
    "state-dir": state,
    gh: "gh",
  };
  writeFileSync(values.manifest, JSON.stringify(manifest));
  writeFileSync(values.reviewed, JSON.stringify({ status: "ok", facts }));
  const issues = [],
    milestones = [],
    posts = [];
  let permission = "WRITE",
    fault = null,
    preflightFailure = null;

  const run = async (_binary, args, options = {}) => {
    if (args[0] === "-C")
      return { code: 1, stdout: "", stderr: "not a repository" };
    if (args[1] === "graphql")
      return {
        code: 0,
        stdout: JSON.stringify({
          data: { repository: { viewerPermission: permission } },
        }),
      };
    if (args[0] !== "api") throw Error(`unexpected command ${args}`);
    if (args[1] === "--method") {
      const payload = JSON.parse(options.input);
      const kind = args[3].endsWith("/issues") ? "issue" : "milestone";
      posts.push({ kind, args, payload });
      if (kind === "issue" && fault === "fail-issue") {
        fault = null;

        return { code: 422, stderr: "rejected" };
      }
      if (kind === "issue" && fault === "fail-second" && issues.length === 1) {
        fault = null;

        return { code: 422, stderr: "rejected" };
      }
      if (kind === "milestone") {
        const created = {
          number: 10 + milestones.length,
          title: payload.title,
          state: "OPEN",
        };
        milestones.push(created);
        if (fault === "lost-milestone") {
          fault = null;

          return { code: "ETIMEDOUT", signal: "SIGTERM" };
        }

        return { code: 0, stdout: JSON.stringify(created) };
      }
      const created = {
        ...payload,
        number: 100 + issues.length,
        node_id: `I_${100 + issues.length}`,
        state: "open",
        type: { name: payload.type },
        labels: payload.labels.map((name) => ({ name })),
        milestone: payload.milestone
          ? {
              title: milestones.find((m) => m.number === payload.milestone)
                ?.title,
            }
          : null,
      };
      issues.push(created);
      if (fault === "lost-issue") {
        fault = null;

        return { code: "ETIMEDOUT", signal: "SIGTERM" };
      }

      return {
        code: 0,
        stdout: JSON.stringify({
          number: created.number,
          node_id: created.node_id,
        }),
      };
    }
    const number = Number(args[1].split("/").at(-1));
    const issue = issues.find((x) => x.number === number);

    return issue
      ? { code: 0, stdout: JSON.stringify(issue) }
      : { code: 404, stderr: "missing" };
  };

  const preflight = async (input, receipt) => {
    if (preflightFailure)
      return { code: 1, report: { status: preflightFailure } };
    const live = {
      status: "ok",
      baseline: [],
      closed: [],
      base: {
        labels: ["foreman: hold"],
        milestones: copy(milestones),
        issues: issues.map((issue) => ({
          number: issue.number,
          body: issue.body,
          title: issue.title,
          labels: issue.labels.map((label) => label.name),
        })),
      },
    };
    const filtered = await filterOwnedLive(live, input, receipt, "gh", run);
    if (filtered.status !== "ok") return { code: 1, report: filtered };

    return {
      code: 0,
      report: {
        status: "ok",
        facts: {
          ...facts,
          milestones: {
            [manifest.milestones[0].title]: milestones.length
              ? "OPEN"
              : "MISSING",
          },
        },
      },
      live: filtered,
    };
  };

  return {
    dir,
    state,
    values,
    issues,
    milestones,
    posts,
    run,
    preflight,
    apply: () =>
      applyBatch({
        values,
        run,
        preflight,
        clock: () => new Date("2026-09-30T00:00:00Z"),
      }),
    setFault: (value) => {
      fault = value;
    },
    setPermission: (value) => {
      permission = value;
    },
    failPreflight: (value) => {
      preflightFailure = value;
    },
    receipt: () =>
      JSON.parse(readFileSync(join(state, "receipt.json"), "utf8")),
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

test("preflight and permission refusals make no GitHub mutation", async () => {
  for (const status of [
    "invalid",
    "stale",
    "setup-incomplete",
    "errors",
    "capability-gap",
  ]) {
    const h = harness();
    try {
      h.failPreflight(status);
      assert.notEqual((await h.apply()).code, 0);
      assert.equal(h.posts.length, 0);
    } finally {
      h.cleanup();
    }
  }
  const h = harness();
  try {
    h.setPermission("READ");
    assert.equal((await h.apply()).code, 3);
    assert.equal(h.posts.length, 0);
  } finally {
    h.cleanup();
  }
});

test("early child exit during a large stdin write returns a failure", async () => {
  const result = await runFile(process.execPath, ["-e", "process.exit(1)"], {
    input: "x".repeat(200_000),
  });
  assert.notEqual(result.code, 0);
});

test("invalid XDG state roots fall back to the home state directory", () => {
  const old = process.env.XDG_STATE_HOME;
  try {
    for (const value of ["", "relative/state"]) {
      process.env.XDG_STATE_HOME = value;
      assert.ok(
        receiptDirectory(manifest).startsWith(
          join(homedir(), ".local", "state"),
        ),
      );
    }
  } finally {
    if (old === undefined) delete process.env.XDG_STATE_HOME;
    else process.env.XDG_STATE_HOME = old;
  }
});

test("receipt paths stay within the state root unless explicitly overridden", () => {
  const old = process.env.XDG_STATE_HOME;
  const state = mkdtempSync(join(tmpdir(), "receipt-state-"));
  try {
    process.env.XDG_STATE_HOME = state;
    const override = join(state, "explicit-receipt");
    for (const fields of [
      { repository: "owner" },
      { repository: "owner/name/extra" },
      { repository: "owner/" },
      { repository: "/name" },
      { repository: "owner/." },
      { repository: "owner/.." },
      { repository: "own\\er/name" },
      ...["", ".", "..", "batch/key", "batch\\key"].map((key) => ({
        batch: { ...manifest.batch, key },
      })),
    ]) {
      const malformed = { ...manifest, ...fields };
      assert.throws(() => receiptDirectory(malformed), JSON.stringify(fields));
      assert.equal(receiptDirectory(malformed, override), resolve(override));
    }
    assert.equal(
      receiptDirectory(manifest),
      resolve(
        state,
        "publish-backlog",
        ...manifest.repository.toLowerCase().split("/"),
        manifest.batch.key,
      ),
    );
  } finally {
    if (old === undefined) delete process.env.XDG_STATE_HOME;
    else process.env.XDG_STATE_HOME = old;
    rmSync(state, { recursive: true, force: true });
  }
});

test("lost issue response and mid-batch failure resume without duplicate creates", async () => {
  for (const firstFault of ["lost-issue", "fail-issue", "fail-second"]) {
    const h = harness();
    try {
      h.setFault(firstFault);
      const stopped = await h.apply();
      assert.equal(stopped.code, 4, JSON.stringify(stopped.report));
      assert.equal(
        h.receipt().items[
          manifest.items[firstFault === "fail-second" ? 1 : 0].key
        ].state,
        "create_requested",
      );
      const resumed = await h.apply();
      assert.equal(resumed.code, 0, JSON.stringify(resumed.report));
      assert.equal(h.issues.length, manifest.items.length);
      assert.equal(
        new Set(h.issues.map((issue) => issue.number)).size,
        manifest.items.length,
      );
      assert.equal(
        h.posts.filter((post) => post.kind === "issue").length,
        manifest.items.length + (firstFault === "lost-issue" ? 0 : 1),
      );
      assert.ok(
        h.posts
          .filter((post) => post.kind === "issue")
          .every(
            (post) =>
              post.payload.labels.includes("foreman: hold") &&
              post.args.join(" ").includes("--input -"),
          ),
      );
      assert.equal(statSync(join(h.state, "receipt.json")).mode & 0o777, 0o600);
      assert.equal(statSync(h.state).mode & 0o777, 0o700);
      assert.equal(
        h.receipt().items[manifest.items[0].key].updated_at,
        "2026-09-30T00:00:00.000Z",
      );
    } finally {
      h.cleanup();
    }
  }
});

test("lost milestone response is recovered by a new preflight", async () => {
  const h = harness();
  try {
    h.setFault("lost-milestone");
    assert.equal((await h.apply()).code, 4);
    assert.equal(h.milestones.length, 1);
    assert.equal((await h.apply()).code, 0);
    assert.equal(h.posts.filter((post) => post.kind === "milestone").length, 1);
  } finally {
    h.cleanup();
  }
});

test("missing receipt, duplicate markers, human edits and removed hold stop without further writes", async () => {
  for (const change of ["missing", "duplicate", "edit", "hold"]) {
    const h = harness();
    try {
      h.setFault("lost-issue");
      assert.equal((await h.apply()).code, 4);
      const before = h.posts.length;
      if (change === "missing") rmSync(join(h.state, "receipt.json"));
      if (change === "duplicate")
        h.issues.push({ ...h.issues[0], number: 999, node_id: "I_999" });
      if (change === "edit") h.issues[0].title += " changed";
      if (change === "hold")
        h.issues[0].labels = h.issues[0].labels.filter(
          (label) => label.name !== "foreman: hold",
        );
      const result = await h.apply();
      assert.notEqual(result.code, 0);
      assert.equal(h.posts.length, before);
      if (change === "duplicate")
        assert.equal(
          h.receipt().items[manifest.items[0].key].state,
          "ambiguous",
        );
      if (change === "edit" || change === "hold") {
        assert.equal(result.code, 4);
        assert.equal(
          h.receipt().items[manifest.items[0].key].state,
          "create_requested",
        );
      }
    } finally {
      h.cleanup();
    }
  }
});

test("a created receipt issue missing from the complete scan becomes ambiguous", async () => {
  const h = harness();
  try {
    assert.equal((await h.apply()).code, 0);
    const before = h.posts.length;
    const key = manifest.items[0].key;
    h.issues.shift();
    const stopped = await h.apply();
    assert.equal(stopped.code, 4);
    assert.equal(h.receipt().items[key].state, "ambiguous");
    assert.equal(h.posts.length, before);
  } finally {
    h.cleanup();
  }
});

test("held lock refuses publication without mutation", async () => {
  const h = harness();
  try {
    const { mkdirSync } = await import("node:fs");
    mkdirSync(h.state);
    writeFileSync(join(h.state, "lock"), "other publisher");
    assert.equal((await h.apply()).report.status, "refused");
    assert.equal(h.posts.length, 0);
  } finally {
    h.cleanup();
  }
});

test("an intentional hold in the manifest is preserved", async () => {
  const h = harness();
  try {
    const changed = copy(manifest);
    changed.items[0].labels.push("foreman: hold");
    writeFileSync(h.values.manifest, JSON.stringify(changed));
    assert.equal((await h.apply()).code, 0);
    assert.equal(
      h.receipt().items[changed.items[0].key].staging_hold_added,
      false,
    );
  } finally {
    h.cleanup();
  }
});

test("CLI apply uses fake gh POST input, GET readback, and rejects offline apply", () => {
  const h = harness();
  try {
    const stateFile = join(h.dir, "github.json"),
      log = join(h.dir, "commands.jsonl");
    writeFileSync(stateFile, JSON.stringify({ issues: [], milestones: [] }));
    const entry = join(
      root,
      "skills/publish-backlog/scripts/publish-backlog.mjs",
    );
    const common = [
      entry,
      "--manifest",
      h.values.manifest,
      "--planning-home",
      h.values["planning-home"],
      "--repository",
      manifest.repository,
      "--foreman",
      join(root, "tests/publish-backlog/fixtures/fake-foreman.mjs"),
      "--gh",
      join(root, "tests/publish-backlog/fixtures/fake-gh.mjs"),
      "--json",
    ];
    const env = {
      ...process.env,
      TMPDIR: h.dir,
      FAKE_GH_STATE: stateFile,
      FAKE_COMMAND_LOG: log,
      FAKE_FOREMAN_SNAPSHOT: join(
        root,
        "tests/publish-backlog/fixtures/live-snapshot.json",
      ),
    };
    const preview = spawnSync(
      process.execPath,
      [common[0], "preview", ...common.slice(1)],
      { encoding: "utf8", env },
    );
    assert.equal(preview.status, 0, preview.stdout || preview.stderr);
    writeFileSync(h.values.reviewed, preview.stdout);
    const args = [
      common[0],
      "apply",
      ...common.slice(1),
      "--reviewed",
      h.values.reviewed,
      "--state-dir",
      h.state,
    ];
    const applied = spawnSync(process.execPath, args, {
      encoding: "utf8",
      env,
    });
    assert.equal(applied.status, 0, applied.stdout || applied.stderr);
    assert.equal(JSON.parse(applied.stdout).status, "held");
    const repeated = spawnSync(process.execPath, args, {
      encoding: "utf8",
      env,
    });
    assert.equal(repeated.status, 0, repeated.stdout || repeated.stderr);
    const commands = readFileSync(log, "utf8")
      .trim()
      .split("\n")
      .map(JSON.parse);
    assert.ok(
      commands.some(
        (command) =>
          command.binary === "gh" &&
          command.args.join(" ").includes("--method POST"),
      ),
    );
    assert.equal(
      commands.filter(
        (command) =>
          command.binary === "gh" &&
          command.args.join(" ").includes("--method POST"),
      ).length,
      manifest.items.length + manifest.milestones.length,
    );
    assert.ok(
      commands.some(
        (command) =>
          command.binary === "gh" && command.args[1]?.endsWith("/issues/100"),
      ),
    );
    const offline = spawnSync(
      process.execPath,
      [...args, "--snapshot", "offline.json"],
      { encoding: "utf8", env },
    );
    assert.equal(offline.status, 2);
  } finally {
    h.cleanup();
  }
});
