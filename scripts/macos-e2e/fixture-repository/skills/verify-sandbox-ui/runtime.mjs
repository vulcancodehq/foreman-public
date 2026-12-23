import { readFile } from "node:fs/promises";
import { isAbsolute, join } from "node:path";

const { QA_DATA_DIR = "" } = process.env;
if (!isAbsolute(QA_DATA_DIR))
  throw new Error("Set QA_DATA_DIR to an absolute, isolated directory");

export const originFile = join(QA_DATA_DIR, "app-origin");

export async function readApp(path) {
  const origin = (await readFile(originFile, "utf8")).trim();
  if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(origin))
    throw new Error("Expected a loopback origin");
  const response = await fetch(new URL(path, origin), {
    redirect: "error",
    signal: AbortSignal.timeout(1000),
  });
  if (!response.ok) throw new Error(`${path} returned ${response.status}`);

  return response.text();
}
