import assert from "node:assert/strict";
import { test } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { rows, text, type Fields } from "../scripts/packaging/json-fields.ts";
import { mirrorBuildTitle } from "../scripts/mirror-ci-poll.ts";
import { releaseStatus, type ReleaseState } from "../scripts/release-status.ts";
import {
  candidateRecord,
  draftRecord,
  FakePipeline,
  githubRelease,
  IDS,
  job,
  minute,
  publisher,
  run,
  stageOf,
  status,
  statusHost,
  TAG,
  targets,
  VIEWER_RUN,
} from "./support/release-pipeline.ts";
import { httpError } from "./support/release-state-ref.ts";

type Phase = ConstructorParameters<typeof FakePipeline>[0];
type Change = (fake: FakePipeline) => unknown;

const unchanged: Change = () => {};

const refuse = (code: number) => () => {
  throw httpError("Refused", code);
};

const later =
  (value: number, change: Change): Change =>
  (fake) => {
    change(fake);
    fake.now = minute(value);
  };

const repaired =
  (updated: number, conclusion: "failure" | null): Change =>
  (fake) => {
    const repair = publisher("release-binaries", 150);
    fake.candidate({ publisher: { ...repair, event: "workflow_dispatch" } });
    fake.runs["release-binaries.yml"] = [
      run(150, [5, updated], { conclusion }),
    ];
    fake.now = minute(40);
  };

const inProgress: [string, Phase, Change][] = [
  ["ready draft", "draft", unchanged],
  ["build", "building", unchanged],
  ["unstarted verification", "published", later(13, unchanged)],
  ["running verification", "verifying", unchanged],
  ["awaited promotion", "verifying", (f) => f.verified("success")],
  ["queued promotion", "promoting", unchanged],
  ["publisher beside a failed dispatch", "draft", (f) => f.failBeside()],
  ["active repair of a hold", "published", repaired(13, null)],
  [
    "pending draft",
    "draft",
    (f) => f.records.set(`drafts/${TAG}.json`, draftRecord("draft_pending")),
  ],
  [
    "release published before its candidate record",
    "building",
    (f) => {
      f.publishPending();
      f.releases[0] = githubRelease(TAG, { prerelease: true });
    },
  ],
  [
    "repair build after a failed run",
    "building",
    (f) => {
      f.failRelease("release-binaries / mirror-build");
      f.runs["build-binaries.yml"] = [
        run(201, [15, 16], { display_title: mirrorBuildTitle(TAG) }),
      ];
    },
  ],
  [
    "repair publication after a failed run",
    "building",
    (f) => {
      f.failRelease("release-binaries / publish");
      f.built("success");
      f.runs["release-binaries.yml"] = [run(150, [15, 16])];
      f.publishPending({ publisher: publisher("release-binaries", 150) });
    },
  ],
];

const held: [string, Phase, Change][] = [
  ["verification never started", "published", unchanged],
  ["failed verification", "verifying", (f) => f.verified("failure")],
  ["cancelled verification", "verifying", (f) => f.verified("cancelled")],
  ["nobody promoted", "verifying", later(31, (f) => f.verified("success"))],
  ["no state records", "published", (f) => f.records.clear()],
];

const failed: [string, Phase, Change][] = [
  ["release job", "draft", (f) => f.failRelease("release")],
  ["public build", "building", (f) => f.built("failure")],
  ["dispatch", "published", (f) => f.failRelease("dispatch-verification")],
  ["promotion", "promoting", (f) => f.promoting("failure")],
  ["repair dispatch", "published", repaired(13, "failure")],
  ["abandoned", "draft", later(60, (f) => (f.runs = {}))],
];

const promoted: [string, Phase, Change][] = [
  ["live run", "promoted", unchanged],
  ["exemption", "promoted", (f) => f.promoted("exemption")],
  ["no state records", "promoted", (f) => f.records.clear()],
  ["expired runs", "promoted", (f) => (f.runs = {})],
];

const bypass: Change = (fake) => fake.candidate({ status: "bypassed_latest" });

test("the state follows the furthest hop a release reached", async () => {
  for (const [expected, exit, cases] of [
    ["in_progress", 0, inProgress],
    ["held", 1, held],
    ["failed", 1, failed],
    ["promoted", 0, promoted],
    ["bypassed", 0, [["gate off", "published", bypass]]],
  ] as const)
    for (const [name, phase, change] of cases) {
      const fake = new FakePipeline(phase);
      change(fake);
      const { code, json, err } = await status(fake);
      assert.deepEqual([json.state, code, err], [expected, exit, []], name);
      if (expected === "held")
        assert.deepEqual(json.held_prereleases, [TAG], name);
    }
});

test("a promoted release links and times every stage", async () => {
  const { json } = await status(new FakePipeline("promoted"));
  const github = "https://github.com/vulcancodehq";
  assert.deepEqual(
    rows(json, "stages").map(({ name, status: state, url, duration_ms }) => [
      name,
      state,
      url,
      duration_ms,
    ]),
    [
      ["release", "success", `${github}/foreman/actions/runs/100`, 60_000],
      [
        "build-binaries",
        "success",
        `${github}/foreman-public/actions/runs/200`,
        480_000,
      ],
      ["publish", "success", `${github}/foreman/releases/tag/${TAG}`, 120_000],
      [
        "verify-candidate",
        "success",
        `${github}/foreman-sandbox/actions/runs/300`,
        480_000,
      ],
      [
        "promote-release",
        "success",
        `${github}/foreman/actions/runs/400`,
        60_000,
      ],
      ["artifacts", "success", json.artifacts_url, null],
    ],
  );
  assert.equal(
    json.artifacts_url,
    `https://foreman-artifacts.vulcancode.dev/runs/${VIEWER_RUN}`,
  );
  assert.deepEqual(
    [json.latest_tag, json.held_prereleases, json.updated_at],
    [TAG, [], new Date(minute(22)).toISOString()],
  );
});

const localJobs: Change = (fake) => {
  fake.jobs[IDS.release] = targets("success", "release-binaries / ");
};

const localProvenance: Change = (fake) => {
  localJobs(fake);
  const { workflow, run_id, run_attempt } = publisher();
  const mode = "local_fallback";
  fake.candidate({
    build_provenance: { mode, workflow, run_id, run_attempt },
  });
};

const twoTargets: Change = (fake) => {
  fake.jobs[IDS.build] = targets("success").with(0, job("build (other)"));
};

test("stage details report assets, targets, exemptions and bypasses", async () => {
  const cases: [Phase, Change, string, RegExp][] = [
    ["published", unchanged, "publish", /11\/11 assets, held prerelease/],
    ["promoted", unchanged, "promote-release", /latest.*live_run/],
    ["published", bypass, "verify-candidate", /bypassed/],
    ["building", twoTargets, "build-binaries", /2\/3 targets/],
    ["building", localJobs, "build-binaries", /3\/3 .*local fallback/],
    ["published", localProvenance, "build-binaries", /3\/3 .*local fallback/],
    [
      "promoted",
      (f) => f.promoted("exemption"),
      "verify-candidate",
      /exemption.*tier-3: skipped/,
    ],
  ];
  for (const [phase, change, name, detail] of cases) {
    const fake = new FakePipeline(phase);
    change(fake);
    const { json } = await status(fake);
    assert.match(text(stageOf(json, name), "detail"), detail);
  }
});

const localBuild =
  (jobs: Fields[], found = true): Change =>
  (fake) => {
    const { workflow, run_id, run_attempt } = publisher("release", 160);
    const mode = "local_fallback";
    fake.publishPending({
      build_provenance: { mode, workflow, run_id, run_attempt },
    });
    fake.runs["ci.yml"] = found ? [run(160, [2, 10])] : [];
    fake.jobs[160] = jobs;
  };

const skippedPublish: Change = (fake) => {
  fake.failRelease("release-binaries / mirror-build");
  fake.jobs[IDS.release]?.push(job("release-binaries / publish", "skipped"));
  fake.built("failure");
};

test("a stage reports its own jobs, not those of other stages", async () => {
  const [first = {}, second = {}, third = {}] = targets("success");
  const mixed = [
    { ...first, conclusion: "skipped" },
    { ...second, conclusion: "failure" },
    third,
  ];
  for (const [change, name, expected] of [
    [localBuild([], false), "build-binaries", "waiting"],
    [localBuild([]), "build-binaries", "in_progress"],
    [localBuild([first, second]), "build-binaries", "in_progress"],
    [localBuild([first, second, third]), "build-binaries", "success"],
    [localBuild(mixed), "build-binaries", "failed"],
    [skippedPublish, "publish", "skipped"],
  ] as const) {
    const fake = new FakePipeline("building");
    change(fake);
    const { json } = await status(fake);
    assert.equal(stageOf(json, name).status, expected);
  }
});

test("an unrecorded build is matched by its tag, not by its place on main", async () => {
  const own = { display_title: mirrorBuildTitle(TAG) };
  const other = { display_title: mirrorBuildTitle("v1.2.30") };
  const legacy = { head_branch: TAG, display_title: "chore(mirror): release" };
  for (const [name, runs, expected] of [
    ["only another tag on main", [run(202, [3, 4], other)], null],
    [
      "below another tag",
      [run(202, [3, 4], other), run(201, [2, 3], own)],
      201,
    ],
    ["newest of a repair", [run(203, [3, 4], own), run(201, [2, 3], own)], 203],
    ["tag ref", [run(202, [3, 4], other), run(204, [2, 3], legacy)], 204],
  ] as const) {
    const fake = new FakePipeline("building");
    fake.runs["build-binaries.yml"] = [...runs];
    const { json } = await status(fake);
    const url =
      expected &&
      `https://github.com/vulcancodehq/foreman-public/actions/runs/${expected}`;
    assert.equal(stageOf(json, "build-binaries").url, url, name);
  }
});

test("only holds that latest has not superseded are reported and selected", async () => {
  for (const [latest, state, args, held] of [
    ["v1.2.2", "promoted", [], [TAG]],
    ["v1.2.10", "bypassed_latest", [], []],
    ["v1.10.0", null, [], []],
    ["v1.10.0", "promoted", [TAG], [TAG]],
    ["v1.10.0", "held_prerelease", [], ["v1.10.0", TAG]],
  ] as const) {
    const fake = new FakePipeline("published");
    fake.latest = latest;
    fake.releases[1] = githubRelease(latest, { id: 6 });
    const record = state && candidateRecord(state, latest);
    if (record) fake.records.set(`candidates/${latest}.json`, record);
    const { code, json } = await status(fake, [...args]);
    const actual = [json.tag, json.held_prereleases, code];
    assert.deepEqual(actual, [held[0] ?? latest, held, held.length ? 1 : 0]);
  }
});

test("usage errors exit 2 before any GitHub read", async () => {
  const numbers = ["0", "-1", "1.5", "x", "", "1e3", "99999999999"];
  for (const args of [
    ["--unknown"],
    [TAG, TAG],
    ["1.2.3"],
    ["v1.2.3-rc.1"],
    ...numbers.map((value) => [`--interval-ms=${value}`]),
    ...numbers.map((value) => [`--timeout-ms=${value}`]),
  ]) {
    const fake = new FakePipeline("promoted");
    assert.equal((await status(fake, args)).code, 2, args.join(" "));
    assert.deepEqual(fake.calls, [], args.join(" "));
  }
});

test("a refused, malformed or partial GitHub answer exits 2", async () => {
  const releaseRuns =
    "foreman/actions/workflows/release.yml/runs?per_page=100&branch=main";
  const answers: [string, () => unknown][] = [
    ["foreman/git/ref/foreman/release-state", refuse(401)],
    ["foreman/git/ref/foreman/release-state", refuse(500)],
    ["foreman/releases/latest", refuse(403)],
    ["foreman/releases/latest", () => "not json"],
    ["foreman-sandbox/actions/runs/300", refuse(403)],
    [releaseRuns, refuse(404)],
    [releaseRuns, () => ({ workflow_runs: [{ id: "1" }] })],
    [
      "foreman-public/actions/runs/200/jobs?per_page=100",
      () => ({ total_count: 101, jobs: [] }),
    ],
  ];
  for (const [endpoint, answer] of answers) {
    const fake = new FakePipeline("promoted");
    fake.answers.set(endpoint, answer);
    const { code, err } = await status(fake);
    assert.deepEqual([code, err.length], [2, 1], endpoint);
  }
  const fake = new FakePipeline("promoted");
  fake.truncated = true;
  assert.equal((await status(fake)).code, 2);
});

test("an unresolvable release exits 2", async () => {
  const empty = new FakePipeline("dispatched");
  Object.assign(empty, { runs: {}, releases: [], latest: null });
  for (const [fake, args] of [
    [new FakePipeline("promoted"), ["v9.9.9"]],
    [new FakePipeline("dispatched"), []],
    [empty, []],
  ] as const)
    assert.equal((await status(fake, [...args])).code, 2);
});

test("watching prints each change and stops at a terminal state", async () => {
  const fake = new FakePipeline("draft");
  const steps: (() => void)[] = [
    () => {},
    () => fake.building(),
    () => fake.published(),
    () => fake.verifying(),
    () => fake.promoting(),
    () => fake.promoted(),
  ];
  fake.now = minute(12);
  const { host, out, sleeps } = statusHost(fake, (tick) => steps[tick - 1]?.());
  assert.equal(await releaseStatus(["--watch"], host), 0);
  assert.deepEqual(
    sleeps,
    steps.map(() => 15_000),
  );
  assert.equal(out.length, steps.length);
  assert.match(out.at(-1) ?? "", /v1\.2\.3: promoted/);
});

test("watching as JSON prints one document at the end, on a hold, a failure or a timeout", async () => {
  const cases: [Change, number, ReleaseState][] = [
    [(f) => f.promoted(), 0, "promoted"],
    [(f) => f.verified("failure"), 1, "held"],
    [(f) => f.promoting("failure"), 1, "failed"],
    [unchanged, 2, "in_progress"],
  ];
  for (const [change, expected, state] of cases) {
    const fake = new FakePipeline("verifying");
    const { host, out, err, sleeps } = statusHost(fake, (tick) => {
      if (tick === 2) change(fake);
    });
    const args = [TAG, "--watch", "--json", "--interval-ms", "4000"];
    const code = await releaseStatus([...args, "--timeout-ms", "10000"], host);
    assert.equal(code, expected);
    assert.equal(out.length, 1);
    assert.equal(jsonRecord(JSON.parse(out[0] ?? "")).state, state);
    assert.equal(err.length, code === 2 ? 1 : 0);
    if (code === 2) assert.deepEqual(sleeps, [4000, 4000, 2000]);
  }
});

test("watching stops with 2 when GitHub fails between polls", async () => {
  const fake = new FakePipeline("verifying");
  const { host, out, err, sleeps } = statusHost(fake, () =>
    fake.answers.set("foreman/releases/latest", refuse(502)),
  );
  assert.equal(await releaseStatus([TAG, "--watch", "--json"], host), 2);
  assert.deepEqual([out, err.length, sleeps.length], [[], 1, 1]);
});

test("a watch that wakes after its deadline does not poll again", async () => {
  const fake = new FakePipeline("verifying");
  let calls = 0;
  const { host, out, err } = statusHost(fake, () => {
    fake.now += 1000;
    fake.promoted();
    calls = fake.calls.length;
  });
  const args = [TAG, "--watch", "--json", "--timeout-ms", "100"];
  assert.equal(await releaseStatus(args, host), 2);
  assert.equal(fake.calls.length, calls);
  assert.deepEqual([out.length, err.length], [1, 1]);
  assert.equal(jsonRecord(JSON.parse(out[0] ?? "")).state, "in_progress");
});
