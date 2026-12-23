import assert from "node:assert/strict";
import { execFile, spawnSync, type SpawnSyncReturns } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { promisify } from "node:util";
import { isMap, isSeq, parseDocument } from "yaml";
import {
  NATIVE_BINARIES,
  RELEASE_TARGETS,
  renderHomebrewFormula,
  stageNativeBundle,
  writeSha256Sums,
} from "../scripts/packaging/native-release.ts";
import { readTargetChecksums } from "../scripts/packaging/homebrew.ts";
import { assertOnlyShadowJob } from "./support/macos-e2e-job.ts";
import {
  assertRefusesOtherBuilds,
  verifyBuildWorkflow,
} from "./support/native-build-workflows.ts";
import {
  assertProductionBundle,
  bundleOptions,
} from "./support/native-bundle.ts";

const REPO_ROOT = resolve(import.meta.dirname, "..");
const TEMPLATE_PATH = join(REPO_ROOT, "packaging/homebrew/foreman.rb.tmpl");
const WORKFLOWS = join(REPO_ROOT, ".github/workflows");
const execFileAsync = promisify(execFile);

async function listTarEntries(tarballPath: string): Promise<string[]> {
  const { stdout } = await execFileAsync("tar", ["-tzf", tarballPath]);

  return stdout.trim().split("\n").filter(Boolean);
}

const REQUIRED_SHARE_FILES = {
  "share/foreman/scripts/qa/capture-shim.mjs": 0o644,
  "share/foreman/scripts/qa/capture-steps.mjs": 0o644,
  "share/foreman/scripts/qa/qa-mockup-shim.mjs": 0o644,
  "share/foreman/contract/CONTRACT.md": 0o644,
  "share/foreman/contract/schema/foreman-config.schema.json": 0o644,
  "share/foreman/contract/examples/snapshot.json": 0o644,
  "share/foreman/skills/foreman-coordinator/SKILL.md": 0o644,
  "share/foreman/libexec/foreman-roles-helper": 0o755,
  "share/foreman/libexec/foreman-rundir-helper": 0o755,
  "share/foreman/THIRD_PARTY_NOTICES.md": 0o644,
} as const;

test("stageNativeBundle packs deterministic layout, manifest, tarball and sha256", async () => {
  const work = mkdtempSync(join(tmpdir(), "foreman-native-pkg-"));
  try {
    const options = bundleOptions(work, "aarch64-apple-darwin");
    const result = await stageNativeBundle(options);
    assert.equal(result.bundleName, "foreman-1.2.3-aarch64-apple-darwin");
    assert.equal(result.manifest.format, 1);
    assert.equal(result.manifest.version, "1.2.3");
    assert.equal(result.manifest.target, "aarch64-apple-darwin");
    for (const bin of NATIVE_BINARIES) {
      const entry = result.manifest.files[`bin/${bin}`];
      assert.ok(entry, `missing binary in manifest: bin/${bin}`);
      assert.equal(entry.mode, 0o755);
      assert.match(entry.sha256, /^[0-9a-f]{64}$/);
    }
    for (const [rel, mode] of Object.entries(REQUIRED_SHARE_FILES)) {
      const entry = result.manifest.files[rel];
      assert.ok(entry, `missing share asset: ${rel}`);
      assert.equal(entry.mode, mode);
    }
    const stagedPlists = Object.keys(result.manifest.files).filter((path) =>
      path.startsWith("share/foreman/launchd/"),
    );
    assert.equal(stagedPlists.length, 6, "expected all 6 launchd plists");
    const actualSha = createHash("sha256")
      .update(readFileSync(result.tarballPath))
      .digest("hex");
    assert.equal(result.sha256, actualSha);
    assert.equal(
      readFileSync(result.checksumPath, "utf8"),
      `${actualSha}  foreman-1.2.3-aarch64-apple-darwin.tar.gz\n`,
    );
    const entries = await listTarEntries(result.tarballPath);
    assert.ok(entries.includes(`${result.bundleName}/NATIVE-MANIFEST.json`));
    assert.ok(entries.includes(`${result.bundleName}/bin/foreman`));
    assert.ok(entries.includes(`${result.bundleName}/bin/foreman-diagd`));
    assertProductionBundle(result.manifest, entries);
    assert.equal(
      writeSha256Sums([result.tarballPath], join(options.outDir, "SHA256SUMS")),
      `${actualSha}  foreman-1.2.3-aarch64-apple-darwin.tar.gz\n`,
    );
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
});

test("stageNativeBundle fails closed on missing or non-executable binary", async () => {
  const work = mkdtempSync(join(tmpdir(), "foreman-native-fail-"));
  try {
    for (const helper of ["foreman-roles-helper", "foreman-rundir-helper"]) {
      const options = bundleOptions(work, "aarch64-apple-darwin");
      rmSync(join(options.targetDir, helper));
      await assert.rejects(
        stageNativeBundle(options),
        /Missing required native binary/,
      );
    }
    const options = bundleOptions(work, "x86_64-unknown-linux-gnu");
    chmodSync(join(options.targetDir, "pair"), 0o644);
    await assert.rejects(stageNativeBundle(options), /not executable/);
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
});

test("renderHomebrewFormula expands all targets and rejects invalid inputs", () => {
  const checksums = {
    "aarch64-apple-darwin": "a".repeat(64),
    "x86_64-unknown-linux-gnu": "b".repeat(64),
    "aarch64-unknown-linux-gnu": "c".repeat(64),
  } as const;
  const options = { templatePath: TEMPLATE_PATH, version: "2.3.4", checksums };
  const formula = renderHomebrewFormula(options);
  assert.doesNotMatch(formula, /\{\{[^}]*\}\}/);
  assert.match(formula, /version "2\.3\.4"/);
  assert.match(formula, /license :cannot_represent/);
  assert.match(formula, /#\{opt_pkgshare\}/);
  assert.match(formula, /--bin "#\{opt_bin\}\/foremand"/);
  for (const target of RELEASE_TARGETS) {
    assert.match(formula, new RegExp(`foreman-2\\.3\\.4-${target}\\.tar\\.gz`));
    assert.match(formula, new RegExp(`sha256 "${checksums[target]}"`));
  }
  for (const bin of NATIVE_BINARIES) {
    assert.match(formula, new RegExp(`bin\\.install "bin/${bin}"`));
  }
  assert.match(
    formula,
    /pkgshare\.install "share\/foreman\/THIRD_PARTY_NOTICES\.md"/,
  );
  const invalidChecksums = { ...checksums, "aarch64-apple-darwin": "bad" };
  for (const [overrides, error] of [
    [{ version: "v2.3.4" }, /Invalid semver/],
    [{ repo: "vulcancodehq/.." }, /Invalid repository/],
    [{ checksums: invalidChecksums }, /Invalid SHA-256/],
  ] as const) {
    const invalid = { ...options, ...overrides };
    assert.throws(() => renderHomebrewFormula(invalid), error);
  }
});

test("readTargetChecksums and native-release CLI reject traversal, symlinks and unknown flags", () => {
  const work = mkdtempSync(join(tmpdir(), "foreman-native-sec-"));
  try {
    assert.throws(
      () => readTargetChecksums(work, "../../etc/passwd"),
      /Invalid semver/,
    );
    const realChecksum = join(work, "real.sha256");
    writeFileSync(
      realChecksum,
      `${"a".repeat(64)}  foreman-1.2.3-aarch64-apple-darwin.tar.gz\n`,
    );
    symlinkSync(
      realChecksum,
      join(work, "foreman-1.2.3-aarch64-apple-darwin.tar.gz.sha256"),
    );
    assert.throws(
      () => readTargetChecksums(work, "1.2.3"),
      /Expected regular checksum file/,
    );
    const script = join(REPO_ROOT, "scripts", "packaging", "native-release.ts");
    const cases = [
      ["checksums", "SHA256SUMS", ["--bogus", "1"], /Unknown flag: --bogus/],
      [
        "formula",
        "foreman.rb",
        ["--version", "../1.2.3", "--checksums-dir", work],
        /Invalid semver/,
      ],
    ] as const;
    for (const [command, output, flags, error] of cases) {
      const result = spawnSync(
        process.execPath,
        [script, command, "--out", join(work, output), ...flags],
        { encoding: "utf8" },
      );
      assert.equal(result.status, 2);
      assert.match(result.stderr, error);
    }
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
});

test("build workflows refuse every Cargo invocation except the shipped build", () => {
  for (const name of ["build-binaries.yml", "release-binaries.yml"] as const)
    assertRefusesOtherBuilds(readFileSync(join(WORKFLOWS, name), "utf8"), name);
});

const lock = { group: "foreman-release-main", "cancel-in-progress": false };
const fallbackInput = { type: "boolean", required: false, default: false };

test("the public build workflow runs the hosted matrix with no secrets and pinned actions", () => {
  const yaml = readFileSync(join(WORKFLOWS, "build-binaries.yml"), "utf8");
  const workflow = verifyBuildWorkflow(yaml, "build-binaries.yml");
  assert.doesNotMatch(
    yaml,
    /environment:|secrets|create-github-app-token|rust-cache/,
  );
  const jobs = workflow.get("jobs");
  assert.ok(isMap(jobs));
  assert.equal(jobs.items.length, 1);
  assert.partialDeepStrictEqual(workflow.toJS(), {
    on: {
      push: { tags: ["v*"] },
      workflow_dispatch: {
        inputs: { tag: { type: "string", required: true } },
      },
    },
    concurrency: {
      group:
        "foreman-mirror-build-${{ github.event_name == 'push' && github.ref_name || inputs.tag }}",
      "cancel-in-progress": false,
    },
    jobs: {
      build: {
        if: "${{ github.repository == 'vulcancodehq/foreman-public' }}",
        "timeout-minutes": 45,
      },
    },
  });
});

test("private native publication accepts artifacts from exactly one build path", () => {
  const yaml = readFileSync(join(WORKFLOWS, "release-binaries.yml"), "utf8");
  const workflow = verifyBuildWorkflow(yaml, "release-binaries.yml");
  assert.doesNotMatch(yaml, /^  (?:push|pull_request(?:_target)?|release):/m);
  assert.doesNotMatch(yaml, /RELEASE_SIGNING_KEY/);
  for (const job of ["mirror-build", "build", "publish"])
    assert.doesNotMatch(
      JSON.stringify(workflow.getIn(["jobs", job])),
      /"environment"|create-github-app-token|RELEASE_APP_PRIVATE_KEY/,
    );
  const inputs = {
    tag: { type: "string", required: true },
    local_fallback: fallbackInput,
  };
  assert.partialDeepStrictEqual(workflow.toJS(), {
    on: {
      workflow_call: {
        inputs,
        secrets: { MIRROR_PUSH_TOKEN: { required: false } },
      },
      workflow_dispatch: { inputs },
    },
    jobs: {
      "mirror-build": { "timeout-minutes": 65 },
      publish: {
        needs: ["mirror-build", "build"],
        if: "${{ !cancelled() && github.repository == 'vulcancodehq/foreman' && github.ref == 'refs/heads/main' && ((inputs.reauthorize_only == true && needs.mirror-build.result == 'skipped' && needs.build.result == 'skipped') || (needs.mirror-build.result == 'success' && needs.build.result == 'skipped') || (needs.build.result == 'success' && needs.mirror-build.result == 'skipped')) }}",
        concurrency: lock,
        "runs-on": "ubuntu-24.04",
        permissions: { contents: "write" },
        steps: [
          {
            if: "${{ needs.mirror-build.result == 'success' }}",
            env: { GH_TOKEN: "${{ secrets.MIRROR_PUSH_TOKEN }}" },
          },
          {
            if: "${{ needs.build.result == 'success' }}",
            with: {
              pattern: "native-*",
              "merge-multiple": true,
              path: "dist-native",
            },
          },
        ],
      },
    },
  });
  const publish = workflow.getIn(["jobs", "publish", "steps"]);
  assert.ok(isSeq(publish));
  const env = publish.getIn([publish.items.length - 1, "env"]);
  assert.ok(isMap(env));
  assert.partialDeepStrictEqual(env.toJSON(), {
    GH_TOKEN: "${{ github.token }}",
    RELEASE_PROMOTION_GATE: "${{ vars.RELEASE_PROMOTION_GATE }}",
  });
});

test("main CI uses hosted public runners and an opt-in private fallback", () => {
  const ci = parseDocument(readFileSync(join(WORKFLOWS, "ci.yml"), "utf8"));
  assert.partialDeepStrictEqual(ci.toJS(), {
    on: { workflow_dispatch: { inputs: { local_fallback: fallbackInput } } },
    jobs: {
      "mirror-ci": {
        if: "${{ github.repository == 'vulcancodehq/foreman' && vars.MIRROR_CI_ENABLED != 'false' && inputs.local_fallback != true }}",
        "timeout-minutes": 65,
        steps: [
          {
            run: "node scripts/mirror-ci.ts sync-ci",
            env: {
              MIRROR_PUSH_TOKEN: "${{ secrets.MIRROR_PUSH_TOKEN }}",
              SOURCE_SHA: "${{ github.sha }}",
              EVENT_NAME: "${{ github.event_name }}",
            },
          },
        ],
      },
      rust: { "timeout-minutes": 40 },
      check: {
        "runs-on":
          "${{ github.repository == 'vulcancodehq/foreman-public' && 'ubuntu-24.04' || fromJSON(vars.CI_RUNS_ON || '\"ubuntu-24.04\"') }}",
      },
    },
  });
  for (const job of [
    "changes",
    "repo-checks",
    "workflow",
    "rust",
    "rust-linux",
    "formal",
    "check",
  ]) {
    const runner = job === "rust" ? "macos-15" : "ubuntu-24.04";
    const expression = ci.getIn(["jobs", job, "runs-on"]);
    assert.ok(typeof expression === "string");
    assert.ok(
      expression.startsWith(
        `\${{ github.repository == 'vulcancodehq/foreman-public' && '${runner}' || fromJSON(`,
      ),
    );
  }
});

test("the macOS E2E job is isolated on the public mirror and gates nothing", () => {
  const [ci = "", build = ""] = ["ci.yml", "build-binaries.yml"].map((name) =>
    readFileSync(join(WORKFLOWS, name), "utf8"),
  );
  assertOnlyShadowJob(ci, build);
});

test("publication verifies every archive before uploading it", () => {
  const yaml = readFileSync(join(WORKFLOWS, "release-binaries.yml"), "utf8");
  assert.match(
    yaml,
    /sha256sum -c "foreman-[^]*\n +node scripts\/packaging\/native-release\.ts verify-release \\\n(?: +--.* \\\n)+ +--version "\$VERSION"\n[^]*node scripts\/packaging\/publish-release\.ts /,
  );
});

test("main CI checks every target's notices when packaging changes", () => {
  const ci = parseDocument(readFileSync(join(WORKFLOWS, "ci.yml"), "utf8"));
  const run =
    "node scripts/packaging/third-party-notices.ts check --all-targets";
  for (const job of ["rust", "rust-linux"]) {
    const steps = ci.getIn(["jobs", job, "steps"]);
    assert.ok(isSeq(steps));
    assert.ok(
      steps.items.some((step) => isMap(step) && step.get("run") === run),
    );
  }
  const select = ci.getIn(["jobs", "changes", "steps", 1, "run"]);
  assert.ok(typeof select === "string");
  const rust = /rust=\$\(grep -qE '([^']+)'/.exec(select)?.[1];
  assert.ok(rust);
  for (const [path, selected] of [
    ["scripts/packaging/spdx.ts", true],
    ["packaging/notices/inventory.json", true],
    ["packaging/homebrew/foreman.rb.tmpl", true],
    ["scripts/release.ts", false],
  ] as const)
    assert.equal(new RegExp(rust).test(path), selected, path);
});

test("the main CI check requires one successful validation path", () => {
  const ci = parseDocument(readFileSync(join(WORKFLOWS, "ci.yml"), "utf8"));
  const check = ci.getIn(["jobs", "check", "steps", 0, "run"]);
  assert.ok(typeof check === "string");
  const expression = /jq -e '([^']+)'/.exec(check)?.[1];
  assert.ok(expression);
  const jobs = ci.getIn(["jobs", "check", "needs"]);
  assert.ok(isSeq(jobs));
  const skipped = Object.fromEntries(
    jobs.items.map((job) => [String(job), "skipped"]),
  );
  const cases = [
    [{ "mirror-ci": "success" }, 0],
    [{ changes: "success", "repo-checks": "success", rust: "success" }, 0],
    [{}, 1],
    [{ "mirror-ci": "failure", "repo-checks": "success" }, 1],
    [{ "mirror-ci": "success", formal: "cancelled" }, 1],
  ] as const;
  for (const [results, status] of cases) {
    const needs = Object.fromEntries(
      Object.entries({ ...skipped, ...results }).map(([job, result]) => [
        job,
        { result },
      ]),
    );
    const jq: SpawnSyncReturns<string> = spawnSync("jq", ["-e", expression], {
      input: JSON.stringify(needs),
      encoding: "utf8",
    });
    assert.ifError(jq.error);
    assert.equal(jq.status, status, jq.stderr);
  }
});
