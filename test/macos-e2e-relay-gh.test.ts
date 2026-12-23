import assert from "node:assert/strict";
import { test } from "node:test";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { MAINTAINER } from "../scripts/macos-e2e/loopback/identities.ts";
import { runRelayGh } from "../scripts/macos-e2e/loopback/relay-gh.ts";
import { GithubHarness } from "./support/fake-github.ts";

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
