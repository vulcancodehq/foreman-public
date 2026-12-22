import { hostname } from "node:os";
import { homedir } from "node:os";
import { dirname, join, relative, resolve, isAbsolute } from "node:path";
import {
  mkdir,
  open,
  readFile,
  realpath,
  rename,
  rm,
  stat,
} from "node:fs/promises";
import { manifestDigest } from "./canonical.mjs";
import { runFile } from "./foreman.mjs";
import { repo, slug } from "./validate.mjs";

const inside = (root, target) => {
  const path = relative(root, target);

  return (
    path === "" ||
    (path !== ".." &&
      !path.startsWith(`..${process.platform === "win32" ? "\\" : "/"}`) &&
      !isAbsolute(path))
  );
};

export function receiptDirectory(manifest, override) {
  if (override) return resolve(override);
  const repository = manifest?.repository;
  if (!repo(repository))
    throw new Error("receipt repository must be a valid owner/name");
  const batchKey = manifest.batch?.key;
  if (!slug(batchKey))
    throw new Error("receipt batch key must be a valid slug");
  const configured = process.env.XDG_STATE_HOME;
  const root =
    configured && isAbsolute(configured)
      ? configured
      : join(homedir(), ".local", "state");
  const [owner, name] = repository.toLowerCase().split("/");
  const base = resolve(root, "publish-backlog");
  const target = resolve(base, owner, name, batchKey);
  if (target === base || !inside(base, target))
    throw new Error(
      "receipt directory is outside the publish-backlog state root",
    );

  return target;
}

export async function checkStateLocation(dir, planningHome, run = runFile) {
  let ancestor = dir;
  for (;;) {
    try {
      await stat(ancestor);
      break;
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      if (dirname(ancestor) === ancestor) break;
      ancestor = dirname(ancestor);
    }
  }
  const physical = resolve(await realpath(ancestor), relative(ancestor, dir));
  const git = await run("git", [
    "-C",
    ancestor,
    "rev-parse",
    "--show-toplevel",
  ]);
  if (git.code === 0 && inside(await realpath(git.stdout.trim()), physical))
    throw new Error("state directory is inside a Git work tree");
  if (
    git.error?.code === "ENOENT" &&
    inside(await realpath(planningHome), physical)
  )
    throw new Error(
      "state directory is inside planning home while git is unavailable",
    );
}

export async function readReceipt(dir) {
  try {
    return JSON.parse(await readFile(join(dir, "receipt.json"), "utf8"));
  } catch (error) {
    if (error.code === "ENOENT") return null;
    throw new Error(`receipt cannot be read: ${error.message}`);
  }
}

export function newReceipt(manifest) {
  return {
    receipt_version: 1,
    repository: manifest.repository.toLowerCase(),
    batch_key: manifest.batch.key,
    manifest_digest: manifestDigest(manifest),
    foreman_contract: manifest.foreman_contract,
    items: {},
  };
}

export function checkReceipt(receipt, manifest) {
  const expected = newReceipt(manifest);
  for (const key of [
    "receipt_version",
    "repository",
    "batch_key",
    "manifest_digest",
    "foreman_contract",
  ])
    if (receipt[key] !== expected[key])
      throw new Error(`receipt ${key} differs from current manifest`);
  if (
    !receipt.items ||
    typeof receipt.items !== "object" ||
    Array.isArray(receipt.items)
  )
    throw new Error("receipt items are invalid");
  const keys = new Set(manifest.items.map((item) => item.key));
  for (const [key, entry] of Object.entries(receipt.items))
    if (
      !keys.has(key) ||
      ![
        "planned",
        "create_requested",
        "created",
        "relations_applied",
        "verified",
        "released",
        "ambiguous",
      ].includes(entry?.state)
    )
      throw new Error(`receipt entry ${key} is unknown or invalid`);
}

export async function writeReceipt(dir, receipt) {
  await mkdir(dir, { recursive: true, mode: 0o700 });
  const tmp = join(dir, `.receipt-${process.pid}-${Date.now()}`);
  const handle = await open(tmp, "wx", 0o600);
  try {
    await handle.writeFile(`${JSON.stringify(receipt, null, 2)}\n`);
    await handle.sync();
  } finally {
    await handle.close();
  }
  await rename(tmp, join(dir, "receipt.json"));
  if (process.platform !== "win32") {
    const directory = await open(dir, "r");
    try {
      await directory.sync();
    } finally {
      await directory.close();
    }
  }
}

export async function acquireLock(dir, clock = () => new Date()) {
  await mkdir(dir, { recursive: true, mode: 0o700 });
  const file = join(dir, "lock");
  let handle;
  try {
    handle = await open(file, "wx", 0o600);
  } catch (error) {
    if (error.code !== "EEXIST") throw error;
    const holder = await readFile(file, "utf8").catch(
      () => "holder unreadable",
    );
    throw new Error(
      `publication lock exists (${holder.trim()}); remove it by hand only after confirming no publisher is running`,
    );
  }
  try {
    await handle.writeFile(
      JSON.stringify({
        pid: process.pid,
        host: hostname(),
        started_at: clock().toISOString(),
      }),
    );
    await handle.sync();
  } finally {
    await handle.close();
  }

  return async () => rm(file);
}
