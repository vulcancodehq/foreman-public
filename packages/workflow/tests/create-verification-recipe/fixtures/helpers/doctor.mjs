#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

const run = process.env.VERIFY_RUN_DIR;
if (!run || !isAbsolute(run)) process.exit(2);
const { pid, command } = JSON.parse(
  await readFile(join(run, "state/process.json"), "utf8"),
);
const live = execFileSync("ps", ["-p", String(pid), "-o", "command="], {
  encoding: "utf8",
}).trim();
if (!live.includes(command)) throw Error("process identity mismatch");
const port = Number(await readFile(join(run, "state/port"), "utf8"));
const response = await fetch(`http://127.0.0.1:${port}/health`);
const health = await response.json();
if (!response.ok || health.status !== "ok" || health.version !== "1.0.0")
  throw Error("unhealthy version");
console.log("healthy");
