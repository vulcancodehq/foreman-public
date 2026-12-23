import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  appendFileSync,
  cpSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { after, test } from "node:test";
import { updateCargoLockWorkspaceVersions } from "../scripts/packaging/cargo-version.ts";
import {
  RELEASE_TARGETS,
  sha256File,
  type ReleaseTarget,
} from "../scripts/packaging/homebrew.ts";
import {
  verifyNativeBundle,
  verifyNativeRelease,
} from "../scripts/packaging/native-bundle.ts";
import { stageNativeBundle } from "../scripts/packaging/native-release.ts";
import {
  assertInventory,
  dependencyPins,
  formatInventory,
  reviewedNoticesSha256,
} from "../scripts/packaging/notices-inventory.ts";
import {
  renderThirdPartyNotices,
  validateThirdPartyNotices,
} from "../scripts/packaging/third-party-notices.ts";
import {
  TERMS,
  bundleOptions,
  noticesInput,
  sqliteCrate,
} from "./support/native-bundle.ts";

const REPO_ROOT = resolve(import.meta.dirname, "..");
const TARGET = "aarch64-apple-darwin";
const NOTICES = "share/foreman/THIRD_PARTY_NOTICES.md";
const work = mkdtempSync(join(tmpdir(), "foreman-inventory-"));

after(() => rmSync(work, { recursive: true, force: true }));

function scratch(): string {
  return mkdtempSync(join(work, "case-"));
}

function assertCliRefusal(
  script: string,
  args: readonly string[],
  error: RegExp,
): void {
  const result = spawnSync(
    process.execPath,
    [join(REPO_ROOT, "scripts/packaging", script), ...args],
    { encoding: "utf8" },
  );
  assert.equal(result.status, 2, args.join(" "));
  assert.match(result.stderr, error);
}

function input(workspaceVersion?: string) {
  const crates = [
    { name: "alpha", license: "ISC", files: { LICENSE: TERMS.ISC } },
    { name: "beta", license: "Apache-2.0", files: { LICENSE: TERMS.Apache } },
    sqliteCrate,
  ];

  return noticesInput(scratch(), crates, workspaceVersion);
}

test("validation refuses notices with missing or altered parts", () => {
  const { content } = renderThirdPartyNotices(input());

  const cut = (from: string, to: string, replacement = "") =>
    content.slice(0, content.indexOf(from)) +
    replacement +
    content.slice(content.indexOf(to));

  validateThirdPartyNotices(content, TARGET);
  assert.throws(
    () => validateThirdPartyNotices(content, "x86_64-unknown-linux-gnu"),
    /Wrong notices target/,
  );
  for (const [changed, error] of [
    ["", /lack their title/],
    [content.replace("foreman-qad, ", ""), /Wrong shipped packages/],
    [cut("## Bundled C", "## Rust Standard"), /lack a required section/],
    [cut("### SQLite", "## Rust Standard"), /every bundled library/],
    [cut("### rust-std", "## Shipped Third"), /Rust standard library/],
    [content.replace("Crates: 3", "Crates: 4"), /every crate they count/],
    [
      cut("### alpha@", "## License and", "### fake@0\n\n").replace(
        "Crates: 3",
        "Crates: 1",
      ),
      /no license for ### fake@0/,
    ],
    [
      content.replace(/(### \[TEXT-001\]\n\n.*\n\n```text\n)[^`]*/, "$1"),
      /have an empty text/,
    ],
    [cut("### [TEXT-002]", "### [TEXT-003]"), /every license text/],
    [content.slice(0, -8), /end inside a license text/],
  ] as const)
    assert.throws(() => validateThirdPartyNotices(changed, TARGET), error);
});

test("the reviewed inventory survives a release bump and refuses other drift", () => {
  const lock = readFileSync(join(REPO_ROOT, "Cargo.lock"), "utf8");
  const toolchain = readFileSync(
    join(REPO_ROOT, "rust-toolchain.toml"),
    "utf8",
  );
  const root = scratch();

  const store = (path: string, text: string) =>
    writeFileSync(join(root, path), text);

  mkdirSync(join(root, "packaging/notices"), { recursive: true });
  const inventory = "packaging/notices/inventory.json";
  store(inventory, readFileSync(join(REPO_ROOT, inventory), "utf8"));
  store("rust-toolchain.toml", toolchain);
  const bumped = updateCargoLockWorkspaceVersions(lock, ["foremand"], "99.0.0");
  assert.notEqual(bumped, lock);
  store("Cargo.lock", bumped);
  for (const target of RELEASE_TARGETS)
    assert.match(reviewedNoticesSha256(root, target), /^[0-9a-f]{64}$/);

  store("Cargo.lock", lock.replace('name = "ring"', 'name = "ring2"'));
  assert.throws(
    () => reviewedNoticesSha256(root, TARGET),
    /out of date.*thirdPartyLockSha256/s,
  );
  store("Cargo.lock", lock);
  store("rust-toolchain.toml", 'channel = "1.0.0"\n');
  assert.throws(
    () => reviewedNoticesSha256(root, TARGET),
    /out of date.*toolchainChannel/s,
  );

  const synthetic = input();
  const { inventory: current } = renderThirdPartyNotices(synthetic);
  assert.deepEqual(renderThirdPartyNotices(input("9.9.9")).inventory, current);
  store("Cargo.lock", synthetic.lock);
  store("rust-toolchain.toml", 'channel = "1.90.0"\n');
  const pins = dependencyPins(synthetic.lock, 'channel = "1.90.0"\n');
  store(
    inventory,
    formatInventory({ ...pins, targets: { [TARGET]: current } }),
  );
  assertInventory(root, TARGET, current);
  assert.throws(
    () => assertInventory(root, TARGET, { ...current, noticesSha256: "0" }),
    /out of date.*noticesSha256/s,
  );
});

test("every target's archive carries its own reviewed notices", async () => {
  for (const target of RELEASE_TARGETS) {
    const root = scratch();
    const options = bundleOptions(root, target);
    const { bundleName, tarballPath, checksumPath } =
      await stageNativeBundle(options);
    assert.equal(
      readFileSync(checksumPath, "utf8"),
      `${sha256File(tarballPath)}  ${bundleName}.tar.gz\n`,
    );
    execFileSync("tar", ["-xpzf", tarballPath, "-C", root]);
    const bundle = join(root, bundleName);
    const notices = join(bundle, NOTICES);
    assert.equal(statSync(notices).mode & 0o777, 0o644);
    assert.deepEqual(readFileSync(notices), readFileSync(options.noticesPath));
    const manifest: unknown = JSON.parse(
      readFileSync(join(bundle, "NATIVE-MANIFEST.json"), "utf8"),
    );
    assert.partialDeepStrictEqual(manifest, {
      version: "1.2.3",
      target,
      files: { [NOTICES]: { sha256: sha256File(notices), mode: 0o644 } },
    });
    assert.deepEqual(verifyNativeBundle(tarballPath, options), manifest);
  }
});

test("a bundle refuses missing, stale and foreign notices", async () => {
  const root = scratch();
  const options = bundleOptions(root, TARGET);
  const link = join(root, "link.md");
  symlinkSync(options.noticesPath, link);
  const empty = join(root, "empty.md");
  writeFileSync(empty, "");
  const foreign = bundleOptions(root, "x86_64-unknown-linux-gnu");
  for (const [change, error] of [
    [{ noticesPath: join(root, "absent.md") }, /ENOENT/],
    [{ noticesPath: link }, /Expected regular file/],
    [{ noticesPath: empty }, /lack their title/],
    [{ noticesPath: foreign.noticesPath }, /Wrong notices target/],
    [{ expectedNoticesSha256: "0".repeat(64) }, /differ from the reviewed/],
    [{ expectedNoticesSha256: undefined }, /differ from the reviewed/],
  ] as const)
    await assert.rejects(stageNativeBundle({ ...options, ...change }), error);
});

/** Replaces an archive and its checksum with the contents of `source`. */
function repack(archive: string, source: string): void {
  execFileSync("tar", ["-czf", archive, "-C", source, "."]);
  writeFileSync(
    `${archive}.sha256`,
    `${sha256File(archive)}  ${basename(archive)}\n`,
  );
}

test("archive verification refuses altered archives", async () => {
  const root = scratch();
  const options = bundleOptions(root, TARGET);
  const { bundleName, tarballPath } = await stageNativeBundle(options);
  assert.throws(
    () =>
      verifyNativeBundle(tarballPath, { repoRoot: REPO_ROOT, target: TARGET }),
    /differ from the reviewed inventory/,
  );
  assert.throws(
    () =>
      verifyNativeBundle(tarballPath, {
        ...options,
        target: "x86_64-unknown-linux-gnu",
      }),
    /Unexpected archive name/,
  );
  const extracted = scratch();
  execFileSync("tar", ["-xpzf", tarballPath, "-C", extracted]);
  appendFileSync(join(extracted, bundleName, "bin/foreman"), "altered\n");
  repack(tarballPath, extracted);
  assert.throws(
    () => verifyNativeBundle(tarballPath, options),
    /NATIVE-MANIFEST\.json does not match the archive/,
  );
  appendFileSync(tarballPath, "altered");
  assert.throws(
    () => verifyNativeBundle(tarballPath, options),
    /Checksum mismatch/,
  );
});

test("archive verification never follows a symlink out of the archive", async () => {
  const root = scratch();
  const options = bundleOptions(root, TARGET);
  const { bundleName, tarballPath } = await stageNativeBundle(options);
  const outside = scratch();
  execFileSync("tar", ["-xpzf", tarballPath, "-C", outside]);
  const target = join(outside, bundleName);
  const manifest = join(target, "NATIVE-MANIFEST.json");
  const before = readFileSync(manifest);

  const linkedRoot = scratch();
  symlinkSync(target, join(linkedRoot, bundleName));
  const linkedManifest = scratch();
  cpSync(target, join(linkedManifest, bundleName), { recursive: true });
  rmSync(join(linkedManifest, bundleName, "NATIVE-MANIFEST.json"));
  symlinkSync(
    manifest,
    join(linkedManifest, bundleName, "NATIVE-MANIFEST.json"),
  );
  for (const [source, error] of [
    [linkedRoot, /Expected a real directory/],
    [linkedManifest, /Non-regular file refused.*NATIVE-MANIFEST\.json/],
  ] as const) {
    repack(tarballPath, source);
    assert.throws(() => verifyNativeBundle(tarballPath, options), error);
    assert.deepEqual(readFileSync(manifest), before);
  }
});

test("release verification requires a valid archive for every target", async () => {
  const root = scratch();
  const expectedNotices: Partial<Record<ReleaseTarget, string>> = {};
  let directory = "";
  for (const target of RELEASE_TARGETS) {
    const options = bundleOptions(root, target);
    await stageNativeBundle(options);
    expectedNotices[target] = options.expectedNoticesSha256;
    directory = options.outDir;
  }
  const expected = { repoRoot: REPO_ROOT, expectedNotices };
  const archives = RELEASE_TARGETS.map(
    (target) => `foreman-1.2.3-${target}.tar.gz`,
  );
  assert.deepEqual(verifyNativeRelease(directory, "1.2.3", expected), archives);
  for (const archive of archives) {
    const missing = scratch();
    cpSync(directory, missing, { recursive: true });
    rmSync(join(missing, archive));
    assert.throws(
      () => verifyNativeRelease(missing, "1.2.3", expected),
      /ENOENT/,
    );
    const invalid = scratch();
    cpSync(directory, invalid, { recursive: true });
    appendFileSync(join(invalid, archive), "altered");
    assert.throws(
      () => verifyNativeRelease(invalid, "1.2.3", expected),
      new RegExp(`Checksum mismatch for ${archive}`),
    );
  }
});

test("the native release CLI refuses missing and unreviewed notices", () => {
  const root = scratch();
  const { targetDir, noticesPath, outDir } = bundleOptions(root, TARGET);
  const foreign = bundleOptions(root, "x86_64-unknown-linux-gnu").noticesPath;
  const bundle = [
    "bundle",
    "--target-dir",
    targetDir,
    "--version",
    "1.2.3",
    "--target",
    TARGET,
    "--out-dir",
    outDir,
  ];
  const release = ["verify-release", "--dir", root, "--version"];
  for (const [args, error] of [
    [bundle, /Missing required flag --notices/],
    [[...bundle, "--notices", foreign], /Wrong notices target/],
    [[...bundle, "--notices", noticesPath], /differ from the reviewed/],
    [[...release, "1.2.3"], /ENOENT/],
    [[...release, "../1.2.3"], /Invalid semver/],
  ] as const)
    assertCliRefusal("native-release.ts", args, error);
});

test("the notices CLI refuses incomplete and unknown arguments", () => {
  for (const [args, error] of [
    [["render", "--target", TARGET], /Usage/],
    [["check"], /Usage/],
    [["check", "--target", TARGET, "--all-targets"], /Usage/],
    [["check", "--target", TARGET, "--out", "x"], /--out/],
    [["generate", "--target", TARGET], /Usage/],
    [["update-inventory", "--target", TARGET], /--target/],
    [["check", "--target", "riscv64"], /Unsupported release target/],
    [["check", "--target", TARGET, "--bogus"], /--bogus/],
    [["check", "--target", TARGET, "extra"], /extra/],
  ] as const)
    assertCliRefusal("third-party-notices.ts", args, error);
});
