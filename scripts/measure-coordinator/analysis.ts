import {
  arrivals,
  callActivity,
  type Arrival,
  type CallActivity,
} from "./attribution.ts";
import { issueNumbers, type Signals } from "./commands.ts";
import {
  TranscriptError,
  type ApiCall,
  type parseTranscript,
} from "./transcript.ts";

const startupReference = "references/launch-and-refine.md";

type Phase = "startup" | "refinement" | "post-pass";

interface Pass {
  start?: number;
  end?: number;
  complete: boolean;
  issues: number[];
}

function refinementPass(calls: CallActivity[], incoming: Arrival[]): Pass {
  const start = calls.find(({ commands }) =>
    commands.includes("foreman refine --next"),
  )?.call.line;
  if (start === undefined) return { complete: false, issues: [] };
  const results = incoming
    .filter(({ line }) => line > start)
    .flatMap(({ line, refinement }) =>
      refinement.map((result) => ({ ...result, line })),
    );
  const end = results.find(({ complete }) => complete)?.line;

  const inPass = ({ line }: { line: number }) =>
    line >= start && line <= (end ?? Infinity);

  return {
    start,
    end,
    complete: end !== undefined,
    issues: issueNumbers([
      ...results.filter(inPass).flatMap(({ issues }) => issues),
      ...calls
        .filter(({ call }) => inPass(call))
        .flatMap(({ refined }) => refined),
    ]),
  };
}

function phaseAt(pass: Pass, line: number): Phase {
  if (pass.start === undefined || line < pass.start) return "startup";
  if (!pass.issues.length || (pass.end !== undefined && line > pass.end))
    return "post-pass";

  return "refinement";
}

function splitTokens(total: number, weights: number[]): number[] {
  const weight = weights.reduce((sum, item) => sum + item, 0);
  const magnitude = Math.abs(total);
  const shares = weights.map((item, index) => {
    const quota = (item / weight) * magnitude;
    const floor = Math.floor(quota);

    return { index, floor, fraction: quota - floor };
  });
  let remainder =
    magnitude - shares.reduce((sum, share) => sum + share.floor, 0);
  const tokens: number[] = [];
  for (const share of shares.sort(
    (a, b) => b.fraction - a.fraction || a.index - b.index,
  )) {
    const extra = Math.min(1, remainder);
    remainder -= extra;
    tokens[share.index] = Math.sign(total) * (share.floor + extra);
  }

  return tokens;
}

function splitEvenly<T>(total: number, items: T[]): number[] {
  return splitTokens(
    total,
    items.map(() => 1),
  );
}

interface Step {
  phase: Phase;
  step: "initial" | "output" | "arrival";
  commands: string[];
  tokens: number;
  bytes: number;
  refinement?: { direct: number; shared: number; unrelated: number };
}

interface Charge extends Signals {
  line: number;
  step: Step["step"];
  tokens: number;
  bytes: number;
  unrelated?: boolean;
}

interface ReferenceRead {
  path: string;
  phase: Phase;
  reads: number;
  arrival_tokens: number;
}

interface Totals {
  phases: Record<Phase, number>;
  steps: Map<string, Step>;
  referenceReads: Map<string, ReferenceRead>;
  direct: Map<number, number>;
  shared: number;
  unrelated: number;
}

function chargeIssue(
  totals: Totals,
  sample: Charge,
  step: NonNullable<Step["refinement"]>,
): void {
  if (sample.unrelated) {
    totals.unrelated += sample.tokens;
    step.unrelated += sample.tokens;
  } else if (!sample.issues.length) {
    totals.shared += sample.tokens;
    step.shared += sample.tokens;
  } else {
    const shares = splitEvenly(sample.tokens, sample.issues);
    sample.issues.forEach((issue, index) => {
      const share = shares[index] ?? 0;
      const previous = totals.direct.get(issue);
      if (previous === undefined) {
        totals.unrelated += share;
        step.unrelated += share;
      } else {
        totals.direct.set(issue, previous + share);
        step.direct += share;
      }
    });
  }
}

function charge(totals: Totals, pass: Pass, sample: Charge): void {
  const { step, tokens, bytes } = sample;
  const phase = phaseAt(pass, sample.line);
  const commands = sample.commands.toSorted((a, b) => a.localeCompare(b));
  const key = JSON.stringify([phase, step, commands]);
  const entry: Step = totals.steps.get(key) ?? {
    phase,
    step,
    commands,
    tokens: 0,
    bytes: 0,
  };
  entry.tokens += tokens;
  entry.bytes += bytes;
  totals.steps.set(key, entry);
  if (phase === "refinement") {
    entry.refinement ??= { direct: 0, shared: 0, unrelated: 0 };
    chargeIssue(totals, sample, entry.refinement);
  }
  totals.phases[phase] += tokens;
}

function referenceKey(phase: Phase, path: string): string {
  return `${phase}:${path}`;
}

function referenceReads(
  calls: CallActivity[],
  pass: Pass,
): Map<string, ReferenceRead> {
  const reads = new Map<string, ReferenceRead>();
  for (const activity of calls) {
    const phase = phaseAt(pass, activity.call.line);
    for (const path of activity.references) {
      if (path === startupReference) continue;
      const key = referenceKey(phase, path);
      const existing = reads.get(key);
      if (existing) existing.reads++;
      else reads.set(key, { path, phase, reads: 1, arrival_tokens: 0 });
    }
  }

  return reads;
}

function chargeReferenceReads(
  reads: Map<string, ReferenceRead>,
  pass: Pass,
  arrival: Arrival & { tokens: number },
): void {
  const shares = splitEvenly(arrival.tokens, arrival.results);
  arrival.results.forEach((tool, index) => {
    if (!tool?.references.length) return;
    const phase = phaseAt(pass, tool.line);
    const referenceShares = splitEvenly(shares[index] ?? 0, tool.references);
    tool.references.forEach((path, file) => {
      const read = reads.get(referenceKey(phase, path));
      if (read) read.arrival_tokens += referenceShares[file] ?? 0;
    });
  });
}

function chargeOutput(
  totals: Totals,
  pass: Pass,
  output: { activity: CallActivity; tokens: number },
): void {
  const {
    activity: {
      call: { line },
      commands,
      issues,
    },
    tokens,
  } = output;
  charge(totals, pass, {
    line,
    step: "output",
    commands,
    issues: line === pass.start ? [] : issues,
    tokens,
    bytes: 0,
  });
}

function chargeArrivals(
  totals: Totals,
  pass: Pass,
  transition: { line: number; incoming: Arrival[]; tokens: number },
): void {
  const { line, incoming, tokens } = transition;
  if (!incoming.length) {
    charge(totals, pass, {
      step: "arrival",
      line,
      tokens,
      bytes: 0,
      commands: [],
      issues: [],
    });

    return;
  }
  const shares = splitTokens(
    tokens,
    incoming.map((arrival) => arrival.bytes),
  );
  incoming.forEach((arrival, index) => {
    const sample = { ...arrival, tokens: shares[index] ?? 0 };
    charge(totals, pass, { ...sample, step: "arrival" });
    chargeReferenceReads(totals.referenceReads, pass, sample);
  });
}

function transitions(
  calls: [CallActivity, ...CallActivity[]],
  incoming: Arrival[],
  accumulate: (transition: {
    previous: CallActivity;
    incoming: Arrival[];
    delta: number;
    arrivalTokens: number;
  }) => void,
): number {
  let [previous, ...later] = calls;
  let index = 0;
  for (const current of later) {
    while ((incoming[index]?.line ?? Infinity) <= previous.call.line) index++;
    const start = index;
    while ((incoming[index]?.line ?? Infinity) < current.call.line) index++;
    const delta = current.call.context - previous.call.context;
    const arrivalTokens = delta - previous.call.output;
    if (!Number.isFinite(arrivalTokens))
      throw new TranscriptError(
        "invalid context transition",
        current.call.line,
      );
    accumulate({
      previous,
      incoming: incoming.slice(start, index),
      delta,
      arrivalTokens,
    });
    previous = current;
  }

  return previous.call.output;
}

function shapeMatch(
  call: ApiCall,
  baseline: ApiCall,
): { model?: boolean; cwd?: boolean } {
  const matches: { model?: boolean; cwd?: boolean } = {};
  if (call.model !== undefined && baseline.model !== undefined)
    matches.model = call.model === baseline.model;
  if (call.cwd !== undefined && baseline.cwd !== undefined)
    matches.cwd = call.cwd === baseline.cwd;

  return matches;
}

function measureContext(
  calls: [CallActivity, ...CallActivity[]],
  pass: Pass,
  context: { baseline: number; incoming: Arrival[] },
) {
  const [first, ...later] = calls;
  const startup = first.call.context - context.baseline;
  const totals: Totals = {
    phases: { startup, refinement: 0, "post-pass": 0 },
    steps: new Map(),
    referenceReads: referenceReads(calls, pass),
    direct: new Map(pass.issues.map((issue) => [issue, 0])),
    shared: 0,
    unrelated: 0,
  };
  totals.steps.set("initial", {
    phase: "startup",
    step: "initial",
    commands: [],
    tokens: startup,
    bytes: 0,
  });
  let compactions = 0;
  let negativeArrivals = 0;
  const trailing = transitions(calls, context.incoming, (transition) => {
    const { previous, incoming, delta, arrivalTokens } = transition;
    if (delta < 0) compactions++;
    if (arrivalTokens < 0) negativeArrivals++;
    chargeOutput(totals, pass, {
      activity: previous,
      tokens: previous.call.output,
    });
    chargeArrivals(totals, pass, {
      line: previous.call.line,
      incoming,
      tokens: arrivalTokens,
    });
  });
  const last = later.at(-1) ?? first;
  if (last.commands.length)
    chargeOutput(totals, pass, { activity: last, tokens: 0 });

  return { totals, compactions, negativeArrivals, trailing };
}

export function analyze(
  transcript: ReturnType<typeof parseTranscript>,
  baseline: ApiCall,
) {
  const { calls, tools } = callActivity(transcript.calls);
  const [first, ...later] = calls;
  if (!first) throw new TranscriptError("no measurable API call");
  const incoming = arrivals(transcript.records, tools);
  const pass = refinementPass(calls, incoming);
  const { totals, compactions, negativeArrivals, trailing } = measureContext(
    [first, ...later],
    pass,
    { baseline: baseline.context, incoming },
  );
  const shared = splitEvenly(totals.shared, pass.issues);

  return {
    baseline_tokens: baseline.context,
    baseline_shape_match: shapeMatch(first.call, baseline),
    startup_tokens: totals.phases.startup,
    refinement: {
      pass_opened: pass.issues.length > 0,
      pass_complete: pass.complete,
      total_tokens: totals.phases.refinement,
      shared_tokens: totals.shared,
      unrelated_tokens: totals.unrelated,
      issues: [...totals.direct].map(([issue, direct_tokens], index) => {
        const shared_tokens = shared[index] ?? 0;

        return {
          issue,
          direct_tokens,
          shared_tokens,
          total_tokens: direct_tokens + shared_tokens,
        };
      }),
    },
    post_pass_tokens: totals.phases["post-pass"],
    api_calls: calls.length,
    compaction_events: compactions,
    negative_arrivals: negativeArrivals,
    trailing_output_tokens: trailing,
    extra_reference_reads: [...totals.referenceReads.values()],
    steps: [...totals.steps.values()],
  };
}
