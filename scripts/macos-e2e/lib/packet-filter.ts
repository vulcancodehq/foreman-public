import { PublicFailure } from "./failure.ts";

/** The stock main ruleset evaluates `com.apple/*`, so a child anchor needs no change to host rules. */
export const OFFLINE_ANCHOR = "com.apple/com.vulcancodehq.foreman.e2e.offline";

/** Lanes reach no loopback port below this one. */
export const FIRST_LANE_PORT = 49_152;
/** Login accounts, including the one that runs the CI agent, stay below every fenced UID. */
export const LAST_LOGIN_UID = 600;

export interface FencedUids {
  lanes: readonly number[];
  services: readonly number[];
}

const EXTERNAL = {
  "inet tcp": "inet proto tcp from any to ! 127.0.0.1",
  "inet udp": "inet proto udp from any to ! 127.0.0.1",
  "inet6 tcp": "inet6 proto tcp from any to ! ::1",
  "inet6 udp": "inet6 proto udp from any to ! ::1",
} as const;

const LOW_LOOPBACK = {
  "lo0 tcp": `on lo0 proto tcp from any to any port < ${String(FIRST_LANE_PORT)}`,
  "lo0 udp": `on lo0 proto udp from any to any port < ${String(FIRST_LANE_PORT)}`,
} as const;

export type RuleKind = keyof typeof EXTERNAL | keyof typeof LOW_LOOPBACK;

const RULES: Readonly<Record<RuleKind, string>> = {
  ...EXTERNAL,
  ...LOW_LOOPBACK,
};

/** The text that `pfctl` both accepts and prints for one rule, which identifies its counter. */
export const ruleText = (kind: RuleKind, uid: number) =>
  `block return out log quick ${RULES[kind]} user = ${String(uid)}`;

export function offlineRules({ lanes, services }: FencedUids): string[] {
  const all = [...lanes, ...services];
  if (lanes.length === 0 || services.length === 0)
    throw new PublicFailure("The offline fence needs lane and service UIDs");
  if (
    new Set(all).size !== all.length ||
    !all.every((uid) => Number.isSafeInteger(uid) && uid > LAST_LOGIN_UID)
  )
    throw new PublicFailure(
      "The offline fence needs distinct UIDs above the login accounts",
    );
  const external = ["inet tcp", "inet udp", "inet6 tcp", "inet6 udp"] as const;
  const loopback = ["lo0 tcp", "lo0 udp"] as const;

  return [
    ...external.flatMap((kind) => all.map((uid) => ruleText(kind, uid))),
    ...loopback.flatMap((kind) => lanes.map((uid) => ruleText(kind, uid))),
  ];
}

export type RuleCounters = ReadonlyMap<string, number>;

/** Reads `pfctl -vs rules` and refuses any rule set other than `expected`. */
export function parseRuleCounters(
  output: string,
  expected: readonly string[],
): RuleCounters {
  const counters = new Map<string, number>();
  let rule: string | undefined;
  for (const line of output.split("\n")) {
    if (/^(?:block|pass)\b/.test(line)) {
      rule = line.trim();
      if (counters.has(rule) || !expected.includes(rule))
        throw new PublicFailure("PF has an unexpected offline rule");
    }
    const packets = /^\s*\[ Evaluations: \d+\s+Packets: (\d+)\b/.exec(
      line,
    )?.[1];
    if (packets === undefined) continue;
    if (rule === undefined)
      throw new PublicFailure("PF reported a counter without a rule");
    counters.set(rule, Number(packets));
    rule = undefined;
  }
  if (counters.size !== expected.length)
    throw new PublicFailure(
      `PF has ${String(counters.size)} of ${String(expected.length)} offline rules`,
    );

  return counters;
}

interface BlockedDelta {
  rule: string;
  packets: number;
}

/** Lists the rules that counted packets. A counter that went backwards was reset. */
export function blockedSince(
  baseline: RuleCounters,
  current: RuleCounters,
): BlockedDelta[] {
  return [...baseline].flatMap(([rule, before]) => {
    const packets = (current.get(rule) ?? -1) - before;
    if (packets < 0) throw new PublicFailure("PF reset an offline counter");

    return packets === 0 ? [] : [{ rule, packets }];
  });
}

export function parseEnableToken(output: string): string {
  const token = /^Token : (\d+)$/m.exec(output)?.[1];
  if (!token) throw new PublicFailure("pfctl -E returned no enable token");

  return token;
}
