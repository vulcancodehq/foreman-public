import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { test, type TestContext } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import { list, rows, text } from "../scripts/packaging/json-fields.ts";
import { reply } from "../scripts/macos-e2e/drivers/stub-hc.ts";
import { commitAll } from "../scripts/macos-e2e/lib/fixture-git.ts";
import { FIXTURE_REPO } from "../scripts/macos-e2e/lib/fixture.ts";
import { isPrivate } from "../scripts/macos-e2e/lib/foreman.ts";
import { isGone, until } from "../scripts/macos-e2e/lib/process.ts";
import {
  withCompanion,
  type Companion,
} from "../scripts/macos-e2e/lib/services.ts";
import {
  checkBasePruning,
  checkRefineReader,
  passState,
  reader,
  showsWork,
} from "../scripts/macos-e2e/scenarios/loopback-refine-bridge-prune.ts";
import { FakeServices, temporaryDirectory } from "./support/macos-e2e.ts";

function stubHc(t: TestContext) {
  const dir = temporaryDirectory(t);
  mkdirSync(join(dir, "terminals"));

  const hc = (...args: string[]) => {
    const { error, output } = reply(dir, args);

    return error ? { failed: error.kind } : jsonRecord(output);
  };

  return { dir, hc };
}

const WORKING =
  "process.stdout.write('\\u001b]7501;state=working:app=foreman\\u001b\\\\'); setTimeout(() => {}, 20000)";
const MIRROR = ["--label", "foreman_mirror=1"];
const RUN = ["run", "--bg", "--no-notify", "--outlive-parent"];
const FOLLOWER = ["--json", "--", process.execPath, "-e", WORKING];

test("the stub hc keeps a terminal through every command of the bridge", async (t) => {
  const { dir, hc } = stubHc(t);
  const labels = [...MIRROR, "--label", "foreman_id=lane:1"];
  const named = ["--parent", "t0", "--name", "fm-a-7-1"];
  const address = text(hc(...RUN, ...named, ...labels, ...FOLLOWER), "address");

  const listed = (...args: string[]) =>
    rows(hc("ls", ...args, "--json"), "terminals").map((row) => row.address);

  await until("the follower to print its state", () =>
    Promise.resolve(showsWork(dir, "lane:1", "-7-")),
  );
  assert.equal(showsWork(dir, "lane:1", "-8-"), false);
  assert.equal(showsWork(dir, "review:"), false);
  assert.deepEqual(listed("--all", ...labels), [address]);
  assert.deepEqual(listed("--label", "foreman_id=lane:2"), []);
  assert.partialDeepStrictEqual(hc("get", address, "--json"), {
    address,
    parent: "t0",
    state: "live",
    labels: { foreman_mirror: "1", foreman_id: "lane:1" },
  });
  assert.deepEqual(hc("rm", address), { failed: "still_running" });
  hc("kill", address);
  await until("the follower to end", () =>
    Promise.resolve(hc("get", address, "--json").state === "finished"),
  );
  assert.deepEqual(listed(), []);
  assert.deepEqual(listed("--all"), [address]);
  hc("rm", address);
  assert.deepEqual(hc("get", address, "--json"), { failed: "not_found" });
});

test("the stub hc refuses and records a call that the bridge must not make", (t) => {
  const { dir, hc } = stubHc(t);
  const refused = [
    [],
    ["send", "t1", "text"],
    ["ls"],
    ["ls", "--json", "--label", "no-value"],
    ["get", "t1"],
    ["get", "--json"],
    ["kill"],
    ["rm", "t1", "t2"],
    [...RUN, "--parent", "t0", "--json"],
    [...RUN, ...FOLLOWER],
    [...RUN, "--no-parent", "--json", "--", ""],
    [...RUN, "--parent", "t0", "--no-parent", ...FOLLOWER],
    ["run", "--parent", "t0", ...FOLLOWER],
  ];
  for (const args of refused)
    assert.deepEqual(hc(...args), { failed: "usage" }, args.join(" "));
  const missing = [...RUN, "--no-parent", "--json", "--", join(dir, "none")];
  assert.deepEqual(hc(...missing), { failed: "spawn_failed" });
  assert.deepEqual(hc("kill", "t1"), { failed: "not_found" });
  const stub = "../scripts/macos-e2e/drivers/stub-hc.ts";
  const command = [resolve(import.meta.dirname, stub), "get", "t1", "--json"];
  const env = { ...process.env, FOREMAN_E2E_HC_DIR: dir };
  const { status, stderr } = spawnSync(process.execPath, command, { env });
  const { error } = jsonRecord(JSON.parse(String(stderr)));
  assert.deepEqual([status, jsonRecord(error).kind], [2, "not_found"]);
  const calls = readFileSync(join(dir, "calls.jsonl"), "utf8").trim();
  assert.equal(calls.split("\n").length, refused.length + 3);
});

test("a companion program has ended before the work or its failure is reported", async () => {
  type Work = (companion: Companion) => Promise<unknown>;

  const start = async (onSigterm: string, work: Work) => {
    let pid = 0;
    const program = `process.on("SIGTERM", () => {${onSigterm}}); console.log(process.pid); setTimeout(() => {}, 20000)`;
    const command = [process.execPath, "-e", program];
    const options = { stopTimeoutMs: onSigterm ? 10_000 : 50 };
    try {
      return await withCompanion(command, options, async (companion) => {
        const printed = () => Promise.resolve(companion.stdout() || false);

        pid = Number(await until("the program to start", printed));

        return work(companion);
      });
    } finally {
      assert.ok(pid > 0 && isGone(pid));
    }
  };

  const failure = new Error("Synthetic failure");

  const fail = () => Promise.reject(failure);

  assert.equal(await start("process.exit(0)", ({ stop }) => stop()), 0);
  await assert.rejects(start("process.exit(0)", fail), failure);
  await assert.rejects(start("", fail), failure);
});

test("the installed foreman refuses a second reader and a cursor that goes back", async (t) => {
  const help = ["refine", "pass-state", "--help"];
  if (spawnSync("foreman", help).status !== 0) {
    t.skip("no foreman with pass-state is installed");

    return;
  }
  const path = join(temporaryDirectory(t), "pass.json");

  const run = (args: readonly string[]) =>
    spawnSync("foreman", [...args, "--json"], { encoding: "utf8" });

  const host: Parameters<typeof passState>[0] = {
    foreman: (args) =>
      Promise.resolve(jsonRecord(JSON.parse(run(args).stdout))),
    exitCode: (args) => Promise.resolve(run(args).status ?? -1),
  };
  const { apply, isRefused } = passState(host, path);

  await apply("arm-reader", ...reader("r1", 10));
  await apply("reserve", "--issues", "7");
  assert.equal(isPrivate(path), true);
  const before = readFileSync(path, "utf8");
  assert.equal(await isRefused("arm-reader", ...reader("r2", 10)), true);
  assert.equal(await isRefused("consume-reader", ...reader("r1", 9)), true);
  assert.equal(readFileSync(path, "utf8"), before);
  const state = await apply("consume-reader", ...reader("r1", 12));
  assert.deepEqual(
    [state.event_cursor, state.pending_reader, list(state, "in_progress")],
    [12, null, [7]],
  );
  assert.equal(await isRefused("arm-reader", ...reader("r2", 11)), true);
  assert.equal(await isRefused("arm-reader", ...reader("r2", 12)), false);
});

test("the pruning steps need four trees before a restart and the newest three after it", async (t) => {
  const source = temporaryDirectory(t);
  const mirror = join(source, "mirrors", `${FIXTURE_REPO}.git`);
  mkdirSync(mirror, { recursive: true });
  writeFileSync(join(mirror, "file"), "synthetic");
  const headSha = await commitAll(mirror);
  const beside = [".git", ".git.digest", "0"].map((end) => headSha + end);
  beside.push(`.retired-${headSha}`, "D".repeat(40), "g".repeat(40));

  const prune = async (isCapped: boolean, first: number, last?: number) => {
    let [trees, isSweeping] = [[headSha], true];
    const results: boolean[] = [];

    const diagnose = (op: string, params: object) => {
      if (op === "diag.pr_check")
        trees.push(text(jsonRecord(params), "commit_sha"));
      if (isSweeping) trees = trees.slice(-3);

      return Promise.resolve({ ok: true, code: "", message: "", result: {} });
    };

    const restart = () => {
      [trees, isSweeping] = [trees.slice(first, last), isCapped];

      return Promise.resolve();
    };

    const listBases = () => Promise.resolve([...beside, ...trees].join("\n"));

    await checkBasePruning(
      (_id, ok) => results.push(ok),
      { headSha, source, diagnose },
      { restart, listBases },
    );

    return results.slice(-2);
  };

  assert.deepEqual(await prune(false, -3), [true, true]);
  assert.deepEqual(await prune(true, -3), [false, true]);
  for (const [first = 0, last] of [[0], [0, 3], [9]])
    assert.deepEqual(await prune(false, first, last), [true, false]);
});

test("the reader steps need two ordered notices on one live stream, which a replay cannot give", async () => {
  const refine = async (seqs: readonly number[], isOpen = true) => {
    const actions = ["armed", "", "refused", "", "refused", "armed"];
    const left = [...seqs];
    let stdout = "";

    const foreman = (args: readonly string[]) => {
      const [verb = "", , step, , path = ""] = args;
      const notice = { notice_id: args.at(-1) };
      const seq = verb === "notify" && left.shift();
      if (seq) stdout += `${JSON.stringify({ seq, event: notice })}\n`;
      assert.ok(stdout || step !== "reserve", "reserved before a marker");
      if (verb === "refine") writeFileSync(path, "", { mode: 0o600 });
      const action = verb === "refine" ? actions.shift() : "";
      const event_cursor = Number(args.at(-1)) || 2;
      const kept = { pending_reader: null, in_progress: [7] };

      return Promise.resolve({ ...kept, action, event_cursor, notice });
    };

    const stop = () => Promise.resolve(0);

    const events = { stdout: () => stdout, isRunning: () => isOpen, stop };
    const results: boolean[] = [];
    await checkRefineReader(
      {
        foreman,
        clock: new FakeServices().clock,
        exitCode: () => Promise.resolve(1),
        withCompanion: (_command, _options, work) => work(events),
      },
      (_id, ok) => results.push(ok),
    );

    return results;
  };

  assert.deepEqual(await refine([3, 5]), [true, true, true]);
  await assert.rejects(refine([3]), /Timed out/);
  for (const second of [2, 3])
    await assert.rejects(refine([3, second]), /did not stream/);
  await assert.rejects(refine([3, 5], false), /did not stream/);
});
