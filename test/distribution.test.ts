import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  cpSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  readlinkSync,
  realpathSync,
  rmSync,
  symlinkSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import {
  checkDistribution,
  generateDistribution,
  pairAssets,
  run,
} from "../scripts/distribution/generate.ts";
import { agyReadme, codexReadme } from "../scripts/distribution/host-readme.ts";
import { jsonRecord, readJsonRecord } from "../scripts/distribution/json.ts";
import { isolateDistributionGitDiscovery } from "./support/distribution-env.ts";
import { readDistributionReceipt } from "./support/distribution-receipt.ts";
const root = resolve(import.meta.dirname, "..");
const gitCeiling = isolateDistributionGitDiscovery();
const lab = realpathSync(
  mkdtempSync(join(tmpdir(), "foreman-distribution-test-")),
);
const source = join(lab, "source");
mkdirSync(source);
const deleted = new Set(
  run(root, "git", ["ls-files", "-d"]).split("\n").filter(Boolean),
);
for (const path of run(root, "git", [
  "ls-files",
  "-co",
  "--exclude-standard",
]).split("\n")) {
  if (!path || deleted.has(path)) continue;
  mkdirSync(dirname(join(source, path)), { recursive: true });
  cpSync(join(root, path), join(source, path));
}
run(source, "git", ["init", "-b", "main"]);
// Git treats symlinks as files, so node_modules/ does not ignore this fixture link.
writeFileSync(join(source, ".git/info/exclude"), "node_modules\n");
run(source, "git", ["config", "user.name", "Distribution Test"]);
run(source, "git", ["config", "user.email", "distribution@example.test"]);
run(source, "git", ["config", "commit.gpgsign", "false"]);
run(source, "git", ["add", "."]);
run(source, "git", ["commit", "-m", "fixture"]);
symlinkSync(join(root, "node_modules"), join(source, "node_modules"), "dir");
const release = generateDistribution({
  source,
  destination: join(lab, "release"),
});
type Receipt = ReturnType<typeof readDistributionReceipt>;
const receipt = readDistributionReceipt(release);

const cli = (
  directory: string,
  args: string[],
  opts: { home?: string; path?: string } = {},
) =>
  spawnSync(process.execPath, [join(directory, "install.mjs"), ...args], {
    cwd: lab,
    env: {
      PATH: opts.path ?? process.env.PATH,
      HOME: opts.home ?? join(lab, "home"),
      TMPDIR: lab,
      GIT_CEILING_DIRECTORIES: gitCeiling,
    },
    encoding: "utf8",
  });

const paths = (directory: string, prefix = ""): string[] =>
  readdirSync(join(directory, prefix), { withFileTypes: true })
    .flatMap((e) =>
      e.isDirectory()
        ? paths(directory, join(prefix, e.name))
        : [join(prefix, e.name)],
    )
    .sort();

process.on("exit", () => rmSync(lab, { recursive: true, force: true }));

test("distribution records source, versions, interfaces, portable runtime inventory and licenses", () => {
  assert.equal(receipt.format, 2);
  assert.equal(receipt.kind, "vulcancode-distribution");
  assert.equal(
    receipt.source.commit,
    run(source, "git", ["rev-parse", "HEAD"]),
  );
  assert.equal(
    receipt.components.foreman.version,
    readJsonRecord(join(root, "package.json")).version,
  );
  assert.equal(receipt.components.foreman.contract, 2);
  assert.deepEqual(receipt.components.foreman.snapshotFormats, [1]);
  assert.equal(receipt.components.foreman.distribution, "native");
  assert.equal(receipt.components.foreman.package, undefined);
  assert.ok(receipt.files["CHANGELOG.md"]);
  for (const path of [
    "package.json",
    "contract/package.json",
    "packages/pair/package.json",
    "packages/workflow/package.json",
  ]) {
    const pkg = readJsonRecord(join(root, path));
    assert.ok(typeof pkg.name === "string", path);
    assert.deepEqual(receipt.interfaces[pkg.name], pkg.interfaces);
  }
  const common = [
    "skills/coding-principles.md",
    "LICENSE",
    "README.md",
    "config.schema.json",
    "launcher.schema.json",
    "qa-scenario.schema.json",
    "qa-replay-manifest.schema.json",
    "qa-assessment.schema.json",
    "qa-publication.schema.json",
    "qa-attestation.schema.json",
    "qa-gate.schema.json",
    "qa-status.schema.json",
    "package.json",
    "skills/discussion.schema.json",
    "skills/findings.schema.json",
    "skills/implement/SKILL.md",
    "skills/design/SKILL.md",
    "skills/implement/references/review-loop.md",
    "skills/implement/references/findings.md",
    "skills/land/SKILL.md",
    "skills/review-rubric.md",
    "skills/verification.schema.json",
  ];
  for (const host of ["claude", "codex", "agy"] as const) {
    const base = join(release, host, "plugins/pair");
    const manifest =
      host === "agy" ? "plugin.json" : `.${host}-plugin/plugin.json`;
    const wrappers =
      host === "claude"
        ? ["config", "land", "result", "review", "status", "status-qa"].map(
            (n) => `commands/${n}.md`,
          )
        : ["config", "result", "review", "status", "status-qa"].map(
            (n) => `skills/${n}/SKILL.md`,
          );
    assert.deepEqual(paths(base), [...common, ...wrappers, manifest].sort());
    assert.equal(existsSync(join(base, "bin")), false);
    for (const name of [
      "skills/implement/SKILL.md",
      "skills/land/SKILL.md",
      "skills/design/SKILL.md",
      "skills/coding-principles.md",
      "skills/review-rubric.md",
      "config.schema.json",
      "launcher.schema.json",
      "qa-scenario.schema.json",
      "qa-replay-manifest.schema.json",
      "qa-assessment.schema.json",
      "qa-publication.schema.json",
      "qa-attestation.schema.json",
      "qa-gate.schema.json",
      "qa-status.schema.json",
    ])
      assert.deepEqual(
        readFileSync(join(base, name)),
        readFileSync(join(root, "packages/pair", name)),
      );
    assert.equal(
      readJsonRecord(join(base, manifest)).version,
      receipt.components.pair.version,
    );
    assert.equal(receipt.components.pair.hosts[host], `${host}/plugins/pair`);
  }
  const claudeReadmeText = readFileSync(
    join(release, "claude/plugins/pair/README.md"),
    "utf8",
  );
  assert.equal(
    readFileSync(join(release, "codex/plugins/pair/README.md"), "utf8"),
    codexReadme(claudeReadmeText),
  );
  assert.equal(
    readFileSync(join(release, "agy/plugins/pair/README.md"), "utf8"),
    agyReadme(claudeReadmeText),
  );
  const tracked = run(source, "git", ["ls-files"]).split("\n");
  assert.deepEqual(
    tracked.filter((p) => p.endsWith("/pair.mjs")),
    [],
  );
  assert.ok(!tracked.some((p) => /^(claude|codex|agy)\/plugins\//.test(p)));
  assert.deepEqual(checkDistribution(release, [source]), []);
  assert.equal(cli(release, ["verify"]).status, 0);
});

test("generation normalizes generated file modes under restrictive and group-writable umasks", () => {
  const { commit } = receipt.source;
  assert.ok(typeof commit === "string");
  const previous = process.umask();
  try {
    for (const mask of [0o077, 0o002]) {
      process.umask(mask);
      const output = generateDistribution({
        source,
        commit,
        destination: join(lab, `umask-${mask}`),
      });
      const generated = readDistributionReceipt(output);
      assert.ok(
        Object.values(generated.files).every((file) => {
          const { mode } = jsonRecord(file);

          return mode === 0o644 || mode === 0o755;
        }),
      );
      assert.equal(cli(output, ["verify"]).status, 0);
    }
  } finally {
    process.umask(previous);
  }
});

test("generation refuses unsafe destinations and mutable default source", () => {
  assert.throws(
    () => generateDistribution({ source, destination: release }),
    /exists/,
  );
  assert.throws(
    () => generateDistribution({ source, destination: join(source, "output") }),
    /outside/,
  );
  assert.throws(
    () =>
      generateDistribution({
        source,
        destination: join(lab, "missing", "output"),
      }),
    /ENOENT/,
  );
  const other = join(lab, "other");
  mkdirSync(other);
  run(other, "git", ["init"]);
  assert.throws(
    () => generateDistribution({ source, destination: join(other, "output") }),
    /Git working tree/,
  );
  writeFileSync(join(source, "uncommitted"), "dirty");
  assert.throws(
    () => generateDistribution({ source, destination: join(lab, "dirty") }),
    /Commit all/,
  );
  rmSync(join(source, "uncommitted"));
});

test("generation removes partial output when assembly fails", () => {
  const broken = join(lab, "broken");
  const schemaPath = join(source, "contract/schema/foreman-config.schema.json");
  const old = readFileSync(schemaPath);
  try {
    writeFileSync(schemaPath, "{invalid json");
    run(source, "git", ["add", "."]);
    run(source, "git", ["commit", "-m", "broken fixture"]);
    assert.throws(
      () => generateDistribution({ source, destination: broken }),
      /JSON|Unexpected|Expected/,
    );
    assert.ok(!existsSync(broken));
  } finally {
    run(source, "git", ["reset", "--hard", "HEAD~1"]);
    writeFileSync(schemaPath, old);
  }
});

test("content policy names missing notices, forbidden names, credentials and checkout references", () => {
  const copy = join(lab, "policy");
  cpSync(release, copy, { recursive: true });
  for (const path of [
    "CHANGELOG.md",
    "claude/plugins/pair/LICENSE",
    "skills/create-verification-recipe/NOTICE.md",
    "codex/plugins/pair/skills/implement/SKILL.md",
    "agy/plugins/pair/plugin.json",
    "agy/plugins/pair/package.json",
    "agy/plugins/pair/README.md",
    "agy/plugins/pair/skills/config/SKILL.md",
    "agy/plugins/pair/skills/implement/SKILL.md",
  ]) {
    rmSync(join(copy, path));
    assert.ok(
      checkDistribution(copy).some(
        (f) => f.name === "required-asset" && f.path === path,
      ),
    );
    cpSync(join(release, path), join(copy, path));
  }
  for (const [path, text, name] of [
    ["claude/plugins/pair/bin/pair.mjs", "legacy", "forbidden-legacy-bin"],
    ["agy/plugins/pair/bin/pair.mjs", "legacy", "forbidden-legacy-bin"],
    ["cases/x.md", "x", "forbidden-name"],
    [".env", "x", "forbidden-name"],
    ["transcript.jsonl", "x", "forbidden-name"],
    ["private.txt", "-----BEGIN RSA PRIVATE KEY-----", "credential"],
    ["checkout.txt", source, "checkout-reference"],
    ["skills/reference.txt", "packages/pair", "development-reference"],
    [
      "agy/plugins/pair/reference.txt",
      "packages/pair",
      "development-reference",
    ],
  ] as const) {
    mkdirSync(dirname(join(copy, path)), { recursive: true });
    writeFileSync(join(copy, path), text);
    assert.ok(
      checkDistribution(copy, [source]).some(
        (f) => f.name === name && f.path === path,
      ),
    );
    rmSync(join(copy, path));
  }
});

function writeLegacyPairBin(dir: string, hosts: readonly string[]) {
  const manifestPath = join(dir, "release.json");
  const raw: unknown = JSON.parse(readFileSync(manifestPath, "utf8"));
  if (
    typeof raw !== "object" ||
    raw === null ||
    !("files" in raw) ||
    typeof raw.files !== "object" ||
    raw.files === null
  )
    throw new Error("Expected receipt.files object");
  for (const host of hosts) {
    const binPath = `${host}/plugins/pair/bin/pair.mjs`;
    const binBody = Buffer.from("#!/usr/bin/env node\n");
    mkdirSync(dirname(join(dir, binPath)), { recursive: true });
    writeFileSync(join(dir, binPath), binBody, { mode: 0o755 });
    Object.defineProperty(raw.files, binPath, {
      value: {
        sha256: createHash("sha256").update(binBody).digest("hex"),
        mode: 0o755,
      },
      enumerable: true,
      configurable: true,
      writable: true,
    });
  }
  writeFileSync(manifestPath, JSON.stringify(raw));
}

function writeLegacyForemanPackage(dir: string) {
  const manifestPath = join(dir, "release.json");
  const raw = readJsonRecord(manifestPath);
  const components = jsonRecord(raw.components);
  const foreman = { ...jsonRecord(components.foreman) };
  const filesMap = jsonRecord(raw.files);
  const version = foreman.version;
  assert.equal(typeof version, "string");
  const tgzName = `foreman/vulcancodehq-foreman-${String(version)}.tgz`;
  const tgzBody = Buffer.from("legacy npm package");
  mkdirSync(dirname(join(dir, tgzName)), { recursive: true });
  writeFileSync(join(dir, tgzName), tgzBody, { mode: 0o644 });
  delete foreman.distribution;
  foreman.package = tgzName;
  const updated = {
    ...raw,
    components: { ...components, foreman },
    files: {
      ...filesMap,
      [tgzName]: {
        sha256: createHash("sha256").update(tgzBody).digest("hex"),
        mode: 0o644,
      },
    },
  };
  writeFileSync(manifestPath, JSON.stringify(updated));
}

test("standalone verifier detects inventory, mode, content, receipt and symlink changes", () => {
  const copy = join(lab, "tamper");
  cpSync(release, copy, { recursive: true });
  const file = join(copy, "claude/plugins/pair/LICENSE");
  writeFileSync(file, "changed");
  assert.equal(cli(copy, ["verify"]).status, 1);
  cpSync(join(release, "claude/plugins/pair/LICENSE"), file);
  chmodSync(file, 0o755);
  assert.equal(cli(copy, ["verify"]).status, 1);
  chmodSync(file, 0o644);
  writeFileSync(join(copy, "extra"), "extra");
  assert.equal(cli(copy, ["verify"]).status, 1);
  rmSync(join(copy, "extra"));
  rmSync(file);
  assert.equal(cli(copy, ["verify"]).status, 1);
  symlinkSync(join(release, "claude/plugins/pair/LICENSE"), file);
  assert.equal(cli(copy, ["verify"]).status, 1);
  rmSync(file);
  cpSync(join(release, "claude/plugins/pair/LICENSE"), file);
  const edited = structuredClone(receipt);
  edited.components.pair.version = "99.0.0";
  writeFileSync(join(copy, "release.json"), JSON.stringify(edited));
  assert.equal(cli(copy, ["verify"]).status, 1);
  const withBin = join(lab, "tamper-legacy-bin");
  cpSync(release, withBin, { recursive: true });
  writeLegacyPairBin(withBin, ["claude"]);
  assert.equal(cli(withBin, ["verify"]).status, 1);
  const withAgyBin = join(lab, "tamper-agy-legacy-bin");
  cpSync(release, withAgyBin, { recursive: true });
  writeLegacyPairBin(withAgyBin, ["agy"]);
  assert.equal(cli(withAgyBin, ["verify"]).status, 1);
});

function stripAgyFiles(dir: string, rec: Receipt): void {
  rmSync(join(dir, "agy"), { recursive: true, force: true });
  delete rec.components.pair.hosts.agy;
  for (const path of Object.keys(rec.files))
    if (path.startsWith("agy/")) delete rec.files[path];
}

function readReceiptRecord(dir: string): {
  raw: Record<string, unknown>;
  files: Record<string, unknown>;
} {
  const raw = readJsonRecord(join(dir, "release.json"));
  const files = jsonRecord(raw.files);

  return { raw, files };
}

function updateReceiptFile(
  dir: string,
  relPath: string,
  content: string,
): void {
  const bytes = Buffer.from(content);
  mkdirSync(dirname(join(dir, relPath)), { recursive: true });
  writeFileSync(join(dir, relPath), bytes, { mode: 0o644 });
  const { raw, files } = readReceiptRecord(dir);
  files[relPath] = {
    sha256: createHash("sha256").update(bytes).digest("hex"),
    mode: 0o644,
  };
  writeFileSync(join(dir, "release.json"), JSON.stringify(raw));
}

function removeReceiptFile(dir: string, relPath: string): void {
  rmSync(join(dir, relPath), { force: true });
  const { raw, files } = readReceiptRecord(dir);
  delete files[relPath];
  writeFileSync(join(dir, "release.json"), JSON.stringify(raw));
}

function mutateRelease(
  name: string,
  base: string,
  fn: (dir: string) => void,
): string {
  const dir = join(lab, `agy-neg-${name}`);
  cpSync(base, dir, { recursive: true });
  fn(dir);

  return dir;
}

test("plans preserve exact user-scope install and rollback commands including legacy cutover", () => {
  const previous = join(lab, "previous");
  cpSync(release, previous, { recursive: true });
  const old = structuredClone(receipt);
  old.source.commit = "a".repeat(40);
  writeFileSync(join(previous, "release.json"), JSON.stringify(old));
  const historical = join(lab, "historical");
  cpSync(previous, historical, { recursive: true });
  const historicalReceipt = structuredClone(old);
  historicalReceipt.source.commit = "c".repeat(40);
  stripAgyFiles(historical, historicalReceipt);
  for (const host of ["claude", "codex"])
    for (const asset of [
      "skills/coding-principles.md",
      "skills/design/SKILL.md",
      "qa-assessment.schema.json",
      "qa-publication.schema.json",
      "qa-attestation.schema.json",
      "qa-gate.schema.json",
      "qa-status.schema.json",
      "qa-scenario.schema.json",
    ]) {
      const path = `${host}/plugins/pair/${asset}`;
      rmSync(join(historical, path));
      delete historicalReceipt.files[path];
    }
  writeFileSync(
    join(historical, "release.json"),
    JSON.stringify(historicalReceipt),
  );
  writeLegacyPairBin(historical, ["claude", "codex"]);
  assert.equal(cli(historical, ["verify"]).status, 1);
  const legacyPkg = join(lab, "legacy-pkg");
  cpSync(previous, legacyPkg, { recursive: true });
  writeLegacyForemanPackage(legacyPkg);
  assert.equal(cli(legacyPkg, ["verify"]).status, 1);
  const legacy = join(lab, "legacy");
  cpSync(previous, legacy, { recursive: true });
  const legacyReceipt = structuredClone(old);
  stripAgyFiles(legacy, legacyReceipt);
  writeFileSync(
    join(legacy, "release.json"),
    JSON.stringify({
      format: 1,
      commit: "b".repeat(40),
      files: legacyReceipt.files,
    }),
  );
  const sameCommit = join(lab, "same-commit");
  cpSync(release, sameCommit, { recursive: true });
  for (const host of ["claude", "codex", "agy"]) {
    const scope = host === "claude" ? ["--scope", "user"] : [];

    const expectedInstall = (target: string, hasPrev: boolean) =>
      host === "agy"
        ? [["agy", "plugin", "install", join(target, "agy/plugins/pair")]]
        : [
            ...(hasPrev
              ? [
                  [
                    host,
                    "plugin",
                    host === "claude" ? "uninstall" : "remove",
                    "pair@vulcancode-local",
                    ...scope,
                    ...(host === "claude" ? ["--keep-data"] : []),
                  ],
                  [
                    host,
                    "plugin",
                    "marketplace",
                    "remove",
                    "vulcancode-local",
                    ...scope,
                  ],
                ]
              : []),
            [
              host,
              "plugin",
              "marketplace",
              "add",
              join(target, host),
              ...scope,
            ],
            [
              host,
              "plugin",
              host === "claude" ? "install" : "add",
              "pair@vulcancode-local",
              ...scope,
            ],
          ];

    const first = expectedInstall(release, false);
    const pairBin = join(lab, "pair-bin");
    mkdirSync(pairBin, { recursive: true });
    writeFileSync(join(pairBin, "pair"), "#!/bin/sh\necho pair 2.0.0\n", {
      mode: 0o755,
    });
    const gitBin = run(lab, "/bin/sh", ["-c", "command -v git"]);

    const makeIsolatedPath = (name: string) => {
      const dir = join(lab, name);
      mkdirSync(dir, { recursive: true });
      writeFileSync(
        join(dir, "git"),
        `#!/bin/sh\nexec '${gitBin.replaceAll("'", "'\\''")}' "$@"\n`,
        { mode: 0o755 },
      );

      return dir;
    };

    const noPairPath = makeIsolatedPath(`empty-bin-${host}`);
    const nonExecPairPath = makeIsolatedPath(`nonexec-pair-${host}`);
    writeFileSync(join(nonExecPairPath, "pair"), "#!/bin/sh\n", {
      mode: 0o644,
    });
    const dirPairPath = makeIsolatedPath(`dir-pair-${host}`);
    mkdirSync(join(dirPairPath, "pair"), { recursive: true });
    for (const pathEnv of [noPairPath, nonExecPairPath, dirPairPath]) {
      const initial = cli(release, ["plan", host, "--json"], {
        path: pathEnv,
      });
      assert.equal(initial.status, 0, initial.stderr);
      assert.deepEqual(JSON.parse(initial.stdout), {
        host,
        target: release,
        previous: null,
        nativePair: { binary: "pair", available: false },
        install: first,
        rollback: [],
      });
    }
    const withPair = cli(release, ["plan", host, "--json"], {
      path: `${pairBin}:${process.env.PATH}`,
    });
    assert.equal(withPair.status, 0, withPair.stderr);
    assert.deepEqual(JSON.parse(withPair.stdout), {
      host,
      target: release,
      previous: null,
      nativePair: { binary: "pair", available: true },
      install: first,
      rollback: [],
    });
    for (const prev of [
      previous,
      legacy,
      legacyPkg,
      historical,
      release,
      sameCommit,
    ]) {
      const result = cli(release, ["plan", host, "--previous", prev, "--json"]);
      assert.equal(result.status, 0, result.stderr);
      const plan = jsonRecord(JSON.parse(result.stdout));
      const preAgyPrev = prev === legacy || prev === historical;
      assert.deepEqual(plan.install, expectedInstall(release, true));
      assert.deepEqual(
        plan.rollback,
        host === "agy" && preAgyPrev
          ? [["agy", "plugin", "uninstall", "pair"]]
          : expectedInstall(prev, true),
      );
    }
  }
  const checkout = join(lab, "checkout");
  cpSync(release, checkout, { recursive: true });
  run(checkout, "git", ["init"]);
  assert.equal(cli(checkout, ["plan", "codex"]).status, 1);
  assert.equal(
    cli(release, ["plan", "codex", "--previous", checkout]).status,
    1,
  );
  writeFileSync(join(sameCommit, "claude/plugins/pair/LICENSE"), "tampered");
  assert.equal(
    cli(release, ["plan", "claude", "--previous", sameCommit]).status,
    1,
  );
  assert.equal(cli(release, ["plan", "unknown"]).status, 2);
});

function makePreAgyRelease(name: string): { dir: string; rec: Receipt } {
  const dir = join(lab, name);
  cpSync(release, dir, { recursive: true });
  const rec = structuredClone(receipt);
  rec.source.commit = "d".repeat(40);
  stripAgyFiles(dir, rec);
  writeFileSync(join(dir, "release.json"), JSON.stringify(rec));

  return { dir, rec };
}

test("agy previous-release cutover rolls back by uninstalling and fails closed on partial or legacy agy state", () => {
  const { dir: preAgy, rec: preReceipt } = makePreAgyRelease("pre-agy");
  assert.equal(cli(preAgy, ["verify"]).status, 1);
  const planRes = cli(release, ["plan", "agy", "--previous", preAgy, "--json"]);
  assert.equal(planRes.status, 0, planRes.stderr);
  const plan = jsonRecord(JSON.parse(planRes.stdout));
  assert.deepEqual(plan.install, [
    ["agy", "plugin", "install", join(release, "agy/plugins/pair")],
  ]);
  assert.deepEqual(plan.rollback, [["agy", "plugin", "uninstall", "pair"]]);
  const cases: Array<[string, string, (dir: string) => void]> = [
    [
      "hosts-agy-without-files",
      preAgy,
      (dir) => {
        const rec = structuredClone(preReceipt);
        rec.components.pair.hosts.agy = "agy/plugins/pair";
        writeFileSync(join(dir, "release.json"), JSON.stringify(rec));
      },
    ],
    [
      "stray-agy-file-without-hosts",
      preAgy,
      (dir) => updateReceiptFile(dir, "agy/stray.txt", "stray\n"),
    ],
    [
      "format-1-with-agy",
      release,
      (dir) =>
        writeFileSync(
          join(dir, "release.json"),
          JSON.stringify({
            format: 1,
            commit: "e".repeat(40),
            files: receipt.files,
          }),
        ),
    ],
    [
      "previous-with-agy-legacy-bin",
      release,
      (dir) => writeLegacyPairBin(dir, ["agy"]),
    ],
    [
      "previous-missing-post-wave5-agy-asset",
      release,
      (dir) =>
        removeReceiptFile(dir, "agy/plugins/pair/skills/design/SKILL.md"),
    ],
  ];
  for (const [name, base, fn] of cases) {
    const prev = mutateRelease(name, base, fn);
    assert.equal(
      cli(release, ["plan", "agy", "--previous", prev]).status,
      1,
      name,
    );
  }
});

test("agy target verification fails closed on manifest, package, README, and wrapper defects", () => {
  const manifestObj = readJsonRecord(
    join(release, "agy/plugins/pair/plugin.json"),
  );
  const pkgObj = readJsonRecord(join(release, "agy/plugins/pair/package.json"));
  const invalidTargets: Array<[string, string]> = [
    [
      "bad-manifest-version",
      mutateRelease("bad-ver", release, (dir) => {
        updateReceiptFile(
          dir,
          "agy/plugins/pair/plugin.json",
          JSON.stringify({ ...manifestObj, version: "99.0.0" }) + "\n",
        );
      }),
    ],
    [
      "bad-manifest-name",
      mutateRelease("bad-name", release, (dir) => {
        updateReceiptFile(
          dir,
          "agy/plugins/pair/plugin.json",
          JSON.stringify({ ...manifestObj, name: "other" }) + "\n",
        );
      }),
    ],
    [
      "bad-package-version",
      mutateRelease("bad-pkg-ver", release, (dir) => {
        updateReceiptFile(
          dir,
          "agy/plugins/pair/package.json",
          JSON.stringify({ ...pkgObj, version: "99.0.0" }) + "\n",
        );
      }),
    ],
    [
      "missing-readme",
      mutateRelease("no-readme", release, (dir) => {
        removeReceiptFile(dir, "agy/plugins/pair/README.md");
      }),
    ],
    [
      "missing-wrapper-skill",
      mutateRelease("no-config-skill", release, (dir) => {
        removeReceiptFile(dir, "agy/plugins/pair/skills/config/SKILL.md");
      }),
    ],
  ];
  for (const [name, dir] of invalidTargets)
    assert.equal(cli(dir, ["verify"]).status, 1, name);
});

function linkStatuses(stdout: string): unknown[] {
  const { links } = jsonRecord(JSON.parse(stdout));
  assert.ok(Array.isArray(links));

  return links.map((link: unknown) => jsonRecord(link).status);
}

test("skill links install, replace and rollback while preserving operator files and dry-run", () => {
  const home = join(lab, "links-home");
  const skill = "plan-release";

  const call = (args: string[]) =>
    cli(release, ["link-skills", "--json", ...args], { home });

  const dry = call(["--dry-run"]);
  assert.equal(dry.status, 0);
  assert.ok(!existsSync(home));
  assert.ok(linkStatuses(dry.stdout).every((status) => status === "pending"));
  const canonical = join(home, ".agents/skills", skill);
  const alias = join(home, ".claude/skills", skill);
  mkdirSync(dirname(alias), { recursive: true });
  symlinkSync(canonical, alias);
  const preview = call(["--skill", skill, "--dry-run"]);
  assert.equal(preview.status, 0, preview.stderr);
  assert.deepEqual(linkStatuses(preview.stdout), ["pending", "done"]);
  assert.ok(!existsSync(canonical));
  assert.equal(readlinkSync(alias), canonical);
  assert.equal(call(["--skill", skill]).status, 0);
  assert.equal(readlinkSync(canonical), join(release, "skills", skill));
  assert.equal(linkStatuses(call(["--skill", skill]).stdout)[0], "done");
  const newer = join(lab, "newer");
  cpSync(release, newer, { recursive: true });
  assert.equal(
    cli(newer, ["link-skills", "--skill", skill], { home }).status,
    0,
  );
  assert.equal(readlinkSync(canonical), join(newer, "skills", skill));
  assert.equal(call(["--skill", skill]).status, 0);
  for (const kind of ["directory", "file", "foreign", "dangling"]) {
    unlinkSync(canonical);
    if (kind === "directory") mkdirSync(canonical);
    else if (kind === "file") writeFileSync(canonical, "mine");
    else symlinkSync(kind === "foreign" ? lab : join(lab, "absent"), canonical);
    const before = lstatSync(canonical);
    const refused = call(["--skill", skill]);
    assert.equal(refused.status, 1);
    assert.equal(linkStatuses(refused.stdout)[0], "refused");
    assert.equal(lstatSync(canonical).ino, before.ino);
    if (kind === "directory") rmSync(canonical, { recursive: true });
    else unlinkSync(canonical);
    symlinkSync(join(release, "skills", skill), canonical);
  }
  assert.equal(call(["--skill", "unknown"]).status, 2);
});

test("Pair plugin packages ship skills and schemas without legacy bin runners; workflow copies stand alone", () => {
  for (const host of ["claude", "codex", "agy"]) {
    const standalone = join(lab, `standalone-${host}`);
    cpSync(join(release, host, "plugins/pair"), standalone, {
      recursive: true,
    });
    assert.equal(existsSync(join(standalone, "bin")), false);
    assert.ok(existsSync(join(standalone, "config.schema.json")));
    assert.ok(existsSync(join(standalone, "skills/implement/SKILL.md")));
    const configEntry =
      host === "claude"
        ? join(standalone, "commands/config.md")
        : join(standalone, "skills/config/SKILL.md");
    assert.match(readFileSync(configEntry, "utf8"), /pair config show/);
  }
  const { skills } = receipt.components.workflow;
  assert.ok(
    Array.isArray(skills) && skills.every((name) => typeof name === "string"),
  );
  for (const name of skills) {
    const isolated = join(lab, `skill-${name}`);
    mkdirSync(join(isolated, "skills"), { recursive: true });
    cpSync(join(release, "skills", name), join(isolated, "skills", name), {
      recursive: true,
    });
    run(root, process.execPath, [
      "packages/workflow/scripts/check-skills.mjs",
      isolated,
    ]);
  }

  const installer = readFileSync(join(release, "install.mjs"), "utf8");
  for (const match of installer.matchAll(/from ["']([^"']+)["']/g))
    assert.ok(match[1]?.startsWith("node:"));
});

const fingerprint = (directory: string, rename: (path: string) => string) =>
  paths(directory)
    .map((path) =>
      [
        rename(path),
        lstatSync(join(directory, path)).mode & 0o777,
        createHash("sha256")
          .update(readFileSync(join(directory, path)))
          .digest("hex"),
      ].join(" "),
    )
    .sort();

const assertEmbeddedStages = (directory: string) => {
  for (const stage of ["shape-product", "plan-release", "publish-backlog"])
    assert.deepEqual(
      fingerprint(
        join(directory, "skills/develop-product/stages", stage),
        (path) => path,
      ),
      fingerprint(join(directory, "skills", stage), (path) =>
        path === "SKILL.md" ? "STAGE.md" : path,
      ),
      stage,
    );
};

test("embedded develop-product stages are the stage skills with SKILL.md renamed STAGE.md", () => {
  assertEmbeddedStages(release);
});

test("generating a revision with committed stages embeds them from the stage skills", () => {
  const stale = join(source, "packages/workflow/skills/develop-product/stages");
  mkdirSync(join(stale, "shape-product"), { recursive: true });
  writeFileSync(join(stale, "shape-product/STAGE.md"), "stale\n");
  writeFileSync(join(stale, "shape-product/extra.md"), "extra\n");
  run(source, "git", ["add", "."]);
  run(source, "git", ["commit", "-m", "committed stages"]);
  try {
    const output = generateDistribution({
      source,
      commit: run(source, "git", ["rev-parse", "HEAD"]),
      destination: join(lab, "committed-stages"),
    });
    assertEmbeddedStages(output);
  } finally {
    run(source, "git", ["reset", "--hard", "HEAD~1"]);
  }
});

test("every Pair asset the installer verifies is in the shared Pair asset list", () => {
  const installer = readFileSync(join(release, "install.mjs"), "utf8");
  const verified = [
    ...installer
      .slice(
        installer.indexOf("for (const asset of ["),
        installer.indexOf("Missing Pair asset"),
      )
      .matchAll(/"([^"]+)"/g),
  ].map(([, asset = ""]) => asset);
  assert.ok(verified.includes("skills/implement/SKILL.md"));
  for (const asset of verified)
    assert.ok(
      [...pairAssets.entrypoints, ...pairAssets.files].includes(asset),
      asset,
    );
});
