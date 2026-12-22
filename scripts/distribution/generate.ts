import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  cpSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import {
  basename,
  dirname,
  isAbsolute,
  join,
  relative,
  resolve,
  sep,
} from "node:path";
import { agyReadme, codexReadme } from "./host-readme.ts";
import { jsonRecord, readJsonRecord } from "./json.ts";
import { embedStages } from "./stages.ts";

interface PairAssets {
  directories: string[];
  files: string[];
  entrypoints: string[];
}

const strings = (value: unknown): value is string[] =>
  Array.isArray(value) && value.every((item) => typeof item === "string");

function readPairAssets(): PairAssets {
  const value: unknown = JSON.parse(
    readFileSync(join(import.meta.dirname, "pair-assets.json"), "utf8"),
  );
  if (
    typeof value !== "object" ||
    value === null ||
    !("directories" in value && strings(value.directories)) ||
    !("files" in value && strings(value.files)) ||
    !("entrypoints" in value && strings(value.entrypoints))
  )
    throw new Error(
      "pair-assets.json must list directories, files and entrypoints",
    );

  return {
    directories: value.directories,
    files: value.files,
    entrypoints: value.entrypoints,
  };
}

/** The Pair plugin files a distribution copies from `packages/pair` for each host. */
export const pairAssets = readPairAssets();

export type PairHostSpec =
  | {
      id: "claude";
      manifest: ".claude-plugin/plugin.json";
      marketplace: "claude/.claude-plugin/marketplace.json";
      wrappers: readonly string[];
    }
  | {
      id: "codex";
      manifest: ".codex-plugin/plugin.json";
      marketplace: "codex/.agents/plugins/marketplace.json";
      wrappers: readonly string[];
    }
  | {
      id: "agy";
      manifest: "plugin.json";
      marketplace: null;
      wrappers: readonly string[];
    };

const SKILL_WRAPPERS = [
  "skills/config/SKILL.md",
  "skills/result/SKILL.md",
  "skills/review/SKILL.md",
  "skills/status/SKILL.md",
  "skills/status-qa/SKILL.md",
] as const;

export const PAIR_HOSTS: readonly PairHostSpec[] = [
  {
    id: "claude",
    manifest: ".claude-plugin/plugin.json",
    marketplace: "claude/.claude-plugin/marketplace.json",
    wrappers: [
      "commands/config.md",
      "commands/land.md",
      "commands/result.md",
      "commands/review.md",
      "commands/status.md",
      "commands/status-qa.md",
    ],
  },
  {
    id: "codex",
    manifest: ".codex-plugin/plugin.json",
    marketplace: "codex/.agents/plugins/marketplace.json",
    wrappers: SKILL_WRAPPERS,
  },
  {
    id: "agy",
    manifest: "plugin.json",
    marketplace: null,
    wrappers: SKILL_WRAPPERS,
  },
];

const HOST_BIN_PREFIXES = PAIR_HOSTS.map(
  (host) => `${host.id}/plugins/pair/bin/`,
);
const HOST_CONTENT_PREFIXES = [
  ...PAIR_HOSTS.map((host) => `${host.id}/`),
  "skills/",
];

export function run(
  cwd: string,
  command: string,
  args: string[],
  env = process.env,
): string {
  const result = spawnSync(command, args, {
    cwd,
    encoding: "utf8",
    env,
    maxBuffer: 32 * 1024 * 1024,
  });
  if (result.error) throw result.error;
  if (result.status !== 0)
    throw new Error(
      `${command} failed (${result.status}): ${result.stderr}${result.stdout}`,
    );

  return result.stdout.trim();
}

const assertSemver = (pkg: unknown, label: string): string => {
  if (
    typeof pkg !== "object" ||
    pkg === null ||
    !("version" in pkg) ||
    typeof pkg.version !== "string" ||
    !/^\d+\.\d+\.\d+/.test(pkg.version)
  )
    throw new Error(`Invalid ${label} package version`);

  return pkg.version;
};

const digest = (path: string) =>
  createHash("sha256").update(readFileSync(path)).digest("hex");

function files(directory: string, prefix = ""): string[] {
  return readdirSync(join(directory, prefix), { withFileTypes: true })
    .flatMap((entry) => {
      const name = join(prefix, entry.name);
      if (entry.isSymbolicLink() || (!entry.isDirectory() && !entry.isFile()))
        throw new Error(`Non-regular file: ${name}`);

      return entry.isDirectory() ? files(directory, name) : [name];
    })
    .sort();
}

export interface Finding {
  name: string;
  path: string;
}

function requiredDistributionPaths(): string[] {
  const required = [
    "install.mjs",
    "CHANGELOG.md",
    "skills/create-verification-recipe/NOTICE.md",
  ];
  for (const host of PAIR_HOSTS) {
    if (host.marketplace) required.push(host.marketplace);
    for (const path of [
      ...pairAssets.entrypoints,
      ...pairAssets.files,
      ...host.wrappers,
      "package.json",
      "README.md",
      host.manifest,
    ])
      required.push(`${host.id}/plugins/pair/${path}`);
  }
  for (const skill of [
    "assess-business-idea",
    "create-verification-recipe",
    "develop-product",
    "learn-from-failures",
    "plan-release",
    "publish-backlog",
    "shape-product",
  ])
    required.push(`skills/${skill}/SKILL.md`);

  return required;
}

export function checkDistribution(
  directory: string,
  forbiddenPaths: string[] = [],
): Finding[] {
  const findings: Finding[] = [];

  const add = (name: string, path: string) => findings.push({ name, path });

  let paths: string[];
  try {
    paths = files(directory);
  } catch (error) {
    add("non-regular", String(error));

    return findings;
  }
  for (const path of requiredDistributionPaths())
    if (!paths.includes(path)) add("required-asset", path);

  const inspect = (name: string, bytes: Buffer, hostContent: boolean) => {
    if (HOST_BIN_PREFIXES.some((prefix) => name.startsWith(prefix)))
      add("forbidden-legacy-bin", name);
    if (
      /(^|\/)(cases|node_modules)(\/|$)|(^|\/)docs\/evaluations(\/|$)|(^|\/)\.env[^/]*|\.(pem|key)$|transcript/i.test(
        name,
      )
    )
      add("forbidden-name", name);
    const text = bytes.toString("utf8");
    if (
      /-----BEGIN[^\r\n]*PRIVATE KEY-----/.test(text) ||
      /gh[pos]_|github_pat_|sk-ant-|AKIA[A-Z0-9]{16}/.test(text)
    )
      add("credential", name);
    if (forbiddenPaths.some((path) => path && text.includes(path)))
      add("checkout-reference", name);
    if (
      hostContent &&
      /packages\/pair|packages\/workflow|scripts\/pair-runner\.mjs|scripts\/pair-config\.schema\.json|npm run check|npm run release/.test(
        text,
      )
    )
      add("development-reference", name);
  };

  for (const path of paths)
    inspect(
      path,
      readFileSync(join(directory, path)),
      HOST_CONTENT_PREFIXES.some((prefix) => path.startsWith(prefix)) ||
        path === "install.mjs",
    );

  return findings;
}

function inside(parent: string, child: string) {
  const path = relative(parent, child);

  return (
    !path ||
    (path !== ".." && !path.startsWith(`..${sep}`) && !isAbsolute(path))
  );
}

function distributionCommit(source: string, commit?: string): string {
  if (!commit) {
    if (run(source, "git", ["status", "--porcelain", "--untracked-files=all"]))
      throw new Error("Commit all changes before generating a distribution");
    commit = run(source, "git", ["rev-parse", "HEAD"]);
  }
  const resolved = run(source, "git", ["rev-parse", `${commit}^{commit}`]);
  if (!/^[a-f0-9]{40}$/.test(resolved))
    throw new Error("Invalid source commit");

  return resolved;
}

function availableDestination(source: string, destination: string): string {
  if (!isAbsolute(destination)) throw new Error("Destination must be absolute");
  destination = join(realpathSync(dirname(destination)), basename(destination));
  if (inside(source, destination))
    throw new Error("Destination must be outside the source checkout");
  try {
    lstatSync(destination);
    throw new Error("Destination already exists");
  } catch (error) {
    if (!(error instanceof Error && "code" in error && error.code === "ENOENT"))
      throw error;
  }
  if (
    spawnSync("git", [
      "-C",
      dirname(destination),
      "rev-parse",
      "--show-toplevel",
    ]).status === 0
  )
    throw new Error("Destination must not be inside a Git working tree");

  return destination;
}

function committedModes(source: string, commit: string): Map<string, number> {
  const entries = run(source, "git", ["ls-tree", "-r", commit]);

  return new Map(
    entries
      .split("\n")
      .filter(Boolean)
      .map((entry) => {
        const [metadata, path] = entry.split("\t");
        assert.ok(metadata && path, `Invalid Git tree entry: ${entry}`);

        return [path, metadata.startsWith("100755") ? 0o755 : 0o644];
      }),
  );
}

function schemaVersion(stage: string, schema: string, key: string): unknown {
  const { properties } = readJsonRecord(
    join(stage, `contract/schema/${schema}.schema.json`),
  );

  return jsonRecord(jsonRecord(properties)[key]).const;
}

function foremanFormats(stage: string) {
  const contractVersion = schemaVersion(stage, "foreman-config", "contract");
  const snapshotFormat = schemaVersion(stage, "snapshot", "formatVersion");
  if (typeof contractVersion !== "number")
    throw new Error("Invalid foreman-config contract version");
  if (typeof snapshotFormat !== "number")
    throw new Error("Invalid snapshot formatVersion");

  return { contractVersion, snapshotFormat };
}

function packageInterfaces(packages: Record<string, unknown>[]) {
  return Object.fromEntries(
    packages.map(({ name, interfaces }) => {
      assert.ok(typeof name === "string", "Package name must be a string");

      return [name, interfaces];
    }),
  );
}

export function generateDistribution({
  source,
  commit,
  destination,
}: {
  source: string;
  commit?: string;
  destination: string;
}): string {
  source = realpathSync(source);
  commit = distributionCommit(source, commit);
  destination = availableDestination(source, destination);
  const temporary = mkdtempSync(join(tmpdir(), "foreman-distribution-"));
  const stage = join(temporary, "stage");
  mkdirSync(stage);
  mkdirSync(destination);
  try {
    const archive = join(temporary, "source.tar");
    run(source, "git", [
      "archive",
      "--format=tar",
      `--output=${archive}`,
      commit,
    ]);
    run(stage, "tar", ["-xf", archive]);
    const modes = committedModes(source, commit);

    const copy = (from: string, to: string) => {
      const sourcePath = join(stage, from);
      const stat = lstatSync(sourcePath);
      if (stat.isDirectory()) {
        for (const name of files(sourcePath))
          copy(join(from, name), join(to, name));

        return;
      }
      const mode = modes.get(from);
      if (!stat.isFile() || mode === undefined)
        throw new Error(`Not a committed regular file: ${from}`);
      mkdirSync(dirname(join(destination, to)), { recursive: true });
      cpSync(sourcePath, join(destination, to));
      chmodSync(join(destination, to), mode);
    };

    const writeText = (path: string, text: string) => {
      mkdirSync(dirname(join(destination, path)), { recursive: true });
      writeFileSync(join(destination, path), text, { mode: 0o644 });
      chmodSync(join(destination, path), 0o644);
    };

    const write = (path: string, value: unknown) =>
      writeText(path, JSON.stringify(value, null, 2) + "\n");

    const pair = readJsonRecord(join(stage, "packages/pair/package.json"));
    const pairVersion = assertSemver(pair, "Pair");
    for (const host of PAIR_HOSTS) {
      const prefix = `${host.id}/plugins/pair`;
      for (const path of [...pairAssets.directories, ...pairAssets.files])
        copy(`packages/pair/${path}`, `${prefix}/${path}`);
      copy(`packages/pair/hosts/${host.id}`, prefix);
      for (const path of ["package.json", host.manifest])
        write(`${prefix}/${path}`, {
          ...readJsonRecord(join(destination, prefix, path)),
          version: pairVersion,
        });
    }
    const claudeHostReadme = readFileSync(
      join(stage, "packages/pair/hosts/claude/README.md"),
      "utf8",
    );
    writeText("codex/plugins/pair/README.md", codexReadme(claudeHostReadme));
    writeText("agy/plugins/pair/README.md", agyReadme(claudeHostReadme));
    write("claude/.claude-plugin/marketplace.json", {
      name: "vulcancode-local",
      owner: { name: "Vulcancode" },
      plugins: [
        {
          name: "pair",
          source: "./plugins/pair",
          version: pairVersion,
          description:
            "Local issue implementation and independent PR review workflows.",
        },
      ],
    });
    write("codex/.agents/plugins/marketplace.json", {
      name: "vulcancode-local",
      interface: { displayName: "Vulcancode local plugins" },
      plugins: [
        {
          name: "pair",
          source: { source: "local", path: "./plugins/pair" },
          policy: { installation: "AVAILABLE", authentication: "ON_INSTALL" },
          category: "Productivity",
        },
      ],
    });
    copy("packages/workflow/skills", "skills");
    rmSync(join(destination, "skills/develop-product/stages"), {
      recursive: true,
      force: true,
    });
    embedStages(join(destination, "skills"));
    copy("scripts/distribution/install.mjs", "install.mjs");
    copy("CHANGELOG.md", "CHANGELOG.md");
    const { contractVersion, snapshotFormat } = foremanFormats(stage);
    const root = readJsonRecord(join(stage, "package.json"));
    const contract = readJsonRecord(join(stage, "contract/package.json"));
    const workflow = readJsonRecord(
      join(stage, "packages/workflow/package.json"),
    );
    const interfaces = packageInterfaces([root, contract, pair, workflow]);
    const receipt = {
      format: 2,
      kind: "vulcancode-distribution",
      source: { repository: "vulcancodehq/foreman", commit },
      components: {
        foreman: {
          version: root.version,
          contract: contractVersion,
          snapshotFormats: [snapshotFormat],
          distribution: "native",
          engines: root.engines,
        },
        pair: {
          version: pair.version,
          marketplace: "vulcancode-local",
          hosts: Object.fromEntries(
            PAIR_HOSTS.map((host) => [host.id, `${host.id}/plugins/pair`]),
          ),
          engines: pair.engines,
        },
        workflow: {
          version: workflow.version,
          skills: readdirSync(join(destination, "skills")).sort(),
          engines: workflow.engines,
        },
      },
      interfaces,
      files: Object.fromEntries(
        files(destination).map((path) => [
          path,
          {
            sha256: digest(join(destination, path)),
            mode: lstatSync(join(destination, path)).mode & 0o777,
          },
        ]),
      ),
    };
    write("release.json", receipt);
    const findings = checkDistribution(destination, [
      source,
      realpathSync(stage),
    ]);
    if (findings.length) throw new Error(JSON.stringify(findings));
    run(destination, process.execPath, ["install.mjs", "verify"]);

    return destination;
  } catch (error) {
    rmSync(destination, { recursive: true, force: true });
    throw error;
  } finally {
    rmSync(temporary, { recursive: true, force: true });
  }
}

if (import.meta.main) {
  try {
    const [destination, flag, commit, ...extra] = process.argv.slice(2);
    if (
      !destination ||
      (flag && flag !== "--commit") ||
      (flag && !commit) ||
      extra.length
    )
      throw new Error("Usage: generate.ts <new-absolute-dir> [--commit <sha>]");
    console.log(
      generateDistribution({
        source: resolve(import.meta.dirname, "../.."),
        destination,
        commit,
      }),
    );
  } catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exitCode = 2;
  }
}
