import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
const CONTRACT_DIR = new URL("../contract/", import.meta.url);

type SchemaNode = {
  properties?: Record<string, SchemaNode>;
  items?: SchemaNode;
};

function propertyKeys(node: SchemaNode, prefix = ""): string[] {
  return Object.entries(node.properties ?? {}).flatMap(([name, property]) => {
    const key = prefix ? `${prefix}.${name}` : name;

    return [
      key,
      ...propertyKeys(property, key),
      ...propertyKeys(property.items ?? {}, `${key}[]`),
    ];
  });
}

test("contract §2 documents every config schema property", () => {
  const schema = JSON.parse(
    readFileSync(
      new URL("schema/foreman-config.schema.json", CONTRACT_DIR),
      "utf8",
    ),
  ) as SchemaNode;
  const keys = propertyKeys(schema);
  assert.ok(keys.includes("lanes.max_parallel"));
  assert.ok(keys.includes("serial_resources[].allocate"));

  const contract = readFileSync(new URL("CONTRACT.md", CONTRACT_DIR), "utf8");
  const section = contract.split("## 2. ")[1]?.split("## 3. ")[0] ?? "";
  const documented = new Set(
    Array.from(section.matchAll(/^\| `([^`]+)`\s*\|/gm), (match) => match[1]),
  );
  const missing = keys.filter((key) => !documented.has(key));
  assert.deepEqual(
    missing,
    [],
    `missing §2 config keys: ${missing.join(", ")}`,
  );
});
