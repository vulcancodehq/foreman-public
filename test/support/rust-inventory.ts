import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import {
  buildCliTree,
  findBlock,
  rustCliTree,
  stripLineComments,
  toRustCase,
  type CommandNode,
  type ResolvedCliSpan,
} from "./rust-cli-tree.ts";

export {
  locateMarkdownSection,
  renderSkill,
  type SkillHost,
} from "./skill-text.ts";
export { rustCliTree, type CommandNode, type ResolvedCliSpan };

const PAIR_CLI_SOURCES = [
  "lib",
  "local/attribution",
  "local/comment_check",
  "local/config_cmd",
  "qa_local",
  "qa_local/mockup",
  "land_ops",
  "push",
  "reviewer_ops",
  "reviewer_ops/merge_plan",
  "qa_ops",
].map((name) => `crates/pair-cli/src/${name}.rs`);

function memo<T>(build: () => T): () => T {
  let cached: T | undefined;

  return () => {
    cached ??= build();

    return cached;
  };
}

function requireBlock(file: string, headerRe: RegExp): string {
  const block = findBlock(
    stripLineComments(readFileSync(file, "utf8")),
    headerRe,
  );
  if (block === null) throw new Error(`missing block ${headerRe} in ${file}`);

  return block;
}

export const pairCliTree = memo((): CommandNode =>
  buildCliTree(PAIR_CLI_SOURCES),
);

function intersectFlags(nodes: CommandNode[]): Set<string> {
  const [first, ...rest] = nodes;
  if (!first) return new Set<string>();
  const out = new Set<string>();
  for (const flag of first.flags) {
    if (rest.every((node) => node.flags.has(flag))) out.add(flag);
  }

  return out;
}

function resolvePipeAlts(
  parent: CommandNode,
  token: string,
  ctx: { binary: string; span: string },
): Set<string> {
  const alts = token.split("|").map((alt) => {
    const child = parent.subcommands.get(alt);
    if (!child)
      throw new Error(`unknown ${ctx.binary} subcommand "${alt}": ${ctx.span}`);

    return child;
  });

  return intersectFlags(alts);
}

const stopsSubcommandWalk = (token: string): boolean =>
  token === "…" || token.startsWith("<");

function leadingFlagStep(
  node: CommandNode,
  token: string,
  ctx: { path: string[]; span: string },
): number {
  const eq = token.indexOf("=");
  const flag = eq >= 0 ? token.slice(0, eq) : token;
  if (!node.flags.has(flag))
    throw new Error(`${ctx.path.join(" ")} lacks ${flag}: ${ctx.span}`);

  return eq < 0 && node.valueFlags.has(flag) ? 2 : 1;
}

function walkSubcommands(
  start: CommandNode,
  tokens: string[],
  ctx: { binary: string; span: string },
): { path: string[]; allowedFlags: Set<string> } {
  const path = [tokens[0] ?? ""];
  let current = start;
  let allowedFlags = current.flags;
  let idx = 1;
  while (current.subcommands.size > 0) {
    const next = tokens[idx];
    if (!next || stopsSubcommandWalk(next)) break;
    if (current.optionalSubcommand && next.startsWith("-")) {
      idx += leadingFlagStep(current, next, { path, span: ctx.span });
      continue;
    }
    if (next.includes("|")) {
      path.push(next);
      allowedFlags = resolvePipeAlts(current, next, ctx);
      break;
    }
    const child = current.subcommands.get(next);
    if (!child)
      throw new Error(
        `unknown ${ctx.binary} subcommand "${next}" under ${path.join(" ")}: ${ctx.span}`,
      );
    path.push(next);
    current = child;
    allowedFlags = child.flags;
    idx++;
  }

  return { path, allowedFlags };
}

function resolveCliSpan(
  binary: "foreman" | "pair",
  root: CommandNode,
  span: string,
): ResolvedCliSpan {
  const prefix = `${binary} `;
  if (!span.startsWith(prefix))
    throw new Error(`expected "${binary} ..." span, got: ${span}`);
  const head = span.split(" -- ")[0] ?? span;
  const tokens = head.slice(prefix.length).trim().split(/\s+/);
  const command = tokens[0] ?? "";
  const top = root.subcommands.get(command);
  if (!top) throw new Error(`unknown ${binary} command: ${span}`);
  const { path, allowedFlags } = walkSubcommands(top, tokens, { binary, span });
  for (const flag of head.match(/--[a-zA-Z0-9_][a-zA-Z0-9_-]*/g) ?? []) {
    if (!allowedFlags.has(flag))
      throw new Error(`${path.join(" ")} lacks ${flag}: ${span}`);
  }

  return { command, path, flags: allowedFlags };
}

export const rustCliSpanFlags = (span: string): ResolvedCliSpan =>
  resolveCliSpan("foreman", rustCliTree(), span);

export function pairCliSpanFlags(span: string): ResolvedCliSpan {
  return resolveCliSpan("pair", pairCliTree(), span);
}

export const rustCliCommands = memo((): Map<string, Set<string>> => {
  const commands = new Map<string, Set<string>>();
  for (const [name, node] of rustCliTree().subcommands)
    commands.set(name, node.flags);

  return commands;
});

const watchEventSource = memo(() =>
  readFileSync("crates/foreman-protocol/src/events.rs", "utf8"),
);

export interface RustCode {
  tokens: string[];
  ends: Map<number, number>;
}

const openDelimiters = new Set(["{", "(", "["]);
const closeDelimiters = new Set(["}", ")", "]"]);

export function rustCode(source: string): RustCode {
  const tokens =
    source.match(
      /\/\*[\s\S]*?\*\/|"(?:\\[\s\S]|[^"\\])*"|[A-Za-z_]\w*|\d[\w.]*|::|=>|==|!=|->|\.\.|[^\s]/g,
    ) ?? [];
  const levels: number[] = [];
  const ends = new Map<number, number>();
  for (const [index, token] of tokens.entries()) {
    if (openDelimiters.has(token)) levels.push(index);
    else if (closeDelimiters.has(token)) {
      const open = levels.pop();
      if (open !== undefined) ends.set(open, index);
    }
  }

  return { tokens, ends };
}

export function* topLevelRustTokens(
  { ends }: RustCode,
  start: number,
  end: number,
): Generator<number> {
  for (let index = start; index < end; index = (ends.get(index) ?? index) + 1)
    yield index;
}

export function rustWatchEventTypes(source = watchEventSource()): string[] {
  const block = findBlock(
    stripLineComments(source),
    /\bpub\s+enum\s+WatchEvent\s*\{/,
  );
  if (block === null) throw new Error("missing enum WatchEvent");
  const events: string[] = [];
  const code = rustCode(block);
  let expectVariant = true;
  for (const index of topLevelRustTokens(code, 0, code.tokens.length)) {
    const token = code.tokens[index] ?? "";
    if (token === ",") expectVariant = true;
    else if (expectVariant && /^[A-Z]\w*$/.test(token)) {
      events.push(toRustCase(token, "_"));
      expectVariant = false;
    }
  }

  return events;
}

export const rustAuthorityActions = memo((): Set<string> => {
  const block = requireBlock(
    "crates/foreman-protocol/src/admin.rs",
    /\bpub\s+enum\s+AuthorityAction\s*\{/,
  );
  const actions = new Set<string>();
  for (const line of block.split("\n")) {
    const variant = /^\s+([A-Z][A-Za-z0-9]*)\s*,/.exec(line)?.[1];
    if (variant) actions.add(toRustCase(variant, "-"));
  }

  return actions;
});

export const rustReservedAuthorityActions = memo((): Set<string> => {
  const implBlock = requireBlock(
    "crates/foreman-protocol/src/admin.rs",
    /\bimpl\s+AuthorityAction\s*\{/,
  );
  const fnBlock = findBlock(
    implBlock,
    /\bpub\s+const\s+fn\s+is_reserved\b[^{]*\{/,
  );
  if (fnBlock === null)
    throw new Error(
      "missing AuthorityAction::is_reserved in crates/foreman-protocol/src/admin.rs",
    );
  const reserved = new Set<string>();
  for (const match of fnBlock.matchAll(/\bSelf::([A-Z][A-Za-z0-9]*)\b/g)) {
    if (match[1]) reserved.add(toRustCase(match[1], "-"));
  }
  if (reserved.size === 0)
    throw new Error(
      "empty AuthorityAction::is_reserved set in crates/foreman-protocol/src/admin.rs",
    );

  return reserved;
});

export const rustLintRuleIds = memo((): Set<string> => {
  const block = requireBlock(
    "crates/foreman-contract/src/lint/mod.rs",
    /\bdefine_rules!\s*\{/,
  );
  const rules = new Set<string>();
  for (const match of block.matchAll(
    /\b[A-Z][A-Za-z0-9]*\s*=>\s*"([a-z0-9-]+)"/g,
  ))
    if (match[1]) rules.add(match[1]);

  return rules;
});

function walkRustFiles(directory: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) {
      if (entry.name !== "target") out.push(...walkRustFiles(path));
    } else if (entry.name.endsWith(".rs")) out.push(path);
  }

  return out;
}

function findNextTestFn(lines: string[], startIndex: number): string | null {
  const limit = Math.min(startIndex + 8, lines.length);
  for (let j = startIndex + 1; j < limit; j++) {
    const fnName =
      /^\s*(?:pub\s+)?(?:async\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\(/.exec(
        lines[j] ?? "",
      )?.[1];
    if (fnName) return fnName;
  }

  return null;
}

export const rustTestNames = memo((): Set<string> => {
  const names = new Set<string>();
  for (const file of walkRustFiles("crates")) {
    const lines = readFileSync(file, "utf8").split("\n");
    for (let i = 0; i < lines.length; i++) {
      if (!/^\s*#\[(?:tokio::)?test\b/.test(lines[i] ?? "")) continue;
      const fnName = findNextTestFn(lines, i);
      if (fnName) names.add(fnName);
    }
  }

  return names;
});

const PROTO_ADMIN = "crates/foreman-protocol/src/admin.rs";
const PROTO_SCHED = "crates/foreman-protocol/src/scheduler.rs";
const PROTO_TRACKER = "crates/foreman-protocol/src/tracker.rs";
const PROTO_REFINE = "crates/foreman-protocol/src/refine_measure.rs";
const PROTO_PARITY = "crates/foreman-protocol/src/parity.rs";
const DAEMON_RPC = "crates/foremand/src/rpc/founder.rs";
const DAEMON_LC = "crates/foremand/src/lifecycle/mod.rs";
const GOV = "GovernorStatusView HostPressureView SlotStatusView";

const FIELD_SPECS: Record<string, [string[], string, string?]> = {
  context: [
    ["crates/foreman-cli/src/local_inspect/context.rs"],
    "ContextOutput ContextSources",
  ],
  routes: [
    ["crates/foreman-cli/src/routes.rs"],
    "RoutesOutput DiscoveredRoute",
  ],
  "ci-profile": [
    ["crates/foreman-cli/src/local_inspect/ci_profile.rs"],
    "CiProfileOutput WorkflowSummary WorkflowJobSummary",
  ],
  doctor: [
    ["crates/foreman-cli/src/doctor/mod.rs"],
    "DoctorReport DoctorSummary DoctorCheck",
  ],
  bootstrap: [[DAEMON_RPC], "", "bootstrap_payload"],
  status: [[DAEMON_RPC, PROTO_SCHED], GOV, "handle_status"],
  capacity: [[PROTO_ADMIN, PROTO_SCHED], `CapacityStatusResult ${GOV}`],
  plan: [
    [
      "crates/foreman-contract/src/planner/mod.rs",
      "crates/foreman-contract/src/planner/stop.rs",
    ],
    "Plan PlanItem ReadyItem RecoveryEligibility GoalProgress",
  ],
  reconcile: [
    ["crates/foreman-protocol/src/control.rs"],
    "ReconcileResult ReconcileActionEntry",
  ],
  lanes: [[PROTO_PARITY], "RepoLanesResult RepoLaneRow"],
  launch: [[DAEMON_LC], "LaunchBatchResult LaunchEntry"],
  "park-armed": [[DAEMON_LC], "ParkArmedResult"],
  resume: [[DAEMON_LC], "ResumeResult"],
  stop: [[DAEMON_LC], "StopResult"],
  verify: [[DAEMON_LC], "VerifyResult VerifiedLane"],
  authority: [
    [PROTO_ADMIN],
    "AuthorityShowResult AuthorityCheckResult AuthorityReadinessResult AuthorityMutationResult",
  ],
  refine: [
    [PROTO_REFINE],
    "RefineNextResult RefineNextEntry RefineBriefResult RefineResult",
  ],
  measure: [
    [PROTO_REFINE],
    "MeasureTicketResult MeasureOpenVerificationResult MeasureRefreshResult",
  ],
  decide: [[PROTO_TRACKER], "DecideResult DecideSteps"],
  "issue-write": [[PROTO_TRACKER], "IssueWriteResult IssueWriteSteps"],
  hold: [[PROTO_TRACKER], "HoldResult HoldSteps"],
  design: [[PROTO_TRACKER], "DesignResult"],
  "founder-notice": [
    [PROTO_ADMIN],
    "FounderNoticeRecordResult FounderNoticeListResult",
  ],
  "founder-approval": [
    [PROTO_ADMIN],
    "FounderApprovalResult FounderApprovalListResult",
  ],
  handover: [[PROTO_PARITY], "HandoverResult HandoverPrSummary"],
  "run-diagnostic": [["crates/foreman-diagd/src/rpc.rs"], "PrCheckResponse"],
};

function addStructFields(
  combined: string,
  structName: string,
  fields: Set<string>,
): void {
  const block = findBlock(
    combined,
    new RegExp(`(?:pub(?:\\([^)]*\\))?\\s+)?struct\\s+${structName}\\s*\\{`),
  );
  if (block === null)
    throw new Error(`missing Rust struct ${structName} in FIELD_SPECS sources`);
  for (const m of block.matchAll(
    /^\s*(?:pub(?:\([^)]*\))?\s+)?([a-z_][a-z0-9_]*)\s*:/gm,
  ))
    if (m[1]) fields.add(m[1]);
  for (const m of block.matchAll(/rename\s*=\s*"([^"]+)"/g))
    if (m[1]) fields.add(m[1]);
}

function addFnJsonFields(
  combined: string,
  fnName: string,
  fields: Set<string>,
): void {
  const block = findBlock(
    combined,
    new RegExp(`(?:async\\s+)?fn\\s+${fnName}\\b[^{]*\\{`),
  );
  if (block === null)
    throw new Error(`missing Rust fn ${fnName} in FIELD_SPECS sources`);
  for (const m of block.matchAll(/"([a-z][a-z0-9_]*)"\s*:/g))
    if (m[1]) fields.add(m[1]);
  for (const m of block.matchAll(/\.get\("([a-z][a-z0-9_]*)"\)/g))
    if (m[1]) fields.add(m[1]);
}

export function rustCommandFields(command: string): Set<string> {
  const fields = new Set<string>();
  const spec = FIELD_SPECS[command];
  if (!spec) return fields;
  const [files, structsRaw, fnsRaw = ""] = spec;
  const combined = files
    .map((file) => stripLineComments(readFileSync(file, "utf8")))
    .join("\n\n");
  for (const name of structsRaw.split(" ").filter(Boolean))
    addStructFields(combined, name, fields);
  for (const name of fnsRaw.split(" ").filter(Boolean))
    addFnJsonFields(combined, name, fields);

  return fields;
}
