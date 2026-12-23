import { setTimeout as delay } from "node:timers/promises";
import { readApp } from "./runtime.mjs";

// The caller starts this beside `launch.mjs` and gives it ten seconds.
const deadline = performance.now() + 8000;
for (;;) {
  try {
    if ((await readApp("/healthz")) === "ok") break;
  } catch (error) {
    if (performance.now() > deadline) throw error;
  }
  await delay(75);
}
