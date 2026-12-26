import assert from "node:assert/strict";
import { test } from "node:test";
import { releaseStatus } from "../scripts/release-status.ts";
import {
  FakePipeline,
  IDS,
  job,
  minute,
  run,
  stageOf,
  status,
  statusHost,
  TAG,
} from "./support/release-pipeline.ts";

test("watching on a TTY redraws in-place with exact rewind rows and resets on resize", async () => {
  const fake = new FakePipeline("verifying");
  fake.now = minute(13);
  let cols = 60;
  const frames: string[] = [];
  const { host, out } = statusHost(fake, (tick) => {
    if (tick === 2) cols = 100;
    if (tick === 3) fake.verified("failure");
  });
  const code = await releaseStatus([TAG, "--watch"], {
    ...host,
    tty: true,
    write: (chunk) => frames.push(chunk),
    columns: () => cols,
  });
  assert.equal(code, 1);
  assert.deepEqual(out, []);
  assert.equal(frames.length, 4);
  const esc = String.fromCharCode(27);
  const [first = "", second = "", third = "", fourth = ""] = frames;

  const countRows = (frame: string, width: number) =>
    frame
      .trimEnd()
      .split("\n")
      .reduce(
        (sum, line) => sum + Math.max(1, Math.ceil(line.length / width)),
        0,
      );

  assert.equal(first.startsWith(`${esc}[`), false);
  assert.equal(
    second.startsWith(`${esc}[${countRows(first, 60)}A\r${esc}[J`),
    true,
  );
  assert.match(second, /\(1m15s\)/);
  assert.equal(third.startsWith(`${esc}[`), false);
  assert.equal(
    fourth.startsWith(`${esc}[${countRows(third, 100)}A\r${esc}[J`),
    true,
  );
  assert.match(
    fourth,
    /Retry verification: pnpm release:retry v1\.2\.3 --watch/,
  );
});

test("release stage keeps the release job duration during and after downstream builds", async () => {
  const during = new FakePipeline("building");
  during.jobs[IDS.release] = [
    job("release", "success", [0, 1]),
    job("release-binaries / mirror-build", null, 1),
  ];
  const active = await status(during);
  assert.equal(active.json.state, "in_progress");
  assert.equal(stageOf(active.json, "release").status, "success");
  assert.equal(stageOf(active.json, "release").duration_ms, 60_000);

  const failed = new FakePipeline("building");
  failed.built("failure");
  failed.runs["release.yml"] = [
    run(IDS.release, [0, 12], { conclusion: "failure" }),
  ];
  failed.jobs[IDS.release] = [
    job("release", "success", [0, 1]),
    job("release-binaries / mirror-build", "failure", [1, 11]),
  ];
  const downstreamFail = await status(failed);
  assert.equal(downstreamFail.json.state, "failed");
  assert.equal(stageOf(downstreamFail.json, "release").status, "success");
  assert.equal(stageOf(downstreamFail.json, "release").duration_ms, 60_000);
  assert.equal(stageOf(downstreamFail.json, "build-binaries").status, "failed");

  const untimed = new FakePipeline("published");
  untimed.jobs[IDS.release] = [
    job("release", "success", 0),
    job("release-binaries / publish", "skipped", 10),
  ];
  const missingTimestamps = await status(untimed);
  assert.equal(stageOf(missingTimestamps.json, "release").duration_ms, null);
  assert.equal(stageOf(missingTimestamps.json, "publish").duration_ms, null);
});
