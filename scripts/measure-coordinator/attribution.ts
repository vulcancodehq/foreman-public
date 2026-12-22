import {
  issueNumbers,
  issuesInText,
  referencePath,
  shellSignals,
  type CommandSignals,
  type Signals,
} from "./commands.ts";
import {
  isObject,
  objects,
  string,
  type ApiCall,
  type JsonObject,
  type RecordLine,
} from "./transcript.ts";

const namedTools = new Set(
  "Agent Bash Edit ExitPlanMode Glob Grep MultiEdit NotebookEdit Read Task TaskOutput TaskStop TodoWrite WebFetch WebSearch Write".split(
    " ",
  ),
);
const supervisionEvent =
  /\b(?:health_changed|rate_limit_alert|host_pressure_changed|verify_merged_pr)\b/;
const supervisionCommands = new Set([
  "foreman events",
  "foreman reconcile",
  "TaskOutput",
]);

export interface ToolActivity extends CommandSignals {
  line: number;
}

export interface CallActivity extends Signals {
  call: ApiCall;
  references: string[];
}

interface RefinementResult {
  issues: number[];
  complete: boolean;
}

export interface Arrival extends Signals {
  line: number;
  bytes: number;
  unrelated: boolean;
  results: (ToolActivity | undefined)[];
  refinement: RefinementResult[];
}

function unique<T>(values: Iterable<T>): T[] {
  return [...new Set(values)];
}

function collectTools(content: JsonObject[]): JsonObject[] {
  const tools: JsonObject[] = [];
  const named = new Map<string, number>();
  for (const block of content) {
    if (block.type !== "tool_use") continue;
    const id = string(block.id);
    const previous = id ? named.get(id) : undefined;
    if (previous === undefined) {
      if (id) named.set(id, tools.length);
      tools.push(block);
    } else {
      const earlier = tools[previous];
      const input = {
        ...(isObject(earlier?.input) ? earlier.input : {}),
        ...(isObject(block.input) ? block.input : {}),
      };
      tools[previous] = { ...earlier, ...block, input };
    }
  }

  return tools;
}

function toolIssues(name: string, input: JsonObject): number[] {
  const fields = [input.file_path, input.path, input.pattern];
  if (name === "Agent" || name === "Task")
    fields.push(input.description, input.prompt);

  return issueNumbers(
    fields.flatMap((value) => issuesInText(string(value) ?? "")),
  );
}

function measureTool(
  block: JsonObject,
  cwd: string | undefined,
): CommandSignals {
  const name = string(block.name) ?? "Tool";
  const input = isObject(block.input) ? block.input : {};
  const command = string(input.command);
  if (name === "Bash" && command) return shellSignals(command, cwd);
  const reference =
    name === "Read"
      ? referencePath(string(input.file_path) ?? "", cwd)
      : undefined;

  return {
    commands: [namedTools.has(name) ? name : "Tool"],
    issues: toolIssues(name, input),
    references: reference ? [reference] : [],
  };
}

export function callActivity(calls: ApiCall[]): {
  calls: CallActivity[];
  tools: Map<string, ToolActivity>;
} {
  const tools = new Map<string, ToolActivity>();
  const activity = calls.map((call) => {
    const blocks = collectTools(call.content).map((block) => {
      const result = measureTool(block, call.cwd);
      const id = string(block.id);
      if (id && !tools.has(id)) tools.set(id, { ...result, line: call.line });

      return result;
    });

    return {
      call,
      commands: unique(blocks.flatMap((block) => block.commands)),
      issues: issueNumbers(blocks.flatMap((block) => block.issues)),
      references: blocks.flatMap((block) => block.references),
    };
  });

  return { calls: activity, tools };
}

function textContent(value: unknown): string {
  return (
    string(value) ??
    objects(value)
      .map((block) => string(block.text) ?? "")
      .join("\n")
  );
}

function refinementResult(
  block: JsonObject,
  tool: ToolActivity | undefined,
): RefinementResult[] {
  if (
    block.is_error === true ||
    !tool?.commands.includes("foreman refine --next")
  )
    return [];
  let result: unknown;
  try {
    result = JSON.parse(textContent(block.content));
  } catch {
    return [];
  }
  if (!isObject(result) || typeof result.complete !== "boolean") return [];
  const candidates: unknown[] = Array.isArray(result.candidates)
    ? result.candidates
    : [];
  const next = objects(result.next).map((entry) => entry.issue);

  return [
    {
      complete: result.complete,
      issues: issueNumbers([...candidates, ...next]),
    },
  ];
}

function notification(data: JsonObject): boolean {
  return (
    (string(data.type) ?? "").includes("notification") ||
    (string(data.subtype) ?? "").includes("notification")
  );
}

function payload(data: JsonObject): string {
  if (data.type === "user" && isObject(data.message))
    return textContent(data.message.content);
  try {
    return JSON.stringify(data);
  } catch {
    return "";
  }
}

function isArrival(data: JsonObject): boolean {
  return (
    data.type === "user" ||
    data.type === "queue-operation" ||
    data.type === "attachment" ||
    notification(data) ||
    (isObject(data.data) && notification(data.data))
  );
}

function reportsSupervision(
  block: JsonObject,
  tool: ToolActivity | undefined,
): boolean {
  return (
    tool?.commands.some((command) => supervisionCommands.has(command)) ===
      true && supervisionEvent.test(textContent(block.content))
  );
}

export function arrivals(
  records: RecordLine[],
  tools: Map<string, ToolActivity>,
): Arrival[] {
  return records
    .filter(({ data }) => isArrival(data))
    .map(({ data, line, bytes }) => {
      const content =
        data.type === "user" && isObject(data.message)
          ? objects(data.message.content)
          : [];
      const resultBlocks = content.filter(
        (block) => block.type === "tool_result",
      );
      const results = resultBlocks.map((block) =>
        tools.get(string(block.tool_use_id) ?? ""),
      );
      const text = payload(data);

      return {
        line,
        bytes,
        unrelated:
          supervisionEvent.test(text) ||
          resultBlocks.some((block, index) =>
            reportsSupervision(block, results[index]),
          ),
        issues: issueNumbers([
          ...issuesInText(text),
          ...results.flatMap((tool) => tool?.issues ?? []),
        ]),
        commands: unique(results.flatMap((tool) => tool?.commands ?? [])),
        results,
        refinement: resultBlocks.flatMap((block, index) =>
          refinementResult(block, results[index]),
        ),
      };
    });
}
