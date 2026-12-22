import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { parse, stringify } from "yaml";
import { isRecord } from "./distribution/json.ts";

const jarName = "tla2tools-v1.7.4.jar";
const jarSha =
  "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88";
const jarUrl =
  "https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar";

type Mutation = { name: string; config: string; expected_violation: string };
type Manifest = Record<
  "name" | "model" | "config" | "statechart" | "sync_commit",
  string
> & {
  covered_files: Record<string, string>;
  mutations: Mutation[];
};

function isMutation(value: unknown): value is Mutation {
  return (
    isRecord(value) &&
    typeof value.name === "string" &&
    typeof value.config === "string" &&
    value.config.endsWith(".cfg") &&
    typeof value.expected_violation === "string"
  );
}

function isCoveredPath(path: string): boolean {
  return (
    !/^[a-z]:/i.test(path) &&
    !path.includes("\\") &&
    !path.includes("\0") &&
    path
      .split("/")
      .every((part) => part !== "" && part !== "." && part !== "..")
  );
}

function isCoveredFiles(value: unknown): value is Record<string, string> {
  if (!isRecord(value) || Object.getPrototypeOf(value) !== Object.prototype)
    return false;
  const entries = Object.entries(value);

  return (
    entries.length > 0 &&
    entries.every(
      ([path, blob]) =>
        isCoveredPath(path) &&
        typeof blob === "string" &&
        /^[0-9a-f]{40}$/.test(blob),
    )
  );
}

function isManifest(value: unknown): value is Manifest {
  const fields = ["name", "model", "config", "statechart", "sync_commit"];

  return (
    isRecord(value) &&
    fields.every((key) => typeof value[key] === "string") &&
    isCoveredFiles(value.covered_files) &&
    Array.isArray(value.mutations) &&
    value.mutations.every(isMutation)
  );
}

function readManifest(path: string): Manifest {
  const frontmatter = /^---\r?\n([\s\S]*?)\r?\n---[ \t]*(?:\r?\n|$)/;
  const markdown = fs.readFileSync(path, "utf8");
  const value: unknown = parse(frontmatter.exec(markdown)?.[1] ?? "");
  if (!isManifest(value) || !/^[\da-f]{40}$/i.test(value.sync_commit))
    throw new Error(`Invalid formal verification manifest ${path}`);

  return value;
}

function readChecks(path: string) {
  const lexer = /\\\*[^\n]*|\(\*[\s\S]*?\*\)|"(?:[^"\\]|\\.)*"|\w+|[^\s]/g;
  const tokens = fs.readFileSync(path, "utf8").match(lexer) ?? [];
  const keyword =
    /^(?:(?:ACTION_)?CONSTRAINTS?|CONSTANTS?|CHECK_DEADLOCK|INIT|NEXT|SPECIFICATION|SYMMETRY|TYPE(?:_CONSTRAINT)?|VIEW)$/;
  const invariants: string[] = [];
  const properties: string[] = [];
  let section: string[] | undefined;
  for (const token of tokens) {
    if (/^INVARIANTS?$/.test(token)) section = invariants;
    else if (/^PROPERT(?:Y|IES)$/.test(token)) section = properties;
    else if (keyword.test(token)) section = undefined;
    else if (!token.startsWith("\\*") && !token.startsWith("(*"))
      section?.push(token);
  }

  return { invariants, properties };
}

function verifyChecksum(bytes: Uint8Array): void {
  if (createHash("sha256").update(bytes).digest("hex") !== jarSha)
    throw new Error(`SHA-256 mismatch for ${jarName}`);
}

async function loadJar(path: string, offline: boolean): Promise<string> {
  if (fs.existsSync(path)) {
    verifyChecksum(fs.readFileSync(path));

    return path;
  }
  if (offline) throw new Error(`Missing tla2tools.jar at ${path}`);
  const response = await fetch(jarUrl);
  if (!response.ok)
    throw new Error(
      `tla2tools.jar download failed with HTTP ${response.status}`,
    );
  const bytes = new Uint8Array(await response.arrayBuffer());
  verifyChecksum(bytes);
  fs.mkdirSync(dirname(path), { recursive: true });
  using scratch = fs.mkdtempDisposableSync(join(dirname(path), "download-"));
  const staged = join(scratch.path, jarName);
  fs.writeFileSync(staged, bytes);
  fs.renameSync(staged, path);

  return path;
}

type Result = {
  status: number | null;
  stdout: string;
  stderr: string;
  error?: Error;
};

function spawnTlc(jar: string, model: string, config: string): Result {
  using metadata = fs.mkdtempDisposableSync(join(tmpdir(), "foreman-tlc-"));
  const java = ["-XX:+UseParallelGC", "-cp", jar, "tlc2.TLC"];
  const tlc = ["-cleanup", "-workers", "auto", "-metadir", metadata.path];
  const args = [...java, ...tlc, "-config", config, model];

  return spawnSync("java", args, {
    cwd: dirname(model),
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
  });
}

function reportedViolation(
  result: Result,
  config: string,
  name: string,
): boolean {
  const lines = `${result.stdout}\n${result.stderr}`.split(/\r?\n/);
  const named = [
    `Error: Invariant ${name} is violated.`,
    `Error: Action property ${name} is violated.`,
    `Error: Temporal property ${name} was violated.`,
  ];
  if (!result.status) return false;
  if (named.some((diagnostic) => lines.includes(diagnostic))) return true;
  if (
    result.status !== 13 ||
    !lines.includes("Error: Temporal properties were violated.")
  )
    return false;
  const { properties } = readChecks(config);

  return properties.length === 1 && properties[0] === name;
}

const defaults = {
  root: join(import.meta.dirname, ".."),
  env: process.env,
  resolveJar: loadJar,
  spawnTlc,
  log: (message: string) => console.log(message),
};

type TlcRun = {
  name: string;
  config: string;
  model?: string;
  expected_violation?: string;
};

function runTlc(run: TlcRun, jar: string, deps: typeof defaults): void {
  const config = resolve(deps.root, run.config);
  const model = run.model ?? run.config.replace(/\.cfg$/, ".tla");
  const start = performance.now();
  deps.log(`\nTLC ${run.name}`);
  const result = deps.spawnTlc(jar, resolve(deps.root, model), config);
  if (result.error) throw result.error;
  deps.log(`${result.stdout}\n${result.stderr}`.trimEnd());
  const expected = run.expected_violation;
  const passed =
    expected === undefined
      ? result.status === 0
      : reportedViolation(result, config, expected);
  if (!passed)
    throw new Error(
      `TLC ${run.name} returned ${result.status ?? "no exit code"}, expected ${expected ?? "exit 0"}`,
    );
  const seconds = ((performance.now() - start) / 1000).toFixed(2);
  deps.log(`TLC ${run.name} verified in ${seconds}s (exit ${result.status})`);
}

function discover(root: string, model?: string) {
  const specs = fs
    .globSync(".agents/skills/verify-*/SKILL.md", { cwd: root })
    .sort((a, b) => a.localeCompare(b))
    .map((path) => readManifest(join(root, path)))
    .filter((spec) => model === undefined || spec.name === model);
  if (!specs.length)
    throw new Error(
      `No formal verification model matches ${model ?? "the checkout"}`,
    );

  return specs;
}

function validateMutationChecks(root: string, spec: Manifest): void {
  const { invariants, properties } = readChecks(resolve(root, spec.config));
  const declared = invariants.concat(properties);
  for (const { expected_violation } of spec.mutations)
    if (!declared.includes(expected_violation))
      throw new Error(`${spec.config} does not check ${expected_violation}`);
}

function coveredBlobs(root: string, spec: Manifest) {
  const checkout = fs.realpathSync(root);

  return Object.entries(spec.covered_files).map(([path, audited]) => {
    const file = join(checkout, path);
    if (
      !fs.lstatSync(file, { throwIfNoEntry: false })?.isFile() ||
      fs.realpathSync(file) !== file
    )
      throw new Error(
        `${spec.name} covered path must be a regular file inside the checkout: ${path}`,
      );
    const bytes = fs.readFileSync(file);
    const current = createHash("sha1")
      .update(`blob ${bytes.length}\0`)
      .update(bytes)
      .digest("hex");

    return { path, audited, current };
  });
}

function checkDrift(specs: Manifest[], { root, log }: typeof defaults): void {
  const drift: string[] = [];
  for (const spec of specs) {
    const changes = coveredBlobs(root, spec)
      .filter(({ audited, current }) => audited !== current)
      .map(({ path, audited, current }) => `${path}: ${audited} -> ${current}`);
    if (changes.length) drift.push(`${spec.name}\n${changes.join("\n")}`);
    else log(`Drift check ${spec.name}: clean`);
  }
  if (drift.length)
    throw new Error(
      `Formal verification drift\n${drift.join("\n")}\nAudit the changed files against the model, update the model, statechart, and mutations as needed, and run pnpm verify:formal. Then use --print-covered to refresh covered_files and record the audited revision in sync_commit.`,
    );
}

function printCovered(
  specs: Manifest[],
  { root, log }: typeof defaults,
): Manifest[] {
  const current = specs.map((spec) => ({
    ...spec,
    covered_files: Object.fromEntries(
      coveredBlobs(root, spec).map(
        ({ path, current }) => [path, current] as const,
      ),
    ),
  }));
  log(
    current
      .map(
        ({ name, covered_files }) =>
          `# ${name}\n${stringify({ covered_files }).trimEnd()}`,
      )
      .join("\n---\n"),
  );

  return current;
}

function nonblank(value?: string): string | undefined {
  const trimmed = value?.trim();

  return trimmed === "" ? undefined : trimmed;
}

function jarPath(env: NodeJS.ProcessEnv): string {
  const cache = nonblank(env.XDG_CACHE_HOME) ?? join(homedir(), ".cache");

  return resolve(
    nonblank(env.FOREMAN_TLA_TOOLS_JAR) ??
      join(cache, "foreman-formal", jarName),
  );
}

export async function runFormalVerification(
  args: string[],
  overrides: Partial<typeof defaults> = {},
) {
  const deps = { ...defaults, ...overrides };
  const { values } = parseArgs({
    args,
    options: {
      model: { type: "string" },
      list: { type: "boolean" },
      "check-drift": { type: "boolean" },
      "print-covered": { type: "boolean" },
      "no-download": { type: "boolean", default: false },
    },
  });
  const specs = discover(deps.root, values.model);
  if (values["check-drift"]) {
    checkDrift(specs, deps);

    return specs;
  }
  if (values["print-covered"]) return printCovered(specs, deps);
  for (const spec of specs) validateMutationChecks(deps.root, spec);
  if (values.list) {
    for (const spec of specs) deps.log(`${spec.name}\t${spec.model}`);

    return specs;
  }
  const jar = await deps.resolveJar(jarPath(deps.env), values["no-download"]);
  for (const spec of specs) {
    runTlc(spec, jar, deps);
    for (const mutation of spec.mutations) runTlc(mutation, jar, deps);
  }

  return specs;
}

if (import.meta.main) {
  try {
    await runFormalVerification(process.argv.slice(2));
  } catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exitCode = 1;
  }
}
