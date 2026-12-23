import assert from "node:assert/strict";
import { after, test } from "node:test";
import { jsonRecord } from "../scripts/distribution/json.ts";
import {
  computeManifestDigest,
  parsePromotionRecord,
} from "../scripts/packaging/promotion-record.ts";
import { parseCandidatePublication } from "../scripts/packaging/release-records.ts";
import { releaseStateStore } from "../scripts/packaging/release-state.ts";
import { takeSandboxClient } from "../scripts/packaging/sandbox-evidence.ts";
import {
  changeRecord,
  foreignReceipts,
  refusedArtifacts,
  refusedExecutions,
  refusedExemptions,
  refusedIntents,
  refusedRecords,
  refusedRuns,
  refusedSelections,
  refusedStates,
  unconfirmedReleases,
} from "./support/promotion-refusals.ts";
import { goldenCandidate } from "./support/promotion-golden.ts";
import {
  addedSuitesScenario,
  allSuites,
  artifactId,
  heldRelease,
  promoter,
  sandboxRunId,
  sandboxToken,
  someSuites,
  trustedCheckout,
  unmappedScenario,
  type HeldRelease,
} from "./support/release-promotion.ts";
import type { HostFaults } from "./support/release-host.ts";
import {
  at,
  baselineTag,
  candidatePath,
  noBaseline,
  publicationLab,
  releaseTag,
  requestIds,
  type Lab,
} from "./support/release-publication.ts";

const [requestId = "", otherRequest = ""] = requestIds;
const receiptPath = `promotions/${requestId}.json`;
const patch = 'PATCH releases/7 {"prerelease":false,"make_latest":"true"}';

let openedLab: Promise<Lab> | undefined;

const sharedLab = () => (openedLab ??= publicationLab());

after(async () => (await openedLab)?.f.cleanup());

async function refuse(p: HeldRelease, promotion: () => Promise<unknown>) {
  const records = p.host.state.files();
  p.host.log.length = 0;
  await assert.rejects(
    promotion,
    (error) => error instanceof Error && !(error instanceof TypeError),
  );
  assert.deepEqual(p.host.log, []);
  assert.deepEqual(p.host.state.files(), records);
}

test("the manifest digest matches the vectors shared with foreman-sandbox", () => {
  assert.equal(
    computeManifestDigest(goldenCandidate),
    "4878b8f598602f9f865a72ae20cf65e42224a3bd60c9717daebe0a2977ce2e46",
  );
  assert.equal(
    computeManifestDigest({
      ...goldenCandidate,
      baseline_transition: noBaseline,
    }),
    "f8e33b8cfe324b0def6ca21140d8c355264609e0e403e57d7f29dd2c97c967b6",
  );
});

test("a verified release becomes latest and consumes its request", async (t) => {
  const lab = await sharedLab();
  for (const [name, route, build] of [
    ["live run", "live_run", (p: HeldRelease) => p.scenario()],
    ["exemption", "exemption", (p: HeldRelease) => p.scenario([])],
    ["unmapped file with every suite", "live_run", unmappedScenario],
    ["suites added to an empty floor", "live_run", addedSuitesScenario],
  ] as const)
    await t.test(name, async () => {
      const p = heldRelease(lab);
      const candidate = parseCandidatePublication(p.candidate());
      const manifest_digest = computeManifestDigest(candidate);
      const plan = {
        tag: releaseTag,
        release_id: 7,
        route,
        request_id: requestId,
        manifest_digest,
      };
      const scenario = build(p);
      const records = p.host.state.files();
      assert.deepEqual(await p.promote(scenario, {}, { dryRun: true }), {
        status: "dry_run",
        ...plan,
      });
      assert.deepEqual(p.host.log, []);
      assert.deepEqual(p.host.state.files(), records);
      assert.deepEqual(await p.promote(scenario), {
        status: "promoted",
        ...plan,
      });
      assert.deepEqual(p.host.log, [patch, "state v0.1.0: promoted"]);
      assert.equal(p.host.catalog.latest?.id, 7);
      const files = p.host.state.files();
      const { sandbox_artifact_digest } = jsonRecord(files[receiptPath]);
      assert.match(String(sandbox_artifact_digest), /^sha256:[0-9a-f]{64}$/);
      assert.deepEqual(files, {
        [candidatePath]: { ...candidate, status: "promoted" },
        [receiptPath]: {
          schema_version: 1,
          kind: "promotion_record",
          repository: "vulcancodehq/foreman",
          tag: releaseTag,
          version: "0.1.0",
          request_id: requestId,
          release_id: 7,
          manifest_digest,
          route,
          sandbox_run_id: sandboxRunId,
          sandbox_run_attempt: 1,
          sandbox_artifact_id: artifactId,
          sandbox_artifact_digest,
          promoted_at: at(10).toISOString(),
          promoter,
        },
      });
      await refuse(p, () => p.promote(scenario));
    });
});

test("a release without an approved baseline is never promoted automatically", async () => {
  const p = heldRelease(await sharedLab(), {}, () => {});
  for (const suites of [[], someSuites, allSuites])
    await refuse(p, () => p.promote(p.scenario(suites)));
});

test("the sandbox must have used the evaluator that main still has", async (t) => {
  const lab = await sharedLab();
  const p = heldRelease(lab);
  const main = trustedCheckout(lab);

  t.after(main.remove);

  const promote = (evaluator: string, suites = someSuites) => {
    const scenario = p.scenario(suites);
    scenario.evidence.triage.evaluator_commit_sha = evaluator;

    return p.promote(scenario, {}, { cwd: main.cwd, dryRun: true });
  };

  const triaged = main.head();
  const branch = main.mergeBranch();
  for (const suites of [[], someSuites]) {
    assert.equal((await promote(triaged, suites)).status, "dry_run");
    await refuse(p, () => promote(branch, suites));
  }
  for (const path of [
    "verification/impact-map.yaml",
    "scripts/triage-impact.ts",
    "scripts/impact-map.ts",
    "scripts/packaging/cargo-version.ts",
    "scripts/distribution/json.ts",
  ]) {
    const before = main.head();
    const after = main.commit(path);
    await refuse(p, () => promote(before));
    await promote(after);
  }
});

test("unsound sandbox evidence never writes on either route", async (t) => {
  const p = heldRelease(await sharedLab());
  const shared = { ...refusedRuns, ...refusedArtifacts, ...refusedIntents };
  for (const [route, suites, changes] of [
    ["exemption", [], { ...shared, ...refusedExemptions }],
    ["live run", someSuites, { ...shared, ...refusedSelections }],
    ["live run", someSuites, refusedExecutions],
  ] as const)
    for (const [name, change] of Object.entries(changes))
      await t.test(`${route}, ${name}`, () => {
        const scenario = p.scenario([...suites]);
        change(scenario);

        return refuse(p, () => p.promote(scenario));
      });
  assert.equal((await p.promote(p.scenario())).route, "live_run");
});

test("receipts of suites that did not run are refused", async () => {
  const p = heldRelease(await sharedLab());
  for (const change of [
    { observed_previous_version: "0.0.9" },
    { delegated_acceptance: { ok: true, assertion_count: 1, failed_count: 0 } },
  ]) {
    const scenario = p.scenario(["launch-stop-reclaim"]);
    Object.assign(scenario.evidence.execution ?? {}, change);
    await refuse(p, () => p.promote(scenario));
  }
});

test("malformed or mismatched requests never write", async () => {
  const p = heldRelease(await sharedLab());
  for (const request of [
    { tag: "0.1.0" },
    { tag: "v0.1.0 --force" },
    { request_id: "00000000-0000-1000-8000-000000000001" },
    { request_id: otherRequest },
    { sandbox_run_id: Number.NaN },
    { sandbox_run_id: 0 },
    { sandbox_run_attempt: 2 },
  ])
    await refuse(p, () => p.promote(p.scenario(), request));
});

test("a release or record that changed stops before the release is updated", async (t) => {
  const lab = await sharedLab();
  for (const [name, change] of Object.entries(refusedStates)) {
    await t.test(name, () => {
      const p = heldRelease(lab);
      const scenario = p.scenario();
      change(p);

      return refuse(p, () => p.promote(scenario));
    });

    await t.test(`${name} during verification`, async () => {
      const p = heldRelease(lab);
      const scenario = p.scenario();
      scenario.downloading = () => change(p);
      await assert.rejects(p.promote(scenario));
      assert.equal(p.host.log.includes(patch), false);
      assert.equal(p.host.state.files()[receiptPath], undefined);
    });
  }
  for (const [name, change] of Object.entries(refusedRecords))
    await t.test(name, () => {
      const p = heldRelease(lab);
      changeRecord(p, change);

      return refuse(p, () => p.promote(p.scenario()));
    });

  await t.test("request renewed during verification", async () => {
    const p = heldRelease(lab);
    const scenario = p.scenario();
    scenario.downloading = () => p.publish({ source: { mode: "reauthorize" } });
    await assert.rejects(p.promote(scenario));
    assert.equal(p.host.log.includes(patch), false);
  });
});

test("an unconfirmed latest release leaves the request unrecorded", async (t) => {
  const lab = await sharedLab();
  for (const [name, patched] of Object.entries(unconfirmedReleases))
    await t.test(name, async () => {
      const faults: HostFaults = {};
      const p = heldRelease(lab, faults);
      faults.patched = patched(p);
      const scenario = p.scenario();
      const records = p.host.state.files();
      await assert.rejects(p.promote(scenario), /has no promotion record/);
      assert.deepEqual(p.host.log, [patch]);
      assert.deepEqual(p.host.state.files(), records);
      await refuse(p, () => p.promote(scenario));
    });

  await t.test("candidate record changed after the update", async () => {
    const faults: HostFaults = {};
    const p = heldRelease(lab, faults);
    const scenario = p.scenario();
    faults.patched = () => {
      changeRecord(p, { expires_at: at(60).toISOString() });
    };
    await assert.rejects(p.promote(scenario), /has no promotion record/);
    assert.equal(p.host.state.files()[receiptPath], undefined);
  });
});

test("promotion waits a bounded time for the sandbox run to finish", async () => {
  const p = heldRelease(await sharedLab());
  const waits: number[] = [];

  const runningUntil = (finish: number, conclusion = "success") => {
    waits.length = 0;
    const scenario = p.scenario();
    Object.assign(scenario.run, { status: "in_progress", conclusion: null });
    scenario.slept = (elapsed) => {
      waits.push(elapsed);
      if (elapsed >= finish)
        Object.assign(scenario.run, { status: "completed", conclusion });
    };

    return scenario;
  };

  const endless = runningUntil(Infinity);
  await refuse(p, () => p.promote(endless));
  assert.equal(waits.at(-1), 60_000);
  assert.deepEqual(
    endless.readTimeouts,
    Array.from({ length: 12 }, (_, read) => 60_000 - read * 5_000),
  );
  const slow = Object.assign(runningUntil(Infinity), { readMs: 900.5 });
  await refuse(p, () => p.promote(slow));
  assert.ok(slow.readTimeouts.every((ms) => Number.isInteger(ms) && ms > 0));
  assert.ok((waits.at(-1) ?? 0) <= 60_000);
  const crossing = runningUntil(Infinity);
  crossing.clock.observationMs = 0.1;
  crossing.slept = (elapsed) => {
    if (elapsed > 59_999) crossing.clock.elapsed = 59_999.95;
  };
  await refuse(p, () => p.promote(crossing));
  assert.equal(crossing.readTimeouts.length, 12);
  assert.ok(crossing.readTimeouts.every((ms) => ms >= 1));
  const spent = Object.assign(runningUntil(Infinity), { readMs: 59_999.5 });
  await refuse(p, () => p.promote(spent));
  assert.deepEqual(waits, []);
  const late = Object.assign(p.scenario(), { readMs: 60_001 });
  await refuse(p, () => p.promote(late));
  await refuse(p, () => p.promote(runningUntil(5_000, "cancelled")));
  await p.promote(runningUntil(10_000));
  assert.deepEqual(waits, [5_000, 10_000]);
});

test("the sandbox token leaves the environment and never mixes with others", () => {
  const env: NodeJS.ProcessEnv = {
    PATH: "/bin",
    GH_TOKEN: "foreman",
    GITHUB_TOKEN: "foreman",
    SANDBOX_EVIDENCE_READ_TOKEN: sandboxToken,
  };
  const client = takeSandboxClient(env);
  assert.deepEqual(env, {
    PATH: "/bin",
    GH_TOKEN: "foreman",
    GITHUB_TOKEN: "foreman",
  });
  assert.deepEqual(client.env, { PATH: "/bin" });
  assert.throws(() => takeSandboxClient(env));
});

test("a request is recorded once, even if its candidate is held again", async () => {
  const p = heldRelease(await sharedLab());
  const { recordPromotion, readRequest, update } = releaseStateStore(
    p.host.command,
  );
  const scenario = p.scenario();
  await p.promote(scenario);
  const receipt = parsePromotionRecord(p.host.state.files()[receiptPath]);
  const candidate = parseCandidatePublication(p.candidate());

  const refuseRecord = (
    key: string,
    held: Partial<typeof candidate>,
    receiptId = key,
  ) => {
    update(releaseTag, () => ({
      draft: null,
      candidate: { ...candidate, status: "held_prerelease", ...held },
    }));
    const records = p.host.state.files();
    assert.throws(() =>
      recordPromotion(releaseTag, key, () => ({
        ...receipt,
        request_id: receiptId,
      })),
    );
    assert.deepEqual(p.host.state.files(), records);
  };

  const other = { request_id: otherRequest };
  refuseRecord(otherRequest, { ...other, status: "promoted" });
  refuseRecord(otherRequest, { ...other, status: "bypassed_latest" });
  refuseRecord(otherRequest, other, requestId);
  refuseRecord(otherRequest, {});
  refuseRecord(requestId, {});
  assert.deepEqual(readRequest(releaseTag, requestId).promotion, receipt);
  p.release.prerelease = true;
  p.host.catalog.promote(baselineTag);
  await refuse(p, () => p.promote(scenario));
});

test("a promotion receipt refuses fields outside the shared contract", async () => {
  const p = heldRelease(await sharedLab());
  await p.promote(p.scenario());
  const receipt = parsePromotionRecord(p.host.state.files()[receiptPath]);
  for (const change of foreignReceipts)
    assert.throws(
      () => parsePromotionRecord({ ...receipt, ...change }),
      JSON.stringify(change),
    );
});
