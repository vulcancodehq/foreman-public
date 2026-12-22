import { execFile } from "node:child_process";
import { mkdtemp, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { toForeman } from "./projection.mjs";

export const TESTED_CONTRACT = 2;
export const TESTED_SNAPSHOT_FORMAT = 1;
export const MIN_FOREMAN = "0.61.0";

const releaseParts = (version) => version.split(".").map(Number);

const beforeRelease = (version, floor) => {
  const actual = releaseParts(version),
    minimum = releaseParts(floor);
  for (let i = 0; i < 3; i++) {
    if (actual[i] !== minimum[i]) return actual[i] < minimum[i];
  }

  return false;
};

const lintFailure = (lint) => {
  const excerpt = (lint.stderr ?? "").slice(0, 300);
  if (lint.code === 2 && /does not match snapshot format/iu.test(excerpt))
    return `Foreman rejected the generated snapshot: ${excerpt}`;

  return `Foreman lint input/runtime failure (exit ${lint.code}): ${excerpt}`;
};

const reportedVersion = (stdout) => {
  try {
    const value = JSON.parse(stdout);

    return value && typeof value === "object" && !Array.isArray(value)
      ? value
      : null;
  } catch {
    return null;
  }
};

export async function probeForeman(binary, run = runFile) {
  const probe = await run(binary, ["--version", "--json"]);
  if (probe.error || probe.code !== 0)
    return {
      status: "missing",
      message:
        probe.error?.code === "ENOENT"
          ? "Foreman executable missing"
          : (probe.error?.message ??
            `Foreman version probe exited ${probe.code}`),
    };
  const { version, contract, snapshotFormats } =
    reportedVersion(probe.stdout) ?? {};
  if (
    typeof version !== "string" ||
    !/^\d+\.\d+\.\d+$/u.test(version) ||
    !Number.isSafeInteger(contract)
  )
    return {
      status: "incompatible",
      message: "Foreman version output is unparseable",
    };
  const snapshot_format = TESTED_SNAPSHOT_FORMAT;

  const incompatible = (message) => ({
    status: "incompatible",
    version,
    contract,
    snapshot_format,
    message,
  });

  if (contract !== TESTED_CONTRACT)
    return incompatible(`Foreman contract ${contract} is incompatible`);
  if (
    !Array.isArray(snapshotFormats) ||
    !snapshotFormats.every(Number.isSafeInteger)
  )
    return incompatible(
      `Foreman ${version} reports an unusable snapshotFormats field`,
    );
  if (!snapshotFormats.includes(TESTED_SNAPSHOT_FORMAT))
    return incompatible(
      `Foreman ${version} reads snapshot formats ${snapshotFormats.length ? snapshotFormats.join(", ") : "none"}; adapter writes ${TESTED_SNAPSHOT_FORMAT}`,
    );
  if (beforeRelease(version, MIN_FOREMAN))
    return incompatible(
      `Foreman ${version} is too old; the publisher requires Foreman ${MIN_FOREMAN} or later`,
    );

  return { status: "ok", version, contract, snapshot_format };
}

export function runFile(binary, args, options = {}) {
  const { input, ...execOptions } = options;

  return new Promise((resolve) => {
    let inputError;
    const child = execFile(
      binary,
      args,
      { shell: false, timeout: 60_000, maxBuffer: 1024 * 1024, ...execOptions },
      (error, stdout, stderr) =>
        resolve({
          code: error?.code ?? (error || inputError ? 2 : 0),
          signal: error?.signal,
          stdout,
          stderr,
          error: error ?? inputError,
        }),
    );
    if (input !== undefined) {
      child.stdin.on("error", (error) => {
        inputError = error;
      });
      child.stdin.end(input);
    }
  });
}

export async function lintProjection(
  binary,
  manifest,
  snapshot,
  projection,
  run = runFile,
  liveBase = null,
) {
  const probe = await probeForeman(binary, run);
  if (probe.status !== "ok") return probe;
  const { version, contract, snapshot_format } = probe;
  const dir = await mkdtemp(join(tmpdir(), "publish-backlog-"));
  try {
    const files = toForeman(manifest, snapshot, projection, liveBase);
    const snapshotFile = join(dir, "snapshot.json"),
      configFile = join(dir, liveBase ? "foreman.yml" : "foreman.json");
    await Promise.all([
      writeFile(snapshotFile, JSON.stringify(files.snapshot)),
      writeFile(
        configFile,
        liveBase ? liveBase.config : JSON.stringify(files.config),
      ),
    ]);
    const lint = await run(
      binary,
      ["lint", "--snapshot", snapshotFile, "--config", configFile, "--json"],
      liveBase ? { maxBuffer: 16 * 1024 * 1024 } : {},
    );
    if (lint.error && typeof lint.code !== "number")
      return {
        status: "incompatible",
        version,
        contract,
        snapshot_format,
        message:
          lint.error.code === "ETIMEDOUT"
            ? "Foreman lint timed out"
            : lint.error.code === "ERR_CHILD_PROCESS_STDIO_MAXBUFFER"
              ? `Foreman output exceeded ${liveBase ? 16 : 1} MiB`
              : lint.error.message,
      };
    if (lint.signal || lint.error?.killed)
      return {
        status: "incompatible",
        version,
        contract,
        snapshot_format,
        message: "Foreman lint timed out or was terminated",
      };
    if (lint.code === 2)
      return {
        status: "incompatible",
        version,
        contract,
        snapshot_format,
        message: lintFailure(lint),
      };
    let parsed;
    try {
      parsed = JSON.parse(lint.stdout);
    } catch {
      return {
        status: "incompatible",
        version,
        contract,
        snapshot_format,
        message: `Foreman lint returned unusable JSON (exit ${lint.code}): ${(lint.stderr ?? "").slice(0, 300)}`,
      };
    }
    if (!Array.isArray(parsed.findings) || ![0, 1].includes(lint.code))
      return {
        status: "incompatible",
        version,
        contract,
        snapshot_format,
        message: lintFailure(lint),
      };

    return {
      status: lint.code === 1 ? "errors" : "ok",
      version,
      contract,
      snapshot_format,
      findings: parsed.findings,
    };
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
