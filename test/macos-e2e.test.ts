import assert from "node:assert/strict";
import { spawnSync, type SpawnSyncReturns } from "node:child_process";
import { mkdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { test } from "node:test";
import * as probes from "../scripts/macos-e2e/drivers/isolation-probes.ts";
import {
  accountPresence,
  jobPresence,
  pathPresence,
} from "../scripts/macos-e2e/lib/absence.ts";
import { offlineEnvironment } from "../scripts/macos-e2e/lib/environment.ts";
import {
  CommandFailure,
  PublicFailure,
  keepDiagnosticsIn,
  publicMessage,
} from "../scripts/macos-e2e/lib/failure.ts";
import { assertDisposableMacOSRunner } from "../scripts/macos-e2e/lib/host-guard.ts";
import { linksRelativeLibraries } from "../scripts/macos-e2e/lib/node-runtime.ts";
import { planScenarios } from "../scripts/macos-e2e/lib/plan.ts";
import {
  openArtifacts,
  sealArtifacts,
} from "../scripts/macos-e2e/lib/prepared.ts";
import { checkProbes } from "../scripts/macos-e2e/lib/probes.ts";
import {
  hasAbandonedCommands,
  interruptCommands,
  orInterrupted,
  run,
} from "../scripts/macos-e2e/lib/process.ts";
import { shellQuote } from "../scripts/macos-e2e/lib/provision.ts";
import { inheritedVariables } from "../scripts/macos-e2e/lib/services.ts";
import {
  recordScenario,
  runProblems,
  type RunSummary,
} from "../scripts/macos-e2e/lib/summary.ts";
import { planVersions } from "../scripts/macos-e2e/lib/versions.ts";
import {
  EXPECTED,
  disposableHost,
  passingSummary,
  temporaryDirectory,
} from "./support/macos-e2e.ts";

const RUNNER = resolve(import.meta.dirname, "../scripts/macos-e2e/run.ts");

test("the host guard accepts only an opted-in disposable runner", () => {
  assertDisposableMacOSRunner(disposableHost());
  const { env } = disposableHost();
  const cases = [
    [{ platform: "linux" }, /arm64 macOS/],
    [{ arch: "x64" }, /arm64 macOS/],
    [{ uid: 0 }, /non-root/],
    [{ uid: undefined }, /non-root/],
    [{ env: { ...env, GITHUB_ACTIONS: undefined } }, /GITHUB_ACTIONS/],
    [
      { env: { ...env, RUNNER_ENVIRONMENT: "self-hosted" } },
      /RUNNER_ENVIRONMENT/,
    ],
    [
      { env: { ...env, FOREMAN_MACOS_E2E_DISPOSABLE_HOST: "true" } },
      /DISPOSABLE_HOST=1/,
    ],
    [{ macosVersion: () => "14.7.1" }, /macOS 15/],
    [{ macosVersion: () => "" }, /macOS 15/],
    [{ passwordlessSudo: () => false }, /passwordless sudo/],
    [{ guiDomain: () => false }, /live gui\/502/],
  ] as const;
  for (const [overrides, reason] of cases)
    assert.throws(
      () => {
        assertDisposableMacOSRunner(disposableHost(overrides));
      },
      reason,
      JSON.stringify(overrides),
    );
});

test("the host guard runs no probe on a host that has not opted in", () => {
  const probe = () => assert.fail("probed a host without an opt-in");

  assert.throws(() => {
    assertDisposableMacOSRunner(
      disposableHost({
        env: {},
        macosVersion: probe,
        passwordlessSudo: probe,
        guiDomain: probe,
      }),
    );
  }, /Refusing to change this host/);
});

test("the runner refuses this host before it reads its artifacts", (t) => {
  const root = temporaryDirectory(t);
  const paths = ["artifacts", "home", "summary"].flatMap((name) => [
    `--${name}`,
    join(root, name),
  ]);
  const result: SpawnSyncReturns<string> = spawnSync(
    process.execPath,
    [RUNNER, "run", ...paths],
    { encoding: "utf8", env: { PATH: process.env.PATH } },
  );
  assert.equal(result.status, 2);
  assert.match(result.stderr, /Refusing to change this host/);
});

test("the offline environment drops credentials, proxies and unknown variables", () => {
  const leaked = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "MIRROR_PUSH_TOKEN",
    "ACTIONS_RUNTIME_TOKEN",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "GIT_ASKPASS",
    "SSH_AUTH_SOCK",
    "NODE_OPTIONS",
    "SOMETHING_NEW",
  ];
  const source = Object.fromEntries(leaked.map((key) => [key, "leaked"]));
  const env = offlineEnvironment(
    { ...source, USER: "runner", HOME: "/real", PATH: "/leaked/bin" },
    "/synthetic",
  );
  assert.ok(!JSON.stringify(env).includes("leaked"));
  assert.partialDeepStrictEqual(env, {
    USER: "runner",
    HOME: "/synthetic",
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_CONFIG_GLOBAL: "/dev/null",
  });
});

test("foremand's inherited variables count only when its environment is visible", () => {
  const command = "/usr/local/bin/foremand --config /GH_TOKENS";
  const job = `${command} HOME=/x XPC_SERVICE_NAME=com.vulcancodehq.foreman`;
  assert.deepEqual(inheritedVariables(`${job} SSH_AUTH_SOCK=/y`), []);
  assert.deepEqual(inheritedVariables(`${job} GH_TOKEN=1 no_proxy=*`), [
    "GH_TOKEN",
    "no_proxy",
  ]);
  assert.throws(() => inheritedVariables(command), /did not show/);
});

test("only a definite answer counts as absence", () => {
  const result = (code: number, stderr = "") => ({ code, stdout: "", stderr });

  const missing = "id: foreman-lane: no such user\n";
  assert.equal(accountPresence("foreman-lane", result(0)), true);
  assert.equal(accountPresence("foreman-lane", result(1, missing)), false);
  assert.equal(pathPresence(result(0)), true);
  const noEntry = "stat: /x: stat: No such file or directory\n";
  assert.equal(pathPresence(result(1, noEntry)), false);
  const label = "com.vulcancodehq.foreman.foremand";
  const noJob = `Bad request.\nCould not find service "${label}" in domain for system\n`;
  assert.equal(jobPresence(label, result(0)), true);
  assert.equal(jobPresence(label, result(113, noJob)), false);
  for (const code of [1, 2, 64, 112, 113, 127]) {
    if (code !== 1) {
      assert.throws(() =>
        accountPresence("foreman-lane", result(code, missing)),
      );
      assert.throws(() => pathPresence(result(code, noEntry)));
    }
    if (code !== 113)
      assert.throws(() => jobPresence(label, result(code, noJob)));
  }
  for (const unclear of [
    result(1),
    result(1, "sudo: a password is required\n"),
    result(1, "id: other: no such user\n"),
    result(1, "stat: /x: stat: Permission denied\n"),
  ]) {
    assert.throws(() => accountPresence("foreman-lane", unclear));
    assert.throws(() => pathPresence(unclear));
    assert.throws(() => jobPresence(label, { ...unclear, code: 113 }));
  }
});

test("a Node runtime with relative libraries is not copied", () => {
  const listing = (...libraries: string[]) =>
    ["/opt/node:", ...libraries.map((path) => `\t${path} (current 1.0)`)].join(
      "\n",
    );

  const system = "/usr/lib/libSystem.B.dylib";
  assert.ok(!linksRelativeLibraries(listing(system)));
  assert.ok(!linksRelativeLibraries(listing(system, "/opt/@rpath/x.dylib")));
  for (const relative of ["@rpath", "@loader_path/..", "@executable_path"])
    assert.ok(
      linksRelativeLibraries(listing(system, `${relative}/libnode.147.dylib`)),
      relative,
    );
});

test("a quoted path reaches the shell unchanged", () => {
  for (const path of ["/plain", '/it\'s/a "path"', "/$HOME/`x`\\'"])
    assert.equal(
      spawnSync("/bin/sh", ["-c", `printf %s ${shellQuote(path)}`], {
        encoding: "utf8",
      }).stdout,
      path,
    );
});

test("the two releases have distinct versions in upgrade order", () => {
  for (const [current, previous] of [
    ["0.320.1", "0.1.0"],
    ["1.0.0", "0.1.0"],
    ["0.1.0", "0.0.1"],
    ["0.0.2", "0.0.1"],
  ] as const)
    assert.deepEqual(planVersions(current), { previous, current });
  for (const invalid of ["0.0.1", "0.0.0", "v1.2.3", "1.2", "1.2.3-rc.1"])
    assert.throws(() => planVersions(invalid), invalid);
});

test("sealed artifacts refuse a later change and releases out of order", (t) => {
  const seal = (versions = planVersions("0.320.1")) => {
    const root = temporaryDirectory(t);
    mkdirSync(join(root, "gh"));
    writeFileSync(join(root, "gh/asset"), "original");
    sealArtifacts(root, { versions, headSha: "a".repeat(40) });

    return root;
  };

  assert.deepEqual(openArtifacts(seal()).versions, planVersions("0.320.1"));
  for (const current of ["0.1.0", "0.0.9"]) {
    const root = seal({ previous: "0.1.0", current });
    assert.throws(() => openArtifacts(root), current);
  }
  const changes = {
    "a changed file": (root: string) => {
      writeFileSync(join(root, "gh/asset"), "changed");
    },
    "an added file": (root: string) => {
      writeFileSync(join(root, "extra"), "");
    },
    "a link": (root: string) => {
      symlinkSync("gh/asset", join(root, "link"));
    },
  };
  for (const [name, change] of Object.entries(changes)) {
    const root = seal();
    change(root);
    assert.throws(() => openArtifacts(root), name);
  }
});

test("scenario selection keeps run order and refuses unknown or repeated IDs", () => {
  const all = planScenarios([]);
  const [first = "", second = "", third = ""] = all;
  assert.equal(all.length, 3);
  assert.deepEqual(planScenarios([third, first]), [first, third]);
  assert.throws(() => planScenarios(["missing"]), /unknown scenario/);
  assert.throws(() => planScenarios([second, second]), /more than once/);
});

test("the verdict fails closed on an incomplete or unexpected run", () => {
  assert.deepEqual(runProblems(passingSummary(), EXPECTED), []);
  for (const expected of [
    { ...EXPECTED, scenarios: [] },
    { ...EXPECTED, accounts: [] },
    { ...EXPECTED, accounts: ["foreman-lane"] },
    { ...EXPECTED, accounts: [...EXPECTED.accounts, "foreman-routed"] },
  ])
    assert.notDeepEqual(runProblems(passingSummary(), expected), []);
  const { scenarios, offline } = passingSummary();
  const [first, second] = scenarios;
  assert.ok(first && second);
  const refuted = { ...second, assertions: [{ id: "x", ok: false }] };
  const broken: Record<string, Partial<RunSummary>> = {
    missing: { scenarios: [first] },
    skipped: { skipped: ["second"] },
    duplicate: { scenarios: [first, first, second] },
    reordered: { scenarios: [second, first] },
    failed: { scenarios: [first, { ...second, status: "failed" }] },
    empty: { scenarios: [first, { ...second, assertions: [] }] },
    refuted: { scenarios: [first, refuted] },
    egress: { offline: { ...offline, unexpected_blocked_packets: 1 } },
    unverified: { offline: { ...offline, verified: false } },
    teardown: { failures: ["teardown"] },
  };
  for (const [name, change] of Object.entries(broken))
    assert.notDeepEqual(
      runProblems({ ...passingSummary(), ...change }, EXPECTED),
      [],
      name,
    );
});

test("a lane's report must hold exactly the expected cases and codes", () => {
  for (const cases of [
    { ...probes.FILE_CASES, ...probes.PEER_CASES, ...probes.CAPABILITY_CASES },
    { ...probes.FENCE_CASES, ...probes.LIVE_CASES },
    probes.REVOKED_CASES,
    probes.SEATBELT_READS,
    probes.FOREIGN_CASES,
    probes.NOT_OWNED_CASES,
    probes.OWNED_CASES,
    ...Object.values(probes.LANE_CASES),
  ]) {
    const report = Object.fromEntries(
      Object.entries(cases).map(([name, [code]]) => [name, code]),
    );

    const evaluate = (reported: Record<string, unknown>) => {
      const ids: string[] = [];
      checkProbes(
        (id, ok) => {
          ids.push(id);
          assert.ok(ok, id);
        },
        "lane",
        { reported, cases },
      );

      return ids;
    };

    assert.equal(evaluate(report).length, Object.keys(cases).length + 1);
    assert.throws(() => evaluate({}));
    assert.throws(
      () => evaluate({ ...report, ghp_injected: "forbidden" }),
      (error: Error) => !error.message.includes("ghp_"),
    );
    for (const name of Object.keys(cases)) {
      const { [name]: _, ...partial } = report;
      assert.throws(() => evaluate(partial), name);
      for (const wrong of ["allowed", true, null])
        assert.throws(() => evaluate({ ...report, [name]: wrong }), name);
    }
  }
});

const SECRETS = [
  `ghp_${"a1B2".repeat(9)}`,
  "ghp_split\n0123456789",
  "x\n    at f (/scripts/macos-e2e/lib/ghp-leak.ts:1:1)",
];

test("public output repeats no text that the suite did not define", async (t) => {
  const file = join(temporaryDirectory(t), "diagnostics.ndjson");
  keepDiagnosticsIn(file);
  for (const secret of SECRETS) {
    const failures: unknown[] = [
      new Error(secret),
      secret,
      { secret },
      new SyntaxError(`Unexpected token in ${secret}`),
      new CommandFailure(`/tmp/${secret}`, 1),
    ];
    for (const failure of failures) {
      const messages: string[] = [];
      const result = await recordScenario(
        "synthetic",
        () => {
          throw failure;
        },
        (message) => messages.push(message),
      );
      const output = `${messages.join("")}${JSON.stringify(result)}${publicMessage(failure)}`;
      for (const part of ["ghp", "0123456789"])
        assert.ok(!output.includes(part), output);
    }
    const messages: string[] = [];
    const result = await recordScenario(
      "synthetic",
      (check) => {
        check("holds", true, secret);
        check("breaks", false, secret);

        return Promise.resolve();
      },
      (message) => messages.push(message),
    );
    assert.deepEqual(result.assertions, [
      { id: "holds", ok: true },
      { id: "breaks", ok: false },
    ]);
    assert.match(messages.join(""), /^synthetic failed: breaks/);
    assert.ok(!JSON.stringify([messages, result]).includes("ghp"));
  }
  assert.ok(readFileSync(file, "utf8").includes("ghp_a1B2"));
});

test("a failed command reports its program and status but not its output", async () => {
  keepDiagnosticsIn("/nonexistent/diagnostics.ndjson");
  const script = `console.log("ghp_out"); console.error("ghp_err"); process.exit(3)`;
  await assert.rejects(run(process.execPath, ["-e", script]), (error) => {
    assert.ok(error instanceof PublicFailure);
    assert.match(publicMessage(error), /^node ended with 3/);

    return !publicMessage(error).includes("ghp");
  });
  await assert.rejects(
    run("/nonexistent/program", [], { allowFailure: true }),
    /program ended with error/,
  );
});

test("an interruption ends commands but not teardown", async () => {
  const wait = ["-e", "setInterval(String, 1000)"];
  const running = assert.rejects(run(process.execPath, wait), /interrupted/);
  const request = Promise.withResolvers<never>().promise;
  const asking = assert.rejects(orInterrupted(request), /interrupted/);
  interruptCommands();
  await running;
  assert.ok(hasAbandonedCommands());
  await asking;
  await assert.rejects(orInterrupted(request), /interrupted/);
  await assert.rejects(run(process.execPath, ["-e", ""]), /interrupted/);
  await run(process.execPath, ["-e", ""], { uninterruptible: true });
});
