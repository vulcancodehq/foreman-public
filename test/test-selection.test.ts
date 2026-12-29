import assert from "node:assert/strict";
import { test } from "node:test";
import { inventoryTestsForPaths } from "../scripts/test-selection.ts";

const formalVerificationTest = "test/formal-verification.test.ts";
const impactMapTest = "test/impact-map.test.ts";
const rustInventory = [formalVerificationTest, impactMapTest];
const crateTests = ["test/coordinator-enforcers.test.ts", ...rustInventory];
const loopbackTests = [
  "test/macos-e2e-loopback.test.ts",
  "test/macos-e2e-loopback-steps.test.ts",
];

const skillTests = [
  "test/coordinator-enforcers.test.ts",
  "test/skill.test.ts",
  "test/skill-prose.test.ts",
  "test/prose-consistency.test.ts",
  "test/entry-skill.test.ts",
  "test/issue-skill.test.ts",
  "test/setup-skill.test.ts",
  "test/skills.test.ts",
];

const pairTests = [
  "test/workspace.test.ts",
  "test/pair-skills.test.ts",
  "test/distribution.test.ts",
  "test/release.test.ts",
];

const contractTests = [
  "test/config-reference.test.ts",
  "test/package-contract.test.ts",
  "test/interfaces.test.ts",
  "test/workspace.test.ts",
];

const noticesTests = [
  "test/third-party-notices.test.ts",
  "test/notices-inventory.test.ts",
];
const promotionTests = [
  "test/promote-release.test.ts",
  "test/promotion-workflow.test.ts",
  "test/release.test.ts",
];
const distributionTests = [
  "test/distribution.test.ts",
  "test/distribution-host-readme.test.ts",
  "test/release-distribution.test.ts",
];

const packagingTests = ["test/native-packaging.test.ts", ...noticesTests];

const edited = (path: string, expected: string[]) => ({
  name: `${path} edit`,
  paths: [path],
  expected,
});

const cases: {
  name: string;
  paths: string[];
  sources?: { path: string; text: string }[];
  expected: string[];
}[] = [
  { name: "no changes", paths: [], expected: [] },
  {
    name: "unrelated changes and similar prefixes",
    paths: [
      "skills-other/SKILL.md",
      "packages/pairing/package.json",
      "packages/workflows/package.json",
      "contracts/schema.json",
      "verification-notes/README.md",
      "Cargo.toml.example",
      "scripts/triage-impact.ts.example",
      ".agents/skills-archive/verify-store-shutdown/SKILL.md",
    ],
    expected: [],
  },
  {
    name: "skill edit",
    paths: ["skills/foreman-coordinator/SKILL.md"],
    expected: skillTests,
  },
  {
    name: "deleted skill reference",
    paths: ["skills/foreman-coordinator/references/removed.md"],
    expected: skillTests,
  },
  {
    name: "Rust CLI edit",
    paths: ["crates/foreman-cli/src/main.rs"],
    expected: [
      "test/coordinator-enforcers.test.ts",
      "test/skill.test.ts",
      "test/entry-skill.test.ts",
      "test/issue-skill.test.ts",
      "test/setup-skill.test.ts",
      "test/skills.test.ts",
      "test/pair-skills.test.ts",
      ...rustInventory,
    ],
  },
  {
    name: "Rust Pair CLI edit",
    paths: ["crates/pair-cli/src/main.rs"],
    expected: [
      "test/pair-skills.test.ts",
      "test/docs.test.ts",
      "test/coordinator-enforcers.test.ts",
      ...rustInventory,
    ],
  },
  {
    name: "Rust watch events edit",
    paths: ["crates/foreman-protocol/src/events.rs"],
    expected: [
      "test/skill.test.ts",
      "test/coordinator-enforcers.test.ts",
      ...rustInventory,
    ],
  },
  {
    name: "Rust admin protocol edit",
    paths: ["crates/foreman-protocol/src/admin.rs"],
    expected: [
      "test/skill.test.ts",
      "test/coordinator-enforcers.test.ts",
      "test/interfaces.test.ts",
      ...rustInventory,
    ],
  },
  {
    name: "Rust refine parser edit",
    paths: ["crates/foreman-contract/src/refine/draft.rs"],
    expected: [
      "test/prose-consistency.test.ts",
      "test/coordinator-enforcers.test.ts",
      ...rustInventory,
    ],
  },
  {
    name: "Rust refine prompt edit",
    paths: ["crates/foremand/src/refine_prompt.md"],
    expected: [
      "test/skill.test.ts",
      "test/entry-skill.test.ts",
      "test/prose-consistency.test.ts",
      "test/coordinator-enforcers.test.ts",
      ...rustInventory,
    ],
  },
  ...[
    "tracker_ops/rearm_disarm/nested/confirm.rs",
    "lifecycle/supervisor.rs",
  ].map((path) =>
    edited(`crates/foremand/src/${path}`, [...loopbackTests, ...crateTests]),
  ),
  ...[
    "foreman-contract/src/lint/mod.rs",
    "foremand/Cargo.toml",
    "foremand/src/lifecycle/other.rs",
    "foremand/src/tracker_ops/rearm_disarm.rs",
  ].map((path) => edited(`crates/${path}`, crateTests)),
  ...["SKILL.md", "removed.md"].map((name) =>
    edited(`packages/workflow/skills/example/${name}`, [
      "test/workspace.test.ts",
    ]),
  ),
  edited("test/docs.test.ts", ["test/coordinator-enforcers.test.ts"]),
  {
    name: "pair asset change",
    paths: ["packages/pair/skills/implement/SKILL.md"],
    expected: pairTests,
  },
  {
    name: "contract change",
    paths: ["contract/schema/foreman-config.schema.json"],
    expected: contractTests,
  },
  {
    name: "distribution script change",
    paths: ["scripts/distribution/generate.ts"],
    expected: distributionTests,
  },
  {
    name: "release script change",
    paths: ["scripts/release.ts"],
    expected: [
      "test/release.test.ts",
      "test/release-distribution.test.ts",
      "test/mirror-ci.test.ts",
    ],
  },
  {
    name: "Rust invariant script edit",
    paths: ["scripts/check-rust-invariants.ts"],
    expected: ["test/rust-source-ratchets.test.ts"],
  },
  edited("scripts/rust-source-ratchets.ts", [
    "test/rust-source-ratchets.test.ts",
  ]),
  ...["scripts/rust-test-selection.ts", "scripts/test-rust-changed.ts"].map(
    (path) => edited(path, ["test/rust-test-selection.test.ts"]),
  ),
  {
    name: "docs and top-level markdown edits",
    paths: ["docs/testing.md", "README.md", "AGENTS.md"],
    expected: ["test/docs.test.ts"],
  },
  {
    name: "test support selects multiline imports and reexports",
    paths: ["test/support/rust-inventory.ts"],
    sources: [
      {
        path: "test/skill.test.ts",
        text: `import {
  rustCliCommands,
} from './support/rust-inventory.ts';`,
      },
      {
        path: "test/other.test.ts",
        text: 'export { rustCliCommands } from "./support/rust-inventory.ts";',
      },
      {
        path: "test/star.test.ts",
        text: "export * from './support/rust-inventory.ts';",
      },
    ],
    expected: [
      "test/coordinator-enforcers.test.ts",
      "test/skill.test.ts",
      "test/other.test.ts",
      "test/star.test.ts",
    ],
  },
  {
    name: "deleted support paths still select normalized bare imports",
    paths: ["test/support/removed.ts"],
    sources: [
      {
        path: "test/removed.test.ts",
        text: 'import "../test/support/../support/removed.ts";',
      },
    ],
    expected: ["test/coordinator-enforcers.test.ts", "test/removed.test.ts"],
  },
  {
    name: "only literal relative imports count",
    paths: ["test/support/skill-text.ts"],
    sources: [
      {
        path: "test/indirect.test.ts",
        text: `import { readSkill } from "./support/forwarder.ts";
import "test/support/skill-text.ts";
import "node:fs";
import(\`./support/skill-text.ts\`);
import("./support/" + "skill-text.ts");
import("./support/skill-text.ts" + suffix);
import(specifier);
readFileSync("./support/skill-text.ts");
new URL("./support/skill-text.ts", import.meta.url);
// import "./support/skill-text.ts";
/* export * from "./support/skill-text.ts"; */
const example = 'import "./support/skill-text.ts";';`,
      },
    ],
    expected: ["test/coordinator-enforcers.test.ts"],
  },
  {
    name: "other paths do not select support importers",
    paths: ["test/supporting/help.ts"],
    sources: [
      {
        path: "test/other.test.ts",
        text: 'import "./supporting/help.ts";',
      },
    ],
    expected: ["test/coordinator-enforcers.test.ts"],
  },
  {
    name: "multiple changes in one tree",
    paths: [
      "skills/foreman-coordinator/SKILL.md",
      "skills/foreman-coordinator/references/playbooks.md",
    ],
    expected: skillTests,
  },
  {
    name: "skill, package, and doc changes",
    paths: [
      "skills/foreman-coordinator/SKILL.md",
      "packages/pair/README.md",
      "test/docs.test.ts",
      "docs/testing.md",
    ],
    expected: [...skillTests, ...pairTests, "test/docs.test.ts"],
  },
  edited("scripts/packaging/native-release.ts", packagingTests),
  ...[
    "release-state.ts",
    "release-records.ts",
    "release-baseline.ts",
    "release-tag.ts",
    "artifact-zip.ts",
    "publish-release.ts",
    "github-api.ts",
    "github-release.ts",
  ].map((name) =>
    edited(`scripts/packaging/${name}`, [
      ...packagingTests,
      ...promotionTests,
      "test/mirror-ci.test.ts",
    ]),
  ),
  ...[
    "promote-release.ts",
    "promotion-gate.ts",
    "promotion-record.ts",
    "sandbox-evidence.ts",
  ].map((name) =>
    edited(`scripts/packaging/${name}`, [...packagingTests, ...promotionTests]),
  ),
  edited(".github/workflows/promote-release.yml", promotionTests),
  edited("packaging/homebrew/foreman.rb.tmpl", packagingTests),
  {
    name: "native release workflow edit",
    paths: [".github/workflows/release-binaries.yml"],
    expected: [
      "test/native-packaging.test.ts",
      "test/release.test.ts",
      "test/mirror-ci.test.ts",
    ],
  },
  {
    name: "main CI workflow edit",
    paths: [".github/workflows/ci.yml"],
    expected: [
      "test/native-packaging.test.ts",
      "test/release.test.ts",
      formalVerificationTest,
      "test/mirror-ci.test.ts",
    ],
  },
  edited(".github/workflows/build-binaries.yml", [
    "test/native-packaging.test.ts",
  ]),
  ...[
    "scripts/mirror-ci.ts",
    "scripts/mirror-ci-lib.ts",
    "scripts/mirror-ci-poll.ts",
  ].map((path) => edited(path, ["test/mirror-ci.test.ts"])),
  {
    name: "formal verification model edit",
    paths: ["verification/tla/LaneLifecycle.tla"],
    expected: [formalVerificationTest, impactMapTest],
  },
  ...["scripts/impact-map.ts", "Cargo.toml"].map((path) => ({
    name: path,
    paths: [path],
    expected: [impactMapTest],
  })),
  edited("scripts/triage-impact.ts", [
    impactMapTest,
    "test/promote-release.test.ts",
  ]),
  ...["Cargo.lock", "rust-toolchain.toml"].map((path) => ({
    name: path,
    paths: [path],
    expected: noticesTests,
  })),
  {
    name: "impact map JSON reader edit",
    paths: ["scripts/distribution/json.ts"],
    expected: [...distributionTests, impactMapTest, ...noticesTests],
  },
  {
    name: "impact map Cargo release helper edit",
    paths: ["scripts/packaging/cargo-version.ts"],
    expected: [
      "test/native-packaging.test.ts",
      ...noticesTests,
      impactMapTest,
      "test/release.test.ts",
    ],
  },
  {
    name: "formal verification manifest edit",
    paths: [".agents/skills/verify-store-shutdown/SKILL.md"],
    expected: [formalVerificationTest],
  },
  edited("scripts/verify-formal.ts", [formalVerificationTest]),
];

test("changed asset paths select their inventory checks", () => {
  assert.deepEqual(
    cases.map(({ name, paths, sources }) => ({
      name,
      tests: inventoryTestsForPaths(paths, sources),
    })),
    cases.map(({ name, expected }) => ({ name, tests: expected })),
  );
});
