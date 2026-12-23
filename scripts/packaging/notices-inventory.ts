import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { isRecord, jsonRecord, readJsonRecord } from "../distribution/json.ts";
import type { ReleaseTarget } from "./homebrew.ts";
import { text } from "./json-fields.ts";
import { sha256, type LockedCrate } from "./reviewed-notices.ts";

export interface InventoryCrate extends LockedCrate {
  source: string;
  license: string | null;
}

export interface TargetInventory {
  noticesSha256: string;
  crateCount: number;
  sqliteVersion: string | null;
  crates: InventoryCrate[];
}

export interface DependencyPins {
  toolchainChannel: string;
  thirdPartyLockSha256: string;
}

const INVENTORY = "packaging/notices/inventory.json";
const REMEDY =
  "review the change, then run `node scripts/packaging/third-party-notices.ts update-inventory`";

/** Returns the `Cargo.lock` package entries that have a registry or git source. */
function thirdPartyEntries(lock: string): string[] {
  return lock
    .split(/^(?=\[)/m)
    .filter(
      (entry) => entry.startsWith("[[package]]") && /^source = "/m.test(entry),
    )
    .map((entry) => entry.trim())
    .sort();
}

export function lockedChecksums(lock: string): Map<string, string> {
  const field = (entry: string, key: string) =>
    new RegExp(`^${key} = "(.*)"$`, "m").exec(entry)?.[1] ?? "";

  return new Map(
    thirdPartyEntries(lock).map((entry) => [
      ["name", "version", "source"].map((key) => field(entry, key)).join(" "),
      field(entry, "checksum"),
    ]),
  );
}

/**
 * Release automation bumps workspace versions in `Cargo.lock` just before it
 * tags, so the digest covers third-party entries only.
 */
export function dependencyPins(
  lock: string,
  toolchain: string,
): DependencyPins {
  const channel = /^channel = "([^"]+)"$/m.exec(toolchain)?.[1];
  assert.ok(channel, "rust-toolchain.toml pins no channel");

  return {
    toolchainChannel: channel,
    thirdPartyLockSha256: sha256(thirdPartyEntries(lock).join("\n\n")),
  };
}

export function readDependencyPins(repoRoot: string): DependencyPins {
  return dependencyPins(
    readFileSync(join(repoRoot, "Cargo.lock"), "utf8"),
    readFileSync(join(repoRoot, "rust-toolchain.toml"), "utf8"),
  );
}

export function inventoryPath(repoRoot: string): string {
  return join(repoRoot, INVENTORY);
}

/** Writes each crate on one line to keep dependency diffs readable. */
export function formatInventory(
  inventory: DependencyPins & {
    targets: Partial<Record<ReleaseTarget, TargetInventory>>;
  },
): string {
  const json = JSON.stringify(inventory, null, 2).replace(
    /\{\s+("name": [^{}]*?)\s+\}/g,
    (_, fields: string) => `{ ${fields.replace(/\n\s+/g, " ")} }`,
  );

  return `${json}\n`;
}

function differences(reviewed: unknown, actual: unknown, path = ""): string[] {
  const nested =
    (isRecord(reviewed) && isRecord(actual)) ||
    (Array.isArray(reviewed) && Array.isArray(actual));
  if (!nested)
    return reviewed === actual
      ? []
      : [
          `${path}: reviewed ${JSON.stringify(reviewed)}, found ${JSON.stringify(actual)}`,
        ];
  const before = new Map<string, unknown>(Object.entries(reviewed));
  const after = new Map<string, unknown>(Object.entries(actual));

  return [...new Set([...before.keys(), ...after.keys()])].flatMap((key) =>
    differences(before.get(key), after.get(key), path ? `${path}.${key}` : key),
  );
}

function assertReviewed(reviewed: unknown, actual: unknown): void {
  const drift = differences(reviewed, actual);
  assert.ok(
    drift.length === 0,
    `${INVENTORY} is out of date; ${REMEDY}:\n${drift.slice(0, 5).join("\n")}`,
  );
}

function reviewedInventory(repoRoot: string, pins: DependencyPins) {
  const { targets, ...reviewed } = readJsonRecord(inventoryPath(repoRoot));
  assertReviewed(reviewed, pins);

  return jsonRecord(targets);
}

export function assertInventory(
  repoRoot: string,
  target: ReleaseTarget,
  actual: TargetInventory,
): void {
  const targets = reviewedInventory(repoRoot, readDependencyPins(repoRoot));
  assertReviewed(targets[target], actual);
}

/** Returns the reviewed digest after checking that its inputs are unchanged. */
export function reviewedNoticesSha256(
  repoRoot: string,
  target: ReleaseTarget,
): string {
  const targets = reviewedInventory(repoRoot, readDependencyPins(repoRoot));

  return text(jsonRecord(targets[target]), "noticesSha256");
}
