import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  accessSync,
  constants,
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  readlinkSync,
  renameSync,
  statSync,
  symlinkSync,
  unlinkSync,
} from "node:fs";
import { homedir } from "node:os";
import {
  basename,
  delimiter,
  dirname,
  isAbsolute,
  join,
  resolve,
} from "node:path";

const PAIR_NOTE =
  "Note: native `pair` binary not found on PATH; install native Pair before invoking Pair commands.";

export function hasNativePair(pathEnv = process.env.PATH ?? "") {
  return pathEnv.split(delimiter).some((dir) => {
    if (!dir) return false;
    const candidate = join(dir, "pair");
    try {
      accessSync(candidate, constants.X_OK);
      const stat = statSync(candidate);

      return stat.isFile() && (stat.mode & 0o111) !== 0;
    } catch {
      return false;
    }
  });
}

export const catalogs = {
  claude: "claude/.claude-plugin/marketplace.json",
  codex: "codex/.agents/plugins/marketplace.json",
};

const SUPPORTED_HOSTS = ["claude", "codex", "agy"];
const AGY_PLUGIN_WRAPPERS = [
  "skills/config/SKILL.md",
  "skills/result/SKILL.md",
  "skills/review/SKILL.md",
  "skills/status/SKILL.md",
  "skills/status-qa/SKILL.md",
];

function hasAgyPlugin(receipt) {
  return (
    receipt.components?.pair?.hosts?.agy !== undefined ||
    Object.keys(receipt.files).some((path) => path.startsWith("agy/"))
  );
}

export const digest = (bytes) =>
  createHash("sha256").update(bytes).digest("hex");

const json = (path) => JSON.parse(readFileSync(path, "utf8"));

function safePath(path) {
  assert.ok(
    typeof path === "string" &&
      path &&
      !isAbsolute(path) &&
      !path.includes("\\") &&
      path.split("/").every((p) => p && p !== "." && p !== ".."),
    `Unsafe release path: ${path}`,
  );
}

export function inventory(directory, prefix = "") {
  const files = [];
  for (const entry of readdirSync(join(directory, prefix), {
    withFileTypes: true,
  })) {
    const name = prefix ? `${prefix}/${entry.name}` : entry.name;
    assert.ok(!entry.isSymbolicLink(), `Release symlink: ${name}`);
    if (entry.isDirectory()) files.push(...inventory(directory, name));
    else {
      assert.ok(entry.isFile(), `Non-regular release file: ${name}`);
      files.push(name);
    }
  }

  return files.sort();
}

function verifyPairAssets(ctx, host) {
  const { receipt, expected, allowLegacy } = ctx;
  const allowLegacyAssets = allowLegacy && host !== "agy";
  assert.equal(receipt.components.pair.hosts[host], `${host}/plugins/pair`);
  assert.ok(
    allowLegacyAssets ||
      !expected.some((p) => p.startsWith(`${host}/plugins/pair/bin/`)),
    `Unexpected legacy Pair bin asset in ${host}/plugins/pair/bin/`,
  );
  for (const asset of [
    "skills/implement/SKILL.md",
    "skills/land/SKILL.md",
    "skills/review-rubric.md",
    "config.schema.json",
    "launcher.schema.json",
    "LICENSE",
    ...(allowLegacyAssets
      ? []
      : [
          "skills/coding-principles.md",
          "skills/design/SKILL.md",
          "qa-scenario.schema.json",
          "qa-replay-manifest.schema.json",
          "qa-assessment.schema.json",
          "qa-publication.schema.json",
          "qa-attestation.schema.json",
          "qa-gate.schema.json",
          "qa-status.schema.json",
        ]),
  ])
    assert.ok(
      receipt.files[`${host}/plugins/pair/${asset}`],
      `Missing Pair asset: ${asset}`,
    );
}

function verifyHostPackageAndAssets(ctx, host, manifest) {
  const { directory, receipt } = ctx;
  const pkgPath = `${host}/plugins/pair/package.json`;
  assert.ok(receipt.files[pkgPath], `Missing plugin package: ${pkgPath}`);
  assert.equal(manifest.version, receipt.components.pair.version);
  assert.equal(json(join(directory, pkgPath)).version, manifest.version);
  verifyPairAssets(ctx, host);
}

function verifyHostCatalog(ctx, host, path) {
  const { directory, receipt, legacy } = ctx;
  assert.ok(receipt.files[path], `Missing catalog: ${path}`);
  const catalog = json(join(directory, path));
  assert.equal(catalog.name, "vulcancode-local");
  assert.deepEqual(
    catalog.plugins.map((p) => p.name),
    ["pair"],
  );
  const plugin = catalog.plugins[0];
  assert.deepEqual(
    plugin.source,
    host === "codex"
      ? { source: "local", path: "./plugins/pair" }
      : "./plugins/pair",
  );
  const pluginPath = `${host}/plugins/pair/.${host}-plugin/plugin.json`;
  assert.ok(
    receipt.files[pluginPath],
    `Missing plugin manifest: ${pluginPath}`,
  );
  const manifest = json(join(directory, pluginPath));
  assert.equal(manifest.name, plugin.name);
  if (host === "claude") assert.equal(plugin.version, manifest.version);
  if (legacy) return;
  verifyHostPackageAndAssets(ctx, host, manifest);
}

function verifyAgyPlugin(ctx) {
  const { directory, receipt, legacy } = ctx;
  assert.ok(!legacy, "Legacy format-1 release cannot ship an agy plugin");
  const pluginPath = "agy/plugins/pair/plugin.json";
  assert.ok(
    receipt.files[pluginPath],
    `Missing plugin manifest: ${pluginPath}`,
  );
  const manifest = json(join(directory, pluginPath));
  assert.equal(manifest.name, "pair");
  assert.match(manifest.version ?? "", /^\d+\.\d+\.\d+/);
  verifyHostPackageAndAssets(ctx, "agy", manifest);
  for (const extra of ["README.md", ...AGY_PLUGIN_WRAPPERS]) {
    const assetPath = `agy/plugins/pair/${extra}`;
    assert.ok(
      receipt.files[assetPath],
      `Missing agy plugin asset: ${assetPath}`,
    );
  }
}

function verifyReleaseComponents(receipt, allowLegacy = false) {
  assert.equal(receipt.source.repository, "vulcancodehq/foreman");
  assert.equal(receipt.components.pair.marketplace, "vulcancode-local");
  assert.match(receipt.components.pair.version, /^\d+\.\d+\.\d+/);
  assert.match(receipt.components.foreman.version, /^\d+\.\d+\.\d+/);
  if (receipt.components.foreman.package !== undefined) {
    assert.ok(
      allowLegacy,
      "Legacy Foreman npm package is only permitted for rollback receipts",
    );
    assert.equal(
      receipt.components.foreman.package,
      `foreman/vulcancodehq-foreman-${receipt.components.foreman.version}.tgz`,
    );
    assert.ok(
      receipt.files[receipt.components.foreman.package],
      "Missing Foreman package",
    );
  } else {
    assert.equal(receipt.components.foreman.distribution, "native");
  }
  assert.ok(receipt.files["install.mjs"], "Missing installer");
  for (const name of receipt.components.workflow.skills) {
    assert.match(name, /^[a-z][a-z0-9-]+$/);
    assert.ok(
      receipt.files[`skills/${name}/SKILL.md`],
      `Missing skill: ${name}`,
    );
  }
  assert.ok(
    receipt.files["skills/create-verification-recipe/NOTICE.md"],
    "Missing NOTICE",
  );
}

export function verifyRelease(directory, allowLegacy = false) {
  const rootStat = lstatSync(directory);
  assert.ok(
    rootStat.isDirectory() && !rootStat.isSymbolicLink(),
    "Release root must be a real directory",
  );
  const receipt = json(join(directory, "release.json"));
  const legacy = allowLegacy && receipt.format === 1;
  assert.ok(
    legacy ||
      (receipt.format === 2 && receipt.kind === "vulcancode-distribution"),
    "Unsupported release format or kind",
  );
  assert.match(
    legacy ? receipt.commit : receipt.source?.commit,
    /^[a-f0-9]{40}$/,
  );
  assert.ok(
    receipt.files &&
      typeof receipt.files === "object" &&
      !Array.isArray(receipt.files),
    "Invalid inventory",
  );
  const expected = Object.keys(receipt.files).sort();
  expected.forEach(safePath);
  assert.deepEqual(
    inventory(directory),
    [...expected, "release.json"].sort(),
    "Release file inventory changed",
  );
  for (const path of expected) {
    const { sha256, mode } = receipt.files[path];
    assert.ok(mode === 0o644 || mode === 0o755, `Invalid mode: ${path}`);
    assert.equal(
      digest(readFileSync(join(directory, path))),
      sha256,
      `Release content changed: ${path}`,
    );
    assert.equal(
      lstatSync(join(directory, path)).mode & 0o777,
      mode,
      `Release mode changed: ${path}`,
    );
  }
  const ctx = { directory, receipt, expected, legacy, allowLegacy };
  for (const [host, path] of Object.entries(catalogs))
    verifyHostCatalog(ctx, host, path);
  if (!allowLegacy || hasAgyPlugin(receipt)) verifyAgyPlugin(ctx);
  if (!legacy) verifyReleaseComponents(receipt, allowLegacy);

  return receipt;
}

function outsideGit(directory) {
  assert.notEqual(
    spawnSync("git", ["-C", directory, "rev-parse", "--show-toplevel"], {
      encoding: "utf8",
    }).status,
    0,
    "Never register a development checkout",
  );
}

function commands(host, target, previous) {
  if (host === "agy")
    return [["agy", "plugin", "install", join(target, "agy/plugins/pair")]];
  const scope = host === "claude" ? ["--scope", "user"] : [];

  return [
    ...(previous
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
    [host, "plugin", "marketplace", "add", join(target, host), ...scope],
    [
      host,
      "plugin",
      host === "claude" ? "install" : "add",
      "pair@vulcancode-local",
      ...scope,
    ],
  ];
}

function rollbackCommands({ host, target, previous, previousReceipt }) {
  if (!previous) return [];
  if (host === "agy" && !hasAgyPlugin(previousReceipt))
    return [["agy", "plugin", "uninstall", "pair"]];

  return commands(host, previous, target);
}

export function installationPlan(host, directory, previous) {
  assert.ok(
    SUPPORTED_HOSTS.includes(host),
    "Host must be claude, codex, or agy",
  );
  const target = realpathSync(directory);
  outsideGit(target);
  verifyRelease(target);
  previous = previous ? realpathSync(previous) : null;
  let previousReceipt = null;
  if (previous) {
    outsideGit(previous);
    previousReceipt = verifyRelease(previous, true);
  }

  return {
    host,
    target,
    previous,
    nativePair: { binary: "pair", available: hasNativePair() },
    install: commands(host, target, previous),
    rollback: rollbackCommands({ host, target, previous, previousReceipt }),
  };
}

function owned(target, name) {
  try {
    if (
      basename(target) !== name ||
      basename(dirname(target)) !== "skills" ||
      !lstatSync(target).isDirectory()
    )
      return false;
    const receipt = json(join(dirname(dirname(target)), "release.json"));

    return receipt.format === 2 && receipt.kind === "vulcancode-distribution";
  } catch {
    return false;
  }
}

function linkState({ skill, path, target }, canonicalReady) {
  let found = false;
  try {
    const entry = lstatSync(path);
    found = true;
    if (!entry.isSymbolicLink()) return "operator-owned";
    const current = resolve(dirname(path), readlinkSync(path));
    if (current === target && (existsSync(path) || canonicalReady))
      return "correct";
    if (existsSync(path) && owned(realpathSync(path), skill))
      return "replaceable";

    return "operator-owned";
  } catch (error) {
    if (error.code !== "ENOENT") throw error;

    return found ? "operator-owned" : "replaceable";
  }
}

function linkFailed(link) {
  return link.status === "refused" || link.status === "failed";
}

function replaceLink(path, target) {
  mkdirSync(dirname(path), { recursive: true });
  const temporary = `${path}.distribution-${randomUUID()}`;
  symlinkSync(target, temporary, "dir");
  try {
    renameSync(temporary, path);
  } catch (error) {
    unlinkSync(temporary);
    throw error;
  }
}

function reconcileLink(link, dryRun, canonical) {
  const { path, target } = link;
  try {
    const blocked = canonical && linkFailed(canonical);
    const state = linkState(link, canonical && !blocked);
    if (blocked || state === "operator-owned")
      return {
        ...link,
        status: "refused",
        detail: "operator-owned, never overwritten",
        fix: `move ${blocked ? canonical.path : path} aside, then re-run`,
      };
    if (state === "correct")
      return {
        ...link,
        status: "done",
        detail: `already linked to ${target}`,
        fix: null,
      };
    if (!dryRun) replaceLink(path, target);

    return {
      ...link,
      status: dryRun ? "pending" : "applied",
      detail: `${dryRun ? "would link" : "linked"} to ${target}`,
      fix: null,
    };
  } catch (error) {
    return { ...link, status: "failed", detail: error.message, fix: null };
  }
}

export function linkSkills(root, home, names, dryRun) {
  const receipt = verifyRelease(root);
  names = names.length
    ? [...new Set(names)]
    : receipt.components.workflow.skills;
  for (const name of names)
    if (!receipt.components.workflow.skills.includes(name))
      throw new Error(`Unknown skill: ${name}`);
  const links = names.flatMap((skill) => {
    const path = join(home, ".agents/skills", skill);
    const canonical = reconcileLink(
      { skill, path, target: join(root, "skills", skill) },
      dryRun,
    );
    const alias = reconcileLink(
      { skill, path: join(home, ".claude/skills", skill), target: path },
      dryRun,
      canonical,
    );

    return [canonical, alias];
  });

  return { dryRun, root, links };
}

function parseInstallerArgs(args) {
  const command = args.shift();
  const flags = {};
  const skills = [];
  let host;
  while (args.length) {
    const arg = args.shift();
    if (["--json", "--dry-run"].includes(arg) && !flags[arg]) flags[arg] = true;
    else if (
      ["--previous", "--skill"].includes(arg) &&
      args[0] &&
      !args[0].startsWith("--")
    ) {
      const value = args.shift();
      if (arg === "--skill") skills.push(value);
      else flags[arg] = value;
    } else if (command === "plan" && !host && SUPPORTED_HOSTS.includes(arg))
      host = arg;
    else
      throw new Error(
        `Usage: install.mjs verify [--json] | plan <claude|codex|agy> [--previous <dir>] [--json] | link-skills [--skill <name>] [--dry-run] [--json]; unexpected ${arg}`,
      );
  }
  if (
    !["verify", "plan", "link-skills"].includes(command) ||
    (command === "plan" && !host) ||
    (command !== "link-skills" && (skills.length || flags["--dry-run"])) ||
    (command !== "plan" && flags["--previous"])
  )
    throw new Error("Invalid installer arguments");

  return { command, flags, skills, host };
}

export function main(args = process.argv.slice(2), root = import.meta.dirname) {
  const { command, flags, skills, host } = parseInstallerArgs(args);
  let result;
  try {
    if (command === "verify") result = verifyRelease(root);
    else if (command === "plan")
      result = installationPlan(host, root, flags["--previous"]);
    else result = linkSkills(root, homedir(), skills, !!flags["--dry-run"]);
  } catch (error) {
    if (/Unknown skill/.test(error.message)) throw error;
    console.error(error.message);

    return 1;
  }
  if (flags["--json"]) console.log(JSON.stringify(result, null, 2));
  else if (command === "plan") {
    const quote = (value) => `'${value.replaceAll("'", "'\\''")}'`;

    console.log(
      "Install:\n" +
        result.install.map((argv) => argv.map(quote).join(" ")).join("\n"),
    );
    if (result.rollback.length)
      console.log(
        "Rollback:\n" +
          result.rollback.map((argv) => argv.map(quote).join(" ")).join("\n"),
      );
    if (!result.nativePair.available) console.log(PAIR_NOTE);
  } else if (command === "verify")
    console.log(
      hasNativePair()
        ? "Distribution verified."
        : `Distribution verified.\n${PAIR_NOTE}`,
    );
  else
    console.log(
      result.links
        .map(
          (l) =>
            `${l.status}: ${l.path}: ${l.detail}${l.fix ? `; ${l.fix}` : ""}`,
        )
        .join("\n"),
    );

  return result.links?.some(linkFailed) ? 1 : 0;
}

if (import.meta.main) {
  try {
    process.exitCode = main();
  } catch (error) {
    console.error(error.message);
    process.exitCode = 2;
  }
}
