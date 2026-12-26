import assert from "node:assert/strict";
import { test } from "node:test";
import { reauthorizeTitle } from "../scripts/release-pipeline.ts";
import { retryRelease } from "../scripts/retry-release.ts";
import type { Command } from "../scripts/release.ts";
import {
  FakePipeline,
  minute,
  requestId,
  run,
  statusHost,
  TAG,
  verifyRun,
} from "./support/release-pipeline.ts";
import { publicationLab } from "./support/release-publication.ts";

const RETRY_A = "11111111-1111-4111-8111-111111111111";
const RETRY_B = "22222222-2222-4222-8222-222222222222";

const renewalRun = (
  id: number,
  retryId: string,
  conclusion?: "success" | "failure",
) =>
  run(id, [25, 26], {
    conclusion,
    display_title: reauthorizeTitle(TAG, retryId),
  });

function retryHost(
  fake: FakePipeline,
  retryId: string,
  tick?: (slept: number) => void,
) {
  const { host, out } = statusHost(fake, tick);

  const cmd: Command = (file, args, cwd) =>
    file === "gh" && args[0] === "workflow" ? "" : host.cmd(file, args, cwd);

  return { host: { ...host, cmd, uuid: () => retryId }, out };
}

test("simultaneous same-tag retries rotate only once via CAS", async (t) => {
  const lab = await publicationLab();

  t.after(() => lab.f.cleanup());

  const pub = lab.setup();
  const initial = pub.publish();
  const first = pub.publish({
    source: { mode: "reauthorize", expectedRequestId: initial.request_id },
  });
  assert.notEqual(first.request_id, initial.request_id);
  assert.throws(
    () =>
      pub.publish({
        source: { mode: "reauthorize", expectedRequestId: initial.request_id },
      }),
    /request ID changed/,
  );
});

test("a rejected retry fails even when another caller promotes the release", async () => {
  const fake = new FakePipeline("verifying");
  fake.verified("failure");
  fake.now = minute(25);
  const { host, out } = retryHost(fake, RETRY_B, (tick) => {
    if (tick === 1) {
      fake.candidate({ request_id: requestId(2) });
      fake.runs["verify-candidate.yml"]?.unshift(
        verifyRun(301, [25, 25], { request: requestId(2) }),
      );
      fake.runs["release-binaries.yml"] = [
        renewalRun(152, RETRY_B),
        renewalRun(151, RETRY_A, "success"),
      ];
    }
    if (tick === 2) {
      fake.runs["verify-candidate.yml"] = [
        verifyRun(301, [25, 26], {
          request: requestId(2),
          conclusion: "success",
        }),
      ];
      fake.candidate({ status: "promoted", request_id: requestId(2) });
      fake.latest = TAG;
      fake.runs["release-binaries.yml"] = [
        renewalRun(152, RETRY_B, "failure"),
        renewalRun(151, RETRY_A, "success"),
      ];
    }
  });
  assert.equal(await retryRelease([TAG, "--watch"], "/repo", host), 1);
  assert.match(out.at(-1) ?? "", /reauthorization workflow failed/);
});

test("a rejected retry fails even if the first poll already sees another promotion", async () => {
  const fake = new FakePipeline("verifying");
  fake.verified("failure");
  fake.now = minute(25);
  let binariesCalls = 0;
  const baseCmd = fake.cmd;
  fake.cmd = (file, args, cwd) => {
    if ((args[1] ?? "").includes("workflows/release-binaries.yml/runs")) {
      binariesCalls += 1;
      if (binariesCalls === 2) {
        fake.candidate({ status: "promoted", request_id: requestId(2) });
        fake.latest = TAG;
        fake.runs["release-binaries.yml"] = [
          renewalRun(152, RETRY_B, "failure"),
        ];
      }
    }

    return baseCmd(file, args, cwd);
  };
  const { host, out } = retryHost(fake, RETRY_B);
  assert.equal(await retryRelease([TAG, "--watch"], "/repo", host), 1);
  assert.match(out.at(-1) ?? "", /reauthorization workflow failed/);
});
