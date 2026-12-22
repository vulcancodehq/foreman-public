import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import {
  chmodSync,
  cpSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import {
  DEFAULT_REPO,
  RELEASE_TARGETS,
  SEMVER_RE,
  assertReleaseTarget,
  readTargetChecksums,
  renderHomebrewFormula,
  sha256File,
  writeSha256Sums,
  type ReleaseTarget,
  type RenderHomebrewFormulaOptions,
} from "./homebrew.ts";

export {
  DEFAULT_REPO,
  RELEASE_TARGETS,
  renderHomebrewFormula,
  writeSha256Sums,
  type ReleaseTarget,
  type RenderHomebrewFormulaOptions,
};

export const NATIVE_BINARIES = [
  "foreman",
  "pair",
  "foremand",
  "foreman-brokerd",
  "foreman-relayd",
  "foreman-reviewerd",
  "foreman-qad",
  "foreman-diagd",
] as const;

const ROLES_HELPER = "foreman-roles-helper";

const LAUNCHD_PLIST_RE = /^com\.vulcancodehq\.foreman\.[a-z]+\.plist$/;
const QA_SHIMS = [
  "capture-shim.mjs",
  "capture-steps.mjs",
  "qa-mockup-shim.mjs",
] as const;

export interface ManifestFileEntry {
  sha256: string;
  mode: number;
}

export interface NativeBundleManifest {
  format: 1;
  kind: "foreman-native-bundle";
  version: string;
  target: ReleaseTarget;
  files: Record<string, ManifestFileEntry>;
}

export interface StageNativeBundleOptions {
  repoRoot: string;
  targetDir: string;
  version: string;
  target: ReleaseTarget;
  outDir: string;
}

export interface StageNativeBundleResult {
  bundleName: string;
  tarballPath: string;
  checksumPath: string;
  sha256: string;
  manifest: NativeBundleManifest;
}

function listRegularFiles(directory: string, prefix = ""): string[] {
  const entries = readdirSync(join(directory, prefix), {
    withFileTypes: true,
  }).sort((a, b) => a.name.localeCompare(b.name));
  const out: string[] = [];
  for (const entry of entries) {
    const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isSymbolicLink() || (!entry.isDirectory() && !entry.isFile())) {
      throw new Error(`Non-regular file refused in bundle: ${rel}`);
    }
    if (entry.isDirectory()) {
      out.push(...listRegularFiles(directory, rel));
    } else {
      out.push(rel);
    }
  }

  return out;
}

function copyFileWithMode(src: string, dest: string, mode: number): void {
  const stat = lstatSync(src);
  assert.ok(stat.isFile(), `Expected regular file: ${src}`);
  mkdirSync(dirname(dest), { recursive: true });
  cpSync(src, dest);
  chmodSync(dest, mode);
}

function stageExecutable(src: string, dest: string): void {
  let stat: ReturnType<typeof lstatSync>;
  try {
    stat = lstatSync(src);
  } catch {
    throw new Error(`Missing required native binary: ${src}`);
  }
  assert.ok(stat.isFile(), `Native binary must be a regular file: ${src}`);
  assert.ok(
    (stat.mode & 0o111) !== 0,
    `Native binary is not executable: ${src}`,
  );
  copyFileWithMode(src, dest, 0o755);
}

// The roles helper is staged under share/ rather than bin/ so `foreman upgrade`, and a
// rollback to an older bundle, which both require every binary in bin/, stay unchanged.
function stageBinaries(targetDir: string, bundleDir: string): void {
  for (const binary of NATIVE_BINARIES) {
    stageExecutable(join(targetDir, binary), join(bundleDir, "bin", binary));
  }
  stageExecutable(
    join(targetDir, ROLES_HELPER),
    join(bundleDir, "share", "foreman", "libexec", ROLES_HELPER),
  );
}

function stageShareAssets(repoRoot: string, bundleDir: string): void {
  const share = join(bundleDir, "share", "foreman");
  for (const shim of QA_SHIMS) {
    copyFileWithMode(
      join(repoRoot, "scripts", "qa", shim),
      join(share, "scripts", "qa", shim),
      0o644,
    );
  }
  const launchdDir = join(repoRoot, "scripts", "launchd");
  const plists = readdirSync(launchdDir)
    .filter((name) => LAUNCHD_PLIST_RE.test(name))
    .sort((a, b) => a.localeCompare(b));
  assert.ok(plists.length > 0, `No launchd plists found under ${launchdDir}`);
  for (const plist of plists) {
    copyFileWithMode(
      join(launchdDir, plist),
      join(share, "launchd", plist),
      0o644,
    );
  }
  copyFileWithMode(
    join(repoRoot, "contract", "CONTRACT.md"),
    join(share, "contract", "CONTRACT.md"),
    0o644,
  );
  for (const subdir of ["schema", "examples"] as const) {
    const dir = join(repoRoot, "contract", subdir);
    const jsonFiles = readdirSync(dir)
      .filter((name) => name.endsWith(".json"))
      .sort((a, b) => a.localeCompare(b));
    assert.ok(jsonFiles.length > 0, `No JSON files under ${dir}`);
    for (const file of jsonFiles) {
      copyFileWithMode(
        join(dir, file),
        join(share, "contract", subdir, file),
        0o644,
      );
    }
  }
  const skillsDir = join(repoRoot, "skills");
  const skillFiles = listRegularFiles(skillsDir);
  assert.ok(skillFiles.length > 0, `No skill files found under ${skillsDir}`);
  for (const rel of skillFiles) {
    copyFileWithMode(join(skillsDir, rel), join(share, "skills", rel), 0o644);
  }
}

function buildManifest(
  bundleDir: string,
  version: string,
  target: ReleaseTarget,
): NativeBundleManifest {
  const relFiles = listRegularFiles(bundleDir);
  const files: Record<string, ManifestFileEntry> = {};
  for (const rel of relFiles) {
    const abs = join(bundleDir, rel);
    files[rel] = {
      sha256: sha256File(abs),
      mode: lstatSync(abs).mode & 0o777,
    };
  }

  return {
    format: 1,
    kind: "foreman-native-bundle",
    version,
    target,
    files,
  };
}

async function packTarball(
  stageRoot: string,
  bundleName: string,
  tarballPath: string,
): Promise<void> {
  const entries = listRegularFiles(join(stageRoot, bundleName)).map(
    (rel) => `${bundleName}/${rel}`,
  );
  const tar = spawn("tar", ["-czf", tarballPath, "-C", stageRoot, "-T", "-"], {
    env: { ...process.env, COPYFILE_DISABLE: "1", TZ: "UTC" },
    stdio: ["pipe", "ignore", "pipe"],
  });
  const closed = new Promise<number | null>((resolve, reject) => {
    tar.once("error", reject);
    tar.once("close", resolve);
  });
  let stderr = "";
  tar.stderr.setEncoding("utf8").on("data", (chunk: string) => {
    stderr += chunk;
  });
  let inputError: Error | undefined;
  tar.stdin.on("error", (error) => {
    inputError = error;
  });
  tar.stdin.end(`${entries.join("\n")}\n`);

  const status = await closed;
  if (status !== 0) {
    throw new Error(`tar failed (${String(status)}): ${stderr.trim()}`);
  }
  if (inputError) throw inputError;
}

export async function stageNativeBundle(
  options: StageNativeBundleOptions,
): Promise<StageNativeBundleResult> {
  const { repoRoot, targetDir, version, outDir } = options;
  assert.match(version, SEMVER_RE, `Invalid semver: ${version}`);
  const target = assertReleaseTarget(options.target);
  const bundleName = `foreman-${version}-${target}`;
  const stageRoot = mkdtempSync(join(tmpdir(), "foreman-native-stage-"));
  const bundleDir = join(stageRoot, bundleName);
  mkdirSync(bundleDir, { recursive: true });
  try {
    stageBinaries(targetDir, bundleDir);
    stageShareAssets(repoRoot, bundleDir);
    const manifest = buildManifest(bundleDir, version, target);
    const manifestPath = join(bundleDir, "NATIVE-MANIFEST.json");
    writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`, {
      mode: 0o644,
    });
    chmodSync(manifestPath, 0o644);
    mkdirSync(outDir, { recursive: true });
    const tarballName = `${bundleName}.tar.gz`;
    const tarballPath = join(outDir, tarballName);
    await packTarball(stageRoot, bundleName, tarballPath);
    const sha256 = sha256File(tarballPath);
    const checksumPath = `${tarballPath}.sha256`;
    writeFileSync(checksumPath, `${sha256}  ${tarballName}\n`);

    return { bundleName, tarballPath, checksumPath, sha256, manifest };
  } finally {
    rmSync(stageRoot, { recursive: true, force: true });
  }
}

function parseFlags(args: readonly string[]): {
  flags: Map<string, string>;
  positional: string[];
} {
  const flags = new Map<string, string>();
  const positional: string[] = [];
  for (let i = 0; i < args.length; i++) {
    const token = args[i] ?? "";
    if (token.startsWith("--")) {
      const value = args[i + 1];
      assert.ok(value && !value.startsWith("--"), `Missing value for ${token}`);
      flags.set(token.slice(2), value);
      i++;
    } else {
      positional.push(token);
    }
  }

  return { flags, positional };
}

function requireFlag(flags: ReadonlyMap<string, string>, name: string): string {
  const value = flags.get(name);
  assert.ok(value, `Missing required flag --${name}`);

  return value;
}

function assertAllowedFlags(
  flags: ReadonlyMap<string, string>,
  allowed: readonly string[],
): void {
  const allowedSet = new Set(allowed);
  for (const key of flags.keys()) {
    assert.ok(allowedSet.has(key), `Unknown flag: --${key}`);
  }
}

function assertNoPositional(positional: readonly string[]): void {
  assert.equal(
    positional.length,
    0,
    `Unexpected positional arguments: ${positional.join(" ")}`,
  );
}

function runFormulaCli(
  flags: ReadonlyMap<string, string>,
  defaultRoot: string,
): void {
  assertAllowedFlags(flags, [
    "version",
    "checksums-dir",
    "out",
    "template",
    "repo",
  ]);
  const version = requireFlag(flags, "version");
  const outPath = resolve(requireFlag(flags, "out"));
  const templatePath = resolve(
    flags.get("template") ??
      join(defaultRoot, "packaging", "homebrew", "foreman.rb.tmpl"),
  );
  const rendered = renderHomebrewFormula({
    templatePath,
    version,
    checksums: readTargetChecksums(
      resolve(requireFlag(flags, "checksums-dir")),
      version,
    ),
    repo: flags.get("repo") ?? DEFAULT_REPO,
  });
  mkdirSync(dirname(outPath), { recursive: true });
  writeFileSync(outPath, rendered);
  console.log(outPath);
}

async function runCli(argv: readonly string[]): Promise<void> {
  const [subcommand, ...rest] = argv;
  const { flags, positional } = parseFlags(rest);
  const defaultRoot = resolve(import.meta.dirname, "../..");
  if (subcommand === "bundle") {
    assertAllowedFlags(flags, [
      "repo-root",
      "target-dir",
      "version",
      "target",
      "out-dir",
    ]);
    assertNoPositional(positional);
    const result = await stageNativeBundle({
      repoRoot: resolve(flags.get("repo-root") ?? defaultRoot),
      targetDir: resolve(requireFlag(flags, "target-dir")),
      version: requireFlag(flags, "version"),
      target: assertReleaseTarget(requireFlag(flags, "target")),
      outDir: resolve(requireFlag(flags, "out-dir")),
    });
    console.log(JSON.stringify(result, null, 2));

    return;
  }
  if (subcommand === "formula") {
    assertNoPositional(positional);
    runFormulaCli(flags, defaultRoot);

    return;
  }
  if (subcommand === "checksums") {
    assertAllowedFlags(flags, ["out"]);
    const outPath = resolve(requireFlag(flags, "out"));
    writeSha256Sums(
      positional.map((item) => resolve(item)),
      outPath,
    );
    console.log(outPath);

    return;
  }
  throw new Error(
    "Usage: native-release.ts <bundle|formula|checksums> [options]",
  );
}

if (import.meta.main) {
  try {
    await runCli(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 2;
  }
}
