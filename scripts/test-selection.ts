import { posix } from "node:path";

const formalVerificationTest = "test/formal-verification.test.ts";
const impactMapTest = "test/impact-map.test.ts";
const mirrorCiTest = "test/mirror-ci.test.ts";
const promotionTests = [
  "test/promote-release.test.ts",
  "test/promotion-workflow.test.ts",
  "test/release.test.ts",
];
const noticesTests = [
  "test/third-party-notices.test.ts",
  "test/notices-inventory.test.ts",
];

const loopbackTests = [
  "test/macos-e2e-loopback.test.ts",
  "test/macos-e2e-loopback-steps.test.ts",
];

const macosE2eTests = [
  "test/macos-e2e.test.ts",
  "test/macos-e2e-fake-github.test.ts",
  "test/macos-e2e-fake-github-boundary.test.ts",
  "test/macos-e2e-fake-github-rest.test.ts",
  "test/macos-e2e-fence.test.ts",
  "test/macos-e2e-fence-release.test.ts",
  "test/macos-e2e-lanes.test.ts",
  ...loopbackTests,
  "test/macos-e2e-relay-gh.test.ts",
  "test/macos-e2e-upgrade.test.ts",
  "test/macos-e2e-verify-summary.test.ts",
];

const inventoryTests = [
  {
    prefix: "skills/",
    tests: [
      "test/coordinator-enforcers.test.ts",
      "test/skill.test.ts",
      "test/skill-prose.test.ts",
      "test/prose-consistency.test.ts",
      "test/entry-skill.test.ts",
      "test/issue-skill.test.ts",
      "test/setup-skill.test.ts",
      "test/skills.test.ts",
    ],
  },
  {
    prefix: "packages/pair/",
    tests: [
      "test/workspace.test.ts",
      "test/pair-skills.test.ts",
      "test/distribution.test.ts",
      "test/release.test.ts",
    ],
  },
  { prefix: "packages/workflow/", tests: ["test/workspace.test.ts"] },
  { prefix: "test/", tests: ["test/coordinator-enforcers.test.ts"] },
  {
    prefix: "contract/",
    tests: [
      "test/config-reference.test.ts",
      "test/package-contract.test.ts",
      "test/interfaces.test.ts",
      "test/workspace.test.ts",
    ],
  },
  {
    prefix: "scripts/distribution/",
    tests: [
      "test/distribution.test.ts",
      "test/distribution-host-readme.test.ts",
      "test/release-distribution.test.ts",
    ],
  },
  {
    prefix: "scripts/release.ts",
    tests: [
      "test/release.test.ts",
      "test/release-distribution.test.ts",
      mirrorCiTest,
    ],
  },
  {
    exact: "scripts/distribution/json.ts",
    tests: [impactMapTest, ...noticesTests],
  },
  {
    prefix: "scripts/check-rust-invariants.ts",
    tests: ["test/rust-source-ratchets.test.ts"],
  },
  {
    prefix: "scripts/rust-source-ratchets.ts",
    tests: ["test/rust-source-ratchets.test.ts"],
  },
  {
    exact: "scripts/rust-test-selection.ts",
    tests: ["test/rust-test-selection.test.ts"],
  },
  {
    exact: "scripts/test-rust-changed.ts",
    tests: ["test/rust-test-selection.test.ts"],
  },
  { prefix: "docs/", tests: ["test/docs.test.ts"] },
  { prefix: "README.md", tests: ["test/docs.test.ts"] },
  { prefix: "AGENTS.md", tests: ["test/docs.test.ts"] },
  { prefix: "verification/", tests: [formalVerificationTest, impactMapTest] },
  {
    exact: "scripts/triage-impact.ts",
    tests: [impactMapTest, "test/promote-release.test.ts"],
  },
  { exact: "scripts/impact-map.ts", tests: [impactMapTest] },
  { exact: "Cargo.toml", tests: [impactMapTest] },
  { exact: "Cargo.lock", tests: noticesTests },
  { exact: "rust-toolchain.toml", tests: noticesTests },
  { prefix: ".agents/skills/", tests: [formalVerificationTest] },
  {
    prefix: "scripts/verify-formal.ts",
    tests: [formalVerificationTest],
  },
  {
    prefix: "crates/foreman-cli/src/",
    tests: [
      "test/coordinator-enforcers.test.ts",
      "test/skill.test.ts",
      "test/entry-skill.test.ts",
      "test/issue-skill.test.ts",
      "test/setup-skill.test.ts",
      "test/skills.test.ts",
      "test/pair-skills.test.ts",
    ],
  },
  {
    prefix: "crates/pair-cli/src/",
    tests: ["test/pair-skills.test.ts", "test/docs.test.ts"],
  },
  {
    prefix: "crates/foreman-protocol/src/events.rs",
    tests: ["test/skill.test.ts"],
  },
  {
    prefix: "crates/foreman-protocol/src/admin.rs",
    tests: [
      "test/skill.test.ts",
      "test/coordinator-enforcers.test.ts",
      "test/interfaces.test.ts",
    ],
  },
  {
    prefix: "crates/foreman-contract/src/refine/",
    tests: ["test/prose-consistency.test.ts"],
  },
  {
    prefix: "crates/foreman-contract/src/lint/",
    tests: ["test/coordinator-enforcers.test.ts"],
  },
  {
    prefix: "crates/foremand/src/refine/",
    tests: ["test/prose-consistency.test.ts"],
  },
  {
    prefix: "crates/foremand/src/refine_prompt.md",
    tests: [
      "test/skill.test.ts",
      "test/entry-skill.test.ts",
      "test/prose-consistency.test.ts",
    ],
  },
  {
    prefix: "crates/foremand/src/tracker_ops/rearm_disarm/",
    tests: loopbackTests,
  },
  {
    exact: "crates/foremand/src/lifecycle/supervisor.rs",
    tests: loopbackTests,
  },
  {
    prefix: "crates/",
    tests: [
      "test/coordinator-enforcers.test.ts",
      formalVerificationTest,
      impactMapTest,
    ],
  },
  {
    prefix: "scripts/packaging/",
    tests: ["test/native-packaging.test.ts", ...noticesTests],
  },
  {
    exact: "scripts/packaging/cargo-version.ts",
    tests: [impactMapTest, "test/release.test.ts"],
  },
  ...["release-", "publish-release.ts", "github-", "artifact-zip.ts"].map(
    (name) => ({
      prefix: `scripts/packaging/${name}`,
      tests: [...promotionTests, mirrorCiTest],
    }),
  ),
  ...["promot", "sandbox-evidence.ts"].map((name) => ({
    prefix: `scripts/packaging/${name}`,
    tests: promotionTests,
  })),
  {
    exact: ".github/workflows/promote-release.yml",
    tests: promotionTests,
  },
  {
    prefix: "packaging/",
    tests: ["test/native-packaging.test.ts", ...noticesTests],
  },
  {
    prefix: ".github/workflows/release-binaries.yml",
    tests: [
      "test/native-packaging.test.ts",
      "test/release.test.ts",
      mirrorCiTest,
    ],
  },
  {
    prefix: ".github/workflows/ci.yml",
    tests: [
      "test/native-packaging.test.ts",
      "test/release.test.ts",
      formalVerificationTest,
      mirrorCiTest,
    ],
  },
  {
    exact: ".github/workflows/build-binaries.yml",
    tests: ["test/native-packaging.test.ts"],
  },
  { prefix: "scripts/mirror-ci", tests: [mirrorCiTest] },
  { prefix: "scripts/macos-e2e/", tests: macosE2eTests },
];

function relativeImports(text: string): string[] {
  const imports: string[] = [];
  for (const match of text.matchAll(
    /\/\/[^\r\n]*|\/\*[\s\S]*?\*\/|\b(?:import|export)\s+(?:type\s+)?(?:[\w$]+\s*(?:,\s*)?)?(?:\*\s*(?:as\s+[\w$]+\s*)?|\{[^}]*\}\s*)?from\s*(["'])([^"'\r\n]+)\1|\bimport\s*(["'])([^"'\r\n]+)\3|\bimport\s*\(\s*(["'])([^"'\r\n]+)\5\s*(?=[,)])|"(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|`(?:\\[\s\S]|[^`\\])*`/g,
  )) {
    const specifier = match[2] ?? match[4] ?? match[6];
    if (specifier?.startsWith("./") || specifier?.startsWith("../"))
      imports.push(specifier);
  }

  return imports;
}

export function inventoryTestsForPaths(
  paths: readonly string[],
  sources: readonly { path: string; text: string }[] = [],
): string[] {
  const supportPaths = new Set(
    paths.filter((path) => path.startsWith("test/support/")),
  );
  const importers = supportPaths.size
    ? sources
        .filter(({ path, text }) =>
          relativeImports(text).some((specifier) =>
            supportPaths.has(
              posix.normalize(posix.join(posix.dirname(path), specifier)),
            ),
          ),
        )
        .map(({ path }) => path)
    : [];

  return [
    ...new Set([
      ...inventoryTests.flatMap(({ prefix, exact, tests }) =>
        paths.some((path) =>
          prefix === undefined ? path === exact : path.startsWith(prefix),
        )
          ? tests
          : [],
      ),
      ...importers,
    ]),
  ];
}
