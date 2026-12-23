/** Models the part of Claude's plugin CLI that `foreman upgrade` uses, backed by a state file. */
import { mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

const MARKETPLACE = "vulcancode-local";
const PLUGIN = `pair@${MARKETPLACE}`;

interface State {
  marketplace?: string;
  plugin?: string;
}

const directory = join(homedir(), ".claude");
const stateFile = join(directory, "foreman-e2e-plugins.json");

function readState(): State {
  let raw: string;
  try {
    raw = readFileSync(stateFile, "utf8");
  } catch {
    return {};
  }
  const state: unknown = JSON.parse(raw);

  const read = (key: string) => {
    const value: unknown =
      typeof state === "object" && state !== null
        ? Reflect.get(state, key)
        : undefined;

    return typeof value === "string" ? { [key]: value } : {};
  };

  return { ...read("marketplace"), ...read("plugin") };
}

function writeState(state: State): void {
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  writeFileSync(stateFile, JSON.stringify(state), { mode: 0o600 });
}

const COMMANDS: Readonly<
  Record<string, (state: State, argument: string) => State | object[]>
> = {
  "plugin list": ({ plugin }) =>
    plugin === undefined
      ? []
      : [{ id: PLUGIN, enabled: true, installPath: plugin }],
  "plugin marketplace list": ({ marketplace }) =>
    marketplace === undefined
      ? []
      : [{ name: MARKETPLACE, installLocation: marketplace }],
  "plugin marketplace add": (state, path) => ({
    ...state,
    marketplace: realpathSync(path),
  }),
  "plugin marketplace remove": ({ plugin }) => ({ plugin }),
  "plugin install": ({ marketplace }) => {
    if (marketplace === undefined) throw new Error("No marketplace is added");

    return { marketplace, plugin: join(marketplace, "plugins/pair") };
  },
  "plugin uninstall": ({ marketplace }) => ({ marketplace }),
};

export function claudePlugins(argv: readonly string[]): void {
  const words = argv[1] === "marketplace" ? 3 : 2;
  const command = COMMANDS[argv.slice(0, words).join(" ")];
  if (!command) throw new Error("Unsupported claude plugin command");
  const result = command(readState(), argv[words] ?? "");
  if (Array.isArray(result)) console.log(JSON.stringify(result));
  else writeState(result);
}
