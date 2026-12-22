import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { execFileSync, spawnSync } from "node:child_process";
import { publishBatch } from "../../skills/publish-backlog/scripts/lib/release.mjs";
import { filterOwnedLive } from "../../skills/publish-backlog/scripts/lib/apply.mjs";
import {
  contentDigest,
  marker,
} from "../../skills/publish-backlog/scripts/lib/canonical.mjs";
import {
  newReceipt,
  writeReceipt,
} from "../../skills/publish-backlog/scripts/lib/receipt.mjs";

const root = resolve(import.meta.dirname, "../..");
const source = JSON.parse(
  readFileSync(
    join(root, "docs/contracts/examples/mobile/manifest.json"),
    "utf8",
  ),
);

const copy = (value) => structuredClone(value);

async function harness(changeManifest = () => {}, initial = source) {
  const manifest = copy(initial);
  changeManifest(manifest);
  const dir = mkdtempSync(join(tmpdir(), "release-test-")),
    state = join(dir, "state");
  const values = {
    manifest: join(dir, "manifest.json"),
    reviewed: join(dir, "reviewed.json"),
    "planning-home": join(root, "docs/contracts/examples"),
    repository: manifest.repository,
    "state-dir": state,
    gh: "gh",
  };
  const facts = {
    facts_version: 1,
    milestones: { [manifest.milestones[0].title]: "MISSING" },
  };
  writeFileSync(values.manifest, JSON.stringify(manifest));
  writeFileSync(values.reviewed, JSON.stringify({ status: "ok", facts }));
  const receipt = newReceipt(manifest),
    issues = [],
    mutations = [];
  const graph = new Map();
  let fault = null,
    lint = [],
    events = new Map();
  for (const [index, item] of manifest.items.entries()) {
    const number = index + 100,
      node_id = `I_${number}`,
      digest = contentDigest(item);
    const issue = {
      number,
      node_id,
      state: "open",
      title: item.title,
      type: { name: item.type },
      labels: [...new Set([...item.labels, "foreman: hold"])].map((name) => ({
        name,
      })),
      milestone: item.milestone ? { title: item.milestone } : null,
      body: `${item.body}\n\n${marker(manifest.batch.key, item.key, digest)}`,
    };
    issues.push(issue);
    receipt.items[item.key] = {
      state: "created",
      issue_number: number,
      node_id,
      content_digest: digest,
      staging_hold_added: !item.labels.includes("foreman: hold"),
      updated_at: "2026-09-30T00:00:00Z",
    };
    graph.set(node_id, {
      parent: null,
      children: new Set(),
      blockers: new Set(),
    });
    events.set(number, [
      {
        event: "labeled",
        label: { name: "foreman: hold" },
        actor: { login: "publisher" },
      },
    ]);
  }
  await writeReceipt(state, receipt);

  const out = (value, code = 0) => ({ code, stdout: JSON.stringify(value) });

  const reference = (id) => {
    const issue = issues.find((value) => value.node_id === id);

    return {
      id,
      number: issue?.number ?? 999,
      repository: { nameWithOwner: manifest.repository },
    };
  };

  const run = async (_binary, args) => {
    if (args[0] === "-C") return { code: 1 };
    if (args[0] !== "api") throw Error(`unexpected ${args}`);
    if (args[1] === "graphql") {
      const query =
        args.find((arg) => arg.startsWith("query="))?.slice(6) ?? "";

      const field = (name) =>
        args.find((arg) => arg.startsWith(`${name}=`))?.slice(name.length + 1);

      if (query.includes("viewerPermission"))
        return out({ data: { repository: { viewerPermission: "WRITE" } } });
      if (query.startsWith("query($id:")) {
        const id = field("id"),
          node = graph.get(id);
        if (!node) return out({ data: { node: null } });

        const nodes = (set) => ({
          totalCount: set.size,
          nodes: [...set].map(reference),
        });

        return out({
          data: {
            node: {
              ...reference(id),
              parent: node.parent ? reference(node.parent) : null,
              subIssues: nodes(node.children),
              blockedBy: nodes(node.blockers),
            },
          },
        });
      }
      const issueId = field("issueId");
      if (query.includes("addSubIssue")) {
        const subIssueId = field("subIssueId");
        graph.get(issueId).children.add(subIssueId);
        graph.get(subIssueId).parent = issueId;
        mutations.push("parent");
        if (fault === "lost-parent") {
          fault = null;

          return { code: 2, signal: "SIGTERM" };
        }

        return out({
          data: {
            addSubIssue: {
              issue: reference(issueId),
              subIssue: reference(subIssueId),
            },
          },
        });
      }
      if (query.includes("addBlockedBy")) {
        graph.get(issueId).blockers.add(field("blockingIssueId"));
        mutations.push("blocker");
        if (fault === "fail-blocker") {
          fault = null;

          return { code: 2, signal: "SIGTERM" };
        }

        return out({ data: { addBlockedBy: { issue: reference(issueId) } } });
      }
    }
    if (args[1] === "user") return out({ login: "publisher" });
    if (args[1] === "--method" && args[2] === "DELETE") {
      const number = Number(args[3].match(/issues\/(\d+)/u)?.[1]);
      mutations.push(`delete:${number}`);
      if (fault === `delete:${number}`) {
        fault = null;

        return { code: 500 };
      }
      const issue = issues.find((value) => value.number === number);
      issue.labels = issue.labels.filter(
        (label) => label.name !== "foreman: hold",
      );

      return out([]);
    }
    if (args[1]?.includes("/events?")) {
      const number = Number(args[1].match(/issues\/(\d+)/u)?.[1]);

      return out(events.get(number) ?? []);
    }
    const number = Number(args[1]?.match(/issues\/(\d+)/u)?.[1]);
    const issue = issues.find((value) => value.number === number);

    return issue ? out(issue) : { code: 404 };
  };

  const preflight = async (input, current) => {
    const live = {
      status: "ok",
      baseline: [],
      closed: [],
      base: {
        labels: ["foreman: hold"],
        milestones: [{ title: manifest.milestones[0].title, state: "OPEN" }],
        issues: issues.map((issue) => ({
          number: issue.number,
          title: issue.title,
          body: issue.body,
          labels: issue.labels.map((label) => label.name),
        })),
      },
    };
    const filtered = await filterOwnedLive(live, input, current, "gh", run);
    if (filtered.status !== "ok") return { code: 1, report: filtered };

    return {
      code: 0,
      report: {
        status: "ok",
        facts: {
          ...facts,
          milestones: { [manifest.milestones[0].title]: "OPEN" },
        },
      },
      live: filtered,
    };
  };

  const call = (mode) =>
    publishBatch({
      mode,
      values,
      preflight,
      run,
      liveRead: async () => ({ status: "ok", baseline: lint }),
      clock: () => new Date("2026-09-30T00:00:00Z"),
    });

  return {
    manifest,
    issues,
    graph,
    mutations,
    events,
    state,
    call,
    receipt: () =>
      JSON.parse(readFileSync(join(state, "receipt.json"), "utf8")),
    setFault: (value) => {
      fault = value;
    },
    setLint: (value) => {
      lint = value;
    },
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

test("partial native mutations recover from read-back without duplicate edges", async () => {
  const h = await harness();
  try {
    h.setFault("lost-parent");
    assert.equal((await h.call("verify")).code, 4);
    assert.equal((await h.call("verify")).code, 0);
    assert.equal(
      h.mutations.filter((value) => value === "parent").length,
      h.manifest.items.length - 1,
    );
    assert.equal(h.receipt().items.release.state, "verified");
  } finally {
    h.cleanup();
  }
});

test("unexpected edge and partial blocker creation keep every hold", async () => {
  const h = await harness();
  try {
    h.graph.get("I_102").blockers.add("I_999");
    assert.equal((await h.call("verify")).code, 1);
    assert.equal(h.mutations.length, 0);
    h.graph.get("I_102").blockers.delete("I_999");
    h.setFault("fail-blocker");
    assert.equal((await h.call("verify")).code, 4);
    assert.equal((await h.call("verify")).code, 0);
    assert.equal(h.mutations.filter((value) => value === "blocker").length, 3);
    assert.ok(
      h.issues.every((issue) =>
        issue.labels.some((label) => label.name === "foreman: hold"),
      ),
    );
  } finally {
    h.cleanup();
  }
});

test("an explicit existing blocker is attached without editing that issue", async () => {
  const web = JSON.parse(
    readFileSync(
      join(root, "docs/contracts/examples/web-b2b/manifest.json"),
      "utf8",
    ),
  );
  const h = await harness(() => {}, web);
  try {
    h.issues.push({
      number: 42,
      node_id: "I_42",
      state: "closed",
      title: "External prerequisite",
      body: "External work",
      labels: [],
      type: { name: "Task" },
      milestone: null,
    });
    assert.equal((await h.call("verify")).code, 0);
    assert.ok(
      h.graph.get(`I_${100 + web.items.length - 1}`).blockers.has("I_42"),
    );
    assert.equal(h.issues.at(-1).body, "External work");
  } finally {
    h.cleanup();
  }
});

test("lint error outside batch after attachment leaves every item held", async () => {
  const h = await harness();
  try {
    h.setLint([{ severity: "error", rule: "unrelated", subject: "#999" }]);
    assert.equal((await h.call("verify")).code, 4);
    assert.ok(
      h.issues.every((issue) =>
        issue.labels.some((label) => label.name === "foreman: hold"),
      ),
    );
    assert.equal((await h.call("release")).code, 1);
    h.setLint([]);
    assert.equal((await h.call("verify")).code, 0);
  } finally {
    h.cleanup();
  }
});

test("full-repository lint, stale content and changed gates stop release before deletes", async () => {
  for (const change of ["lint", "content", "gate"]) {
    const h = await harness();
    try {
      assert.equal((await h.call("verify")).code, 0);
      if (change === "lint")
        h.setLint([{ severity: "error", rule: "unrelated", subject: "#999" }]);
      if (change === "content") h.issues[1].title += " human edit";
      if (change === "gate")
        h.issues[2].labels.push({ name: "needs: approval" });
      assert.notEqual((await h.call("release")).code, 0);
      assert.equal(
        h.mutations.filter((value) => value.startsWith("delete:")).length,
        0,
      );
    } finally {
      h.cleanup();
    }
  }
});

test("human-toggled hold is refused and intentional hold remains", async () => {
  const h = await harness((manifest) =>
    manifest.items[0].labels.push("foreman: hold"),
  );
  try {
    assert.equal((await h.call("verify")).code, 0);
    h.events.get(101).push({
      event: "unlabeled",
      label: { name: "foreman: hold" },
      actor: { login: "person" },
    });
    assert.notEqual((await h.call("release")).code, 0);
    assert.equal(
      h.mutations.filter((value) => value.startsWith("delete:")).length,
      0,
    );
    h.events.get(101).pop();
    assert.equal((await h.call("release")).code, 0);
    assert.ok(
      h.issues[0].labels.some((label) => label.name === "foreman: hold"),
    );
    assert.ok(h.mutations.every((value) => value !== "delete:100"));
  } finally {
    h.cleanup();
  }
});

test("partial release resumes; released Foreman edits are tolerated, missing unrecorded hold is refused", async () => {
  const h = await harness();
  try {
    assert.equal((await h.call("release")).code, 1);
    assert.equal(h.mutations.length, 0);
    assert.equal((await h.call("verify")).code, 0);
    h.setFault("delete:101");
    assert.equal((await h.call("release")).code, 4);
    assert.equal(h.receipt().items.release.state, "released");
    h.issues[0].body += "\n\nForeman section";
    h.issues[0].labels.push({ name: "spec: changed" });
    assert.equal((await h.call("release")).code, 0);
    assert.ok(
      h.mutations.filter((value) => value === "delete:100").length === 1,
    );
  } finally {
    h.cleanup();
  }
  const other = await harness();
  try {
    assert.equal((await other.call("verify")).code, 0);
    other.issues[0].labels = other.issues[0].labels.filter(
      (label) => label.name !== "foreman: hold",
    );
    assert.notEqual((await other.call("release")).code, 0);
    assert.equal(
      other.mutations.filter((value) => value.startsWith("delete:")).length,
      0,
    );
  } finally {
    other.cleanup();
  }
});

test("fake CLI runs preview, apply, verify and release end to end", async () => {
  const h = await harness();
  try {
    rmSync(h.state, { recursive: true });
    const github = join(resolve(h.state, ".."), "github.json"),
      log = join(resolve(h.state, ".."), "commands.jsonl");
    writeFileSync(github, JSON.stringify({ issues: [], milestones: [] }));
    const packageDir = join(resolve(h.state, ".."), "publish-backlog");
    execFileSync("cp", [
      "-R",
      join(root, "skills/publish-backlog"),
      packageDir,
    ]);
    const entry = join(packageDir, "scripts/publish-backlog.mjs");
    const base = [
      entry,
      "--manifest",
      join(resolve(h.state, ".."), "manifest.json"),
      "--planning-home",
      join(root, "docs/contracts/examples"),
      "--repository",
      source.repository,
      "--foreman",
      join(root, "tests/publish-backlog/fixtures/fake-foreman.mjs"),
      "--gh",
      join(root, "tests/publish-backlog/fixtures/fake-gh.mjs"),
      "--json",
    ];
    const env = {
      ...process.env,
      FAKE_GH_STATE: github,
      FAKE_COMMAND_LOG: log,
      FAKE_FOREMAN_SNAPSHOT: join(
        root,
        "tests/publish-backlog/fixtures/live-snapshot.json",
      ),
    };

    const execute = (action, extra = []) =>
      spawnSync(
        process.execPath,
        [base[0], action, ...base.slice(1), ...extra],
        { encoding: "utf8", env },
      );

    const preview = execute("preview");
    assert.equal(preview.status, 0, preview.stdout || preview.stderr);
    writeFileSync(
      join(resolve(h.state, ".."), "reviewed.json"),
      preview.stdout,
    );
    const applied = execute("apply", [
      "--reviewed",
      join(resolve(h.state, ".."), "reviewed.json"),
      "--state-dir",
      h.state,
    ]);
    assert.equal(applied.status, 0, applied.stdout || applied.stderr);
    assert.equal(JSON.parse(applied.stdout).status, "held");
    env.FAKE_FOREMAN_VERSION = "0.62.0";
    const stale = execute("verify", [
      "--reviewed",
      join(resolve(h.state, ".."), "reviewed.json"),
      "--state-dir",
      h.state,
    ]);
    assert.equal(stale.status, 1, stale.stdout || stale.stderr);
    assert.equal(JSON.parse(stale.stdout).status, "stale");
    const refreshed = execute("preview", ["--state-dir", h.state]);
    assert.equal(refreshed.status, 0, refreshed.stdout || refreshed.stderr);
    assert.deepEqual(JSON.parse(refreshed.stdout).facts.marker_collisions, []);
    writeFileSync(
      join(resolve(h.state, ".."), "reviewed.json"),
      refreshed.stdout,
    );
    for (const [action, status] of [
      ["verify", "verified"],
      ["release", "released"],
    ]) {
      const execution = execute(action, [
        "--reviewed",
        join(resolve(h.state, ".."), "reviewed.json"),
        "--state-dir",
        h.state,
      ]);
      assert.equal(execution.status, 0, execution.stdout || execution.stderr);
      assert.equal(JSON.parse(execution.stdout).status, status);
    }
    const plain = spawnSync(
      process.execPath,
      [
        base[0],
        "verify",
        ...base.slice(1).filter((value) => value !== "--json"),
        "--reviewed",
        join(resolve(h.state, ".."), "reviewed.json"),
        "--state-dir",
        h.state,
      ],
      { encoding: "utf8", env },
    );
    assert.equal(plain.status, 0, plain.stdout || plain.stderr);
    assert.match(plain.stdout, /release: released #100/u);
    assert.doesNotMatch(plain.stdout, /undefined/u);

    const mutationCount = () =>
      readFileSync(log, "utf8")
        .trim()
        .split("\n")
        .map(JSON.parse)
        .filter(
          (command) =>
            command.args.includes("--method") ||
            command.args.some(
              (arg) =>
                String(arg).includes("addSubIssue") ||
                String(arg).includes("addBlockedBy"),
            ),
        ).length;

    const beforeRetry = mutationCount();
    const appliedAgain = execute("apply", [
      "--reviewed",
      join(resolve(h.state, ".."), "reviewed.json"),
      "--state-dir",
      h.state,
    ]);
    assert.equal(
      appliedAgain.status,
      0,
      appliedAgain.stdout || appliedAgain.stderr,
    );
    assert.ok(
      Object.values(JSON.parse(appliedAgain.stdout).items).every(
        (item) => item.state === "released",
      ),
    );
    assert.equal(mutationCount(), beforeRetry);
    const state = JSON.parse(readFileSync(github, "utf8"));
    assert.ok(
      state.issues.every(
        (issue) =>
          !issue.labels.some((label) => label.name === "foreman: hold"),
      ),
    );
    const commands = readFileSync(log, "utf8")
      .trim()
      .split("\n")
      .map(JSON.parse);
    assert.ok(
      commands.some((command) =>
        command.args.some((arg) => String(arg).includes("addSubIssue")),
      ),
    );
    assert.equal(
      commands.filter((command) => command.args.includes("DELETE")).length,
      source.items.length,
    );
  } finally {
    h.cleanup();
  }
});
