import assert from "node:assert/strict";
import { spawnSync, type SpawnSyncReturns } from "node:child_process";
import { test } from "node:test";
import {
  EGRESS_PROBES,
  OfflineFence,
  verifyFounderFence,
  type EgressProbe,
} from "../scripts/macos-e2e/lib/offline-fence.ts";
import {
  offlineRules,
  parseRuleCounters,
  ruleText,
  type RuleKind,
} from "../scripts/macos-e2e/lib/packet-filter.ts";
import {
  hasAbandonedCommands,
  run,
  type Execution,
} from "../scripts/macos-e2e/lib/process.ts";
import { quiesceHost } from "../scripts/macos-e2e/lib/quiesce.ts";
import type { RunSummary } from "../scripts/macos-e2e/lib/summary.ts";
import {
  supervise,
  type SupervisedRun,
} from "../scripts/macos-e2e/lib/supervise.ts";
import {
  COVERED_BY,
  EXPECTED,
  FakePacketFilter,
  FakeServices,
  HOST_UIDS,
  LANE_UID,
  SERVICE_UID,
  UIDS,
  commandExit,
  denySignals,
  passingSummary,
} from "./support/macos-e2e.ts";

const LANE = { user: "foreman-lane", uid: LANE_UID };

const refusal = (probe: EgressProbe) => ({
  status: "refused",
  code: "ECONNREFUSED",
  redirects: probe === "redirect" ? 1 : 0,
});

const FLUSH = /pfctl -a com\.apple\/com\.vulcancodehq\S* -F rules$/;

test("the offline rules cover every UID and limit only lanes on loopback", () => {
  const uids = { lanes: [701, 702], services: [703] };
  const rules = offlineRules(uids);
  assert.equal(rules.length, 4 * 3 + 2 * 2);
  assert.ok(rules.every((rule) => rule.startsWith("block return out log ")));
  assert.deepEqual(
    rules.filter((rule) => rule.includes(" lo0 ")),
    ["tcp", "udp"].flatMap((proto) =>
      [701, 702].map(
        (uid) =>
          `block return out log quick on lo0 proto ${proto} from any to any port < 49152 user = ${String(uid)}`,
      ),
    ),
  );
  for (const invalid of [
    { lanes: [], services: [703] },
    { lanes: [701], services: [] },
    { lanes: [701], services: [701] },
    { lanes: [0], services: [703] },
    { lanes: [501], services: [703] },
  ])
    assert.throws(() => offlineRules(invalid), JSON.stringify(invalid));
});

test(
  "pfctl expands the offline rules to exactly the text that identifies them",
  { skip: process.platform !== "darwin" && "pfctl is a macOS tool" },
  () => {
    const rules = offlineRules({ lanes: [701, 702], services: [703] });
    const result: SpawnSyncReturns<string> = spawnSync(
      "/sbin/pfctl",
      ["-n", "-v", "-f", "-"],
      { encoding: "utf8", input: `${rules.join("\n")}\n` },
    );
    assert.equal(result.status, 0);
    assert.deepEqual(result.stdout.trim().split("\n").sort(), rules.sort());
  },
);

test("each probe must advance the one rule that covers it", async () => {
  const pf = new FakePacketFilter();
  const fence = await OfflineFence.raise(pf.run, UIDS);
  for (const { user, uid } of [
    LANE,
    { user: "foreman-broker", uid: SERVICE_UID },
  ]) {
    const probed: string[] = [];
    await fence.verifyAccount({ user, uid }, (probe) => {
      probed.push(probe);
      pf.block(COVERED_BY[probe], uid, 2);

      return Promise.resolve(refusal(probe));
    });
    assert.deepEqual(probed, [
      ...EGRESS_PROBES,
      ...(uid === LANE_UID ? ["loopback-tcp", "loopback-udp"] : []),
    ]);
  }
  assert.deepEqual(fence.verifiedAccounts, ["foreman-broker", "foreman-lane"]);
  await fence.assertQuiet("after the negative control");
  assert.equal(fence.unexpectedBlockedPackets, 0);
});

test("the negative control fails closed", async () => {
  const covered = (probe: EgressProbe) => COVERED_BY[probe];

  const other = (probe: EgressProbe): RuleKind =>
    covered(probe) === "inet tcp" ? "inet udp" : "inet tcp";

  type Counted = [(probe: EgressProbe) => RuleKind, number][];
  const right: Counted = [[covered, LANE_UID]];
  const cases: [RegExp, object, Counted][] = [
    [/was connected/, { status: "connected" }, right],
    [/Invalid status/, { status: "ok" }, right],
    [/redirect probe took/, { redirects: 0 }, right],
    [/ipv4 probe took/, { redirects: undefined }, right],
    [/ipv4 probe took/, { redirects: 1 }, right],
    [/counted no ipv4 packet/, {}, []],
    [/counted no ipv4 packet/, {}, [[other, LANE_UID]]],
    [/counted no ipv4 packet/, {}, [[covered, SERVICE_UID]]],
    [/other packets during ipv4/, {}, [...right, [other, SERVICE_UID]]],
  ];
  for (const [reason, change, counted] of cases) {
    const pf = new FakePacketFilter();
    const fence = await OfflineFence.raise(pf.run, UIDS);
    await assert.rejects(
      fence.verifyAccount(LANE, (probe) => {
        for (const [kind, uid] of counted) pf.block(kind(probe), uid);

        return Promise.resolve({ ...refusal(probe), ...change });
      }),
      reason,
    );
    assert.deepEqual(fence.verifiedAccounts, []);
  }
});

test("a sample without the exact rule set fails closed", async () => {
  const quiet = ruleText("inet6 udp", SERVICE_UID);
  const changes: Record<string, (pf: FakePacketFilter) => void> = {
    "one missing rule that never counted": (pf) => {
      pf.counters.delete(quiet);
    },
    "every rule missing": (pf) => {
      pf.counters.clear();
    },
    "an added rule": (pf) => {
      pf.counters.set("pass out quick all", 0);
    },
    "a rule for another UID": (pf) => {
      pf.counters.delete(quiet);
      pf.counters.set(ruleText("inet6 udp", 799), 0);
    },
    "a reset counter": (pf) => {
      pf.counters.set(ruleText("inet tcp", LANE_UID), 0);
    },
  };
  for (const [name, change] of Object.entries(changes)) {
    const pf = new FakePacketFilter();
    pf.block("inet tcp", LANE_UID, 2);
    const fence = await OfflineFence.raise(pf.run, UIDS);
    await fence.assertQuiet("before the change");
    change(pf);
    await assert.rejects(fence.assertQuiet("after the change"), name);
    const changed = OfflineFence.raise(pf.run, UIDS);
    if (name === "a reset counter") await changed;
    else await assert.rejects(changed, /offline rule/, name);
  }
  const pf = new FakePacketFilter();
  const counterOnly = pf.rules().split("\n").slice(3).join("\n");
  assert.throws(() => parseRuleCounters(counterOnly, offlineRules(UIDS)));
});

test("lowering the fence releases only what raising it added", async () => {
  for (const ipv6Route of [false, true]) {
    const pf = Object.assign(new FakePacketFilter(), { ipv6Route });
    const fence = await OfflineFence.raise(pf.run, UIDS);
    pf.commands.length = 0;
    await fence.lower();
    await fence.lower();
    const [token, rules] = pf.commands.slice(-2);
    assert.equal(token, "/sbin/pfctl -X 987654");
    assert.match(rules ?? "", FLUSH);
    assert.equal(pf.commands.length, ipv6Route ? 2 : 3);
  }
});

test("a partly raised fence is lowered", async () => {
  for (const [failOn, released] of [
    [" -f -", []],
    ["-E", []],
    ["route -n add", ["/sbin/pfctl -X 987654"]],
    ["-vs", [/route -n delete/, "/sbin/pfctl -X 987654"]],
  ] as const) {
    const pf = Object.assign(new FakePacketFilter(), { failOn });
    await assert.rejects(OfflineFence.raise(pf.run, UIDS), failOn);
    const commands = pf.commands.slice(-1 - released.length);
    assert.match(commands.pop() ?? "", FLUSH);
    for (const [index, expected] of released.entries())
      if (typeof expected === "string") assert.equal(commands[index], expected);
      else assert.match(commands[index] ?? "", expected);
  }
});

test("the founder fence accepts only the kernel's EPERM", async () => {
  const outcomes =
    (change: object = {}) =>
    (probe: EgressProbe) =>
      Promise.resolve({ ...refusal(probe), code: "EPERM", ...change });

  await verifyFounderFence(outcomes());
  for (const change of [
    { code: "EHOSTUNREACH" },
    { code: "unknown" },
    { status: "connected" },
    { status: "silent" },
    { status: "ok" },
    { redirects: 0 },
    { redirects: undefined },
  ])
    await assert.rejects(
      verifyFounderFence(outcomes(change)),
      JSON.stringify(change),
    );
});

async function superviseWith(
  pf: FakePacketFilter,
  overrides: Partial<SupervisedRun> = {},
  failOn = "",
) {
  const fence = await OfflineFence.raise(pf.run, UIDS);
  for (const user of EXPECTED.accounts)
    await fence.verifyAccount(
      { user, uid: user === LANE.user ? LANE_UID : SERVICE_UID },
      (probe) => {
        pf.block(
          COVERED_BY[probe],
          user === LANE.user ? LANE_UID : SERVICE_UID,
        );

        return Promise.resolve(refusal(probe));
      },
    );
  pf.commands.length = 0;
  pf.failOn = failOn;
  const written: RunSummary[] = [];
  const summary = passingSummary();
  const problems = supervise(summary, EXPECTED, {
    fence,
    runScenarios: () => Promise.resolve(),
    quiesce: () => Promise.resolve(),
    interrupted: () => false,
    writeSummary: (final) => written.push(final),
    report: () => null,
    ...overrides,
  });

  return { problems, summary, written };
}

const lowered = (pf: FakePacketFilter) =>
  FLUSH.test(pf.commands.at(-1) ?? "") &&
  pf.commands.includes("/sbin/pfctl -X 987654");

test("a supervised run samples PF after the services stop, then lowers the fence", async () => {
  const pf = new FakePacketFilter();
  const { problems, summary, written } = await superviseWith(pf, {
    quiesce: () => {
      pf.commands.push("quiesce");

      return Promise.resolve();
    },
  });
  assert.deepEqual(await problems, []);
  assert.equal(pf.commands[0], "quiesce");
  assert.match(pf.commands[1] ?? "", / -vs rules$/);
  assert.ok(lowered(pf));
  assert.deepEqual(written, [summary]);
});

test("every failure around the scenarios fails the verdict and lowers the fence", async () => {
  const reject = () => Promise.reject(new Error("synthetic"));

  const cases: [string, Partial<SupervisedRun>, string][] = [
    ["scenario-run", { runScenarios: reject }, ""],
    ["quiesce", { quiesce: reject }, ""],
    ["interrupted", { interrupted: () => true }, ""],
    ["final-egress-check", {}, "-vs"],
    ["teardown", {}, "-X"],
  ];
  for (const [failure, overrides, failOn] of cases) {
    const pf = new FakePacketFilter();
    const { problems, summary, written } = await superviseWith(
      pf,
      overrides,
      failOn,
    );
    assert.ok((await problems).includes(`${failure} failed`), failure);
    assert.deepEqual(summary.failures, [failure]);
    assert.equal(written.length, 1);
    assert.ok(lowered(pf), failure);
  }
});

test("a packet that a service sends while it stops fails the verdict", async () => {
  const pf = new FakePacketFilter();
  const { problems, summary } = await superviseWith(pf, {
    quiesce: () => {
      pf.block("inet udp", SERVICE_UID, 3);

      return Promise.resolve();
    },
  });
  assert.notDeepEqual(await problems, []);
  assert.equal(summary.offline.verified, false);
  assert.equal(summary.offline.unexpected_blocked_packets, 3);
});

test("a summary that cannot be written still leaves the fence lowered", async () => {
  const pf = new FakePacketFilter();
  const { problems } = await superviseWith(pf, {
    writeSummary: () => {
      throw new Error("no space left");
    },
  });
  await assert.rejects(problems, /no space left/);
  assert.ok(lowered(pf));
});

const quiesce = ({ execute, clock }: FakeServices) =>
  quiesceHost(HOST_UIDS, { urgent: true, execute, clock });

test("quiesce ends every job and proves that no lane process is left", async () => {
  const services = new FakeServices();
  for (const name of ["foremand", "brokerd", "diagd"])
    services.loaded.add(`com.vulcancodehq.foreman.${name}`);
  services.processes.set(701, 3).set(702, 1);
  services.endedPerKill = 1;
  await quiesce(services);
  assert.deepEqual([...services.loaded], []);
  assert.deepEqual([...services.processes.values()], [0, 0]);
  await quiesce(new FakeServices());
});

test("quiesce fails when a command fails or a process survives", async () => {
  const sudoError = commandExit(1, "", "sudo: a password is required\n");

  const listing = (row: string) =>
    commandExit(0, `${String(process.pid)} 501 501\n${row}\n`);

  const broker = "print system/com.vulcancodehq.foreman.brokerd";
  const cases: [RegExp, string, Execution][] = [
    [/could not be signalled/, "pkill", sudoError],
    [/could not be signalled/, "pkill", commandExit(3)],
    [/ps ended with 1/, "/bin/ps", commandExit(1)],
    [/listing is incomplete/, "/bin/ps", commandExit(0, "1 0 0\n")],
    [/listing is malformed/, "/bin/ps", listing("789 ? ?")],
    [/listing is malformed/, "/bin/ps", listing("789 501")],
    [/listing is malformed/, "/bin/ps", listing("789 501 501 1")],
    [/brokerd was inconclusive/, broker, sudoError],
    [/diagd to leave launchd/, "bootout", sudoError],
    [/last process of foreman-routed/, "pkill", commandExit(0)],
  ];
  for (const [reason, command, answer] of cases) {
    const services = new FakeServices();
    services.answers.set(command, answer);
    if (command === "bootout")
      services.loaded.add("com.vulcancodehq.foreman.diagd");
    if (reason.source.includes("routed")) services.processes.set(702, 1);
    const pf = new FakePacketFilter();
    const { problems, summary } = await superviseWith(pf, {
      quiesce: () => quiesce(services),
      report: (message) => {
        assert.match(message, reason);
      },
    });
    assert.ok((await problems).includes("quiesce failed"), String(reason));
    assert.deepEqual(summary.failures, ["quiesce"]);
    assert.ok(lowered(pf), String(reason));
  }
});

test("a command that ended or never started is not abandoned", async (t) => {
  for (const code of ["process.exit(3)", "process.kill(process.pid, 9)"])
    await assert.rejects(run(process.execPath, ["-e", code]));
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const unstarted = run("/nonexistent/program", []);
  t.mock.timers.tick(30_000);
  await assert.rejects(unstarted, /program ended with timeout/);
  assert.ok(!hasAbandonedCommands());
});

test("quiesce looks up no job while an abandoned child that refuses signals runs", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  for (const released of [true, false]) {
    const endChildren = denySignals(t);
    const wait = run(process.execPath, ["-e", "setInterval(String, 1000)"]);
    t.mock.timers.tick(30_000);
    await assert.rejects(wait, /node ended with timeout/);
    const services = new FakeServices();
    let polls = 0;

    const pause = async (milliseconds: number) => {
      assert.ok(hasAbandonedCommands());
      assert.deepEqual(services.commands, []);
      polls += 1;
      if (released && polls === 3) await endChildren();
      await services.clock.pause(milliseconds);
    };

    const clock = { now: services.clock.now, pause };
    const { execute } = services;
    const quiesced = quiesceHost(HOST_UIDS, { urgent: false, execute, clock });
    if (released) await quiesced;
    else await assert.rejects(quiesced, /abandoned commands to end/);
    assert.equal(polls === 3, released);
    assert.ok(services.commands.some((command) => command.includes("pkill")));
    await endChildren();
    assert.ok(!hasAbandonedCommands());
  }
});
