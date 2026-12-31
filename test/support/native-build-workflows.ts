import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
import { parseDocument } from "yaml";
import { jsonRecord } from "../../scripts/distribution/json.ts";
import { list, type Fields } from "../../scripts/packaging/json-fields.ts";
import { RELEASE_TARGETS } from "../../scripts/packaging/native-release.ts";
import { TEST_ONLY_RE } from "./native-bundle.ts";

const RUNNERS = {
  "build-binaries.yml": ["macos-15", "ubuntu-24.04", "ubuntu-24.04-arm"],
  "release-binaries.yml": [
    "${{ fromJSON(vars.CI_MACOS_RUNS_ON || '\"macos-15\"') }}",
    "${{ fromJSON(vars.CI_RUNS_ON || '\"ubuntu-24.04\"') }}",
    "${{ fromJSON(vars.CI_LINUX_ARM_RUNS_ON || '\"ubuntu-24.04-arm\"') }}",
  ],
} as const;

export const PATH_STEP = {
  name: "Add rustup to PATH",
  shell: "bash",
  run: `for dir in /opt/homebrew/opt/rustup/bin "$HOME/.cargo/bin"; do
  if [ -d "$dir" ]; then
    echo "$dir" >> "$GITHUB_PATH"
  fi
done
`,
};

const BUILD = "node scripts/packaging/binary-inventory.ts build";
const BUILD_STEP = {
  name: "Build native release binaries",
  shell: "bash",
  env: { TARGET: "${{ matrix.target }}" },
  run: `set -euo pipefail
${BUILD} --target "$TARGET"
`,
};

const SMOKE_STEP = {
  name: "Smoke-check binary versions",
  shell: "bash",
  env: {
    TARGET: "${{ matrix.target }}",
    VERSION: "${{ steps.release.outputs.version }}",
  },
  run: `set -euo pipefail
node scripts/packaging/binary-inventory.ts smoke \\
  --target "$TARGET" \\
  --version "$VERSION"
`,
};

const scalars = (value: unknown): string[] =>
  typeof value === "object" && value !== null
    ? Object.entries(value).flat().flatMap(scalars)
    : [String(value)];

/** Finds Cargo in any shell quoting, but not in the name of its manifest or lock file. */
const mentionsCargo = (value: string) =>
  /cargo/i.test(
    value.replace(/\\\n|["'\\]/g, "").replace(/\bCargo\.(?:lock|toml)\b/g, ""),
  );

/** Requires the approved steps word for word, and no mention of Cargo outside them. */
function assertOnlyShippedBuild(workflow: Fields): void {
  const jobs = jsonRecord(workflow.jobs);
  const steps = list(jsonRecord(jobs.build), "steps");
  const approved = [PATH_STEP, BUILD_STEP, SMOKE_STEP];

  const isApproved = (step: unknown) =>
    approved.some((expected) => isDeepStrictEqual(step, expected));

  assert.deepEqual(
    steps.filter(isApproved),
    approved,
    "An approved step changed",
  );
  const others = steps.filter((step) => !isApproved(step));
  const build = { ...jsonRecord(jobs.build), steps: others };
  const rest = { ...workflow, jobs: { ...jobs, build } };
  assert.deepEqual(
    scalars(rest).filter(mentionsCargo),
    [],
    "Cargo is mentioned outside the approved steps",
  );
}

const OTHER_FLAGS = [
  "--all",
  "--workspace",
  "--all-targets",
  "--all-features",
  "--features test-support",
  "-F test-support",
  "-F foo",
  "-Ffoo",
  "--tests",
  "--examples",
  "--bins",
  "--config foo",
  "-p foreman-e2e",
];

const OTHER_COMMANDS = [
  "cargo test",
  "$HOME/.cargo/bin/cargo build --all",
  '"$HOME/.cargo/bin/cargo" build --all',
  '"$HOME"/.cargo/bin/cargo build --all',
  '"$HOME/.cargo/bin"/cargo build --all',
  "/usr/local/bin/cargo build --workspace",
  'car"go" build --all',
  "c\\argo build --all",
  "car\\\n          go build --all",
  "env CI=1 cargo build --all",
  "RUST_LOG=info cargo build --all",
  "rustup run stable cargo build --all",
  "true && cargo build --all",
  "echo $(cargo build --all)",
  'bash -c "cargo build --all"',
  "$CARGO build --all",
  "cargo-zigbuild --all",
];

/** Proves that `verifyBuildWorkflow` refuses each way to build more than the shipped packages. */
export function assertRefusesOtherBuilds(
  yaml: string,
  name: keyof typeof RUNNERS,
): void {
  verifyBuildWorkflow(yaml, name);
  const other = "notices=dist-native-notices/THIRD_PARTY_NOTICES.md";

  const insert = (before: string) => (command: string) =>
    yaml.replace(before, () => `${command}\n          ${before}`);

  const changedStep = [
    ...OTHER_FLAGS.map((flag) => yaml.replace(BUILD, `${BUILD} ${flag}`)),
    ...OTHER_COMMANDS.map(insert(BUILD)),
    insert(BUILD)('tool=car; "${tool}go" build --all'),
    yaml.replace(BUILD, "cargo build --locked --release"),
    yaml.replace("binary-inventory.ts smoke", "binary-inventory.ts build"),
    yaml.replace(`- name: ${BUILD_STEP.name}`, "$&\n        if: always()"),
    yaml.replace(
      /^( +- name: Build native(?:.*\n)+?)(?= +- name: Smoke)/m,
      "$1$1",
    ),
  ];
  const otherMention = [
    ...OTHER_COMMANDS.map(insert(other)),
    yaml.replace(/^jobs:$/m, "env:\n  CARGO_HOME: /tmp/other\n$&"),
    yaml.replace(/^      - name: Smoke/m, "      - uses: a/cargo@v1\n$&"),
  ];
  const cases: [RegExp, string[]][] = [
    [/An approved step changed/, changedStep],
    [/Cargo is mentioned outside/, otherMention],
  ];
  for (const [reason, mutations] of cases)
    for (const mutated of mutations) {
      assert.notEqual(mutated, yaml);
      assert.throws(() => verifyBuildWorkflow(mutated, name), reason, mutated);
    }
}

export function verifyBuildWorkflow(yaml: string, name: keyof typeof RUNNERS) {
  const workflow = parseDocument(yaml);
  assert.deepEqual(workflow.errors, []);
  assert.ok(yaml.includes("ref: refs/tags/${{ steps.release.outputs.tag }}"));
  assertOnlyShippedBuild(jsonRecord(workflow.toJS()));
  assert.doesNotMatch(yaml, TEST_ONLY_RE);
  assert.doesNotMatch(
    yaml,
    /CARGO_(?:BUILD|PROFILE|FEATURE|ENCODED)|RUSTFLAGS/,
  );
  assert.match(
    yaml,
    /third-party-notices\.ts generate \\\n +--target "\$TARGET" \\\n +--out "\$notices"\n +node scripts\/packaging\/native-release\.ts bundle (?:.*\\\n)+? +--notices "\$notices" /,
  );
  const uses = [...yaml.matchAll(/^\s*-?\s*uses:\s*([^\s#]+)/gm)];
  assert.ok(uses.length >= 4);
  for (const [, ref] of uses) assert.match(ref ?? "", /^[^@]+@[0-9a-f]{40}$/);
  assert.equal(workflow.getIn(["permissions", "contents"]), "read");
  assert.partialDeepStrictEqual(workflow.toJS(), {
    jobs: {
      build: {
        name: "build (${{ matrix.target }})",
        "runs-on": "${{ matrix.runs_on }}",
        permissions: { contents: "read" },
        strategy: {
          "fail-fast": false,
          matrix: {
            include: RELEASE_TARGETS.map((target, i) => ({
              target,
              runs_on: RUNNERS[name][i],
            })),
          },
        },
        steps: [
          {
            uses: "actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9",
            with: {
              name: "native-${{ matrix.target }}",
              path: "dist-native/*",
              "retention-days": 1,
              "if-no-files-found": "error",
            },
          },
        ],
      },
    },
  });

  return workflow;
}
