import { spawn } from "node:child_process";
import { globSync, readFileSync } from "node:fs";
import type { EventEmitter } from "node:events";
import { tap } from "node:test/reporters";
import type { TestEvent } from "node:test/reporters";
import { fileURLToPath } from "node:url";

const reporter = fileURLToPath(import.meta.url);
const graceMs = 1000;
type Child = EventEmitter & { pid?: number };
type Dependencies = {
  spawn: (
    executable: string,
    args: string[],
    options: {
      detached: boolean;
      stdio: ["inherit", "inherit", "inherit", "ipc"];
    },
  ) => Child;
  kill: (pid: number, signal: NodeJS.Signals) => void;
  schedule: (fn: () => void, ms: number) => void;
};

export function selectTestFiles(
  args: string[],
  allFiles: string[],
  serialFiles: string[],
): string[] {
  const groups = args.filter((arg) => arg.startsWith("--group="));
  if (!groups.length) return args;
  if (
    groups.length !== 1 ||
    !["--group=shared", "--group=serial"].includes(groups[0]!)
  )
    throw new Error("expected one --group=shared or --group=serial");
  const serial = groups[0] === "--group=serial";
  const excluded = args
    .filter((arg) => arg.startsWith("--exclude="))
    .map((arg) => arg.slice("--exclude=".length));
  const forwarded = args.filter(
    (arg) => !arg.startsWith("--group=") && !arg.startsWith("--exclude="),
  );
  const files = allFiles
    .filter(
      (file) =>
        serialFiles.includes(file) === serial && !excluded.includes(file),
    )
    .sort();
  if (!files.length) throw new Error("test group selects no files");

  return [...forwarded, ...(serial ? ["--test-concurrency=1"] : []), ...files];
}

export async function runTests(
  args: string[],
  deps: Dependencies = {
    spawn,
    kill: process.kill,
    schedule: (fn, ms) => {
      setTimeout(fn, ms);
    },
  },
): Promise<number> {
  const child = deps.spawn(
    process.execPath,
    ["--test", "--test-timeout=120000", `--test-reporter=${reporter}`, ...args],
    {
      detached: true,
      stdio: ["inherit", "inherit", "inherit", "ipc"],
    },
  );

  return new Promise((resolve, reject) => {
    let timedOut = false;

    const signal = (name: NodeJS.Signals) => {
      try {
        deps.kill(-child.pid!, name);
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== "ESRCH") reject(error);
      }
    };

    const interrupt = () => signal("SIGINT");

    const terminate = () => signal("SIGTERM");

    const hangup = () => signal("SIGHUP");

    process.on("SIGHUP", hangup);
    process.on("SIGINT", interrupt);
    process.on("SIGTERM", terminate);
    child.on("message", (message) => {
      if (message?.type !== "test-timeout" || timedOut) return;
      timedOut = true;
      deps.schedule(() => {
        signal("SIGKILL");
        resolve(1);
      }, graceMs);
    });

    const cleanup = () => {
      process.off("SIGHUP", hangup);
      process.off("SIGINT", interrupt);
      process.off("SIGTERM", terminate);
    };

    child.once("error", (error) => {
      cleanup();
      reject(error);
    });
    child.once("close", (code: number | null) => {
      cleanup();
      if (!timedOut) resolve(code ?? 1);
    });
  });
}

export function watchParent(
  parent: EventEmitter & { connected: boolean },
  killGroup: () => void,
) {
  const disconnected = () => {
    parent.off("disconnect", disconnected);
    killGroup();
  };

  parent.once("disconnect", disconnected);
  if (!parent.connected) disconnected();

  return () => parent.off("disconnect", disconnected);
}

export default async function* report(source: AsyncIterable<TestEvent>) {
  // SIGKILL cannot be forwarded; IPC disconnect still reaches the detached runner.
  const cleanup = process.send
    ? watchParent(process, () => process.kill(-process.pid, "SIGKILL"))
    : () => {};

  const slowest: {
    name: string;
    file: string | undefined;
    duration: number;
  }[] = [];

  async function* observe() {
    for await (const event of source) {
      if (
        (event.type === "test:pass" || event.type === "test:fail") &&
        event.data.details.type !== "suite"
      ) {
        const { name, file, details } = event.data;
        slowest.push({
          name:
            "classname" in event.data &&
            typeof event.data.classname === "string"
              ? `${event.data.classname} > ${name}`
              : name,
          file,
          duration: details.duration_ms,
        });
        slowest.sort((a, b) => b.duration - a.duration);
        if (slowest.length > 20) slowest.pop();
      }
      if (
        event.type === "test:complete" &&
        event.data.details.error &&
        "failureType" in event.data.details.error &&
        event.data.details.error.failureType === "testTimeoutFailure"
      ) {
        process.stderr.write(
          `Test timed out: ${JSON.stringify(event.data.name)}: ${event.data.details.error.message}\n`,
        );
        process.send?.({ type: "test-timeout" });
      }
      yield event;
    }
  }

  try {
    yield* tap(observe());
    yield "# Slowest tests (up to 20)\n";
    for (const test of slowest) {
      yield `# ${test.duration} ms ${JSON.stringify(test.file ?? "<unknown file>")} ${JSON.stringify(test.name)}\n`;
    }
  } finally {
    cleanup();
  }
}

if (process.argv[1] === reporter) {
  const args = process.argv.slice(2);
  const selected = args.some((arg) => arg.startsWith("--group="))
    ? selectTestFiles(
        args,
        globSync("test/*.test.ts"),
        JSON.parse(
          readFileSync(
            new URL("../test/support/serial-files.json", import.meta.url),
            "utf8",
          ),
        ),
      )
    : args;
  process.exitCode = await runTests(selected);
}
