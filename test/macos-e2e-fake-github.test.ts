import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import {
  EVIDENCE_REPO,
  FIXTURE_REPO,
} from "../scripts/macos-e2e/lib/fixture.ts";
import { MAINTAINER } from "../scripts/macos-e2e/loopback/identities.ts";
import { rows } from "../scripts/packaging/json-fields.ts";
import { CI, GithubHarness } from "./support/fake-github.ts";

const succeeds = async (reply: Promise<{ errors: unknown[] }>) =>
  assert.deepEqual((await reply).errors, []);

function watchChanges(harness: GithubHarness, number: number) {
  const { product, events } = harness.github;
  const pull = product.pulls.get(number);
  const seen: string[] = [];

  const lastTwo = () => events.slice(-2).map((e) => e.action ?? e.event);

  for (const key of ["autoMerge", "headSha", "mergedAt", "reviews"] as const) {
    let value: unknown = pull[key];
    Object.defineProperty(pull, key, {
      enumerable: true,
      get: () => value,
      set: (next: unknown) => {
        value = next;
        queueMicrotask(() => {
          seen.push(`${key}: ${lastTwo().join()}`);
        });
      },
    });
  }

  return seen;
}

test("a push names the missing branch or the stale head, as GitHub does", async (t) => {
  const github = await GithubHarness.start(t);
  const files = { "a.txt": "1\n" };
  const missing = await github.push("lane/one", github.main, files);
  assert.deepEqual(missing.data, { createCommitOnBranch: null });
  assert.equal(missing.errors[0]?.type, "NOT_FOUND");
  assert.match(String(missing.errors[0].message), /no ref found for/i);

  const { data } = await github.graphql(
    "lane_token",
    `query PushRepositoryId($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { id } }`,
    { owner: "acme", name: "foreman-e2e-fixture" },
  );
  const create = `mutation CreateBranch($input: CreateRefInput!) { createRef(input: $input) { ref { name } } }`;
  const input = {
    repositoryId: jsonRecord(data.repository).id,
    name: "refs/heads/lane/one",
    oid: github.main,
  };
  await succeeds(github.graphql("lane_token", create, { input }));
  const repeated = await github.graphql("lane_token", create, { input });
  assert.match(String(repeated.errors[0]?.message), /already exists/);

  const pushed = await github.push("lane/one", github.main, files);
  assert.deepEqual(pushed.errors, []);
  const { commit } = jsonRecord(pushed.data.createCommitOnBranch);
  const { product } = github.github;
  assert.equal(await product.branch("lane/one"), jsonRecord(commit).oid);
  const stale = await github.push("lane/one", github.main, { "a.txt": "2\n" });
  assert.equal(stale.errors[0]?.type, "STALE_DATA");
});

test("an armed pull request merges into the bare repository once its requirements hold", async (t) => {
  const github = await GithubHarness.start(t);
  const { product } = github.github;
  const issue = product.issues.create(
    { title: "Issue", body: "", labels: [], milestone: null, type: "Task" },
    MAINTAINER,
  );
  const { head, id, number } = await github.openPull(
    "lane/armed",
    { "a.txt": "armed\n" },
    `Closes #${String(issue.number)}`,
  );
  await succeeds(github.changePull("enablePullRequestAutoMerge", id, head));

  await github.review(number, head, "REQUEST_CHANGES");
  await github.passChecks(head);
  assert.equal((await github.pull(number)).mergeable_state, "blocked");
  await github.review(number, head, "APPROVE");

  const merged = await github.pull(number);
  const tip = await product.branch("main");
  assert.ok(tip !== null && tip !== github.main);
  assert.partialDeepStrictEqual(merged, {
    merged: true,
    state: "closed",
    merge_commit_sha: tip,
  });
  assert.deepEqual(await product.git.parents(tip), [github.main]);
  assert.equal(await product.git.treeOf(tip), await product.git.treeOf(head));
  assert.equal(issue.state, "closed");

  await github.github.webhooks.drain();
  assert.ok(github.received.every(({ signed }) => signed));
  const ids = github.received.map((delivery) => delivery.id);
  assert.equal(new Set(ids).size, ids.length);
  const seen = github.received.map(({ event, payload }) =>
    [event, payload.action ?? payload.ref].join(" "),
  );
  for (const expected of [
    "pull_request opened",
    "pull_request auto_merge_enabled",
    "check_run completed",
    "pull_request_review submitted",
    "pull_request closed",
    "push refs/heads/main",
    "issues closed",
  ])
    assert.ok(seen.includes(expected), expected);
});

test("a clean pull request refuses auto-merge and merges only at its expected head", async (t) => {
  const github = await GithubHarness.start(t);
  const { head, id, number } = await github.openPull("lane/clean", {
    "a.txt": "clean\n",
  });
  await github.review(number, head, "APPROVE");
  await github.passChecks(head);
  const seen = watchChanges(github, number);
  const reply = await github.changePull("enablePullRequestAutoMerge", id, head);
  assert.partialDeepStrictEqual(reply.errors[0], {
    type: "UNPROCESSABLE",
    path: ["enablePullRequestAutoMerge"],
    message: "Pull request Pull request is in clean status",
  });
  const moved = await github.changePull("mergePullRequest", id, github.main);
  assert.equal(moved.errors[0]?.type, "UNPROCESSABLE");
  await succeeds(github.changePull("mergePullRequest", id, head));
  assert.deepEqual(seen, ["mergedAt: closed,push", "autoMerge: closed,push"]);
  assert.notEqual(await github.github.product.branch("main"), github.main);
});

test("a new head needs a new approval, and auto-merge can be switched off", async (t) => {
  const github = await GithubHarness.start(t);
  const { product } = github.github;
  const { head, id, number } = await github.openPull("lane/moving", {
    "a.txt": "first\n",
  });
  const seen = watchChanges(github, number);
  await github.review(number, head, "APPROVE");
  await succeeds(github.changePull("enablePullRequestAutoMerge", id, head));
  await succeeds(github.push("lane/moving", head, { "a.txt": "second\n" }));
  const pull = product.pulls.get(number);
  assert.notEqual(pull.headSha, head);
  await github.passChecks(pull.headSha);
  assert.equal(pull.mergedAt, null);
  await succeeds(github.changePull("disablePullRequestAutoMerge", id));
  await github.review(number, pull.headSha, "APPROVE");
  assert.deepEqual(seen, [
    "reviews: opened,submitted",
    "autoMerge: submitted,auto_merge_enabled",
    "headSha: push,synchronize",
    "autoMerge: completed,auto_merge_disabled",
    "reviews: auto_merge_disabled,submitted",
  ]);
  assert.equal(pull.mergedAt, null);
  assert.equal((await product.pulls.mergeState(pull)).status, "CLEAN");
  assert.equal(
    await product.git.resolve(`refs/pull/${String(number)}/head`),
    pull.headSha,
  );
});

test("a merge makes Git report conflicts and leaves the stored base of other pull requests", async (t) => {
  const github = await GithubHarness.start(t);
  const winner = await github.openPull("lane/winner", { "a.txt": "winner\n" });
  const loser = await github.openPull("lane/loser", { "a.txt": "loser\n" });
  const disjoint = await github.openPull("lane/disjoint", { "b.txt": "b2\n" });
  await github.review(winner.number, winner.head, "APPROVE");
  await github.passChecks(winner.head);
  await succeeds(github.changePull("mergePullRequest", winner.id, winner.head));
  const main = String(await github.github.product.branch("main"));

  assert.partialDeepStrictEqual(await github.pull(loser.number), {
    mergeable: false,
    mergeable_state: "dirty",
  });
  const stale = await github.pull(disjoint.number);
  assert.equal(stale.mergeable, true);
  assert.equal(jsonRecord(stale.base).sha, github.main);
  const { body: compared } = await github.api("control_plane_token", [
    "GET",
    `compare/${main}...${disjoint.head}?per_page=1`,
  ]);
  assert.equal(compared.status, "diverged");
  assert.equal(jsonRecord(compared.merge_base_commit).sha, github.main);
  assert.deepEqual(
    rows(compared, "files").map(({ filename }) => filename),
    ["b.txt"],
  );

  await github.github.product.createBranch("base/other", main, MAINTAINER);
  const path = `pulls/${String(disjoint.number)}`;
  for (const base of ["base/other", "main"])
    await github.api("control_plane_token", ["PATCH", path], { base });
  const refreshed = await github.pull(disjoint.number);
  assert.equal(jsonRecord(refreshed.base).sha, main);
  assert.equal(jsonRecord(refreshed.head).sha, disjoint.head);
});

test("the open merge states match the REST answers", async (t) => {
  const github = await GithubHarness.start(t);
  const { head } = await github.openPull("lane/state", { "a.txt": "state\n" });
  const { data, errors } = await github.graphql(
    "control_plane_token",
    `query ForemanOpenPullMergeStates($owner: String!, $repo: String!, $page: Int!, $after: String) {
      repository(owner: $owner, name: $repo) { pullRequests(states: OPEN, first: $page, after: $after) {
        nodes { number headRefOid baseRefOid mergeStateStatus } pageInfo { endCursor hasNextPage } } } }`,
    { owner: "acme", repo: "foreman-e2e-fixture", page: 100, after: null },
  );
  assert.deepEqual(errors, []);
  const { pullRequests } = jsonRecord(data.repository);
  assert.partialDeepStrictEqual(pullRequests, {
    nodes: [
      {
        headRefOid: head,
        baseRefOid: github.main,
        mergeStateStatus: "BLOCKED",
      },
    ],
    pageInfo: { hasNextPage: false },
  });
});

test("issues keep their relations, holds and types across both APIs", async (t) => {
  const github = await GithubHarness.start(t);

  const create = async (title: string) =>
    (
      await github.api("control_plane_token", ["POST", "issues"], {
        title,
        body: "Body",
        labels: ["spec: ready"],
        type: "Task",
      })
    ).body;

  const [blocked, blocker] = [await create("Blocked"), await create("Blocker")];
  const relate = `mutation($issueId: ID!, $blockingIssueId: ID!) { addBlockedBy(input: { issueId: $issueId, blockingIssueId: $blockingIssueId }) { issue { id } } }`;
  const related = await github.graphql("control_plane_token", relate, {
    issueId: blocked.node_id,
    blockingIssueId: blocker.node_id,
  });
  assert.deepEqual(related.errors, []);
  const path = `issues/${String(blocked.number)}`;
  const { list } = await github.api("control_plane_token", [
    "GET",
    `${path}/dependencies/blocked_by?per_page=100&page=1`,
  ]);
  assert.deepEqual(
    list.map(({ number }) => number),
    [blocker.number],
  );

  await github.api("control_plane_token", ["POST", `${path}/labels`], {
    labels: ["foreman: hold"],
  });
  const ready = `${path}/labels/spec%3A%20ready`;
  await github.api("control_plane_token", ["DELETE", ready]);
  const { body } = await github.api("control_plane_token", ["PATCH", path], {
    state: "closed",
    state_reason: "not_planned",
  });
  assert.partialDeepStrictEqual(body, {
    state: "closed",
    state_reason: "not_planned",
    labels: [{ name: "foreman: hold" }],
    type: { name: "Task" },
  });
});

const PNG = Buffer.concat([
  Buffer.from("89504e470d0a1a0a", "hex"),
  Buffer.from([0, 255, 1, 254]),
]);

test("private evidence reads back byte for byte and refuses a rewritten branch", async (t) => {
  const github = await GithubHarness.start(t);
  const root = `/repos/${EVIDENCE_REPO}`;

  const write = async (path: string, body: object, method = "POST") => {
    const reply = await github.rest(
      "qa_evidence_token",
      [method, `${root}/${path}`],
      { body },
    );

    return { status: reply.status, sha: String(reply.body.sha) };
  };

  const meta = await github.rest("qa_evidence_token", ["GET", root]);
  assert.partialDeepStrictEqual(meta.body, {
    private: true,
    default_branch: "main",
  });
  const parent = String(await github.github.evidence.branch("main"));
  const blob = await write("git/blobs", {
    encoding: "base64",
    content: PNG.toString("base64"),
  });
  const tree = await write("git/trees", {
    base_tree: await github.github.evidence.git.treeOf(parent),
    tree: [{ path: "run/actual.png", mode: "100644", sha: blob.sha }],
  });
  const commit = await write("git/commits", {
    message: "Publish",
    tree: tree.sha,
    parents: [parent],
  });
  const ref = "git/refs/heads/main";
  const moved = await write(ref, { sha: commit.sha, force: false }, "PATCH");
  assert.equal(moved.status, 200);

  const read = (path: string, headers = {}) =>
    github.rest(
      "qa_evidence_read_token",
      ["GET", `${root}/contents/${path}?ref=${commit.sha}`],
      { headers },
    );

  assert.partialDeepStrictEqual((await read("run")).list, [
    { type: "file", path: "run/actual.png", sha: blob.sha, size: PNG.length },
  ]);
  const { body } = await read("run/actual.png");
  const contents = Buffer.from(String(body.content), "base64");

  const digest = (bytes: Buffer) =>
    createHash("sha256").update(bytes).digest("hex");

  assert.equal(digest(contents), digest(PNG));
  const raw = await read("run/actual.png", {
    accept: "application/vnd.github.raw+json",
  });
  assert.deepEqual(raw.bytes, PNG);
  const rewound = await write(ref, { sha: parent, force: false }, "PATCH");
  assert.equal(rewound.status, 422);
});

test("only a synthetic token with the right repository and permission is served", async (t) => {
  const github = await GithubHarness.start(t);
  const product = `/repos/${FIXTURE_REPO}`;
  for (const authorization of [
    null,
    "",
    `Bearer ghp_${"a1B2".repeat(9)}`,
    "Bearer foreman-e2e-unknown_token",
    "Basic Zm9yZW1hbg==",
  ]) {
    const reply = await github.rest("", ["GET", product], { authorization });
    assert.equal(reply.status, 401, String(authorization));
  }
  const blobs = `/repos/${EVIDENCE_REPO}/git/blobs`;
  const check = { name: CI, head_sha: github.main, status: "in_progress" };
  for (const [kind, method, path, body, status] of [
    ["lane_token", "POST", `${product}/check-runs`, check, 403],
    ["reviewer_token", "POST", `${product}/issues`, { title: "x" }, 403],
    ["qa_token", "PUT", `${product}/contents/x`, { content: "" }, 403],
    ["qa_evidence_read_token", "POST", blobs, { content: "" }, 403],
    ["qa_evidence_token", "GET", product, undefined, 404],
    ["control_plane_token", "GET", `/repos/${EVIDENCE_REPO}`, undefined, 404],
    ["control_plane_token", "GET", `${product}/unknown`, undefined, 404],
    ["control_plane_token", "DELETE", product, undefined, 404],
  ] as const) {
    const reply = await github.rest(kind, [method, path], { body });
    assert.equal(reply.status, status, `${kind} ${method} ${path}`);
  }
  const mutation = await github.graphql(
    "reviewer_token",
    `mutation($input: CreateRefInput!) { createRef(input: $input) { ref { name } } }`,
    { input: {} },
  );
  assert.equal(mutation.errors[0]?.type, "FORBIDDEN");
  assert.ok(!JSON.stringify(github.github.requests).includes("ghp_"));
  assert.equal(github.github.failure, undefined);
});

test("a GraphQL document with an unknown field or bad syntax returns no data", async (t) => {
  const github = await GithubHarness.start(t);
  for (const query of [
    `{ repository(owner: "acme", name: "foreman-e2e-fixture") { invented } }`,
    `{ repository(owner: "acme", name: "foreman-e2e-fixture") { id }`,
    `{ repository(owner: "acme", name: "foreman-e2e-fixture") }`,
    `{ a: viewer { login } }`,
  ]) {
    const { body } = await github.rest("lane_token", ["POST", "/graphql"], {
      body: { query },
    });
    assert.equal(body.data, undefined, query);
    assert.ok(Array.isArray(body.errors), query);
  }
  const { data, errors } = await github.graphql(
    "lane_token",
    `{ repository(owner: "acme", name: "foreman-e2e-fixture") { id issue(number: 9) { id } } }`,
  );
  assert.equal(jsonRecord(data.repository).issue, null);
  assert.partialDeepStrictEqual(errors, [
    { type: "NOT_FOUND", path: ["repository", "issue"] },
  ]);
});

test("lists paginate, idle connections outlive a 90-second pool and an unchanged ETag gives 304", async (t) => {
  const github = await GithubHarness.start(t);
  for (const title of ["1", "2", "3"])
    github.github.product.issues.create(
      { title, body: "", labels: [], milestone: null, type: null },
      MAINTAINER,
    );
  const first = `/repos/${FIXTURE_REPO}/issues?state=all&per_page=2&page=1`;
  const page = await github.rest("control_plane_token", ["GET", first]);
  assert.equal(page.list.length, 2);
  assert.equal(page.headers.get("keep-alive"), "timeout=120");
  const [, next = ""] =
    /<([^>]+)>; rel="next"/.exec(page.headers.get("link") ?? "") ?? [];
  const path = next.replace(github.github.origin, "");
  const rest = await github.rest("control_plane_token", ["GET", path]);
  assert.equal(rest.list.length, 1);
  assert.equal(rest.headers.get("link"), null);
  const etag = page.headers.get("etag") ?? "";
  const again = await github.rest("control_plane_token", ["GET", first], {
    headers: { "if-none-match": etag },
  });
  assert.equal(again.status, 304);
  assert.equal(again.bytes.length, 0);
});
