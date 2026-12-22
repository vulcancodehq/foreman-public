import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  grantableActions,
  reservedActions,
} from "../../skills/publish-backlog/scripts/lib/validate.mjs";

const references = [
  "docs/contracts/backlog-manifest-v2.md",
  "docs/contracts/product-specification.md",
  "skills/publish-backlog/references/manifest-v2.md",
  "skills/plan-release/references/manifest-v2.md",
  "skills/shape-product/references/specification-contract.md",
  "skills/shape-product/references/resume-and-change.md",
];

const read = (path) =>
  readFileSync(new URL(`../../${path}`, import.meta.url), "utf8");

function assertVocabulary(text, path) {
  const actions = path.endsWith("manifest-v2.md")
    ? [...grantableActions, ...reservedActions]
    : grantableActions;
  const missing = actions.filter(
    (action) => !new RegExp(`(?<![\\w-])${action}(?![\\w-])`, "iu").test(text),
  );
  assert.deepEqual(
    missing,
    [],
    `${path}: delegation actions must match validator; missing: ${missing.join(", ")}`,
  );
}

for (const path of references) {
  test(`${path} delegation vocabulary agrees with the validator`, () => {
    assertVocabulary(read(path), path);
  });
}

test("references missing a delegation action report the missing name", () => {
  for (const path of references) {
    const actions = path.endsWith("manifest-v2.md")
      ? [
          "issue-reclassification",
          "issue-intake",
          "issue-closure",
          "credential",
        ]
      : ["issue-reclassification", "issue-intake", "issue-closure"];
    for (const action of actions) {
      const text = read(path).replaceAll(
        new RegExp(`(?<![\\w-])${action}(?![\\w-])`, "giu"),
        "",
      );
      assert.throws(
        () => assertVocabulary(text, path),
        new RegExp(`missing: ${action}`, "u"),
        `${path}: missing ${action} must fail`,
      );
    }
  }
});
