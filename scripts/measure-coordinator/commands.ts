import { posix as path } from "node:path";
import { flattenSegments, parseShell, type ShellSegment } from "./shell.ts";

const foremanCommands = new Set(
  "activity alert authority bootstrap capacity capacity-clear ci-profile config context decide design disarm doctor events exec finding founder-approval founder-notice handover hold init issue-intake issue-write lanes launch lint measure notify park-armed ping plan pr-close pr-ready project-sync quota rearm reconcile recovery-prompt refine register relay-gh resume retire roles routes run-diagnostic skills state status stop upgrade verify".split(
    " ",
  ),
);
const foremanSubcommands = new Map([
  [
    "authority",
    new Set(["check", "grant", "readiness", "role", "show", "update"]),
  ],
  [
    "measure",
    new Set(["claim", "import", "open-verification", "refresh", "ticket"]),
  ],
  ["quota", new Set(["list", "set"])],
  ["roles", new Set(["set", "show"])],
  ["skills", new Set(["install", "status"])],
]);
const ghGroups = new Set([
  "issue",
  "pr",
  "repo",
  "run",
  "search",
  "release",
  "workflow",
]);
const ghActions = new Set(
  "checks clone close comment create diff download edit list merge ready reopen rerun status view watch".split(
    " ",
  ),
);
const readCommands = new Set([
  "awk",
  "cat",
  "head",
  "less",
  "nl",
  "sed",
  "tail",
  "wc",
]);
const safeExecutables = new Set(
  "Bash cd chmod cp cut echo env find git grep jq ls mkdir mv node pair pnpm printf pwd rg sort tee tr uniq xargs".split(
    " ",
  ),
);
const issueCommands = new Set(
  "decide design hold issue-intake issue-write launch park-armed refine resume retire stop".split(
    " ",
  ),
);
const foremanValueFlags = new Set(
  "--account --action --add-blocked-by --add-label --add-sub-issue --adopt --apply --arg --attempt-id --author --base-sha --basis --blocked-by --body-file --brief-file --command --count --cwd --decision --destination --duplicate-of --env --existing --expect-revision --file --goal --grace-ms --in-progress --incident --incident-key --issue --label --limit --merged-pr --milestone --not-before --owner --parent --pool --pr --prerequisite-of --priority --profile --question --reason --reland --remove-blocked-by --remove-label --repo --route --set-label --slug --socket --subject --summary --timeout-ms --title --today --tried --type --under --until --written".split(
    " ",
  ),
);
const ghValueFlags = new Set(
  "--add-assignee --add-label --add-project --app --assignee --author --body --body-file --cache --field --header --hostname --input --jq --json --label --limit --mention --method --milestone --raw-field --remove-assignee --remove-label --remove-project --repo --search --state --template --title -F -H -L -R -X -a -b -f -l -m -q -s -t".split(
    " ",
  ),
);
const targetFlags = new Map([
  ["authority", "--subject"],
  ["finding", "--issue"],
  ["founder-approval", "--issue"],
  ["founder-notice", "--issue"],
  ["issue-write", "--prerequisite-of"],
  ["measure", "--issue"],
  ["notify", "--issue"],
]);

export interface Signals {
  commands: string[];
  issues: number[];
}

export interface CommandSignals extends Signals {
  refined: number[];
  references: string[];
}

export function issueNumber(value: unknown): number | undefined {
  const number =
    typeof value === "string" && /^\d+$/.test(value) ? Number(value) : value;

  return typeof number === "number" &&
    Number.isSafeInteger(number) &&
    number > 0
    ? number
    : undefined;
}

export function issueNumbers(values: Iterable<unknown>): number[] {
  const issues = new Set<number>();
  for (const value of values) {
    const number = issueNumber(value);
    if (number !== undefined) issues.add(number);
  }

  return [...issues].sort((a, b) => a - b);
}

const issuePath = /(?:\bdrafts\/|\bbrief-)([1-9]\d*)\.md\b/g;
const issueText =
  /(?:#|\/issues\/|\bissue(?:_number|s)?["']?[:=\s]+)([1-9]\d*)\b/gi;

export function issuesInText(text: string): number[] {
  return issueNumbers(
    [...text.matchAll(issuePath), ...text.matchAll(issueText)].map(
      (match) => match[1],
    ),
  );
}

function argsWithoutOptions(
  args: string[],
  valueFlags: ReadonlySet<string>,
): string[] {
  const values: string[] = [];
  for (let index = 0; index < args.length; index++) {
    const arg = args[index] ?? "";
    if (arg === "--") {
      values.push(...args.slice(index + 1));
      break;
    }
    if (valueFlags.has(arg)) index++;
    else if (!arg.startsWith("-")) values.push(arg);
  }

  return values;
}

function flaggedIssues(
  args: string[],
  targetFlag: string | undefined,
): number[] {
  if (targetFlag === undefined) return [];

  return issueNumbers(
    args.flatMap((arg, index) => {
      const [flag] = arg.split("=", 1);
      if (flag !== targetFlag) return [];
      const value = arg.includes("=")
        ? arg.slice(flag.length + 1)
        : args[index + 1];

      return value?.split(",") ?? [];
    }),
  );
}

function foremanSignal(words: string[]): { command: string; issues: number[] } {
  const [subcommand, repo, ...args] = argsWithoutOptions(
    words,
    foremanValueFlags,
  );
  if (!subcommand || !foremanCommands.has(subcommand))
    return { command: "foreman", issues: [] };
  const delimiter = words.indexOf("--");
  const options = delimiter < 0 ? words : words.slice(0, delimiter);
  if (subcommand === "refine" && options.includes("--next"))
    return { command: "foreman refine --next", issues: [] };
  const nested =
    repo && foremanSubcommands.get(subcommand)?.has(repo) ? ` ${repo}` : "";
  const positional = issueCommands.has(subcommand) ? args : [];

  return {
    command: `foreman ${subcommand}${nested}`,
    issues: issueNumbers([
      ...positional,
      ...flaggedIssues(options, targetFlags.get(subcommand)),
    ]),
  };
}

function ghSignal(words: string[]): { command: string; issues: number[] } {
  const [group, action, selector] = argsWithoutOptions(words, ghValueFlags);
  if (group === "api")
    return { command: "gh api", issues: issuesInText(action ?? "") };
  if (!group || !ghGroups.has(group)) return { command: "gh", issues: [] };
  if (!action || !ghActions.has(action))
    return { command: `gh ${group}`, issues: [] };

  return {
    command: `gh ${group} ${action}`,
    issues:
      group === "issue"
        ? issueNumbers([selector, ...issuesInText(selector ?? "")])
        : [],
  };
}

function shellSignal(
  executable: string,
  args: string[],
): { command: string; issues: number[] } {
  if (executable === "foreman") return foremanSignal(args);
  if (executable === "gh") return ghSignal(args);
  if (safeExecutables.has(executable) || readCommands.has(executable))
    return { command: executable, issues: [] };

  return { command: "Bash", issues: [] };
}

const shellKeywords = new Set(
  "! { do elif else if then time until while".split(" "),
);

function commandWords(words: string[]): string[] {
  const first = words.findIndex(
    (word) => word && !shellKeywords.has(word) && !/^[A-Za-z_]\w*=/.test(word),
  );
  if (first < 0) return [];
  const executable = words[first];
  const rest = words.slice(first + 1);
  if (executable === "command" && rest[0] !== "-v" && rest[0] !== "-V")
    return commandWords(rest);
  if (executable && path.basename(executable) === "env")
    return commandWords(rest);

  return words.slice(first);
}

export function referencePath(
  file: string,
  cwd: string | undefined,
): string | undefined {
  const normalized =
    file.startsWith("/") || !cwd ? path.normalize(file) : path.join(cwd, file);
  const match =
    /(?:^|\/)foreman-coordinator\/(references\/[A-Za-z0-9][A-Za-z0-9_.-]*)$/.exec(
      normalized,
    );

  return match?.[1];
}

function programFlag(arg: string) {
  const flag =
    /^(-[efv])(.*)$/.exec(arg) ??
    /^(--(?:assign|expression|file))(?:=(.*))?$/.exec(arg);
  if (!flag) return;
  const option = flag[1];
  const value = flag[2];
  const isFile = option === "-f" || option === "--file";
  const operand = isFile ? "file" : "ignore";

  return {
    hasProgram: option !== "-v" && option !== "--assign",
    operand: value ? undefined : operand,
    file: isFile ? value : undefined,
  } as const;
}

function programmedReads(args: string[]): string[] {
  const files: string[] = [];
  let hasProgram = false;
  let pending: "file" | "ignore" | undefined;
  for (const arg of args) {
    if (pending) {
      if (pending === "file") files.push(arg);
      pending = undefined;
      continue;
    }
    const option = programFlag(arg);
    if (option) {
      hasProgram ||= option.hasProgram;
      pending = option.operand;
      if (option.file) files.push(option.file);
      continue;
    }
    if (arg.startsWith("-")) continue;
    if (hasProgram) files.push(arg);
    hasProgram = true;
  }

  return files;
}

function readOperands(executable: string, args: string[]): string[] {
  return executable === "sed" || executable === "awk"
    ? programmedReads(args)
    : args.filter((arg) => !arg.startsWith("-"));
}

function segmentReferences(
  executable: string,
  segment: { args: string[]; inputs: string[] },
  cwd: string | undefined,
): string[] {
  if (!readCommands.has(executable)) return [];
  const operands = [
    ...readOperands(executable, segment.args),
    ...segment.inputs,
  ];

  return operands
    .map((file) => referencePath(file, cwd))
    .filter((file) => file !== undefined);
}

function nextDirectory(
  executable: string,
  arg: string | undefined,
  cwd: string | undefined,
): string | undefined {
  if (executable !== "cd" || !arg || arg.startsWith("-")) return cwd;

  return path.isAbsolute(arg) || !cwd
    ? path.normalize(arg)
    : path.join(cwd, arg);
}

export function segmentCommand({ words }: Pick<ShellSegment, "words">): {
  executable: string | undefined;
  args: string[];
  command: string | undefined;
} {
  const [raw, ...args] = commandWords(words);
  if (!raw) return { executable: undefined, args, command: undefined };
  const executable = path.basename(raw);

  return { executable, args, command: shellSignal(executable, args).command };
}

export function shellSignals(
  command: string,
  cwd: string | undefined,
): CommandSignals {
  const commands = new Set<string>();
  const issues = new Set<number>();
  const refined = new Set<number>();
  const references: string[] = [];
  for (const segment of flattenSegments(parseShell(command))) {
    const [raw, ...args] = commandWords(segment.words);
    if (!raw) continue;
    const executable = path.basename(raw);
    const signal = shellSignal(executable, args);
    commands.add(signal.command);
    if (signal.command === "foreman refine")
      for (const issue of signal.issues) refined.add(issue);
    for (const issue of [
      ...signal.issues,
      ...issueNumbers(
        args.flatMap((arg) =>
          [...arg.matchAll(issuePath)].map((match) => match[1]),
        ),
      ),
    ])
      issues.add(issue);
    references.push(
      ...segmentReferences(executable, { args, inputs: segment.inputs }, cwd),
    );
    cwd = nextDirectory(executable, args[0], cwd);
  }

  return {
    commands: [...commands],
    issues: issueNumbers(issues),
    refined: issueNumbers(refined),
    references,
  };
}
