#!/usr/bin/env node
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdir, readFile, realpath, writeFile } from "node:fs/promises";
import { isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

async function verifyReadiness(state, message, signal) {
  const port = Number(
    await readFile(join(state, "port"), { encoding: "utf8", signal }),
  );
  if (message?.ready !== true || message.port !== port)
    throw new Error("notes server readiness message did not match state/port");

  const response = await fetch(`http://127.0.0.1:${port}/health`, { signal });
  await response.body?.cancel();
  if (!response.ok) throw new Error(`health check returned ${response.status}`);
}

export async function launchNotesApp(run, cwd) {
  const state = join(run, "state");
  await mkdir(state, { recursive: true });
  await mkdir(join(run, "evidence"), { recursive: true });
  const server = resolve(cwd, "..", "..", "notes-app/server.mjs");
  const cancel = new AbortController();
  const signal = AbortSignal.any([cancel.signal, AbortSignal.timeout(10_000)]);
  let child;
  try {
    child = spawn(process.execPath, [server, run], {
      cwd,
      detached: true,
      stdio: ["ignore", "ignore", "ignore", "ipc"],
    });
    const ready = Promise.race([
      once(child, "message", { signal }),
      once(child, "exit", { signal }).then(([code, sig]) => {
        throw new Error(`notes server exited during launch (${sig ?? code})`);
      }),
    ]);
    const [[message]] = await Promise.all([
      ready,
      writeFile(
        join(state, "process.json"),
        JSON.stringify({ pid: child.pid, command: `${server} ${run}` }),
        { signal },
      ),
    ]);
    if (child.connected) child.disconnect();
    await verifyReadiness(state, message, signal);

    return child;
  } catch (error) {
    if (child?.connected) child.disconnect();
    child?.kill("SIGKILL");
    throw error;
  } finally {
    cancel.abort();
  }
}

const entrypoint = process.argv[1]
  ? await realpath(process.argv[1]).catch(() => "")
  : "";
if (
  entrypoint &&
  entrypoint ===
    (await realpath(fileURLToPath(import.meta.url)).catch(() => ""))
) {
  const run = process.env.VERIFY_RUN_DIR;
  if (!run || !isAbsolute(run)) process.exit(2);
  try {
    const child = await launchNotesApp(run, process.cwd());
    child.unref();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
