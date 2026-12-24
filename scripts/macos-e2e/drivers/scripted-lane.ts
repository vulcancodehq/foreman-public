/** Stands in for the `claude` executable. `FOREMAN_E2E_LANE` selects what the lane does. */
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { existsSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { claudePlugins } from "./claude-plugins.ts";
import { implement, writeMarker } from "./implement-lane.ts";
import { captureCapability, writeFenceCodes } from "./isolation-probes.ts";

const { FOREMAN_E2E_REPO = "", FOREMAN_E2E_CAPABILITY_FILE = "" } = process.env;

async function holdUntilStopped(): Promise<void> {
  const timer = setInterval(String, 60_000);
  await Promise.race([once(process, "SIGTERM"), once(process, "SIGINT")]);
  clearInterval(timer);
}

const BUILD_CHILD = `
  const { renameSync, writeFileSync } = require("node:fs");
  const target = ".foreman-e2e-build.json";
  writeFileSync(target + ".tmp", JSON.stringify({
    pid: process.pid, lease: process.env.FOREMAN_SLOT_LEASE_ID,
  }));
  renameSync(target + ".tmp", target);
  setInterval(() => {}, 60_000);
`;

async function holdBuildSlot(): Promise<void> {
  const child = spawn(
    "foreman",
    ["exec", "--slot", "build", "--", process.execPath, "-e", BUILD_CHILD],
    { stdio: "inherit" },
  );
  await once(child, "close");
}

const LANES: Readonly<Record<string, () => Promise<void>>> = {
  build: holdBuildSlot,
  exit: async () => {
    while (!existsSync(".foreman-e2e-exit")) await delay(200);
  },
  hold: async () => {
    writeMarker(
      "live",
      await captureCapability(FOREMAN_E2E_REPO, FOREMAN_E2E_CAPABILITY_FILE),
    );
    await holdUntilStopped();
  },
  implement: async () => {
    if (await implement()) await holdUntilStopped();
  },
  isolation: async () => {
    writeMarker("isolation", {
      ...writeFenceCodes(),
      ...(await captureCapability(
        FOREMAN_E2E_REPO,
        FOREMAN_E2E_CAPABILITY_FILE,
      )),
    });
    await holdUntilStopped();
  },
};

async function runLane(): Promise<void> {
  const lane = LANES[process.env.FOREMAN_E2E_LANE ?? ""];
  if (!lane) throw new Error("FOREMAN_E2E_LANE names no scripted lane");
  const session = `foreman-e2e-${randomUUID()}`;
  console.log(
    JSON.stringify({ type: "system", subtype: "init", session_id: session }),
  );
  writeMarker("session", { session, pid: process.pid });
  try {
    await lane();
  } catch (error) {
    writeMarker("error", { error: String(error) });
    throw error;
  }
}

const argv = process.argv.slice(2);
if (argv[0] === "--version") console.log("2.1.0 (Foreman E2E driver)");
else if (argv[0] === "plugin") claudePlugins(argv);
else await runLane();
