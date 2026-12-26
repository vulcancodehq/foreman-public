import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import { api, commandRunner, systemRuntime } from "../scripts/mirror-ci-lib.ts";
import { runMirrorCi } from "../scripts/mirror-ci.ts";
import { verifyLocalMirror } from "./support/mirror-ci-git.ts";
import {
  byGh,
  byGit,
  ciJobs,
  completed,
  completedCi,
  fixture,
  lastRead,
  nativeFiles,
  refusedCiRuns,
  refusedReleaseBuilds,
  releaseJobs,
  repo,
  runSha,
  sha,
  source,
  tag,
  tagRef,
  token,
  type Scenario,
} from "./support/mirror-ci.ts";
import {
  acceptedBuilds,
  downloadOptions,
  foreignArtifactBuilds,
  provenance,
  refusedBuilds,
  tagPushBuild,
} from "./support/mirror-download.ts";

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
        ...completedCi,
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
      const endpoints = byGh(f.calls, "api").map(([, endpoint]) => endpoint);
      for (const endpoint of [
        `workflows/ci.yml/runs?head_sha=${sha}&event=${run.event}&per_page=20`,
        "runs/42/attempts/1/jobs?per_page=100",
      ])
        assert.ok(endpoints.includes(`repos/${repo}/actions/${endpoint}`));
      assert.ok(f.now() >= 1000);
    });
});

test("sync-ci fails closed when the run or a required job cannot pass", async (t) => {
  for (const [name, refusal] of Object.entries(refusedCiRuns))
    await t.test(name, async (t) => {
      const f = fixture(t, refusal.scenario);
      await assert.rejects(f.run([...ciOptions, "--event", "push"]), Error);
      assert.equal(lastRead(f.calls), refusal.lastRead);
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
    polls: [failure, [{ ...completedCi, status: "queued" }]],
    completions: [failure, completedCi],
    jobReads: [failure, ciJobs],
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
    polls: [...failures, [], ...failures, [completedCi]],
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

test("sync-release builds a new or existing tag from public main", async (t) => {
  for (const tagExists of [false, true])
    await t.test(tagExists ? "repair" : "new tag", async (t) => {
      const otherTag = {
        ...completed,
        id: 43,
        display_title: "Build Native Binaries v1.2.4",
      };
      const earlier = { ...completed, id: 41 };
      const f = fixture(t, {
        tagExists,
        polls: [
          [earlier],
          [otherTag, earlier],
          [otherTag, { ...completed, status: "queued" }, earlier],
        ],
        jobs: releaseJobs,
      });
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
      const message = `chore(mirror): release ${tag}\n\nSource-Commit: ${source}\nSource-Tag: ${tag}`;
      assert.deepEqual(
        byGit(f.calls, "commit"),
        tagExists ? [] : [["commit", "--allow-empty", "-m", message]],
      );
      const build = ["build-binaries.yml", "--repo", repo, "--ref", "main"];
      assert.deepEqual(byGh(f.calls, "workflow"), [
        ["workflow", "run", ...build, "-f", `tag=${tag}`],
      ]);
      assert.equal(
        readFileSync(output, "utf8"),
        `mirror_run_id=42\nmirror_run_attempt=1\nmirror_tag_sha=${sha}\nmirror_run_head_sha=${runSha}\nmirror_expected_event=workflow_dispatch\n`,
      );
    });
});

test("sync-release refuses a mismatched tree, a foreign run or an incomplete build matrix", async (t) => {
  for (const [name, scenario, read] of refusedReleaseBuilds)
    await t.test(name, async (t) => {
      const f = fixture(t, scenario);
      const output = join(f.dir, "output");
      await assert.rejects(
        f.run(["sync-release", "--tag", tag], { GITHUB_OUTPUT: output }),
      );
      assert.equal(lastRead(f.calls), read);
      assert.equal(
        byGh(f.calls, "workflow").length,
        scenario.mirrorTree ? 0 : 1,
      );
      if (scenario.tagExists) assert.deepEqual(byGit(f.calls, "push"), []);
      assert.equal(existsSync(output), false);
    });
});

test("download-release downloads and records only the three artifacts of the verified build", async (t) => {
  for (const [name, scenario] of Object.entries(acceptedBuilds))
    await t.test(name, async (t) => {
      const f = fixture(t, { ...scenario, peeled: { type: "commit", sha } });
      const out = join(f.dir, "out");
      const receipt = join(f.dir, "provenance.json");
      await f.run([
        ...downloadOptions,
        `--out-dir=${out}`,
        `--provenance-out=${receipt}`,
      ]);
      assert.deepEqual(
        Object.fromEntries(
          readdirSync(out).map((name) => [
            name,
            readFileSync(join(out, name), "utf8"),
          ]),
        ),
        Object.fromEntries(
          nativeFiles.flat().map(({ name, content }) => [name, content]),
        ),
      );
      assert.deepEqual(JSON.parse(readFileSync(receipt, "utf8")), provenance);
    });
});

test("download-release expects the run on the tag commit when no run SHA is given", async (t) => {
  const f = fixture(t, tagPushBuild);
  const receipt = join(f.dir, "provenance.json");
  await f.run([
    ...downloadOptions.filter((item) => !item.startsWith("--expected-run-sha")),
    "--expected-event=push",
    `--out-dir=${join(f.dir, "out")}`,
    `--provenance-out=${receipt}`,
  ]);
  assert.deepEqual(JSON.parse(readFileSync(receipt, "utf8")), {
    ...provenance,
    mirror_event: "push",
    mirror_run_head_sha: sha,
  });
});

test("download-release never overwrites an existing file", async (t) => {
  const f = fixture(t);
  const name = nativeFiles[0]?.[0]?.name ?? "";
  writeFileSync(join(f.dir, name), "existing");
  await assert.rejects(
    f.run([...downloadOptions, `--out-dir=${f.dir}`]),
    /EEXIST/,
  );
  assert.equal(readFileSync(join(f.dir, name), "utf8"), "existing");
});

test("the system runtime saves binary output unchanged", (t) => {
  const { dir } = fixture(t);
  const bytes = Buffer.from(Array.from({ length: 256 }, (_, byte) => byte));
  writeFileSync(join(dir, "bytes"), bytes);
  const stdoutFile = join(dir, "bytes.tar");
  const { status } = systemRuntime.run({
    file: "tar",
    args: ["-cf", "-", "-C", dir, "bytes"],
    stdoutFile,
  });
  assert.equal(status, 0);
  assert.ok(readFileSync(stdoutFile).includes(bytes));
});

test("a command forwards its time limit and fails when it expires", () => {
  const limits: unknown[] = [];
  const expired = {
    status: null,
    signal: "SIGTERM",
    stdout: "",
    stderr: "",
    error: new Error("spawnSync gh ETIMEDOUT"),
  };

  const run = commandRunner((_file, _args, { timeout }) => {
    limits.push(timeout);

    return expired;
  });

  const runtime = { ...systemRuntime, run };
  const mirror = { repo, token, secrets: [token], env: {}, runtime };
  for (const limit of [1234, undefined])
    assert.throws(() => api(mirror, "actions/runs/1", limit), /unavailable/);
  assert.deepEqual(limits, [1234, undefined]);
});

async function refuseDownload(t: TestContext, scenario: Scenario) {
  const f = fixture(t, scenario);
  const out = join(f.dir, "out");
  const receipt = join(f.dir, "provenance.json");
  const outputs = [`--out-dir=${out}`, `--provenance-out=${receipt}`];
  await assert.rejects(f.run([...downloadOptions, ...outputs]));
  assert.deepEqual([existsSync(out), existsSync(receipt)], [false, false]);

  return f.calls.filter(({ stdoutFile }) => stdoutFile);
}

test("download-release refuses an artifact that the verified run does not own", async (t) => {
  for (const [name, scenario] of foreignArtifactBuilds)
    await t.test(name, async (t) =>
      assert.deepEqual(await refuseDownload(t, scenario), []),
    );
});

test("download-release refuses unexpected tag, run and artifact metadata before writing files", async (t) => {
  for (const [name, scenario] of Object.entries(refusedBuilds))
    await t.test(name, async (t) => {
      await refuseDownload(t, scenario);
    });
  for (const flag of ["--expected-attempt", "--expected-tree"]) {
    const f = fixture(t);
    const options = downloadOptions.filter((item) => !item.startsWith(flag));
    await assert.rejects(f.run([...options, "--out-dir=out"]), RegExp(flag));
    assert.deepEqual(f.calls, []);
  }
  const malformed = fixture(t);
  await assert.rejects(
    malformed.run([
      ...downloadOptions,
      "--expected-run-sha=beef",
      "--out-dir=out",
    ]),
    /--expected-run-sha/,
  );
  assert.deepEqual(malformed.calls, []);
});
