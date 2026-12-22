#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

const run = process.env.VERIFY_RUN_DIR;
if (!run || !isAbsolute(run)) process.exit(2);
const evidence = join(run, "evidence");
await mkdir(evidence, { recursive: true });
let result;
try {
  const { pid, command } = JSON.parse(
    await readFile(join(run, "state/process.json"), "utf8"),
  );
  const ps = spawnSync("ps", ["-p", String(pid), "-o", "command="], {
    encoding: "utf8",
  });
  const live = ps.status === 0 ? ps.stdout.trim() : "";
  if (live.includes(command)) {
    process.kill(-pid, "SIGTERM");
    result = `stopped ${pid}`;
  } else if (live) result = `identity mismatch; did not stop ${pid}`;
  else result = "no recorded process";
} catch {
  result = "no recorded process";
}
await rm(join(run, "scratch"), { recursive: true, force: true });
await writeFile(join(evidence, "cleanup.log"), result + "\n");
