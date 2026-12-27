import assert from "node:assert/strict";
import { test } from "node:test";
import {
  cargoTestCommands,
  selectRustTests,
  type CargoMetadata,
  type RustTestPlan,
  type TargetDirectorySources,
} from "../scripts/rust-test-selection.ts";

const ROOT = "/repo";

function pkg(
  id: string,
  name: string,
  testTarget: [string, string],
): CargoMetadata["packages"][number] {
  return {
    id,
    name,
    manifest_path: `${ROOT}/crates/${name}/Cargo.toml`,
    targets: [
      {
        name: testTarget[0],
        kind: ["test"],
        src_path: `${ROOT}/crates/${name}/tests/${testTarget[1]}`,
      },
    ],
  };
}

const metadata: CargoMetadata = {
  workspace_root: ROOT,
  workspace_members: [
    "pkg:protocol",
    "pkg:contract",
    "pkg:store",
    "pkg:foremand",
    "pkg:reviewerd",
    "pkg:coordinatord",
    "pkg:e2e",
    "pkg:cli",
  ],
  packages: [
    pkg("pkg:protocol", "foreman-protocol", [
      "launch_queue",
      "launch_queue.rs",
    ]),
    pkg("pkg:contract", "foreman-contract", [
      "integration",
      "integration/main.rs",
    ]),
    pkg("pkg:store", "foreman-store", ["integration", "integration/main.rs"]),
    pkg("pkg:foremand", "foremand", ["integration", "integration/main.rs"]),
    pkg("pkg:reviewerd", "foreman-reviewerd", [
      "integration",
      "integration/main.rs",
    ]),
    pkg("pkg:coordinatord", "foreman-coordinatord", [
      "integration",
      "integration/main.rs",
    ]),
    pkg("pkg:e2e", "foreman-e2e", ["integration", "integration/main.rs"]),
    pkg("pkg:cli", "foreman-cli", ["integration", "integration/main.rs"]),
  ],
  resolve: {
    nodes: [
      { id: "pkg:protocol", deps: [] },
      { id: "pkg:contract", deps: [{ pkg: "pkg:protocol" }] },
      {
        id: "pkg:store",
        deps: [{ pkg: "pkg:protocol" }, { pkg: "pkg:store" }],
      },
      {
        id: "pkg:foremand",
        deps: [{ pkg: "pkg:protocol" }, { pkg: "pkg:store" }],
      },
      {
        id: "pkg:reviewerd",
        deps: [{ pkg: "pkg:protocol" }, { pkg: "pkg:store" }],
      },
      {
        id: "pkg:coordinatord",
        deps: [{ pkg: "pkg:protocol" }, { pkg: "pkg:store" }],
      },
      {
        id: "pkg:e2e",
        deps: [
          { pkg: "pkg:foremand" },
          { pkg: "pkg:reviewerd" },
          { pkg: "pkg:cli" },
        ],
      },
      { id: "pkg:cli", deps: [{ pkg: "pkg:protocol" }] },
    ],
  },
};

const foremandIntegrationDir: TargetDirectorySources = {
  mainSource: `
mod harness;
mod brace_helper;
mod root_used;
mod multi_host_isolation;
mod lane_lifecycle;
fn main_helper() { root_used::ping(); }
`,
  siblingSources: [
    { relPath: "harness.rs", text: "pub fn setup() {}" },
    { relPath: "brace_helper.rs", text: "pub fn helper() {}" },
    { relPath: "root_used.rs", text: "pub fn ping() {}" },
    {
      relPath: "multi_host_isolation.rs",
      text: "use crate::{brace_helper, harness};\n#[test] fn isolation() { harness::setup(); brace_helper::helper(); }",
    },
    {
      relPath: "lane_lifecycle.rs",
      text: "use crate::harness::setup;\nmod pr_only;",
    },
    {
      relPath: "lane_lifecycle/pr_only.rs",
      text: "use crate::harness::setup;\n#[test] fn pr_only_case() { setup(); }",
    },
  ],
};

const cliIntegrationDir: TargetDirectorySources = {
  mainSource: "mod offline_cli;\n",
  siblingSources: [
    { relPath: "offline_cli.rs", text: "#[test] fn cli_ok() {}" },
    { relPath: "codex_config.rs", text: "#[test] fn lib_included() {}" },
  ],
};

const wildcardDir: TargetDirectorySources = {
  mainSource: "mod helper;\nmod suite;\n",
  siblingSources: [
    { relPath: "helper.rs", text: "pub fn setup() {}" },
    {
      relPath: "suite.rs",
      text: "use super::*;\n#[test] fn runs() { helper::setup(); }",
    },
  ],
};

function readTargetDir(
  dir: string,
  mainPath: string,
): TargetDirectorySources | undefined {
  if (
    dir === "crates/foremand/tests/integration" &&
    mainPath === "crates/foremand/tests/integration/main.rs"
  ) {
    return foremandIntegrationDir;
  }
  if (
    dir === "crates/foreman-cli/tests/integration" &&
    mainPath === "crates/foreman-cli/tests/integration/main.rs"
  ) {
    return cliIntegrationDir;
  }
  if (
    dir === "crates/foreman-protocol/tests/launch_queue" &&
    mainPath === "crates/foreman-protocol/tests/launch_queue.rs"
  ) {
    return wildcardDir;
  }

  return undefined;
}

const scoped = (
  packages: string[],
  targets: { pkg: string; test: string; filters: string[] }[] = [],
): RustTestPlan => ({ kind: "scoped", packages, targets });

const cases: {
  name: string;
  changedPaths: string[];
  deletedPaths?: string[];
  expectedPlan: RustTestPlan;
  expectedCommands: string[][];
}[] = [
  {
    name: "non-Rust edits select nothing",
    changedPaths: ["docs/testing.md", "scripts/test-changed.ts"],
    expectedPlan: { kind: "none" },
    expectedCommands: [],
  },
  {
    name: "workspace manifest and toolchain edits fail closed to workspace",
    changedPaths: ["Cargo.toml", "rust-toolchain.toml"],
    expectedPlan: {
      kind: "workspace",
      reasons: ["Cargo.toml", "rust-toolchain.toml"],
    },
    expectedCommands: [["test", "--locked", "--workspace"]],
  },
  {
    name: "shared contract and unmapped crates/ paths fail closed to workspace",
    changedPaths: [
      "contract/schema/foreman-config.schema.json",
      "crates/new-unregistered/src/lib.rs",
    ],
    expectedPlan: {
      kind: "workspace",
      reasons: [
        "contract/schema/foreman-config.schema.json",
        "crates/new-unregistered/src/lib.rs",
      ],
    },
    expectedCommands: [["test", "--locked", "--workspace"]],
  },
  {
    name: "crate src edit expands to reverse-dependency closure",
    changedPaths: ["crates/foremand/src/lifecycle/supervisor.rs"],
    expectedPlan: scoped(["foreman-e2e", "foremand"]),
    expectedCommands: [
      ["test", "--locked", "-p", "foreman-e2e", "-p", "foremand"],
    ],
  },
  {
    name: "foundational crate edit touching all members upgrades to workspace",
    changedPaths: ["crates/foreman-protocol/src/events.rs"],
    expectedPlan: {
      kind: "workspace",
      reasons: ["all workspace packages affected"],
    },
    expectedCommands: [["test", "--locked", "--workspace"]],
  },
  {
    name: "non-crate Rust inputs select their owning packages and dependents",
    changedPaths: [
      "packages/pair/skills/review-rubric.md",
      "packages/pair/config.schema.json",
      "docs/unattended.md",
    ],
    expectedPlan: scoped([
      "foreman-contract",
      "foreman-coordinatord",
      "foreman-e2e",
      "foreman-reviewerd",
    ]),
    expectedCommands: [
      [
        "test",
        "--locked",
        "-p",
        "foreman-contract",
        "-p",
        "foreman-coordinatord",
        "-p",
        "foreman-e2e",
        "-p",
        "foreman-reviewerd",
      ],
    ],
  },
  {
    name: "single-file integration test narrows to that target",
    changedPaths: ["crates/foreman-protocol/tests/launch_queue.rs"],
    expectedPlan: scoped(
      [],
      [{ pkg: "foreman-protocol", test: "launch_queue", filters: [] }],
    ),
    expectedCommands: [
      ["test", "--locked", "-p", "foreman-protocol", "--test", "launch_queue"],
    ],
  },
  {
    name: "standalone directory-rooted test modules narrow to module filters",
    changedPaths: [
      "crates/foremand/tests/integration/multi_host_isolation.rs",
      "crates/foremand/tests/integration/lane_lifecycle/pr_only.rs",
    ],
    expectedPlan: scoped(
      [],
      [
        {
          pkg: "foremand",
          test: "integration",
          filters: ["lane_lifecycle::", "multi_host_isolation::"],
        },
      ],
    ),
    expectedCommands: [
      [
        "test",
        "--locked",
        "-p",
        "foremand",
        "--test",
        "integration",
        "--",
        "lane_lifecycle::",
        "multi_host_isolation::",
      ],
    ],
  },
  {
    name: "helper, brace-imported, root-referenced, and wildcard-sibling modules run full target",
    changedPaths: [
      "crates/foremand/tests/integration/harness.rs",
      "crates/foremand/tests/integration/brace_helper.rs",
      "crates/foremand/tests/integration/root_used.rs",
      "crates/foreman-protocol/tests/launch_queue/helper.rs",
    ],
    expectedPlan: scoped(
      [],
      [
        { pkg: "foreman-protocol", test: "launch_queue", filters: [] },
        { pkg: "foremand", test: "integration", filters: [] },
      ],
    ),
    expectedCommands: [
      ["test", "--locked", "-p", "foreman-protocol", "--test", "launch_queue"],
      ["test", "--locked", "-p", "foremand", "--test", "integration"],
    ],
  },
  {
    name: "lib-included test under tests/integration/ falls back to full package",
    changedPaths: ["crates/foreman-cli/tests/integration/codex_config.rs"],
    expectedPlan: scoped(["foreman-cli"]),
    expectedCommands: [["test", "--locked", "-p", "foreman-cli"]],
  },
  {
    name: "non-Rust fixture inside tests/integration/ falls back to full package",
    changedPaths: ["crates/foreman-cli/tests/integration/fixtures/tool.sh"],
    expectedPlan: scoped(["foreman-cli"]),
    expectedCommands: [["test", "--locked", "-p", "foreman-cli"]],
  },
  {
    name: "deleted test file falls back to full package",
    changedPaths: ["crates/foremand/tests/integration/multi_host_isolation.rs"],
    deletedPaths: ["crates/foremand/tests/integration/multi_host_isolation.rs"],
    expectedPlan: scoped(["foremand"]),
    expectedCommands: [["test", "--locked", "-p", "foremand"]],
  },
  {
    name: "src edit subsumes integration test edit in the same crate",
    changedPaths: [
      "crates/foremand/src/core/pr_only.rs",
      "crates/foremand/tests/integration/multi_host_isolation.rs",
    ],
    expectedPlan: scoped(["foreman-e2e", "foremand"]),
    expectedCommands: [
      ["test", "--locked", "-p", "foreman-e2e", "-p", "foremand"],
    ],
  },
];

test("Rust changed-path selection plans impacted crates and test targets", () => {
  for (const c of cases) {
    const plan = selectRustTests({
      changedPaths: c.changedPaths,
      deletedPaths: new Set(c.deletedPaths ?? []),
      metadata,
      readTargetDir,
    });
    assert.deepEqual(plan, c.expectedPlan, c.name);
    assert.deepEqual(cargoTestCommands(plan), c.expectedCommands, c.name);
  }
});
