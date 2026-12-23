import { createHash } from "node:crypto";
import {
  appendFileSync,
  copyFileSync,
  constants,
  existsSync,
  lstatSync,
  readFileSync,
  readdirSync,
  writeFileSync,
} from "node:fs";
import { isAbsolute, join, normalize } from "node:path";
import { jsonRecord, readJsonRecord } from "../../distribution/json.ts";
import { list, oneOf, text } from "../../packaging/json-fields.ts";
import { PublicFailure } from "./failure.ts";
import { compareVersions } from "./versions.ts";

export const GH_FIXTURE_ENV = "FOREMAN_E2E_GH_FIXTURE_DIR";
const TAG_RE = /^v\d+\.\d+\.\d+$/;

const REFUSALS = [
  "unknown-subcommand",
  "wrong-repo",
  "invalid-flag",
  "invalid-tag",
  "invalid-pattern",
  "invalid-dir",
  "internal-error",
] as const;

type RefusalReason = (typeof REFUSALS)[number];

export interface ServedCall {
  command: "view" | "download";
  exit_code: 0;
  tag: string;
  assets: string[];
  /** The accepted arguments, with the target directory replaced. */
  argv: string[];
}

/** A refused call keeps only the reason, because its arguments are not trusted. */
export type GhCall =
  ServedCall | { command: "refused"; exit_code: 2; reason: RefusalReason };

interface GhResult {
  exitCode: 0 | 2;
  stdout: string;
  stderr: string;
}

class Refusal extends Error {
  readonly reason: RefusalReason;

  constructor(reason: RefusalReason) {
    super(reason);
    this.reason = reason;
  }
}

const releases = (fixture: string) => join(fixture, "releases");

const refuseUnless: (met: boolean, reason: RefusalReason) => asserts met = (
  met,
  reason,
) => {
  if (!met) throw new Refusal(reason);
};

export function writeGhFixture(fixture: string, repo: string): void {
  writeFileSync(join(fixture, "fixture.json"), JSON.stringify({ repo }));
  setCorruptChecksums(fixture, []);
}

/** Serves wrong checksums for `tags` without changing the bundles themselves. */
export function setCorruptChecksums(
  fixture: string,
  tags: readonly string[],
): void {
  writeFileSync(
    join(fixture, "faults.json"),
    JSON.stringify({ checksum: tags }),
  );
}

function parseCall(line: string): GhCall {
  const call = jsonRecord(JSON.parse(line));
  const command = oneOf(call, "command", ["view", "download", "refused"]);
  if (command === "refused")
    return {
      command,
      exit_code: oneOf(call, "exit_code", [2]),
      reason: oneOf(call, "reason", REFUSALS),
    };

  return {
    command,
    exit_code: oneOf(call, "exit_code", [0]),
    tag: text(call, "tag"),
    assets: list(call, "assets").map(String),
    argv: list(call, "argv").map(String),
  };
}

export function readGhCalls(fixture: string): GhCall[] {
  const path = join(fixture, "calls.ndjson");
  if (!existsSync(path)) return [];

  return readFileSync(path, "utf8").split("\n").filter(Boolean).map(parseCall);
}

function releaseAssets(fixture: string, tag: string): string[] {
  refuseUnless(
    TAG_RE.test(tag) && readdirSync(releases(fixture)).includes(tag),
    "invalid-tag",
  );

  return readdirSync(join(releases(fixture), tag)).sort();
}

function latestTag(fixture: string): string {
  const latest = readdirSync(releases(fixture))
    .filter((tag) => TAG_RE.test(tag))
    .sort((a, b) => compareVersions(a.slice(1), b.slice(1)))
    .at(-1);
  refuseUnless(latest !== undefined, "invalid-tag");

  return latest;
}

type Served = Omit<ServedCall, "argv" | "exit_code"> & { stdout: string };

function view(fixture: string, repoFlag: string, args: string[]): Served {
  const requested = args[0]?.startsWith("-") ? undefined : args.shift();
  const [repo, json, fields, ...extra] = args;
  refuseUnless(repo === repoFlag, "wrong-repo");
  refuseUnless(
    json === "--json" &&
      fields === "tagName,isDraft,assets" &&
      extra.length === 0,
    "invalid-flag",
  );
  const tag = requested ?? latestTag(fixture);
  const assets = releaseAssets(fixture, tag);
  const described = assets.map((name) => ({
    name,
    state: "uploaded",
    size: lstatSync(join(releases(fixture), tag, name)).size,
  }));

  return {
    command: "view",
    tag,
    assets,
    stdout: `${JSON.stringify({ tagName: tag, isDraft: false, assets: described })}\n`,
  };
}

function requestedAssets(patterns: string[], available: string[]): string[] {
  const assets = patterns.filter((_, index) => index % 2 === 1);
  refuseUnless(
    patterns.every((flag, index) => index % 2 === 1 || flag === "--pattern"),
    "invalid-flag",
  );
  refuseUnless(
    assets.length > 0 &&
      patterns.length === assets.length * 2 &&
      new Set(assets).size === assets.length &&
      assets.every((name) => available.includes(name)),
    "invalid-pattern",
  );

  return assets;
}

const corruptChecksum = (contents: string) =>
  contents.replace(/^[0-9a-f]{64}/, (digest) =>
    createHash("sha256").update(digest).digest("hex"),
  );

function download(fixture: string, repoFlag: string, args: string[]): Served {
  const [tag = "", repo, dirFlag, directory = "", ...patterns] = args;
  refuseUnless(repo === repoFlag, "wrong-repo");
  refuseUnless(dirFlag === "--dir", "invalid-flag");
  const assets = requestedAssets(patterns, releaseAssets(fixture, tag));
  refuseUnless(
    isAbsolute(directory) &&
      normalize(directory) === directory &&
      lstatSync(directory, { throwIfNoEntry: false })?.isDirectory() === true,
    "invalid-dir",
  );
  const faults = readJsonRecord(join(fixture, "faults.json"));
  const corrupt = list(faults, "checksum").includes(tag);
  for (const name of assets) {
    const source = join(releases(fixture), tag, name);
    const target = join(directory, name);
    if (corrupt && name.endsWith(".sha256"))
      writeFileSync(target, corruptChecksum(readFileSync(source, "utf8")), {
        flag: "wx",
      });
    else copyFileSync(source, target, constants.COPYFILE_EXCL);
  }

  return { command: "download", tag, assets, stdout: "" };
}

function serve(argv: readonly string[], fixture: string): Served {
  const [group, command, ...args] = argv;
  const { repo } = readJsonRecord(join(fixture, "fixture.json"));
  const repoFlag = `--repo=${String(repo)}`;
  if (group === "release" && command === "view")
    return view(fixture, repoFlag, args);
  if (group === "release" && command === "download")
    return download(fixture, repoFlag, args);
  throw new Refusal("unknown-subcommand");
}

export function runFakeGh(argv: readonly string[], fixture: string): GhResult {
  const record = (call: GhCall) => {
    appendFileSync(join(fixture, "calls.ndjson"), `${JSON.stringify(call)}\n`);
  };

  try {
    const { stdout, ...call } = serve(argv, fixture);
    const accepted = argv.map((arg, index) =>
      argv[index - 1] === "--dir" ? "<dir>" : arg,
    );
    record({ ...call, exit_code: 0, argv: accepted });

    return { exitCode: 0, stdout, stderr: "" };
  } catch (error) {
    const reason = error instanceof Refusal ? error.reason : "internal-error";
    record({ command: "refused", exit_code: 2, reason });

    return { exitCode: 2, stdout: "", stderr: `fake gh: ${reason}\n` };
  }
}

if (import.meta.main) {
  const fixture = process.env[GH_FIXTURE_ENV];
  if (!fixture) throw new PublicFailure(`${GH_FIXTURE_ENV} is not set`);
  const result = runFakeGh(process.argv.slice(2), fixture);
  process.stdout.write(result.stdout);
  process.stderr.write(result.stderr);
  process.exitCode = result.exitCode;
}
