import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { test, type TestContext } from "node:test";
import {
  EVIDENCE_REPO,
  FIXTURE_REPO,
} from "../scripts/macos-e2e/lib/fixture.ts";
import { OfflineFence } from "../scripts/macos-e2e/lib/offline-fence.ts";
import {
  FIRST_LANE_PORT,
  type RuleKind,
} from "../scripts/macos-e2e/lib/packet-filter.ts";
import { syntheticToken } from "../scripts/macos-e2e/loopback/identities.ts";
import { listenBelowLanePorts } from "../scripts/macos-e2e/loopback/low-port.ts";
import { GithubHarness } from "./support/fake-github.ts";
import {
  FakePacketFilter,
  LANE_UID,
  SERVICE_UID,
  UIDS,
  temporaryDirectory,
} from "./support/macos-e2e.ts";

const basic = (user: string, password: string) =>
  `Basic ${Buffer.from(`${user}:${password}`).toString("base64")}`;

const REVIEWER = basic("x-access-token", syntheticToken("reviewer_token"));

/** Runs Git with the configuration of `foreman-git`, which holds only the credential. */
function gitClient(t: TestContext, origin: string, authorization?: string) {
  const root = temporaryDirectory(t);
  const config = join(root, "credential.conf");
  const header = authorization
    ? `[http "${origin}"]\n\textraHeader = Authorization: ${authorization}\n`
    : "";
  writeFileSync(config, header);

  return {
    mirror: join(root, "mirror.git"),
    run: (args: readonly string[], env: Record<string, string> = {}) =>
      new Promise<{ code: number; stdout: string }>((resolve) => {
        execFile(
          "git",
          args,
          {
            cwd: root,
            env: {
              PATH: process.env.PATH,
              HOME: root,
              LC_ALL: "C",
              GIT_CONFIG_NOSYSTEM: "1",
              GIT_CONFIG_GLOBAL: config,
              GIT_TERMINAL_PROMPT: "0",
              ...env,
            },
          },
          (error, stdout) => {
            resolve({ code: error ? 1 : 0, stdout: stdout.trim() });
          },
        );
      }),
  };
}

test("the reviewer mirrors and then fetches the product over loopback HTTP", async (t) => {
  const github = await GithubHarness.start(t);
  const { origin, product, requests } = github.github;
  const url = `${origin}/${FIXTURE_REPO}.git`;
  const clients = ["0", "2"].map((version) => {
    const client = gitClient(t, origin, REVIEWER);

    const git = (...args: string[]) =>
      client.run(["-c", `protocol.version=${version}`, ...args]);

    return { ...client, git };
  });
  // Git treats every repository as another account's, as `foreman-reviewerd` finds the founder's.
  const otherOwner = { GIT_TEST_ASSUME_DIFFERENT_OWNER: "1" };
  for (const { run, git, mirror } of clients) {
    const clone = ["clone", "--quiet", "--mirror", "--", url, mirror];
    assert.equal((await run(clone, otherOwner)).code, 0);
    const main = await git("-C", mirror, "rev-parse", "refs/heads/main");
    assert.equal(main.stdout, github.main);
  }

  const { head } = await github.openPull("lane/fetched", { "a.txt": "new\n" });
  for (const { git, mirror } of clients) {
    const fetched = await git("-C", mirror, "fetch", "--prune", "origin");
    assert.equal(fetched.code, 0);
    for (const ref of ["refs/heads/lane/fetched", "refs/pull/1/head"])
      assert.equal(
        (await git("-C", mirror, "rev-parse", ref)).stdout,
        head,
        ref,
      );
    const pushed = ["push", "--quiet", url, "refs/heads/main:refs/heads/x"];
    assert.equal((await git("-C", mirror, ...pushed)).code, 1);
  }
  assert.equal(await product.branch("x"), null);
  const reads = requests.filter(({ path }) => path.includes(".git/"));
  assert.ok(reads.every(({ caller }) => caller === "foreman-e2e-app-3[bot]"));
  assert.equal(github.github.failure, undefined);
});

test("Git reads need a synthetic token of the same repository", async (t) => {
  const github = await GithubHarness.start(t);
  const { origin, requests } = github.github;
  const wrong = basic("x-access-token", `ghp_${"a1B2".repeat(9)}`);
  for (const authorization of [undefined, wrong]) {
    const { run, mirror } = gitClient(t, origin, authorization);
    const url = `${origin}/${FIXTURE_REPO}.git`;
    const { code } = await run(["clone", "--mirror", "--", url, mirror]);
    assert.equal(code, 1);
    assert.equal(requests.at(-1)?.status, 401);
  }

  const token = syntheticToken("reviewer_token");
  const refs = `/${FIXTURE_REPO}.git/info/refs`;
  const upload = `${refs}?service=git-upload-pack`;
  const evidence = basic("x-access-token", syntheticToken("qa_evidence_token"));
  for (const [method, path, authorization, status] of [
    ["GET", upload, REVIEWER, 200],
    ["GET", upload, null, 401],
    ["GET", upload, `Bearer ${token}`, 401],
    ["GET", upload, basic("founder", token), 401],
    ["GET", upload, basic("x-access-token", ""), 401],
    ["GET", upload, evidence, 404],
    ["GET", upload.replace(FIXTURE_REPO, EVIDENCE_REPO), REVIEWER, 404],
    ["GET", refs, REVIEWER, 404],
    ["GET", `${refs}?service=git-receive-pack`, REVIEWER, 404],
    ["POST", `/${FIXTURE_REPO}.git/git-receive-pack`, REVIEWER, 404],
    ["GET", `/${FIXTURE_REPO}.git/HEAD`, REVIEWER, 404],
  ] as const) {
    const reply = await github.rest("", [method, path], { authorization });
    assert.equal(reply.status, status, `${method} ${path}`);
    assert.equal(reply.headers.has("www-authenticate"), status === 401);
  }
  assert.equal(github.github.failure, undefined);
});

test("the fake GitHub listens only where the packet filter keeps lanes away", async (t) => {
  const { github } = await GithubHarness.start(t, { port: undefined });
  const port = Number(new URL(github.origin).port);
  assert.ok(port < FIRST_LANE_PORT, String(port));

  const server = createServer();

  t.after(() => server.close());

  await assert.rejects(listenBelowLanePorts(server, [port]), /No loopback/);
  await listenBelowLanePorts(server, [port, 0]);
  assert.ok(server.listening);
});

test("a port of the suite is proven closed to a lane without hiding other packets", async () => {
  const port = 48_123;
  const lane = { user: "foreman-lane", uid: LANE_UID };
  const refused = { status: "refused", code: "ECONNREFUSED", redirects: 0 };

  const control = async (
    counted: readonly (readonly [RuleKind, number])[],
    { status = "refused", target = port, account = lane, before = 0 } = {},
  ) => {
    const pf = new FakePacketFilter();
    const fence = await OfflineFence.raise(pf.run, UIDS);
    pf.block("lo0 tcp", LANE_UID, before);
    await fence.verifyLowPort(account, target, (probe) => {
      assert.equal(probe, "loopback-tcp");
      for (const [kind, uid] of counted) pf.block(kind, uid, 3);

      return Promise.resolve({ ...refused, status });
    });

    return { pf, fence };
  };

  const own = ["lo0 tcp", LANE_UID] as const;
  const { pf, fence } = await control([own]);
  await fence.assertQuiet("after the control");
  assert.deepEqual(fence.verifiedAccounts, []);
  pf.block(...own);
  await assert.rejects(fence.assertQuiet("in a scenario"), /1 unexpected/);

  const service = { user: "foreman-broker", uid: SERVICE_UID };
  for (const [reason, ...attempt] of [
    [/was connected/, [own], { status: "connected" }],
    [/counted no loopback-tcp packet/, []],
    [/counted no loopback-tcp packet/, [["inet tcp", LANE_UID]]],
    [/other packets/, [own, ["inet tcp", SERVICE_UID]]],
    [/2 unexpected packets before/, [own], { before: 2 }],
    [/leaves this loopback port open/, [own], { target: FIRST_LANE_PORT }],
    [/leaves this loopback port open/, [own], { account: service }],
  ] as [RegExp, ...Parameters<typeof control>][])
    await assert.rejects(control(...attempt), reason);
});

const CHANGES = [
  "enablePullRequestAutoMerge",
  "disablePullRequestAutoMerge",
  "mergePullRequest",
];

test("a merge needs contents access and the squash method, or nothing changes", async (t) => {
  const github = await GithubHarness.start(t);
  const { product } = github.github;
  const { head, id, number } = await github.openPull("lane/refused", {
    "a.txt": "refused\n",
  });
  const pull = product.pulls.get(number);

  const change = async (kind: string, mutation: string, method?: unknown) => {
    const { errors } = await github.graphql(
      kind,
      `mutation($input: Input!) { ${mutation}(input: $input) { pullRequest { id } } }`,
      {
        input: {
          pullRequestId: id,
          expectedHeadOid: head,
          mergeMethod: method,
        },
      },
    );

    return errors[0]?.type;
  };

  const mergeOverRest = async (method: unknown) => {
    const path = `/repos/${FIXTURE_REPO}/pulls/${String(number)}/merge`;
    const body = { sha: head, merge_method: method };

    return (await github.rest("control_plane_token", ["PUT", path], { body }))
      .status;
  };

  const refuseAll = async () => {
    const before = structuredClone(pull);
    for (const kind of ["reviewer_token", "qa_token"])
      for (const mutation of CHANGES)
        assert.equal(await change(kind, mutation, "SQUASH"), "FORBIDDEN");
    for (const method of ["MERGE", "REBASE", "squash", ["SQUASH"], undefined])
      for (const mutation of ["enablePullRequestAutoMerge", "mergePullRequest"])
        assert.equal(
          await change("control_plane_token", mutation, method),
          "UNPROCESSABLE",
          JSON.stringify(method),
        );
    for (const method of ["merge", "rebase", "SQUASH", ["squash"], undefined])
      assert.equal(await mergeOverRest(method), 405, JSON.stringify(method));
    assert.deepEqual(structuredClone(pull), before);
    assert.equal(await product.branch("main"), github.main);
  };

  await refuseAll();
  const [enable = ""] = CHANGES;
  assert.equal(await change("lane_token", enable, "SQUASH"), undefined);
  assert.ok(pull.autoMerge);
  await refuseAll();
  assert.equal(
    await change("lane_token", "disablePullRequestAutoMerge"),
    undefined,
  );
  await github.review(number, head, "APPROVE");
  await github.passChecks(head);
  await refuseAll();
  assert.equal(await mergeOverRest("squash"), 200);
  assert.notEqual(await product.branch("main"), github.main);
});
