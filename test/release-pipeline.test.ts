import assert from "node:assert/strict";
import { test } from "node:test";
import { text, type Fields } from "../scripts/packaging/json-fields.ts";
import {
  candidateRecord,
  draftRecord,
  FakePipeline,
  githubRelease,
  job,
  minute,
  publisher,
  requestId,
  run,
  stageOf,
  status,
  TAG,
  verifyRun,
} from "./support/release-pipeline.ts";

test("an omitted tag prefers active work, then holds, then the newest release", async () => {
  const resolved = async (fake: FakePipeline) => (await status(fake, [])).json;

  const fake = new FakePipeline("promoted");
  fake.records.set("drafts/v9.9.9.yaml", {});
  fake.records.set("candidates/v9.9.9.yaml", {});
  assert.equal((await resolved(fake)).tag, TAG);
  fake.records.clear();
  assert.equal((await resolved(fake)).tag, TAG);
  for (const tag of ["v1.2.3", "v1.10.0", "v1.9.0"])
    fake.records.set(
      `candidates/${tag}.json`,
      candidateRecord("bypassed_latest", tag),
    );
  assert.equal((await resolved(fake)).tag, "v1.10.0");
  fake.records.set(
    "candidates/v1.9.0.json",
    candidateRecord("held_prerelease", "v1.9.0"),
  );
  fake.releases.push(githubRelease("v1.9.0", { id: 9, prerelease: true }));
  const hold = await resolved(fake);
  assert.deepEqual([hold.tag, hold.held_prereleases], ["v1.9.0", ["v1.9.0"]]);
  fake.records.set("drafts/v1.8.0.json", draftRecord("draft_ready", "v1.8.0"));
  const drafted = await resolved(fake);
  assert.equal(drafted.tag, "v1.8.0");
  assert.deepEqual(drafted.held_prereleases, ["v1.9.0"]);
  fake.runs["release.yml"] = [run(150, [20, 21])];
  fake.records.set("candidates/v1.10.0.json", {
    ...candidateRecord("held_prerelease", "v1.10.0"),
    publisher: { ...publisher("release", 150), event: "workflow_dispatch" },
  });
  assert.equal((await resolved(fake)).tag, "v1.10.0");
});

test("a draft follows its recorded run and falls back to its commit", async () => {
  const fake = new FakePipeline("draft");
  fake.failBeside();
  const recorded = await status(fake);
  assert.match(text(stageOf(recorded.json, "release"), "url"), /100$/);
  fake.runs["release.yml"]?.pop();
  const { code, json } = await status(fake);
  assert.equal(code, 1);
  assert.match(text(stageOf(json, "release"), "url"), /101$/);
});

test("a release without a candidate record matches a run without a request", async () => {
  const fake = new FakePipeline("published");
  fake.records.clear();
  fake.runs["verify-candidate.yml"] = [
    run(303, [14, 15], { display_title: `Verify ${TAG}0 promote=true` }),
    run(302, [13, 14], { display_title: `Verify ${TAG} promote=true` }),
  ];
  const { json } = await status(fake);
  assert.match(text(stageOf(json, "verify-candidate"), "url"), /302$/);
});

test("verification and promotion runs of other requests and releases are ignored", async () => {
  const fake = new FakePipeline("published");
  fake.candidate({ request_id: requestId(2) });
  fake.verifying();
  fake.verified("failure");
  fake.now = minute(13);
  assert.equal((await status(fake)).json.state, "in_progress");
  fake.runs["verify-candidate.yml"]?.unshift(
    verifyRun(302, [30, 40], { tag: "v1.2.4", conclusion: "success" }),
    verifyRun(301, [14, 20], { request: requestId(2), conclusion: "success" }),
  );
  fake.jobs[301] = [job("evidence", "success", 19)];
  fake.runs["promote-release.yml"] = [
    run(402, [41, 42], { conclusion: "failure" }),
    run(399, [10, 11], { conclusion: "failure" }),
  ];
  fake.now = minute(45);
  const { json } = await status(fake);
  assert.equal(json.state, "held");
  assert.match(text(stageOf(json, "verify-candidate"), "url"), /301$/);
  assert.equal(stageOf(json, "promote-release").url, null);
});

const conclusion = "failure";
const laterPromotion = run(401, [31, 32], { conclusion });

const sibling = (times: readonly [number, number], done = true) =>
  run(301, times, {
    conclusion: done ? "success" : null,
    display_title: "Verify v1.2.4 promote=true",
  });

const own = run(400, [20, 21], { conclusion });
const dayLater = run(402, [1460, 1461], { conclusion });
const promotionCases: [string, Fields[], Fields[], string, number | null][] = [
  ["own failure and a day-later run", [], [dayLater, own], "failed", 400],
  ["only a day-later run", [], [dayLater], "held", null],
  [
    "just inside the margin",
    [],
    [run(400, [20.9, 21], { conclusion })],
    "failed",
    400,
  ],
  [
    "just outside the margin",
    [],
    [run(400, [21.1, 21.2], { conclusion })],
    "in_progress",
    null,
  ],
  [
    "sibling ending just before",
    [sibling([5, 18.5])],
    [own],
    "in_progress",
    null,
  ],
  ["sibling ending well before", [sibling([5, 17.5])], [own], "failed", 400],
  ["own failure", [], [run(400, [20, 21], { conclusion })], "failed", 400],
  ["later release", [sibling([22, 30])], [laterPromotion], "in_progress", null],
  [
    "own failure before a later release",
    [sibling([22, 30])],
    [laterPromotion, run(400, [20, 21], { conclusion })],
    "failed",
    400,
  ],
  [
    "overlapping release",
    [sibling([15, 21])],
    [run(401, [21, 21], { conclusion }), run(400, [20, 21])],
    "in_progress",
    null,
  ],
  [
    "earlier release still running",
    [sibling([5, 6], false)],
    [run(400, [20, 21], { conclusion })],
    "in_progress",
    null,
  ],
  [
    "two promotions",
    [],
    [run(401, [21, 21], { conclusion }), run(400, [20, 21])],
    "in_progress",
    null,
  ],
];

test("a promotion run is attributed only when no other release can own it", async () => {
  for (const [name, siblings, promotions, state, id] of promotionCases) {
    const fake = new FakePipeline("verifying");
    fake.verified("success");
    fake.runs["verify-candidate.yml"]?.unshift(...siblings);
    fake.runs["promote-release.yml"] = promotions;
    if (promotions.includes(dayLater)) fake.now = minute(1462);
    const { json } = await status(fake);
    const { url } = stageOf(json, "promote-release");
    const expected =
      id && `https://github.com/vulcancodehq/foreman/actions/runs/${id}`;
    assert.deepEqual([json.state, url], [state, expected], name);
  }
});
