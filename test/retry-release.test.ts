import assert from "node:assert/strict";
import { test } from "node:test";
import { reauthorizeTitle } from "../scripts/release-pipeline.ts";
import { releaseStatus } from "../scripts/release-status.ts";
import { retryRelease } from "../scripts/retry-release.ts";
import type { Command } from "../scripts/release.ts";
import {
  candidateRecord,
  FakePipeline,
  githubRelease,
  minute,
  publisher,
  requestId,
  run,
  status,
  statusHost,
  TAG,
  verifyRun,
} from "./support/release-pipeline.ts";
import { httpError } from "./support/release-state-ref.ts";

const RETRY_A = "11111111-1111-4111-8111-111111111111";

function retryHost(
  fake: FakePipeline,
  {
    tick,
    dispatchError,
    retryId = RETRY_A,
  }: {
    tick?: (slept: number) => void;
    dispatchError?: Error;
    retryId?: string;
  } = {},
) {
  const dispatched: string[][] = [];
  const { host, out, err, sleeps } = statusHost(fake, tick);

  const cmd: Command = (file, args, cwd) => {
    if (file === "gh" && args[0] === "workflow") {
      if (dispatchError) throw dispatchError;
      dispatched.push(args);

      return "";
    }

    return host.cmd(file, args, cwd);
  };

  return {
    host: { ...host, cmd, uuid: () => retryId },
    dispatched,
    out,
    err,
    sleeps,
  };
}

const renewalRun = (
  id: number,
  times: readonly [number, number],
  {
    conclusion,
    tag = TAG,
    retryId = RETRY_A,
  }: {
    conclusion?: "success" | "failure";
    tag?: string;
    retryId?: string;
  } = {},
) =>
  run(id, times, { conclusion, display_title: reauthorizeTitle(tag, retryId) });

test("retry dispatches reauthorize_only with CAS inputs and supports dry-run", async () => {
  const expected =
    `workflow run release-binaries.yml --repo vulcancodehq/foreman --ref main -f tag=${TAG} -f reauthorize_only=true -f expected_request_id=${requestId(1)} -f retry_id=${RETRY_A}`.split(
      " ",
    );
  for (const args of [[], [TAG]]) {
    const fake = new FakePipeline("verifying");
    fake.verified("failure");
    const dry = retryHost(fake);
    assert.equal(
      await retryRelease([...args, "--dry-run"], "/repo", dry.host),
      0,
    );
    assert.deepEqual(dry.dispatched, []);
    assert.ok(dry.out.join("\n").includes(`gh ${expected.join(" ")}`));

    const live = retryHost(fake);
    assert.equal(await retryRelease([...args], "/repo", live.host), 0);
    assert.deepEqual(live.dispatched, [expected]);
    assert.match(live.out.join("\n"), /Dispatched release-binaries\.yml/);
  }
});

test("retry exits 2 on usage errors and GitHub runtime failures", async () => {
  for (const args of [
    ["--watch", "--dry-run"],
    ["--unknown"],
    ["not-a-tag"],
    [TAG, TAG],
  ]) {
    const fake = new FakePipeline("verifying");
    fake.verified("failure");
    const { host, dispatched, err } = retryHost(fake);
    assert.equal(
      await retryRelease([...args], "/repo", host),
      2,
      args.join(" "),
    );
    assert.deepEqual([dispatched, fake.calls, err.length], [[], [], 1]);
  }

  const readFail = new FakePipeline("verifying");
  readFail.verified("failure");
  readFail.answers.set("foreman/git/ref/foreman/release-state", () => {
    throw httpError("Bad Gateway", 502);
  });
  assert.equal(await retryRelease([TAG], "/repo", retryHost(readFail).host), 2);

  const dispatchFail = new FakePipeline("verifying");
  dispatchFail.verified("failure");
  assert.equal(
    await retryRelease(
      [TAG],
      "/repo",
      retryHost(dispatchFail, {
        dispatchError: new Error("dispatch rejected"),
      }).host,
    ),
    2,
  );
});

const addHold = (fake: FakePipeline, tag: string) => {
  fake.releases.push(githubRelease(tag, { id: 5, prerelease: true }));
  fake.records.set(`candidates/${tag}.json`, {
    ...candidateRecord("held_prerelease", tag),
    release_id: 5,
    request_id: requestId(5),
    publisher: { ...publisher("release", 90), event: "workflow_dispatch" },
  });
};

const INELIGIBLE_CASES: [string, string[], (fake: FakePipeline) => void][] = [
  ["no held prerelease", [], () => {}],
  ["only a superseded hold", [], (f) => addHold(f, "v1.2.1")],
  ["superseded explicit tag", ["v1.2.1"], (f) => addHold(f, "v1.2.1")],
  ["unknown explicit tag", ["v9.9.9"], () => {}],
  ["promoted release", [TAG], () => {}],
  [
    "bypassed release",
    [TAG],
    (f) => {
      f.records.set(
        `candidates/${TAG}.json`,
        candidateRecord("bypassed_latest"),
      );
      f.releases[0] = githubRelease(TAG, { prerelease: true });
    },
  ],
  [
    "active verification",
    [TAG],
    (f) => {
      f.published();
      f.verifying();
    },
  ],
  [
    "active same-tag renewal",
    [TAG],
    (f) => {
      f.published();
      f.verified("failure");
      f.runs["release-binaries.yml"] = [renewalRun(151, [25, 25])];
    },
  ],
  [
    "active ambiguous binaries run",
    [TAG],
    (f) => {
      f.published();
      f.verified("failure");
      f.runs["release-binaries.yml"] = [
        run(151, [25, 25], { display_title: "Release Native Binaries" }),
      ];
    },
  ],
  [
    "retagged GitHub release",
    [TAG],
    (f) => {
      f.published();
      f.verified("failure");
      f.releases[0] = githubRelease("v9.9.9", { id: 7, prerelease: true });
    },
  ],
  [
    "missing candidate record",
    [TAG],
    (f) => {
      f.records.clear();
      f.releases[0] = githubRelease(TAG, { prerelease: true });
    },
  ],
];

test("retry refuses ineligible and active releases with exit 1 and zero dispatches", async () => {
  for (const [label, args, setup] of INELIGIBLE_CASES) {
    const fake = new FakePipeline("promoted");
    setup(fake);
    const { host, dispatched, err } = retryHost(fake);
    assert.equal(await retryRelease(args, "/repo", host), 1, label);
    assert.deepEqual([dispatched, err.length], [[], 1], label);
  }
});

test("status warns about exactly the holds that retry accepts", async () => {
  const unrecorded = (fake: FakePipeline) => fake.records.clear();

  const byHand = (fake: FakePipeline) =>
    fake.candidate({ status: "held_prerelease" });

  const noLatest = (fake: FakePipeline) => {
    Object.assign(fake, { latest: null, releases: [], records: new Map() });
  };

  for (const [label, tag, setup, accepted] of [
    ["older", "v1.2.1", () => {}, false],
    ["older than unrecorded", "v0.10.0", unrecorded, false],
    ["older than edited by hand", "v1.2.1", byHand, true],
    ["newer", "v1.2.10", () => {}, true],
    ["no latest", "v1.2.1", noLatest, true],
  ] as [string, string, (fake: FakePipeline) => void, boolean][]) {
    const fake = new FakePipeline("promoted");
    setup(fake);
    addHold(fake, tag);
    const { host, dispatched, out } = retryHost(fake);
    await releaseStatus([], host);
    const warning = /Warning: held prereleases: .*/.exec(out.join("\n"))?.[0];
    assert.equal(warning?.includes(tag) ?? false, accepted, label);
    assert.equal(await retryRelease([tag], "/repo", host), accepted ? 0 : 1);
    assert.deepEqual(
      dispatched.map((sent) => sent.includes(`tag=${tag}`)),
      accepted ? [true] : [],
      label,
    );
  }
});

test("an unrecorded prerelease is selected only while newer than latest", async () => {
  for (const [tag, setup, selected, held] of [
    ["v1.2.1", () => {}, TAG, []],
    ["v1.2.4", () => {}, "v1.2.4", ["v1.2.4"]],
    ["v1.2.10", (f) => addHold(f, "v1.2.4"), "v1.2.10", ["v1.2.10", "v1.2.4"]],
  ] as [string, (fake: FakePipeline) => void, string, string[]][]) {
    const fake = new FakePipeline("promoted");
    setup(fake);
    fake.releases.push(githubRelease(tag, { id: 8, prerelease: true }));
    const { code, json } = await status(fake, []);
    assert.deepEqual(
      [json.tag, json.held_prereleases, code],
      [selected, held, held.length ? 1 : 0],
    );
    const { host, dispatched } = retryHost(fake);
    assert.equal(await retryRelease([], "/repo", host), 1);
    assert.deepEqual(dispatched, []);
  }
});

test("an active release run or draft is selected before a hold", async () => {
  for (const [phase, selected, exit] of [
    ["draft", TAG, 0],
    ["dispatched", undefined, 2],
  ] as const) {
    const fake = new FakePipeline(phase);
    addHold(fake, "v1.2.4");
    const { code, json } = await status(fake, []);
    assert.deepEqual([json.tag, code], [selected, exit], phase);
  }
});

test("watched retry ignores interleaved tags and promotes on the renewed request ID", async () => {
  const fake = new FakePipeline("verifying");
  fake.verified("failure");
  fake.runs["release-binaries.yml"] = [
    renewalRun(150, [10, 11], { conclusion: "success" }),
  ];
  fake.now = minute(25);
  const { host, dispatched, out, sleeps } = retryHost(fake, {
    tick: (tick) => {
      if (tick === 1)
        fake.runs["release-binaries.yml"]?.unshift(
          renewalRun(151, [25, 25], { conclusion: "failure", tag: "v9.9.9" }),
          renewalRun(152, [25, 25]),
        );
      if (tick === 2) {
        fake.runs["release-binaries.yml"] = [
          renewalRun(152, [25, 26], { conclusion: "success" }),
          renewalRun(151, [25, 25], { conclusion: "failure", tag: "v9.9.9" }),
        ];
        fake.candidate({ request_id: requestId(2) });
        fake.runs["verify-candidate.yml"]?.unshift(
          verifyRun(301, [26, 27], { request: requestId(2) }),
        );
      }
      if (tick === 3) {
        fake.runs["verify-candidate.yml"] = [
          verifyRun(301, [26, 28], {
            request: requestId(2),
            conclusion: "success",
          }),
        ];
        fake.candidate({ status: "promoted", request_id: requestId(2) });
        fake.latest = TAG;
      }
    },
  });
  const code = await retryRelease([TAG, "--watch"], "/repo", host);
  assert.equal(code, 0);
  assert.equal(dispatched.length, 1);
  assert.equal(sleeps.length, 3);
  assert.match(out.join("\n"), /waiting for reauthorization/);
  assert.match(out.at(-1) ?? "", /v1\.2\.3: promoted/);
});

test("watched retry refreshes the ref when renewal completes after the poll read", async () => {
  const fake = new FakePipeline("verifying");
  fake.verified("failure");
  fake.now = minute(27);
  fake.runs["release-binaries.yml"] = [
    renewalRun(150, [10, 11], { conclusion: "success" }),
  ];
  let binariesReads = 0;
  const baseCmd = fake.cmd;

  const wrappedCmd: Command = (file, args, cwd) => {
    const path = args[1] ?? "";
    if (path.includes("workflows/release-binaries.yml/runs")) {
      binariesReads += 1;
      if (binariesReads === 2) {
        fake.runs["release-binaries.yml"]?.unshift(
          renewalRun(151, [25, 25], { conclusion: "success" }),
        );
        fake.runs["verify-candidate.yml"]?.unshift(
          verifyRun(301, [25, 26], {
            request: requestId(2),
            conclusion: "success",
          }),
        );
        fake.candidate({ status: "promoted", request_id: requestId(2) });
        fake.latest = TAG;
      }
    }

    return baseCmd(file, args, cwd);
  };

  fake.cmd = wrappedCmd;
  const { host, out, sleeps } = retryHost(fake);
  assert.equal(await retryRelease([TAG, "--watch"], "/repo", host), 0);
  assert.equal(sleeps.length, 0);
  assert.match(out.at(-1) ?? "", /v1\.2\.3: promoted/);
});

test("watched retry holds an unchanged request only after the visibility window", async () => {
  const unchanged = new FakePipeline("verifying");
  unchanged.verified("failure");
  unchanged.now = minute(25);
  const { host, out } = retryHost(unchanged, {
    tick: (tick) => {
      if (tick === 1)
        unchanged.runs["release-binaries.yml"] = [
          renewalRun(151, [25, 25], { conclusion: "success" }),
        ];
    },
  });
  assert.equal(
    await retryRelease(
      [TAG, "--watch", "--interval-ms", "30000"],
      "/repo",
      host,
    ),
    1,
  );
  assert.match(out.join("\n"), /waiting for renewed request record/);
  assert.match(
    out.at(-1) ?? "",
    /reauthorization completed without renewing the request/,
  );
});

test("watched retry surfaces renewal and post-renewal dispatch failures", async () => {
  const renewalFail = new FakePipeline("verifying");
  renewalFail.verified("failure");
  renewalFail.now = minute(25);
  const { host, out } = retryHost(renewalFail, {
    tick: (tick) => {
      if (tick === 1)
        renewalFail.runs["release-binaries.yml"] = [
          renewalRun(151, [25, 26], { conclusion: "failure" }),
        ];
    },
  });
  assert.equal(await retryRelease([TAG, "--watch"], "/repo", host), 1);
  assert.match(out.at(-1) ?? "", /reauthorization workflow failed/);

  const dispatchFail = new FakePipeline("verifying");
  dispatchFail.verified("failure");
  dispatchFail.now = minute(25);
  const { host: dfHost, out: dfOut } = retryHost(dispatchFail, {
    tick: (tick) => {
      if (tick === 1) {
        dispatchFail.candidate({ request_id: requestId(2) });
        dispatchFail.runs["release-binaries.yml"] = [
          renewalRun(151, [25, 26], { conclusion: "failure" }),
        ];
      }
    },
  });
  assert.equal(await retryRelease([TAG, "--watch"], "/repo", dfHost), 1);
  assert.match(dfOut.at(-1) ?? "", /reauthorization workflow failed/);
});
