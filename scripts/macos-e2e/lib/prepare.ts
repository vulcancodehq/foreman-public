import { generateKeyPairSync } from "node:crypto";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { generateDistribution } from "../../distribution/generate.ts";
import { readJsonRecord } from "../../distribution/json.ts";
import {
  syncCargoWorkspaceVersion,
  updateCargoTomlVersion,
} from "../../packaging/cargo-version.ts";
import { sha256File } from "../../packaging/homebrew.ts";
import { text } from "../../packaging/json-fields.ts";
import {
  NATIVE_BINARIES,
  stageNativeBundle,
} from "../../packaging/native-release.ts";
import {
  SHIPPED_CARGO_PACKAGES,
  generateThirdPartyNotices,
} from "../../packaging/third-party-notices.ts";
import { withoutCredentials } from "./environment.ts";
import { PublicFailure } from "./failure.ts";
import { writeGhFixture } from "./fake-gh.ts";
import { BROKER_APPS, FIXTURE_REPO, REPOSITORY_FILES } from "./fixture.ts";
import { artifactPaths, releaseAssets, sealArtifacts } from "./prepared.ts";
import { run } from "./process.ts";
import { planVersions } from "./versions.ts";

const TARGET = "aarch64-apple-darwin";
const BUILD_TIMEOUT_MS = 40 * 60_000;
const VERSIONED_PACKAGES = [
  "package.json",
  "contract/package.json",
  "packages/pair/package.json",
  "packages/workflow/package.json",
];

interface PrepareOptions {
  repoRoot: string;
  /** New directory outside every Git checkout. */
  artifacts: string;
  report: (message: string) => void;
}

const git = (cwd: string, args: readonly string[]) =>
  run(
    "git",
    [
      "-c",
      "user.name=Foreman E2E Fixture",
      "-c",
      "user.email=fixture@example.test",
      ...args,
    ],
    {
      cwd,
      timeoutMs: 120_000,
      env: {
        ...withoutCredentials(process.env),
        GIT_CONFIG_NOSYSTEM: "1",
        GIT_CONFIG_GLOBAL: "/dev/null",
      },
    },
  );

async function commitAll(directory: string): Promise<string> {
  await git(directory, ["init", "--quiet", "--initial-branch=main"]);
  await git(directory, ["add", "--all"]);
  await git(directory, ["commit", "--quiet", "--message=Synthetic fixture"]);

  return (await git(directory, ["rev-parse", "HEAD"])).stdout.trim();
}

async function copyAtVersion(
  repoRoot: string,
  copy: string,
  version: string,
): Promise<void> {
  mkdirSync(copy);
  const archive = `${copy}.tar`;
  await git(repoRoot, [
    "archive",
    "--format=tar",
    `--output=${archive}`,
    "HEAD",
  ]);
  await run("tar", ["-xf", archive, "-C", copy], { timeoutMs: 120_000 });
  rmSync(archive);
  syncCargoWorkspaceVersion(copy, version);
  for (const path of VERSIONED_PACKAGES) {
    const file = join(copy, path);
    const manifest = { ...readJsonRecord(file), version };
    writeFileSync(file, `${JSON.stringify(manifest, null, 2)}\n`);
  }
  await commitAll(copy);
}

async function buildBinaries(source: string, targetDir: string): Promise<void> {
  await run(
    "cargo",
    [
      "build",
      "--locked",
      ...SHIPPED_CARGO_PACKAGES.flatMap((name) => ["-p", name]),
    ],
    {
      cwd: source,
      env: {
        ...withoutCredentials(process.env),
        CARGO_TARGET_DIR: targetDir,
      },
      timeoutMs: BUILD_TIMEOUT_MS,
    },
  );
}

async function assertBuiltVersion(
  binaries: string,
  version: string,
): Promise<void> {
  for (const name of NATIVE_BINARIES) {
    const { stdout } = await run(join(binaries, name), ["--version"]);
    const [program, built] = stdout.trim().split(/\s+/);
    if (program !== name || built !== version)
      throw new PublicFailure(`${name} was not built as release ${version}`);
  }
}

function workspaceVersion(repoRoot: string): string {
  const version = text(
    readJsonRecord(join(repoRoot, "package.json")),
    "version",
  );
  const manifest = readFileSync(join(repoRoot, "Cargo.toml"), "utf8");
  if (updateCargoTomlVersion(manifest, version) !== manifest)
    throw new PublicFailure("Cargo.toml and package.json disagree on versions");

  return version;
}

async function packDistribution(
  source: string,
  scratch: string,
  release: { directory: string; archive: string },
): Promise<void> {
  const name = release.archive.replace(/\.tar\.gz$/, "");
  const archive = join(release.directory, release.archive);
  generateDistribution({ source, destination: join(scratch, name) });
  await run("tar", ["-czf", archive, "-C", scratch, name], {
    env: { ...withoutCredentials(process.env), COPYFILE_DISABLE: "1" },
    timeoutMs: 120_000,
  });
  writeFileSync(
    `${archive}.sha256`,
    `${sha256File(archive)}  ${release.archive}\n`,
  );
}

function writeKeys(directory: string): void {
  mkdirSync(directory, { mode: 0o700 });
  for (const app of BROKER_APPS) {
    const { privateKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
    writeFileSync(
      join(directory, `${app}.pem`),
      privateKey.export({ type: "pkcs1", format: "pem" }),
      { mode: 0o600 },
    );
  }
}

async function writeRepository(scratch: string, bare: string): Promise<string> {
  const work = join(scratch, "repository");
  for (const [path, contents] of Object.entries(REPOSITORY_FILES)) {
    mkdirSync(dirname(join(work, path)), { recursive: true });
    writeFileSync(join(work, path), contents);
  }
  const head = await commitAll(work);
  await git(scratch, ["clone", "--quiet", "--bare", work, bare]);

  return head;
}

/** Builds both releases and every fixture. This is the only phase that may use the network. */
export async function prepareArtifacts(options: PrepareOptions): Promise<void> {
  const { repoRoot, artifacts, report } = options;
  const versions = planVersions(workspaceVersion(repoRoot));
  const paths = artifactPaths(artifacts);
  mkdirSync(artifacts, { mode: 0o700 });
  const scratch = realpathSync(mkdtempSync(join(tmpdir(), "foreman-e2e-")));
  try {
    const older = join(scratch, "older");
    await copyAtVersion(repoRoot, older, versions.previous);
    const targetDir = process.env.CARGO_TARGET_DIR ?? join(repoRoot, "target");
    for (const [version, source] of [
      [versions.previous, older],
      [versions.current, repoRoot],
    ] as const) {
      report(`Building release ${version}`);
      await buildBinaries(source, targetDir);
      await assertBuiltVersion(join(targetDir, "debug"), version);
      const directory = join(paths.gh, "releases", `v${version}`);
      mkdirSync(directory, { recursive: true });
      const noticesPath = join(scratch, `notices-${version}.md`);
      writeFileSync(
        noticesPath,
        generateThirdPartyNotices(source, TARGET).content,
      );
      await stageNativeBundle({
        repoRoot: source,
        targetDir: join(targetDir, "debug"),
        version,
        target: TARGET,
        noticesPath,
        outDir: directory,
      });
      await packDistribution(source, scratch, {
        directory,
        archive: releaseAssets(version).distribution,
      });
    }
    writeGhFixture(paths.gh, FIXTURE_REPO);
    writeKeys(paths.keys);
    const headSha = await writeRepository(scratch, paths.repository);
    sealArtifacts(artifacts, { versions, headSha });
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
}
