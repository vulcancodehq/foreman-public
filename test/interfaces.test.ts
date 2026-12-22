import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import contractPkg from "../contract/package.json" with { type: "json" };
import foremanPkg from "../package.json" with { type: "json" };
import pairPkg from "../packages/pair/package.json" with { type: "json" };
import workflowPkg from "../packages/workflow/package.json" with { type: "json" };
import { jsonRecord, readJsonRecord } from "../scripts/distribution/json.ts";
import {
  rustAuthorityActions,
  rustReservedAuthorityActions,
} from "./support/rust-inventory.ts";

const root = resolve(import.meta.dirname, "..");
const workflow = join(root, "packages/workflow");

type Provider = { id: string; schema?: string; probe?: string[] };
type Package = {
  name: string;
  dependencies?: Record<string, string>;
  devDependencies?: Record<string, string>;
  interfaces: {
    provides: Provider[];
    requires: { id?: string; kind: string }[];
  };
};

const packages: { directory: string; pkg: Package }[] = [
  { directory: ".", pkg: foremanPkg },
  { directory: "contract", pkg: contractPkg },
  { directory: "packages/pair", pkg: pairPkg },
  { directory: "packages/workflow", pkg: workflowPkg },
];

function checkRecipeReferences(properties: Record<string, unknown>): void {
  const recipe = jsonRecord(properties.recipe);
  const referenceSchema = jsonRecord(jsonRecord(recipe.properties).reference);
  assert.ok(typeof referenceSchema.pattern === "string");
  const pattern = new RegExp(referenceSchema.pattern);
  for (const [reference, expected] of [
    ["skills/verify-notes#create-note", true],
    ["verify#check", true],
    ["skills//verify#check", false],
    ["skills/../verify#check", false],
    ["skills\\verify#check", false],
    ["verify#Bad_id", false],
    ["echo hello", false],
  ] as const)
    assert.equal(pattern.test(reference), expected, reference);
}

const pairSchemaIds = new Set([
  "qa-gate",
  "qa-status",
  "qa-attestation",
  "qa-assessment",
  "qa-publication",
  "qa-scenario",
]);

function checkProvider(
  directory: string,
  { id, schema, probe }: Provider,
): void {
  if (probe)
    assert.ok(probe.every((arg) => typeof arg === "string" && arg.length > 0));
  if (!schema) return;
  const path = join(root, directory, schema);
  assert.ok(existsSync(path), id);
  if (!pairSchemaIds.has(id)) return;
  const { $id, properties } = readJsonRecord(path);
  const fields = jsonRecord(properties);
  const version = jsonRecord(fields.version);
  if (id === "qa-publication") {
    assert.equal($id, "urn:pair:qa-publication:2");
    assert.deepEqual(version.enum, [3]);
  } else {
    assert.ok(typeof version.const === "number", id);
    assert.equal($id, `urn:pair:${id}:${version.const}`);
  }
  if (id === "qa-scenario") checkRecipeReferences(fields);
}

function checkDependencyCycles(): void {
  const graph = new Map(
    packages.map(({ pkg }) => [pkg.name, new Set<string>()]),
  );
  for (const { pkg } of packages) {
    const dependencies = graph.get(pkg.name);
    assert.ok(dependencies);
    for (const required of pkg.interfaces.requires.filter((entry) =>
      ["workspace", "cli"].includes(entry.kind),
    )) {
      const owners = packages.filter(
        ({ pkg: other }) =>
          other.name !== pkg.name &&
          other.interfaces.provides.some(
            (provided) => provided.id === required.id,
          ),
      );
      assert.equal(owners.length, 1, `${pkg.name}: ${required.id}`);
      const [owner] = owners;
      assert.ok(owner);
      dependencies.add(owner.pkg.name);
    }
    for (const [name, range] of Object.entries({
      ...pkg.dependencies,
      ...pkg.devDependencies,
    }))
      if (range.startsWith("workspace:")) {
        assert.ok(graph.has(name), name);
        dependencies.add(name);
      }
  }
  const sorted = new Set<string>();
  while (sorted.size < graph.size) {
    const ready = [...graph].filter(
      ([name, deps]) =>
        !sorted.has(name) && [...deps].every((dep) => sorted.has(dep)),
    );
    assert.ok(
      ready.length,
      "workspace interfaces and dependencies must have no cycles",
    );
    for (const [name] of ready) sorted.add(name);
  }
}

function schemaConstant(schema: string, property: string): number {
  const { properties } = readJsonRecord(
    join(root, `contract/schema/${schema}.schema.json`),
  );
  const version = jsonRecord(jsonRecord(properties)[property]).const;
  assert.ok(typeof version === "number", `${schema}.${property}`);

  return version;
}

async function checkWorkflowVersions(): Promise<void> {
  const constants = jsonRecord(
    await import(
      pathToFileURL(
        join(workflow, "skills/publish-backlog/scripts/lib/foreman.mjs"),
      ).href
    ),
  );
  const versions = workflowPkg.interfaces.requires.find(
    (entry) => entry.id === "foreman-cli",
  )?.versions;
  assert.ok(versions);
  assert.deepEqual(versions, {
    contract: [constants.TESTED_CONTRACT],
    snapshotFormats: [constants.TESTED_SNAPSHOT_FORMAT],
  });
  const contractVersion = schemaConstant("foreman-config", "contract");
  const snapshotFormat = schemaConstant("snapshot", "formatVersion");
  assert.ok(versions.contract.includes(contractVersion));
  assert.ok(versions.snapshotFormats.includes(snapshotFormat));
  for (const [schema, id] of [
    ["snapshot", `urn:foreman:snapshot:${snapshotFormat}`],
    [
      "foreman-config",
      `urn:foreman:contract:${contractVersion}:foreman-config`,
    ],
    ["foreman-block", `urn:foreman:contract:${contractVersion}:foreman-block`],
  ])
    assert.equal(
      readJsonRecord(join(root, `contract/schema/${schema}.schema.json`)).$id,
      id,
    );
}

function checkPairMinimum(): void {
  const minimum = foremanPkg.interfaces.requires.find(
    (entry) => entry.id === "pair",
  )?.minimum;
  assert.ok(minimum);
  const installed = pairPkg.version.split(".").map(Number);
  const floor = minimum.split(".").map(Number);
  assert.ok(
    installed.some((part, i) => {
      const minimumPart = floor[i];

      return (
        minimumPart !== undefined &&
        part > minimumPart &&
        installed.slice(0, i).every((v, j) => v === floor[j])
      );
    }) || installed.every((part, i) => part === floor[i]),
  );
}

test("workspace interface providers are unique, acyclic and agree with schemas", async () => {
  assert.ok(
    pairPkg.interfaces.provides.some((entry) => entry.id === "qa-status"),
  );
  for (const { directory, pkg } of packages)
    for (const provided of pkg.interfaces.provides)
      checkProvider(directory, provided);
  checkDependencyCycles();
  await checkWorkflowVersions();
  checkPairMinimum();
});

test("workflow delegation action classes agree with Rust Foreman", async () => {
  const rustActions = rustAuthorityActions();
  const rustReserved = rustReservedAuthorityActions();
  const { grantableActions, reservedActions } = jsonRecord(
    await import(
      pathToFileURL(
        join(workflow, "skills/publish-backlog/scripts/lib/validate.mjs"),
      ).href
    ),
  );
  assert.ok(
    Array.isArray(grantableActions) &&
      grantableActions.every((action) => typeof action === "string"),
  );
  assert.ok(
    Array.isArray(reservedActions) &&
      reservedActions.every((action) => typeof action === "string"),
  );
  const grantable = new Set(grantableActions);
  const reserved = new Set(reservedActions);
  for (const action of reserved)
    assert.equal(grantable.has(action), false, `overlap: ${action}`);
  assert.deepEqual([...reserved].sort(), [...rustReserved].sort());
  assert.deepEqual(
    [...grantable].sort(),
    [...rustActions].filter((action) => !rustReserved.has(action)).sort(),
  );
});
