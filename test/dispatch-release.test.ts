import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import {
  cutAndWatch,
  dispatchRelease,
  verifyCiPassedForCommit,
  verifyServerReleaseGate,
} from "../scripts/dispatch-release.ts";
import type { Fields } from "../scripts/packaging/json-fields.ts";
import { releaseMain, run, type Command } from "../scripts/release.ts";
import {
  FakePipeline,
  run as workflowRun,
  statusHost,
} from "./support/release-pipeline.ts";
import { fixture } from "./support/release-repo.ts";

const SHA = "a".repeat(40);
const OTHER = "b".repeat(40);

interface CiRun {
  run?: Fields;
  jobs?: readonly Fields[];
}

const jobs = (
  results: Readonly<Record<string, string>>,
  status = "completed",
): Fields[] =>
  Object.entries(results).map(([name, conclusion]) => ({
    name,
    status,
    conclusion,
  }));

const MIRRORED = {
  "mirror-ci": "success",
  changes: "skipped",
  "repo-checks": "skipped",
  check: "success",
};
const FALLBACK = {
  "mirror-ci": "skipped",
  changes: "success",
  "repo-checks": "success",
  check: "success",
};

function github(sha: string, runs: CiRun[], local?: Command) {
  const dispatched: string[][] = [];
  const queries: string[] = [];

  const paged = (
    key: string,
    all: readonly Fields[],
    query: URLSearchParams,
  ) => {
    const size = Number(query.get("per_page"));
    const start = (Number(query.get("page")) - 1) * size;

    return JSON.stringify({ [key]: all.slice(start, start + size) });
  };

  const cmd: Command = (file, args, cwd) => {
    if (file !== "gh") {
      assert.ok(local, `Unexpected ${file} ${args.join(" ")}`);

      return local(file, args, cwd);
    }
    if (args[0] !== "api") {
      dispatched.push(args);

      return "";
    }
    queries.push(args[1] ?? "");
    const url = new URL(args[1] ?? "", "https://api.test/");
    const api = "/repos/vulcancodehq/foreman/actions";
    if (url.pathname === `${api}/workflows/ci.yml/runs`)
      return paged(
        "workflow_runs",
        runs.map((ci, index) => ({
          id: index + 1,
          path: ".github/workflows/ci.yml",
          event: "push",
          head_sha: sha,
          head_branch: "main",
          status: "completed",
          conclusion: "success",
          ...ci.run,
        })),
        url.searchParams,
      );
    const id = /\/runs\/(\d+)\/jobs$/.exec(url.pathname)?.[1];
    assert.equal(url.pathname, `${api}/runs/${id}/jobs`);

    return paged(
      "jobs",
      runs[Number(id) - 1]?.jobs ?? jobs(MIRRORED),
      url.searchParams,
    );
  };

  return { cmd, dispatched, queries };
}

const verify = (runs: CiRun[], allowFallback = false) =>
  verifyCiPassedForCommit(github(SHA, runs).cmd, { sha: SHA, allowFallback });

const FAILED: CiRun = { run: { conclusion: "failure" } };
const REFUSED_RUNS: Readonly<Record<string, CiRun>> = {
  "in progress": { run: { status: "in_progress", conclusion: null } },
  queued: { run: { status: "queued", conclusion: null } },
  "stale conclusion": { run: { status: "in_progress" } },
  "success as a status": { run: { status: "success", conclusion: "failure" } },
  "success as status and conclusion": { run: { status: "success" } },
  "conclusion in a list": { run: { conclusion: ["success"] } },
  "no conclusion": { run: { conclusion: null } },
  skipped: { run: { conclusion: "skipped" } },
  failed: FAILED,
  cancelled: { run: { conclusion: "cancelled" } },
  "other branch": { run: { head_branch: "feature" } },
  "other commit": { run: { head_sha: OTHER } },
  "other workflow": { run: { path: ".github/workflows/release.yml" } },
  "other event": { run: { event: "pull_request" } },
};

test("main CI passes for a commit when one of its runs is fully green", () => {
  const filler = Array.from({ length: 100 }, () => FAILED);
  const matrix = jobs(
    Object.fromEntries(filler.map((_, index) => [`suite-${index}`, "success"])),
  );
  for (const [name, runs, id] of [
    ["only run", [{}], 1],
    ["manual run", [{ run: { event: "workflow_dispatch" } }], 1],
    ["after refused runs", [...Object.values(REFUSED_RUNS), {}], 15],
    ["before a failed run", [{}, FAILED], 1],
    ["run on page 2", [...filler, {}], 101],
    ["jobs on page 2", [{ jobs: [...matrix, ...jobs(MIRRORED)] }], 1],
  ] as const)
    assert.equal(verify([...runs]), id, name);
});

test("main CI does not pass without a completed successful main run", () => {
  assert.throws(() => verify([]));
  for (const [name, ci] of Object.entries(REFUSED_RUNS))
    for (const allowFallback of [false, true])
      assert.throws(() => verify([ci], allowFallback), name);
});

const MALFORMED = ["", "main", SHA.slice(1), SHA.toUpperCase(), `${SHA}\n`];

test("main CI is queried only for a full lowercase SHA", () => {
  const attempt = (sha: string) => {
    const { cmd, queries } = github(sha, [{}]);

    const check = () =>
      verifyCiPassedForCommit(cmd, { sha, allowFallback: true });

    return { check, queries };
  };

  const valid = attempt(SHA);
  assert.equal(valid.check(), 1);
  assert.ok(valid.queries.length > 0);
  for (const sha of [...MALFORMED, `${SHA}&x=1`]) {
    const { check, queries } = attempt(sha);
    assert.throws(check, JSON.stringify(sha));
    assert.deepEqual(queries, [], sha);
  }
});

const accepted = (results: Fields[], allowFallback: boolean) => {
  try {
    return verify([{ jobs: results }], allowFallback) === 1;
  } catch {
    return false;
  }
};

test("a green run counts only when the jobs of its validation path succeeded", () => {
  assert.ok(accepted(jobs(MIRRORED), true));
  assert.ok(accepted(jobs(FALLBACK), true));
  assert.equal(accepted(jobs(FALLBACK), false), false);
  const paths = [
    [MIRRORED, false, ["check", "mirror-ci"]],
    [MIRRORED, true, ["check", "mirror-ci"]],
    [FALLBACK, true, ["check", "changes", "repo-checks"]],
  ] as const;
  for (const [path, allowFallback, name] of paths.flatMap(
    ([results, allow, required]) =>
      required.map((job) => [results, allow, job] as const),
  )) {
    const others = jobs(path).filter((job) => job.name !== name);
    for (const replacement of [
      [],
      ...["failure", "cancelled", "skipped"].map((conclusion) =>
        jobs({ [name]: conclusion }),
      ),
      jobs({ [name]: "success" }, "in_progress"),
      jobs({ [name]: "success" }, "success"),
      jobs({ [name]: "failure" }, "success"),
      [{ name, status: "completed", conclusion: ["success"] }],
      [...jobs({ [name]: "success" }), ...jobs({ [name]: "success" })],
      [...jobs({ [name]: "success" }), ...jobs({ [name]: "skipped" })],
    ])
      assert.equal(
        accepted([...others, ...replacement], allowFallback),
        false,
        `${name}, fallback ${allowFallback}, ${JSON.stringify(replacement)}`,
      );
  }
});

test("private validation needs one skipped mirror job and no failed job", () => {
  const { "mirror-ci": _, ...validated } = FALLBACK;
  const skipped = { "mirror-ci": "skipped" };
  for (const mirror of [
    [],
    jobs({ "mirror-ci": "failure" }),
    jobs({ "mirror-ci": "cancelled" }),
    jobs(skipped, "in_progress"),
    jobs({ "mirror-ci": "failure" }, "skipped"),
    [{ name: "mirror-ci", status: "completed", conclusion: ["skipped"] }],
    [...jobs(skipped), ...jobs(skipped)],
  ])
    assert.equal(
      accepted([...jobs(validated), ...mirror], true),
      false,
      `fallback with ${JSON.stringify(mirror)}`,
    );
  for (const path of [MIRRORED, FALLBACK])
    for (const [conclusion, status, passes] of [
      ["success", "completed", true],
      ["skipped", "completed", true],
      ["failure", "completed", false],
      ["cancelled", "completed", false],
      ["success", "in_progress", false],
    ] as const)
      assert.equal(
        accepted([...jobs(path), ...jobs({ rust: conclusion }, status)], true),
        passes,
        `rust ${status} ${conclusion}`,
      );
});

const SERVER = {
  COMMIT_SHA: SHA,
  GITHUB_SHA: SHA,
  ALLOW_FALLBACK_RELEASE: "false",
  GITHUB_REPOSITORY: "vulcancodehq/foreman",
  GITHUB_REF: "refs/heads/main",
  GITHUB_EVENT_NAME: "workflow_dispatch",
};

function serverGate(env: NodeJS.ProcessEnv, ci: CiRun = {}, tip = SHA) {
  let fetched = false;

  const { cmd, queries } = github(SHA, [ci], (_file, args) => {
    if (args[0] === "fetch") fetched = true;

    return `${fetched ? tip : OTHER}\n`;
  });

  const check = () =>
    verifyServerReleaseGate({ ...SERVER, ...env }, { cwd: "/repo", cmd });

  return { check, queries };
}

test("the server gate accepts only the verified main tip that was dispatched", () => {
  assert.doesNotThrow(serverGate({}).check);
  for (const [change, tip] of [
    ...[undefined, ...MALFORMED].map(
      (sha) => [{ COMMIT_SHA: sha, GITHUB_SHA: sha }, sha] as const,
    ),
    [{ GITHUB_SHA: OTHER }, SHA],
    [{ GITHUB_REPOSITORY: "vulcancodehq/foreman-public" }, SHA],
    [{ GITHUB_REF: "refs/heads/feature" }, SHA],
    [{ GITHUB_EVENT_NAME: "push" }, SHA],
    [{}, OTHER],
  ] as const) {
    const { check, queries } = serverGate(change, {}, tip);
    const label = JSON.stringify([change, tip]);
    assert.throws(check, label);
    assert.deepEqual(queries, [], label);
  }
  const failed = serverGate({}, FAILED);
  assert.throws(failed.check);
  assert.ok(failed.queries.length > 0);
});

test("the server gate accepts private validation only when the dispatch allows it", () => {
  const ci = { jobs: jobs(FALLBACK) };
  assert.doesNotThrow(serverGate({ ALLOW_FALLBACK_RELEASE: "true" }, ci).check);
  for (const value of ["false", "", undefined])
    assert.throws(serverGate({ ALLOW_FALLBACK_RELEASE: value }, ci).check);
});

function lab(t: TestContext) {
  const f = fixture();

  t.after(() => f.cleanup());

  const cut = (args: string[], ci: CiRun = {}) => {
    const tip = f.git("rev-parse", "main");
    const { cmd, dispatched, queries } = github(tip, [ci], run);
    const env = { ...SERVER, COMMIT_SHA: tip, GITHUB_SHA: tip };

    const attempt = () => dispatchRelease(args, env, { cwd: f.source, cmd });

    return { attempt, cmd, dispatched, queries };
  };

  return { f, cut };
}

test("a local cut dispatches the verified main tip with the requested flags", (t) => {
  const { f, cut } = lab(t);
  const sha = f.git("rev-parse", "HEAD");
  const command =
    `workflow run release.yml --repo vulcancodehq/foreman --ref main -f commit_sha=${sha}`.split(
      " ",
    );
  const fallback = { jobs: jobs(FALLBACK) };
  for (const [args, ci, flags] of [
    [[], {}, []],
    [[sha.slice(0, 12)], {}, []],
    [["--local-fallback"], {}, ["-f", "local_fallback=true"]],
    [
      [sha, "--allow-fallback-release"],
      fallback,
      ["-f", "allow_fallback_release=true"],
    ],
  ] as const) {
    const live = cut([...args], ci);
    live.attempt();
    assert.deepEqual(live.dispatched, [[...command, ...flags]]);
    const dry = cut([...args, "--dry-run"], ci);
    const output = dry.attempt();
    assert.deepEqual(dry.dispatched, []);
    assert.ok(output.includes(`gh ${[...command, ...flags].join(" ")}`));
    assert.match(output, /v0\.1\.0/);
  }
});

test("a local cut refuses an unreleasable commit without dispatching", async (t) => {
  const { f, cut } = lab(t);
  const initial = f.git("rev-parse", "HEAD");

  const refuses = (args: string[], ci?: CiRun) => {
    for (const flags of [[], ["--dry-run"]]) {
      const { attempt, dispatched, queries } = cut([...args, ...flags], ci);
      const label = [...args, ...flags].join(" ");
      assert.throws(attempt, label);
      assert.deepEqual(dispatched, [], label);
      assert.equal(queries.length > 0, ci !== undefined, label);
    }
  };

  refuses([], FAILED);
  refuses([], { jobs: jobs(FALLBACK) });
  refuses(["not-a-commit"]);
  refuses([initial, initial]);
  assert.doesNotThrow(cut(["--verify-server"]).attempt);
  refuses(["--verify-server", initial]);
  await releaseMain(f.source, initial, () => null);
  refuses([]);
});

test("a local cut refuses a releasable commit behind the main tip", async (t) => {
  const { f, cut } = lab(t);
  await releaseMain(f.source, f.git("rev-parse", "HEAD"), () => null);
  const path = "crates/foreman-cli/src/main.rs";
  const behind = f.change(path, "second\n", "fix: second");
  f.git("push", "origin", "main");
  assert.doesNotThrow(cut([behind]).attempt);
  f.change(path, "third\n", "fix: third");
  f.git("push", "origin", "main");
  assert.doesNotThrow(cut([]).attempt);
  const { attempt, dispatched, queries } = cut([behind], {
    run: { head_sha: behind },
  });
  assert.throws(attempt);
  assert.deepEqual([dispatched, queries], [[], []]);
});

test("a watched cut dispatches once and follows only its own run", async (t) => {
  const { f, cut } = lab(t);
  const { cmd, dispatched } = cut([]);
  const old = workflowRun(90, [0, 1], { conclusion: "failure" });
  const fake = new FakePipeline("dispatched");
  Object.assign(fake, { releases: [], latest: null });
  fake.runs["release.yml"] = [old];
  const { host, out, sleeps } = statusHost(fake, (tick) => {
    const conclusion = tick === 2 ? "failure" : null;
    fake.runs["release.yml"] = [workflowRun(100, [2, 3], { conclusion }), old];
  });

  const release =
    /^repos\/(?!vulcancodehq\/foreman\/actions\/(?:workflows\/ci\.yml|runs\/1\/))/;

  const route: Command = (file, args, cwd) =>
    (release.test(args.at(1) ?? "") || args.includes("--paginate")
      ? fake.cmd
      : cmd)(file, args, cwd);

  const code = await cutAndWatch(["--watch"], f.source, {
    ...host,
    cmd: route,
  });
  assert.equal(code, 1);
  assert.equal(dispatched.length, 1);
  assert.equal(sleeps.length, 2);
  assert.match(out[0] ?? "", /^Tag: v0\.1\.0/);
  assert.match(out.at(-1) ?? "", /v0\.1\.0: failed.*runs\/100/);
});

test("a watched cut refuses bad usage with 2 before it reads or dispatches", async (t) => {
  const { f } = lab(t);
  for (const args of [
    ["--watch", "--dry-run"],
    ["--watch", "--timeout-ms", "0"],
    ["--watch", "--unknown"],
  ]) {
    const fake = new FakePipeline("dispatched");
    const { host, err } = statusHost(fake);
    assert.equal(await cutAndWatch(args, f.source, host), 2, args.join(" "));
    assert.deepEqual([fake.calls, err.length], [[], 1], args.join(" "));
  }
  const { attempt, dispatched } = lab(t).cut(["--verify-server", "--watch"]);
  assert.throws(attempt);
  assert.deepEqual(dispatched, []);
});
