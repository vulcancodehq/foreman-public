import { segmentCommand } from "./commands.ts";
import { parseShell, type Pipeline, type ShellSegment } from "./shell.ts";
import { isObject } from "./transcript.ts";

export interface RefinementResult {
  issues: unknown[];
  complete: boolean;
}

interface View {
  stages: ShellSegment[];
  before: boolean;
  after: boolean;
}

interface Projection {
  kind: "scalars" | "objects" | "opaque";
  issues: boolean;
  complete: boolean;
  single: boolean;
}

export type NextOutput = Projection & Pick<View, "before" | "after">;

const quietCommands = new Set(
  ". : [ [[ case cd chmod cp done esac export false fi find for git ls mkdir mv pwd rm set sleep source test touch true unset wait }".split(
    " ",
  ),
);
const passThrough = new Set(
  "cat column echo grep head paste printf sort tail tee tr uniq xargs".split(
    " ",
  ),
);

function printsNothingRelevant(pipeline: Pipeline): boolean {
  const last = pipeline.at(-1);
  if (!last || last.outputs.length) return true;
  if (last.group.length) return last.group.every(printsNothingRelevant);
  const { executable } = segmentCommand(last);

  return executable === undefined || quietCommands.has(executable);
}

function capturedNames(pipeline: Pipeline, segment: ShellSegment): string[] {
  const { executable } = segmentCommand(segment);
  const variables =
    executable === undefined || executable === "export"
      ? segment.words.flatMap((word) => {
          const name = /^([A-Za-z_]\w*)=/.exec(word)?.[1];

          return name ? [`$${name}`, `\${${name}}`] : [];
        })
      : [];
  const tees = pipeline.flatMap((stage) => {
    const command = segmentCommand(stage);

    return command.executable === "tee"
      ? command.args.filter((arg) => !arg.startsWith("-"))
      : [];
  });

  return [...variables, ...tees, ...(pipeline.at(-1)?.outputs ?? [])];
}

function reads(segment: ShellSegment, name: string): boolean {
  const operands = [...segment.words, ...segment.inputs];
  if (!name.startsWith("$")) return operands.includes(name);

  return operands.some((word) => {
    const index = word.indexOf(name);

    return index >= 0 && !/^\w/.test(word.slice(index + name.length));
  });
}

function origins(
  segment: ShellSegment,
  captured: { name: string; stages: ShellSegment[] }[],
): View[] {
  const own = segmentCommand(segment).command === "foreman refine --next";
  const direct = { before: false, after: false };

  return [
    ...(own ? [{ ...direct, stages: [] }] : []),
    ...views(segment.group),
    ...views(segment.substitutions).map((view) => ({
      ...view,
      stages: [...view.stages, segment],
    })),
    ...captured
      .filter(({ name }) => reads(segment, name))
      .slice(0, 1)
      .map(({ stages }) => ({ ...direct, stages: [...stages, segment] })),
  ];
}

function views(pipelines: Pipeline[]): View[] {
  const captured: { name: string; stages: ShellSegment[] }[] = [];
  const quiet = pipelines.map(printsNothingRelevant);

  return pipelines.flatMap((pipeline, index) =>
    pipeline.flatMap((segment, position) =>
      origins(segment, captured).flatMap((origin) => {
        const stages = [...origin.stages, ...pipeline.slice(position + 1)];
        for (const name of capturedNames(pipeline, segment))
          captured.unshift({ name, stages });
        if (quiet[index]) return [];

        return [
          {
            stages,
            before: origin.before || quiet.slice(0, index).includes(false),
            after: origin.after || quiet.slice(index + 1).includes(false),
          },
        ];
      }),
    ),
  );
}

const jqOperands = new Map([
  ["--arg", 2],
  ["--argjson", 2],
  ["--slurpfile", 2],
  ["--rawfile", 2],
  ["--indent", 1],
]);

function jqProgram(args: string[]): string | undefined {
  for (let index = 0; index < args.length; index++) {
    const arg = args[index] ?? "";
    if (/^(?:-\w*f|--from-file)/.test(arg)) return;
    if (!arg.startsWith("-")) return arg;
    index += jqOperands.get(arg) ?? 0;
  }

  return ".";
}

function stageProgram(stage: ShellSegment): string | undefined {
  const { executable, args } = segmentCommand(stage);
  if (executable === "jq") return jqProgram(args);
  if (executable === undefined) return ".";
  const counts =
    (executable === "grep" || executable === "uniq") &&
    args.some((arg) => /^-[a-zA-Z]*c|^--count/.test(arg));

  return passThrough.has(executable) && !counts ? "." : undefined;
}

const scalarProgram =
  /^(?:\s|\.(?:next|issue|candidates|complete|count|reasons?|repo|disposition|draft_path)\b|\[-?\d*(?::-?\d*)?\]|[[\]?|(),.]|\/\/\s*(?:empty|null|false)\b|@[ct]sv\b|(?:map|first|last|limit\(\d+;|tostring|sort|unique|length|flatten)(?![\w])|join\(\)|"[#\s,:]*\\\(\.issue\)[#\s,:]*")*$/;

function simplifyProgram(program: string): string {
  return program
    .replace(/\bselect\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)/g, ".")
    .replace(/\bjoin\("[^"\\]*"\)/g, "join()");
}

function printsOneValue(program: string): boolean {
  let rest = program.replace(/"[^"]*"/g, "").replace(/\[\]/g, "*");
  for (let previous = ""; previous !== rest;) {
    previous = rest;
    rest = rest.replace(/\[[^[\]]*\]|\bmap\([^()]*\)/g, "");
  }

  return !/[*,]|\blimit\b/.test(rest);
}

function projection(stages: ShellSegment[]): Projection {
  const programs = stages.map(stageProgram);
  const program = simplifyProgram(programs.join("|"));
  const opaque = programs.includes(undefined);
  const scalars =
    !opaque &&
    scalarProgram.test(program) &&
    /\.(?:issue|candidates|complete|count)\b|\blength\b/.test(program);

  const structured = opaque ? "opaque" : "objects";

  return {
    kind: scalars ? "scalars" : structured,
    issues:
      /\.(?:issue|candidates)\b/.test(program) &&
      !/\blength\b|\.count\b/.test(program),
    complete: /\.complete\b/.test(program),
    single: scalars && printsOneValue(program),
  };
}

export function nextOutputs(command: string): NextOutput[] {
  return views(parseShell(command)).map(({ stages, before, after }) => ({
    ...projection(stages),
    before,
    after,
  }));
}

function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

type Item = { value: unknown } | { text: string };

function bracketDepth(line: string): number {
  const brackets = line.replace(/"(?:\\.|[^"\\])*"/g, "");

  return (
    (brackets.match(/[[{]/g)?.length ?? 0) -
    (brackets.match(/[\]}]/g)?.length ?? 0)
  );
}

function documentEnd(lines: string[], start: number): number {
  let depth = 0;
  for (let end = start; end < lines.length; end++) {
    depth += bracketDepth(lines[end] ?? "");
    if (depth <= 0) return end;
  }

  return lines.length;
}

function outputItems(text: string): Item[] {
  const lines = text.split("\n");
  const items: Item[] = [];
  let truncated = false;
  let start = 0;
  while (start < lines.length) {
    const first = lines[start] ?? "";
    const opens: boolean = !truncated && /^\s*[[{]/.test(first);
    const end: number = opens ? documentEnd(lines, start) : start;
    truncated ||= end === lines.length;
    const value = parseJson(lines.slice(start, end + 1).join("\n"));
    if (value !== undefined) items.push({ value });
    else if (first.trim()) items.push({ text: first });
    start = (value === undefined ? start : end) + 1;
  }

  return items;
}

function listedIssues(value: unknown): unknown[] {
  if (Array.isArray(value))
    return value.map((entry: unknown) =>
      isObject(entry) ? entry.issue : entry,
    );
  if (!isObject(value)) return [];

  return [
    value.issue,
    ...[value.candidates, value.next, value.issues].flatMap((list) =>
      Array.isArray(list) ? listedIssues(list) : [],
    ),
  ];
}

interface Fit extends RefinementResult {
  shape: string;
}

function scalarFit(value: unknown, output: NextOutput): Fit | undefined {
  const leaves: unknown[] = Array.isArray(value)
    ? value.flat(Infinity)
    : [value];
  if (leaves.some(isObject)) return;
  const issues = output.issues
    ? leaves.filter((leaf) => typeof leaf !== "boolean" && leaf !== null)
    : [];
  const complete = output.complete && leaves.includes(true);
  const booleans =
    output.complete && leaves.some((leaf) => typeof leaf === "boolean");
  if (!issues.length && !booleans && !Array.isArray(value)) return;

  return { shape: "scalar", issues, complete };
}

function objectFit(value: unknown, output: NextOutput): Fit | undefined {
  const entries: unknown[] = Array.isArray(value) ? value : [value];
  if (!entries.every(isObject)) {
    if (output.kind !== "opaque" || !Array.isArray(value)) return;

    return { shape: "array", issues: value, complete: false };
  }
  const issues = listedIssues(value).filter((issue) => issue !== undefined);
  const complete = isObject(value) && value.complete;
  if (!issues.length && typeof complete !== "boolean") return;
  const shape = entries.some((item) => "disposition" in item)
    ? "entry"
    : "object";

  return {
    shape: typeof complete === "boolean" ? "result" : shape,
    issues,
    complete: complete === true,
  };
}

function textFit(text: string, output: NextOutput): Fit | undefined {
  const row = /^\W*([1-9]\d*)\W+(?:redraft|refresh|adopt)\b/.exec(text);
  if (row) return { shape: "row", issues: [row[1]], complete: false };
  if (output.kind === "scalars")
    return output.issues &&
      /^[\s,#:"]*\d+(?:[\s,#:"]+\d+)*[\s,#:"]*$/.test(text)
      ? {
          shape: "scalar",
          issues: text.match(/\d+/g) ?? [],
          complete: false,
        }
      : undefined;
  if (/^complete: (?!false\b)/.test(text))
    return { shape: "row", issues: [], complete: true };

  return;
}

function fit(item: Item, output: NextOutput): Fit | undefined {
  if ("text" in item) return textFit(item.text, output);

  return output.kind === "scalars"
    ? scalarFit(item.value, output)
    : objectFit(item.value, output);
}

function truncatedResult(text: string): RefinementResult {
  const issues = text.matchAll(
    /"issue":\s*([1-9]\d*)\b|\bdrafts\/([1-9]\d*)\.md\b/g,
  );

  return {
    issues: [...issues].map((found) => found[1] ?? found[2]),
    complete: /"complete":\s*true\b/.test(text),
  };
}

function runs(fits: (Fit | undefined)[]): { start: number; items: Fit[] }[] {
  const found: { start: number; items: Fit[] }[] = [];
  fits.forEach((item, index) => {
    const previous = fits[index - 1];
    if (!item) return;
    const run = found.at(-1);
    if (run && previous?.shape === item.shape) run.items.push(item);
    else found.push({ start: index, items: [item] });
  });

  return found;
}

function pickOwn<T>(found: T[], { before, after }: NextOutput): T | undefined {
  if (found.length < 2 || !before) return found[0];

  return after ? undefined : found.at(-1);
}

function sharedOutput(
  fits: (Fit | undefined)[],
  output: NextOutput,
): RefinementResult[] {
  const present = fits.filter((item) => item !== undefined);
  const results = present.filter(({ shape }) => shape === "result");
  if (results.length) return results;
  if (output.single) {
    const own = pickOwn(present, output);

    return own ? [own] : [];
  }
  const own = pickOwn(runs(fits), output);
  if (!own) return [];
  const separate =
    (!output.before || own.start > 0) &&
    (!output.after || own.start + own.items.length < fits.length);

  return separate ? own.items : [];
}

export function refinementResults(
  text: string,
  outputs: NextOutput[],
): RefinementResult[] {
  if (!outputs.length) return [];
  const items = outputItems(text);

  return outputs.flatMap((output) => {
    const fits = items.map((item) => fit(item, output));
    if (output.before || output.after) return sharedOutput(fits, output);
    const present = fits.filter((item) => item !== undefined);
    if (present.length || output.kind === "scalars") return present;

    return [truncatedResult(text)];
  });
}
