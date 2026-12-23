import assert from "node:assert/strict";
import { test } from "node:test";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { MAINTAINER } from "../scripts/macos-e2e/loopback/identities.ts";
import { GithubHarness } from "./support/fake-github.ts";

const ascending = (a: number, b: number) => a - b;

test("`since` lists what changed later, also when it is older", async (t) => {
  let clock = "2026-01-01T00:00:00Z";
  const github = await GithubHarness.start(t, { now: () => new Date(clock) });
  const { issues, pulls } = github.github.product;
  const [stale, revived] = ["Stale", "Revived"].map((title) =>
    issues.create(
      { title, body: "", labels: [], milestone: null, type: null },
      MAINTAINER,
    ),
  );
  assert.ok(stale && revived);
  const stalePull = await github.openPull("lane/stale", { "a.txt": "1\n" });
  const revivedPull = await github.openPull("lane/revived", { "b.txt": "1\n" });
  clock = "2026-01-03T00:00:00Z";
  issues.update(revived.number, { title: "Changed" }, MAINTAINER);
  pulls.comment(revivedPull.number, "Changed", MAINTAINER);

  const since = async (from: string) => {
    const query = `state=all&per_page=100&since=${encodeURIComponent(from)}`;
    const path = `/repos/${FIXTURE_REPO}/issues?${query}`;
    const { status, list } = await github.rest("control_plane_token", [
      "GET",
      path,
    ]);

    return {
      status,
      numbers: list.map(({ number }) => Number(number)).sort(ascending),
    };
  };

  const changed = [revived.number, revivedPull.number].sort(ascending);
  for (const from of [
    "2026-01-02T00:00:00Z",
    "2026-01-03T00:00:00.000Z",
    "2026-01-03T01:00:00+01:00",
  ])
    assert.deepEqual((await since(from)).numbers, changed, from);
  assert.deepEqual(
    (await since("2026-01-01T00:00:00Z")).numbers,
    [stale.number, stalePull.number, ...changed].sort(ascending),
  );
  assert.deepEqual((await since("2026-01-03T00:00:01Z")).numbers, []);
  assert.equal((await since("yesterday")).status, 422);
});

test("a refused check update changes nothing, and an accepted one keeps its history", async (t) => {
  const github = await GithubHarness.start(t);
  const { checks } = github.github.product;
  const { body } = await github.api("reviewer_token", ["POST", "check-runs"], {
    name: "Pair review",
    head_sha: github.main,
    status: "in_progress",
  });
  const path = `/repos/${FIXTURE_REPO}/check-runs/${String(body.id)}`;

  const patch = async (change: object) =>
    (await github.rest("reviewer_token", ["PATCH", path], { body: change }))
      .status;

  const before = structuredClone(checks.all(github.main));
  for (const refused of [
    { conclusion: "invented", output: { title: "Leaked" } },
    { status: "completed", external_id: "leaked" },
  ])
    assert.equal(await patch(refused), 422);
  assert.deepEqual(checks.all(github.main), before);
  assert.equal(await patch({ conclusion: "success" }), 200);
  assert.equal(await patch({ conclusion: "action_required" }), 200);
  assert.deepEqual(
    checks.history(github.main).map(({ conclusion }) => conclusion),
    [null, "success", "action_required"],
  );
  assert.deepEqual(
    checks.all(github.main).map(({ conclusion }) => conclusion),
    ["action_required"],
  );
});

test("a comment needs a body", async (t) => {
  const github = await GithubHarness.start(t);
  const { number } = await github.openPull("lane/quiet", { "a.txt": "1\n" });
  const path = `/repos/${FIXTURE_REPO}/issues/${String(number)}/comments`;
  for (const body of [{}, { body: "" }, { body: " \n" }, { body: 7 }]) {
    const reply = await github.rest("lane_token", ["POST", path], { body });
    assert.equal(reply.status, 422, JSON.stringify(body));
  }
  assert.deepEqual(github.github.product.pulls.get(number).comments, []);
});
