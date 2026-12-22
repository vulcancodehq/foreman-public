import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join, posix } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const root = fileURLToPath(new URL("../", import.meta.url));
const repositoryFilePrefix =
  "https://github.com/vulcancodehq/foreman/blob/main/";

function inlineLinkTargets(contract: string): string[] {
  return Array.from(
    contract.matchAll(/\[[^\]]+\]\(([^)]+)\)/g),
    (match) => match[1]!,
  );
}

function relativeLinkTargets(contract: string): string[] {
  return inlineLinkTargets(contract)
    .filter(
      (target) =>
        !/^[a-z][a-z\d+.-]*:/i.test(target) && !target.startsWith("#"),
    )
    .map((target) => target.split("#", 1)[0]!);
}

test("contract package files cover every file linked within CONTRACT.md", () => {
  const contract = readFileSync(join(root, "contract/CONTRACT.md"), "utf8");
  const pkg = JSON.parse(
    readFileSync(join(root, "contract/package.json"), "utf8"),
  ) as { files: string[] };
  const linked = new Set<string>();
  for (const target of relativeLinkTargets(contract)) {
    const path = posix.normalize(posix.join("contract", target));
    if (path.startsWith("contract/")) linked.add(path);
  }
  assert.ok(linked.has("contract/examples/snapshot.json"));
  assert.ok(linked.has("contract/schema/snapshot.schema.json"));

  for (const path of linked) {
    assert.ok(existsSync(join(root, path)), `missing contract file: ${path}`);
    const rel = path.slice("contract/".length);
    assert.ok(
      pkg.files.some((entry) => rel === entry || rel.startsWith(`${entry}/`)),
      `${path} is linked from CONTRACT.md but omitted from contract/package.json files`,
    );
  }
});

test("CONTRACT.md relative links stay inside contract/", () => {
  const contract = readFileSync(join(root, "contract/CONTRACT.md"), "utf8");
  const outside = relativeLinkTargets(contract).filter((target) => {
    const normalized = posix.normalize(target);

    return (
      normalized === ".." ||
      normalized.startsWith("../") ||
      normalized.startsWith("/")
    );
  });
  assert.deepEqual(
    outside,
    [],
    `CONTRACT.md links outside contract/: ${outside.join(", ")}`,
  );

  for (const target of inlineLinkTargets(contract)) {
    if (!target.startsWith(repositoryFilePrefix)) continue;
    const path = target.slice(repositoryFilePrefix.length).split("#", 1)[0]!;
    assert.ok(
      existsSync(join(root, path)),
      `${target} is missing from the repository`,
    );
  }
});
