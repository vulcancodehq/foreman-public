/** Checks the JSON output of the installed CLI against the Format 2 schemas of this checkout. */
import { readFileSync, readdirSync } from "node:fs";
import { join, resolve } from "node:path";
import { Ajv2020, type ValidateFunction } from "ajv/dist/2020.js";
import formats from "ajv-formats";
import { jsonRecord } from "../../distribution/json.ts";
import type { Fields } from "../../packaging/json-fields.ts";
import { PublicFailure, recordDiagnostic } from "./failure.ts";

const SCHEMAS = resolve(import.meta.dirname, "../../../contract/schema");
const RESULTS = "urn:foreman:output:2:command-results";

/** The `$defs` entry that describes the output of each command. */
export const COMMAND_SCHEMAS: ReadonlyMap<string, string> = new Map([
  ["status", "v2-status"],
  ["plan", "plan"],
  ["launch", "v2-launch"],
  ["lanes", "v2-lanes"],
  ["roles show", "v2-roles-show"],
  ["roles set", "v2-roles-set"],
  ["roles unset", "v2-roles-unset"],
  ["capacity-clear", "capacity-clear"],
  ["verify", "verify"],
  ["rearm", "rearm"],
  ["disarm", "disarm"],
  ["resume", "resume"],
  ["retire", "retire"],
  ["authority check", "v2-authority-check"],
  ["authority show", "v2-authority-show"],
  ["reconcile", "v2-reconcile"],
]);

const GROUPS = new Set(["authority", "roles", "telemetry"]);
const VALUE_FLAGS = new Set(["--socket", "--timeout-ms"]);

/** Names the subcommand of a `foreman` command line, or its first flag when it has none. */
export function commandKey(args: readonly string[]): string {
  const words = args.filter(
    (arg, index) =>
      !arg.startsWith("-") && !VALUE_FLAGS.has(args[index - 1] ?? ""),
  );
  const [command = args[0] ?? "", subcommand] = words;

  return GROUPS.has(command) && subcommand !== undefined
    ? `${command} ${subcommand}`
    : command;
}

export class SchemaViolation extends PublicFailure {}

/** Turns a failed poll into null, but lets a schema violation end the poll. */
export function nullUnlessViolation(error: unknown): null {
  if (error instanceof SchemaViolation) throw error;

  return null;
}

function loadSchemas(): Ajv2020 {
  const ajv = new Ajv2020({ allErrors: true, strict: false });
  formats.default(ajv);
  ajv.addFormat("timestamp", (value) => !Number.isNaN(Date.parse(value)));
  for (const name of readdirSync(SCHEMAS).filter((file) =>
    file.endsWith(".schema.json"),
  ))
    ajv.addSchema(
      jsonRecord(JSON.parse(readFileSync(join(SCHEMAS, name), "utf8"))),
    );

  return ajv;
}

export class SchemaGuard {
  /** The commands that ran without a schema. */
  readonly unmapped = new Set<string>();
  #schemas: Ajv2020 | undefined;

  validator(definition: string): ValidateFunction {
    this.#schemas ??= loadSchemas();
    const found = this.#schemas.getSchema(`${RESULTS}#/$defs/${definition}`);
    if (!found)
      throw new PublicFailure(`The contract defines no ${definition} output`);

    return found;
  }

  /** Parses the output of a command that succeeded, and refuses it if it breaks its schema. */
  parse(args: readonly string[], stdout: string): Fields {
    const command = commandKey(args);
    const definition = COMMAND_SCHEMAS.get(command);
    if (definition === undefined) {
      if (!this.unmapped.has(command))
        recordDiagnostic("command without an output schema", command);
      this.unmapped.add(command);

      return jsonRecord(JSON.parse(stdout));
    }
    const subject = `foreman ${command} breaks #/$defs/${definition}`;
    let output: unknown;
    try {
      output = JSON.parse(stdout);
    } catch {
      throw new SchemaViolation(`${subject} at JSON syntax`);
    }
    const validate = this.validator(definition);
    if (validate(output)) return jsonRecord(output);
    const { errors } = validate;
    recordDiagnostic(subject, errors);
    const rules = new Set(errors?.map(({ schemaPath }) => schemaPath));
    throw new SchemaViolation(
      `${subject} at ${[...rules].slice(0, 3).join(", ")}`,
    );
  }
}

export const hostGuard = new SchemaGuard();
