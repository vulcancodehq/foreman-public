import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { runMirrorCi } from "../scripts/mirror-ci.ts";
import { RELEASE_TARGETS } from "../scripts/packaging/native-release.ts";
import { verifyLocalMirror } from "./support/mirror-ci-git.ts";
import {
  annotatedSha,
  byGh,
  byGit,
  completed,
  fixture,
  releaseJobs,
  repo,
  sha,
  source,
  successfulJob,
  tag,
  tagRef,
  token,
  type Scenario,
} from "./support/mirror-ci.ts";

const ciOptions = [
  "sync-ci",
  "--startup-timeout-secs",
  "2",
  "--timeout-secs",
  "2",
  "--poll-interval-secs",
  "1",
];

test("sync-ci selects the push run or a new dispatch for the mirrored tree", async (t) => {
  const variants = [
    { event: "push", changed: true, dispatch: false, skip: "" },
    {
      event: "workflow_dispatch",
      changed: true,
      dispatch: true,
      skip: " [skip ci]",
    },
    { event: "push", changed: false, dispatch: true, skip: "" },
    { event: "workflow_dispatch", changed: false, dispatch: true, skip: "" },
  ];
  for (const { event, changed, dispatch, skip } of variants)
    await t.test(`${event}, changed=${changed}`, async (t) => {
      const run = {
        ...completed,
        event: dispatch ? "workflow_dispatch" : "push",
      };
      const earlier = { ...run, id: 41 };
      const wrong = { ...run, id: 40, head_sha: source };
      const polls = [[wrong], [{ ...run, status: "queued" }]];
      if (dispatch) {
        polls[0]?.push({ ...run, id: 39 });
        polls.unshift([earlier]);
        polls.forEach((batch) => batch.push(earlier));
      }
      const f = fixture(t, {
        changed,
        polls,
        completions: [{ ...run, status: "in_progress" }, run],
      });
      await f.run(ciOptions, { EVENT_NAME: event, SOURCE_SHA: source });
      assert.equal(byGit(f.calls, "archive")[0]?.at(-1), source);
      assert.deepEqual(
        byGit(f.calls, "push").map((args) => args.at(-1)),
        changed ? ["HEAD:refs/heads/main"] : [],
      );
      assert.deepEqual(
        byGit(f.calls, "commit").map((args) => args.at(-1)),
        changed
          ? [`chore(mirror): sync aaaaaaa${skip}\n\nSource-Commit: ${source}`]
          : [],
      );
      assert.deepEqual(
        byGh(f.calls, "workflow"),
        dispatch
          ? [["workflow", "run", "ci.yml", "--repo", repo, "--ref", "main"]]
          : [],
      );
      assert.ok(
        byGh(f.calls, "api").some(
          ([, endpoint]) =>
            endpoint ===
            `repos/${repo}/actions/workflows/ci.yml/runs?head_sha=${sha}&event=${run.event}&per_page=20`,
        ),
      );
      assert.ok(f.now() >= 1000);
    });
});

test("sync-ci fails closed when the run or required check cannot pass", async (t) => {
  const variants: { name: string; scenario: Scenario; error: RegExp }[] = [
    {
      name: "failed workflow",
      scenario: { polls: [[{ ...completed, conclusion: "failure" }]] },
      error: /concluded failure/,
    },
    {
      name: "missing check",
      scenario: { jobs: [successfulJob("repo-checks")] },
      error: /jobs without success: check/,
    },
    {
      name: "skipped check",
      scenario: {
        jobs: [{ ...successfulJob("check"), conclusion: "skipped" }],
      },
      error: /jobs without success: check/,
    },
    {
      name: "startup timeout",
      scenario: { polls: [[], [], []] },
      error: /Timed out.*ci\.yml push run/,
    },
    {
      name: "completion timeout",
      scenario: {
        polls: [[{ ...completed, status: "in_progress" }]],
        run: { status: "in_progress" },
      },
      error: /Timed out.*completion/,
    },
  ];
  for (const { name, scenario, error } of variants)
    await t.test(name, async (t) => {
      const f = fixture(t, scenario);
      await assert.rejects(f.run([...ciOptions, "--event", "push"]), error);
    });
});

test("sync-ci requires the main ref before making any calls", async (t) => {
  for (const ref of [undefined, "refs/heads/feature"]) {
    const f = fixture(t);
    await assert.rejects(
      f.run(ciOptions, { EVENT_NAME: "workflow_dispatch", GITHUB_REF: ref }),
    );
    assert.deepEqual(f.calls, []);
  }
});

test("mirror repository components must start with an alphanumeric character", async () => {
  for (const bad of ["-fixture/mirror", "fixture/-mirror", "../mirror"])
    await assert.rejects(
      runMirrorCi(["sync-ci", "--event=push", `--mirror-repo=${bad}`], {
        GITHUB_REF: "refs/heads/main",
      }),
      /--mirror-repo/,
    );
});

test("sync-ci retries run discovery, completion and job reads after a transient GitHub error", async (t) => {
  const failure = { stderr: `HTTP 502 from GitHub for ${token}` };
  const f = fixture(t, {
    polls: [failure, [{ ...completed, status: "queued" }]],
    completions: [failure, completed],
    jobReads: [failure, [successfulJob("check")]],
  });
  await f.run([...ciOptions, "--event", "push"]);
  assert.equal(f.warnings.length, 3);
  for (const warning of f.warnings)
    assert.match(warning, /HTTP 502 from GitHub for \[REDACTED\]$/);
});

test("sync-ci bounds consecutive read failures and resets the count on a successful read", async (t) => {
  const failures = Array.from({ length: 5 }, () => ({ stderr: "HTTP 502" }));
  const last = { stderr: "HTTP 503 from the last read" };
  const options = [
    "sync-ci",
    "--event=push",
    "--startup-timeout-secs=15",
    "--poll-interval-secs=1",
  ];
  const failing = fixture(t, { polls: [...failures, last] });
  await assert.rejects(failing.run(options), /HTTP 503 from the last read/);
  assert.equal(failing.now(), 5000);
  const recovered = fixture(t, {
    polls: [...failures, [], ...failures, [completed]],
  });
  await recovered.run(options);
  assert.equal(recovered.warnings.length, 10);
});

test("sync-ci accepts a result that crosses its read deadline and preserves an error at expiry", async (t) => {
  const late = fixture(t, { readMs: 2001 });
  await late.run([...ciOptions, "--event", "push"]);
  const expired = fixture(t, {
    readMs: 2001,
    polls: [{ stderr: "HTTP 502 at deadline" }],
  });
  await assert.rejects(
    expired.run([...ciOptions, "--event", "push"]),
    /HTTP 502 at deadline/,
  );
  assert.equal(expired.warnings.length, 0);
});

test("a failed workflow dispatch reports redacted stderr and runs only once", async (t) => {
  const other = "fixture-secondary-token";
  const f = fixture(t, {
    dispatchFailure: {
      stderr: `HTTP 403 ruleset refused ${token} and ${other}`,
    },
  });
  await assert.rejects(
    f.run(ciOptions, { EVENT_NAME: "workflow_dispatch", GH_TOKEN: other }),
    /HTTP 403 ruleset refused \[REDACTED\] and \[REDACTED\]$/,
  );
  assert.equal(byGh(f.calls, "workflow").length, 1);
});

test(
  "real Git mirrors archives and tags without moving public main on release",
  verifyLocalMirror,
);

test("sync-release pushes only a new tag or dispatches a matching existing tag", async (t) => {
  for (const tagExists of [false, true])
    await t.test(tagExists ? "repair" : "new tag", async (t) => {
      const event = tagExists ? "workflow_dispatch" : "push";
      const run = { ...completed, event };
      const polls = tagExists ? [[{ ...run, id: 41 }], [run]] : [[run]];
      const f = fixture(t, { tagExists, polls, jobs: releaseJobs });
      const output = join(f.dir, "output");
      await f.run(["sync-release", "--tag", tag, "--github-output", output]);
      assert.deepEqual(
        byGit(f.calls, "push").map((args) => args.at(-1)),
        tagExists ? [] : [`${tagRef}:${tagRef}`],
      );
      assert.deepEqual(
        byGit(f.calls, "checkout"),
        tagExists ? [] : [["checkout", "--detach", "HEAD"]],
      );
      assert.deepEqual(
        byGit(f.calls, "archive").map((args) => args.at(-1)),
        tagExists ? [] : [tagRef],
      );
      assert.deepEqual(
        byGit(f.calls, "fetch").map((args) => args.at(-1)),
        tagExists ? [tagRef] : [],
      );
      const commits = byGit(f.calls, "commit");
      assert.deepEqual(
        commits,
        tagExists
          ? []
          : [
              [
                "commit",
                "--allow-empty",
                "-m",
                `chore(mirror): release ${tag}\n\nSource-Commit: ${source}\nSource-Tag: ${tag}`,
              ],
            ],
      );
      const dispatch = [
        "workflow",
        "run",
        "build-binaries.yml",
        "--repo",
        repo,
        "--ref",
        tagRef,
        "-f",
        `tag=${tag}`,
      ];
      assert.deepEqual(byGh(f.calls, "workflow"), tagExists ? [dispatch] : []);
      assert.equal(
        readFileSync(output, "utf8"),
        `mirror_run_id=42\nmirror_tag_sha=${sha}\nmirror_expected_event=${event}\n`,
      );
    });
});

test("sync-release refuses a mismatched tree or incomplete build matrix", async (t) => {
  const variants = [
    {
      name: "mismatched existing tag",
      scenario: { tagExists: true, mirrorTree: source },
      error: /differs from source tree/,
    },
    {
      name: "missing target job",
      scenario: { jobs: releaseJobs.slice(1) },
      error: /jobs without success: build/,
    },
  ];
  for (const { name, scenario, error } of variants)
    await t.test(name, async (t) => {
      const f = fixture(t, scenario);
      const output = join(f.dir, "output");
      await assert.rejects(
        f.run(["sync-release", "--tag", tag], { GITHUB_OUTPUT: output }),
        error,
      );
      assert.deepEqual(byGh(f.calls, "workflow"), []);
      if (scenario.tagExists) assert.deepEqual(byGit(f.calls, "push"), []);
      assert.equal(existsSync(output), false);
    });
});

const downloadOptions = [
  "download-release",
  "--tag",
  tag,
  "--run-id",
  "42",
  "--expected-sha",
  sha,
  "--expected-event",
  "push",
];
const annotated = { type: "tag", sha: annotatedSha } as const;

test("download-release downloads only the three named artifacts from the verified run", async (t) => {
  for (const ref of [undefined, annotated])
    await t.test(ref ? "annotated tag" : "lightweight tag", async (t) => {
      const f = fixture(t, { ref, peeled: { type: "commit", sha } });
      const out = join(f.dir, "out");
      await f.run([...downloadOptions, "--out-dir", out]);
      assert.ok(existsSync(out));
      assert.deepEqual(
        byGh(f.calls, "run"),
        RELEASE_TARGETS.map((target) => [
          "run",
          "download",
          "42",
          "--repo",
          repo,
          "-n",
          `native-${target}`,
          "-D",
          out,
        ]),
      );
    });
});

test("download-release refuses unexpected tag and run metadata before downloading", async (t) => {
  const variants: { name: string; scenario: Scenario }[] = [
    {
      name: "wrong tag SHA",
      scenario: { ref: { type: "commit", sha: source } },
    },
    {
      name: "wrong peeled SHA",
      scenario: { ref: annotated, peeled: { type: "commit", sha: source } },
    },
    { name: "wrong run SHA", scenario: { run: { head_sha: source } } },
    {
      name: "wrong workflow path",
      scenario: { run: { path: ".github/workflows/ci.yml" } },
    },
    { name: "pull request run", scenario: { run: { event: "pull_request" } } },
    { name: "ongoing run", scenario: { run: { status: "in_progress" } } },
    { name: "failed run", scenario: { run: { conclusion: "failure" } } },
  ];
  for (const { name, scenario } of variants)
    await t.test(name, async (t) => {
      const f = fixture(t, scenario);
      const out = join(f.dir, "out");
      await assert.rejects(f.run([...downloadOptions, "--out-dir", out]));
      assert.deepEqual(byGh(f.calls, "run"), []);
      assert.equal(existsSync(out), false);
    });
});
