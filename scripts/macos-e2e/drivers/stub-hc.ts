/** Stands in for the `hc` that `foreman-pane-bridge` runs. It keeps its terminals in a directory. */
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import * as fs from "node:fs";
import { join } from "node:path";
import { parseArgs } from "node:util";

export interface HcTerminal {
  address: string;
  parent: string | null;
  name: string | null;
  labels: Record<string, string>;
  pid: number;
}

class HcError extends Error {}

const flag = { type: "boolean" } as const;
const word = { type: "string" } as const;
const PLACE = { parent: word, "no-parent": flag, name: word } as const;
const MODE = { bg: flag, "no-notify": flag, "outlive-parent": flag } as const;
const label = { type: "string", multiple: true } as const;
const OPTIONS = { json: flag, all: flag, label, ...PLACE, ...MODE } as const;
const DETACHED = ["json", "bg", "no-notify", "outlive-parent"];

function parse(
  args: string[],
  required: readonly string[],
  { optional = [], words = 0 }: { optional?: string[]; words?: number } = {},
) {
  const parsed = parseArgs({ args, options: OPTIONS, allowPositionals: true });
  const given = Object.keys(parsed.values);
  if (
    parsed.positionals.length !== words ||
    !required.every((name) => given.includes(name)) ||
    !given.every((name) => [...required, ...optional].includes(name))
  )
    throw new HcError("usage");

  return parsed;
}

const terminalFile = (dir: string, address: string, kind = "json") =>
  join(dir, "terminals", `${address}.${kind}`);

const isTerminal = (entry: unknown): entry is HcTerminal =>
  typeof entry === "object" && entry !== null && "address" in entry;

export const readTerminals = (dir: string): HcTerminal[] =>
  fs
    .readdirSync(join(dir, "terminals"))
    .filter((name) => name.endsWith(".json"))
    .map((name): unknown =>
      JSON.parse(fs.readFileSync(join(dir, "terminals", name), "utf8")),
    )
    .filter(isTerminal);

export const readScreen = (dir: string, { address }: HcTerminal): string =>
  fs.readFileSync(terminalFile(dir, address, "screen"), "utf8");

function isLive({ pid }: HcTerminal): boolean {
  try {
    return process.kill(pid, 0);
  } catch {
    return false;
  }
}

const labelsOf = (pairs: readonly string[] = []): Record<string, string> =>
  Object.fromEntries(
    pairs.map((pair) => {
      const at = pair.indexOf("=");
      if (at < 1) throw new HcError("usage");

      return [pair.slice(0, at), pair.slice(at + 1)];
    }),
  );

function list(dir: string, args: string[]) {
  const { values } = parse(args, ["json"], { optional: ["all", "label"] });
  const wanted = Object.entries(labelsOf(values.label));
  const found = readTerminals(dir).filter(
    (terminal) =>
      (values.all === true || isLive(terminal)) &&
      wanted.every(([key, text]) => terminal.labels[key] === text),
  );

  return { terminals: found.map(({ address }) => ({ address })) };
}

function named(dir: string, args: string[], required: string[]): HcTerminal {
  const [address] = parse(args, required, { words: 1 }).positionals;
  const found = readTerminals(dir).find((entry) => entry.address === address);
  if (!found) throw new HcError("not_found");

  return found;
}

function get(dir: string, args: string[]) {
  const terminal = named(dir, args, ["json"]);

  return { ...terminal, state: isLive(terminal) ? "live" : "finished" };
}

function start(dir: string, args: string[]) {
  const split = args.indexOf("--");
  const optional = ["parent", "no-parent", "name", "label"];
  const { values } = parse(args.slice(0, split), DETACHED, { optional });
  const { parent = null, name = null } = values;
  const [program = "", ...rest] = args.slice(split + 1);
  const hasPlace = (parent === null) === (values["no-parent"] === true);
  if (split < 0 || !hasPlace || !program) throw new HcError("usage");
  const labels = labelsOf(values.label);
  const address = `t${randomUUID().slice(0, 8)}`;
  const screen = fs.openSync(terminalFile(dir, address, "screen"), "wx");
  const child = spawn(program, rest, {
    detached: true,
    stdio: ["ignore", screen, "ignore"],
  });
  fs.closeSync(screen);
  child.on("error", () => {});
  child.unref();
  const { pid } = child;
  if (pid === undefined) throw new HcError("spawn_failed");
  const terminal: HcTerminal = { address, parent, name, labels, pid };
  const staged = join(dir, `${address}.tmp`);
  fs.writeFileSync(staged, JSON.stringify(terminal));
  fs.renameSync(staged, terminalFile(dir, address));

  return { address };
}

const end = (verb: "kill" | "rm") => (dir: string, args: string[]) => {
  const terminal = named(dir, args, []);
  const live = isLive(terminal);
  if (verb === "rm" && live) throw new HcError("still_running");
  if (verb === "rm") fs.rmSync(terminalFile(dir, terminal.address));
  else if (live) process.kill(terminal.pid, "SIGTERM");

  return {};
};

const [kill, rm] = [end("kill"), end("rm")];
const VERBS = new Map(Object.entries({ ls: list, get, run: start, kill, rm }));

export function reply(dir: string, [verb = "", ...args]: readonly string[]) {
  let error: { kind: string; message: string } | null = null;
  let output: object = {};
  try {
    const answer = VERBS.get(verb);
    if (!answer) throw new HcError("usage");
    output = answer(dir, args);
  } catch (cause) {
    const kind = cause instanceof HcError ? cause.message : "usage";
    error = { kind, message: String(cause) };
  }
  const call = `${JSON.stringify({ args: [verb, ...args], error })}\n`;
  fs.appendFileSync(join(dir, "calls.jsonl"), call);

  return { error, output };
}

if (import.meta.main) {
  const { FOREMAN_E2E_HC_DIR: dir } = process.env;
  if (!dir) throw new Error("FOREMAN_E2E_HC_DIR is not set");
  const { error, output } = reply(dir, process.argv.slice(2));
  if (error) console.error(JSON.stringify({ error }));
  else console.log(JSON.stringify(output));
  process.exitCode = error ? 2 : 0;
}
