import assert from "node:assert/strict";
import { Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { PEER_CASES } from "../scripts/macos-e2e/drivers/isolation-probes.ts";
import { unixRpc } from "../scripts/macos-e2e/drivers/unix-rpc.ts";
import { PublicFailure } from "../scripts/macos-e2e/lib/failure.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { waitForForemand } from "../scripts/macos-e2e/lib/foreman.ts";
import {
  until,
  type Clock,
  type Executor,
} from "../scripts/macos-e2e/lib/process.ts";
import { MAINTAINER } from "../scripts/macos-e2e/loopback/identities.ts";
import { runRelayGh } from "../scripts/macos-e2e/loopback/relay-gh.ts";
import { GithubHarness } from "./support/fake-github.ts";
import { FakeServices, commandExit } from "./support/macos-e2e.ts";

const LANE = "foreman-e2e-lane_token";

test("the relay's gh serves the commands that lanes use", async (t) => {
  const github = await GithubHarness.start(t);
  const { product, origin } = github.github;
  await product.createBranch("lane/gh", github.main, MAINTAINER);
  await github.push("lane/gh", github.main, { "a.txt": "gh\n" });

  const gh = async (...argv: string[]) => {
    const result = await runRelayGh([origin, FIXTURE_REPO, ...argv], LANE);
    assert.deepEqual([result.code, result.stderr], [0, ""], argv.join(" "));

    return result.stdout.trim();
  };

  const repo = ["--repo", FIXTURE_REPO];
  const url = await gh(
    "pr",
    "create",
    "--title=A title",
    "--base=main",
    "--head=lane/gh",
    "--body=A body = with an equals sign",
    ...repo,
  );
  assert.match(url, /^https:\/\/github\.com\/acme\/[\w-]+\/pull\/1$/);
  assert.equal(product.pulls.get(1).body, "A body = with an equals sign");
  await gh("pr", "edit", "1", "--body=Edited", ...repo);
  assert.deepEqual(
    JSON.parse(
      await gh("pr", "view", url, "--json=number,state,body", ...repo),
    ),
    { number: 1, state: "OPEN", body: "Edited" },
  );
  const listed = ["pr", "list", "--head=lane/gh", "--json=headRefName"];
  assert.deepEqual(JSON.parse(await gh(...listed, ...repo)), [
    { headRefName: "lane/gh" },
  ]);
  assert.deepEqual(
    JSON.parse(await gh("repo", "view", FIXTURE_REPO, "--json=nameWithOwner")),
    { nameWithOwner: FIXTURE_REPO },
  );
  await gh(
    "api",
    `repos/${FIXTURE_REPO}/issues/1/comments`,
    "--raw-field=body=Hello",
    "--method=POST",
  );
  assert.equal(product.pulls.get(1).comments[0]?.body, "Hello");
  const comments = `repos/${FIXTURE_REPO}/issues/1/comments?per_page=100`;
  assert.partialDeepStrictEqual(JSON.parse(await gh("api", comments)), [
    { body: "Hello" },
  ]);
  await gh("pr", "close", "1", ...repo);
  assert.equal(product.pulls.get(1).state, "closed");
});

const REFUSED_COMMANDS = [
  ["constructor"],
  ["toString"],
  ["__proto__"],
  ["repo", "view", FIXTURE_REPO, "--json=valueOf"],
  ...["token", "toString", "constructor", "__proto__", "number,token"].map(
    (field) => ["pr", "view", "1", `--json=${field}`],
  ),
];

/** What follows the repository in an endpoint, and then the flags. */
const REFUSED_API = [
  ["/pulls/1", "--method=PATCH"],
  ["/pulls/1", "--method=GET", "--method=GET"],
  ["/pulls/1/commits"],
  ["/pulls/1?state=all"],
  ["/issues"],
  ["/issues/1", "--raw-field=body=x"],
  ["/actions/secrets"],
  ["/contents/a.txt"],
  ["/issues/1/comments", "--method=POST"],
  ["/issues/1/comments", "--method=GET", "--raw-field=body=x"],
  ["/issues/1/comments", "--raw-field=title=x"],
  ["/issues/1/comments", "--raw-field=body=x", "--raw-field=title=x"],
  ["/issues/1/comments", "--raw-field=body=x", "--raw-field=body=y"],
  ["/issues/1/comments", "--raw-field=body=x", "--field=body=y"],
  ["/issues/1/comments", "--raw-field=body"],
  ["/issues/1/comments", "--raw-field=body="],
  ["/issues/1/comments", "--raw-field==x"],
  ["/issues/1/comments", "--raw-field"],
  ["/issues/1/comments", "--raw-field=__proto__=x"],
  ["/issues/1/comments", "--field=body=@/etc/passwd"],
  ["/issues/1/comments", "--field=body=12"],
];

test("the relay's gh refuses everything else before it sends a request", async (t) => {
  const github = await GithubHarness.start(t);
  const { origin, requests } = github.github;
  const view = ["pr", "view", "1", "--json=number"];
  const secret = `ghp_${"a1B2".repeat(9)}`;
  const refused: [string[], (string | undefined)?][] = [
    [[origin, FIXTURE_REPO, "auth", "status"]],
    [[origin, FIXTURE_REPO, "pr", "merge", "1"]],
    [[origin, FIXTURE_REPO, ...view, "--web"]],
    [[origin, FIXTURE_REPO, ...view, "--repo", "acme/other"]],
    ...REFUSED_COMMANDS.map((argv): [string[]] => [
      [origin, FIXTURE_REPO, ...argv],
    ]),
    [[origin, FIXTURE_REPO, "pr", "view", "https://github.com/acme/x/pull/1"]],
    [[origin, FIXTURE_REPO, "repo", "view", "acme/other", "--json=isPrivate"]],
    [[origin, FIXTURE_REPO, "api", "repos/acme/other/pulls"]],
    [[origin, FIXTURE_REPO, "api", `repos/${FIXTURE_REPO}-other`]],
    [[origin, FIXTURE_REPO, "api", `repos/${FIXTURE_REPO}/../other`]],
    ...REFUSED_API.map(([path = "", ...flags]): [string[]] => [
      [origin, FIXTURE_REPO, "api", `repos/${FIXTURE_REPO}${path}`, ...flags],
    ]),
    [["https://api.github.com", FIXTURE_REPO, ...view]],
    [["http://192.0.2.1:80", FIXTURE_REPO, ...view]],
    [["http://localhost:80", FIXTURE_REPO, ...view]],
    [[origin, FIXTURE_REPO, ...view], secret],
    [[origin, FIXTURE_REPO, ...view], ""],
  ];
  for (const [argv, token = LANE] of refused) {
    const result = await runRelayGh(argv, token);
    assert.equal(result.code, 2, argv.join(" "));
    assert.equal(result.stdout, "");
    assert.match(result.stderr, /^relay-gh: [\w ,-]+\n$/);
    for (const text of [LANE, secret])
      assert.ok(!result.stderr.includes(text), argv.join(" "));
  }
  assert.deepEqual(requests, []);
  const unknown = await runRelayGh([origin, FIXTURE_REPO, ...view], LANE);
  assert.deepEqual(
    [unknown.code, unknown.stderr],
    [1, "relay-gh: the fake GitHub answered 404\n"],
  );
});

/** Connects without a peer, then runs `outcome` in place of the request's write. */
async function rpcCode(
  t: TestContext,
  outcome: (socket: Socket, request: Buffer) => void,
): Promise<string> {
  const connect = t.mock.method(
    Socket.prototype,
    "connect",
    function (this: Socket) {
      t.mock.method(this, "write", (request: Buffer) => {
        outcome(this, request);

        return true;
      });
      process.nextTick(() => this.emit("connect"));

      return this;
    },
  );
  try {
    const { ok, code } = await unixRpc("/unused.sock", "diag.ping", {});

    return ok ? "ok" : code;
  } finally {
    connect.mock.restore();
  }
}

const failWith = (code: string) => (socket: Socket) => {
  socket.destroy(Object.assign(new Error(code), { code }));
};

const accept = (socket: Socket, request: Buffer) => {
  const { id } = jsonRecord(JSON.parse(request.subarray(4).toString()));
  const body = Buffer.from(JSON.stringify({ v: 1, id, ok: true }));
  const header = Buffer.alloc(4);
  header.writeUInt32BE(body.length);
  socket.emit("data", Buffer.concat([header, body]));
};

test("only the sockets that drop a lane peer accept a drop, and none accepts a reply", async (t) => {
  const refusals = {
    EPIPE: failWith("EPIPE"),
    ENOTCONN: failWith("ENOTCONN"),
    ECONNRESET: failWith("ECONNRESET"),
    "peer-closed": (socket: Socket) => {
      socket.destroy();
    },
  };
  const failures = {
    ok: accept,
    ECONNREFUSED: failWith("ECONNREFUSED"),
    ENOENT: failWith("ENOENT"),
    "truncated-reply": (socket: Socket) => {
      socket.emit("data", Buffer.alloc(3));
      socket.destroy();
    },
  };
  const dropping = ["qa/qa-founder.sock qa.ping", "diag/diag.sock diag.ping"];
  for (const [expected, outcome] of Object.entries({
    ...refusals,
    ...failures,
  })) {
    const code = await rpcCode(t, outcome);
    assert.equal(code, expected);
    const accepting = Object.entries(PEER_CASES)
      .filter(([, codes]) => codes.some((accepted) => accepted === code))
      .map(([name]) => name);
    assert.deepEqual(accepting, code in refusals ? dropping : [], code);
  }
});

/** Advances by `overshootMs` more than each pause asks for, as a loaded host does. */
const lateClock = (overshootMs: number): Clock => {
  const { clock } = new FakeServices();

  return {
    now: clock.now,
    pause: (milliseconds) => clock.pause(milliseconds + overshootMs),
  };
};

test("a poll starts no probe without time left, and bounds each one it starts", async () => {
  for (const [name, timeoutMs, overshootMs, takesMs, attempts] of [
    ["a pause that ends at the deadline", 500, 0, 0, [500, 250]],
    ["a shortened pause", 600, 0, 0, [600, 350, 100]],
    ["a pause that overshoots", 500, 5, 0, [500, 245]],
    ["a first attempt cut short", 10_000, 0, Infinity, [10_000]],
    ["hung attempts", 45_000, 0, Infinity, [15_000, 15_000, 14_500]],
    ["a probe that ignores its limit", 500, 0, 700, [500]],
  ] as const) {
    const clock = lateClock(overshootMs);
    const seen: number[] = [];

    const probe = async (attemptMs: number) => {
      seen.push(attemptMs);
      const spent = Number.isFinite(takesMs) ? takesMs : attemptMs;
      if (spent > 0) await clock.pause(spent - overshootMs);

      return false as const;
    };

    await assert.rejects(
      until("nothing", probe, { timeoutMs, clock }),
      PublicFailure,
      name,
    );
    assert.deepEqual(seen, attempts, name);
  }
});

test("a hung status call leaves time to ask foremand again, but not after the deadline", async () => {
  const serving = { github_sync_configured: true };
  for (const [servesAt, hangs, answer] of [
    [30_000, true, serving],
    [45_000, true, undefined],
    [45_000, false, undefined],
  ] as const) {
    const { clock } = new FakeServices();

    const execute: Executor = async (_program, _args, { timeoutMs = 0 }) => {
      if (clock.now() >= servesAt)
        return commandExit(0, JSON.stringify(serving));
      if (!hangs) return commandExit(1);
      await clock.pause(timeoutMs);

      return { ...commandExit(0), status: "timeout" };
    };

    const waiting = waitForForemand(true, { execute, clock });
    if (answer) assert.deepEqual(await waiting, answer);
    else await assert.rejects(waiting, PublicFailure);
    assert.ok(clock.now() <= 45_000);
  }
});
