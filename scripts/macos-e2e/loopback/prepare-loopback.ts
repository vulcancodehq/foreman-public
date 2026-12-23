import { chmodSync, copyFileSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { withoutCredentials } from "../lib/environment.ts";
import { PublicFailure } from "../lib/failure.ts";
import { commitAll, git } from "../lib/fixture-git.ts";
import type { LoopbackPaths } from "../lib/prepared.ts";
import { run } from "../lib/process.ts";
import { fixtureRepositoryFiles } from "./fixture-repository.ts";
import {
  browserPins,
  captureScreens,
  installPlaywright,
} from "./playwright.ts";

const BUILD_TIMEOUT_MS = 40 * 60_000;

/** Test-only programs. They never enter a release bundle. */
export const E2E_HOSTS = [
  "foreman-e2e-brokerd",
  "foreman-e2e-foremand",
] as const;

export interface LoopbackPreparation {
  repoRoot: string;
  targetDir: string;
  scratch: string;
  version: string;
  paths: LoopbackPaths;
  report: (message: string) => void;
}

async function buildHosts({
  repoRoot,
  targetDir,
  version,
  paths,
}: LoopbackPreparation): Promise<void> {
  await run(
    "cargo",
    [
      "build",
      "--locked",
      "-p",
      "foreman-e2e",
      ...E2E_HOSTS.flatMap((name) => ["--bin", name]),
    ],
    {
      cwd: repoRoot,
      env: { ...withoutCredentials(process.env), CARGO_TARGET_DIR: targetDir },
      timeoutMs: BUILD_TIMEOUT_MS,
    },
  );
  mkdirSync(paths.hosts, { recursive: true });
  for (const name of E2E_HOSTS) {
    const target = join(paths.hosts, name);
    copyFileSync(join(targetDir, "debug", name), target);
    chmodSync(target, 0o755);
    const { stdout } = await run(target, ["--version"]);
    if (stdout.trim() !== `${name} ${version}`)
      throw new PublicFailure(`${name} was not built as ${version}`);
  }
}

/** Commits `files` and publishes them as a bare repository that other accounts can read. */
async function publishRepository(
  work: string,
  bare: string,
  files: ReadonlyMap<string, Buffer>,
): Promise<string> {
  for (const [path, contents] of files) {
    mkdirSync(dirname(join(work, path)), { recursive: true });
    writeFileSync(join(work, path), contents);
  }
  const head = await commitAll(work);
  mkdirSync(dirname(bare), { recursive: true });
  await git(dirname(bare), [
    "clone",
    "--quiet",
    "--bare",
    "--config",
    "core.sharedRepository=0644",
    work,
    bare,
  ]);

  return head;
}

/** Builds the loopback hosts, installs the browser and returns the first fixture commit. */
export async function prepareLoopback(
  preparation: LoopbackPreparation,
): Promise<string> {
  const { scratch, paths, report } = preparation;
  report("Building the loopback hosts");
  await buildHosts(preparation);
  report("Installing Playwright without a cache");
  await installPlaywright({
    root: paths.playwright,
    scratch: join(scratch, "playwright"),
  });
  const screens = join(scratch, "screens");
  mkdirSync(screens);
  await publishRepository(
    join(scratch, "evidence"),
    paths.evidence,
    new Map([["README.md", Buffer.from("Synthetic Visual QA evidence\n")]]),
  );

  return publishRepository(
    join(scratch, "product"),
    paths.product,
    fixtureRepositoryFiles(
      browserPins(paths.playwright),
      await captureScreens(paths.playwright, screens),
    ),
  );
}
