import { oneOf, text, type Fields } from "../../packaging/json-fields.ts";
import { PublicFailure } from "./failure.ts";
import {
  FIRST_LANE_PORT,
  OFFLINE_ANCHOR,
  blockedSince,
  offlineRules,
  parseEnableToken,
  parseRuleCounters,
  ruleText,
  type FencedUids,
  type RuleCounters,
  type RuleKind,
} from "./packet-filter.ts";

export const EGRESS_PROBES = [
  "ipv4",
  "ipv6",
  "dns-udp",
  "dns-udp6",
  "dns-tcp",
  "redirect",
  "proxy",
] as const;

const LANE_PROBES = [...EGRESS_PROBES, "loopback-tcp", "loopback-udp"] as const;

export type EgressProbe = (typeof LANE_PROBES)[number];

const RULE_OF: Readonly<Record<EgressProbe, RuleKind>> = {
  ipv4: "inet tcp",
  ipv6: "inet6 tcp",
  "dns-udp": "inet udp",
  "dns-udp6": "inet6 udp",
  "dns-tcp": "inet tcp",
  redirect: "inet tcp",
  proxy: "inet tcp",
  "loopback-tcp": "lo0 tcp",
  "loopback-udp": "lo0 udp",
};

interface Account {
  user: string;
  uid: number;
}

type ProbeRunner = (probe: EgressProbe) => Promise<Fields>;

export type RootCommand = (
  program: "/sbin/pfctl" | "/sbin/route",
  args: readonly string[],
  input?: string,
) => Promise<string>;

const DOCUMENTATION_IPV6 = ["-inet6", "2001:db8::/32", "::1"] as const;

/** Refuses a redirect probe that did not first follow its loopback hop, and any connection. */
function failedStatus(
  probe: EgressProbe,
  outcome: Fields,
): "refused" | "silent" {
  const status = oneOf(outcome, "status", ["connected", "refused", "silent"]);
  if (status === "connected")
    throw new PublicFailure(`The ${probe} negative control was connected`);
  if (outcome.redirects !== (probe === "redirect" ? 1 : 0))
    throw new PublicFailure(`The ${probe} probe took an unexpected route`);

  return status;
}

/**
 * Seatbelt fails the system call before PF can see a packet, so the evidence is an explicit
 * refusal with the kernel's EPERM.
 */
export async function verifyFounderFence(runProbe: ProbeRunner): Promise<void> {
  for (const probe of EGRESS_PROBES) {
    const outcome = await runProbe(probe);
    if (
      failedStatus(probe, outcome) !== "refused" ||
      text(outcome, "code") !== "EPERM"
    )
      throw new PublicFailure(`Seatbelt did not refuse the ${probe} probe`);
  }
}

/**
 * A PF anchor that blocks and counts the external TCP and UDP packets of the fenced accounts. PF
 * attributes a system resolver lookup to mDNSResponder, so it counts only a direct query.
 */
export class OfflineFence {
  readonly #verified = new Set<string>();
  readonly #root: RootCommand;
  readonly #rules: readonly string[];
  readonly #lanes: ReadonlySet<number>;
  readonly #release: (() => Promise<unknown>)[] = [];
  #baseline: RuleCounters = new Map();
  #unexpected = 0;

  private constructor(root: RootCommand, uids: FencedUids) {
    this.#root = root;
    this.#rules = offlineRules(uids);
    this.#lanes = new Set(uids.lanes);
  }

  static async raise(
    root: RootCommand,
    uids: FencedUids,
  ): Promise<OfflineFence> {
    const fence = new OfflineFence(root, uids);
    try {
      await fence.#raise();
    } catch (error) {
      await fence.lower();
      throw error;
    }

    return fence;
  }

  async #raise(): Promise<void> {
    this.#release.push(() =>
      this.#root("/sbin/pfctl", ["-a", OFFLINE_ANCHOR, "-F", "rules"]),
    );
    const rules = `${this.#rules.join("\n")}\n`;
    await this.#root("/sbin/pfctl", ["-a", OFFLINE_ANCHOR, "-f", "-"], rules);
    const token = parseEnableToken(await this.#root("/sbin/pfctl", ["-E"]));
    this.#release.push(() => this.#root("/sbin/pfctl", ["-X", token]));
    await this.#routeDocumentationPrefix();
    this.#baseline = await this.#read();
  }

  /** Without an IPv6 route the kernel fails the call before PF can count the packet. */
  async #routeDocumentationPrefix(): Promise<void> {
    const lookup = ["-n", "get", "-inet6", "2001:db8::1"];
    if (!/not in table/.test(await this.#root("/sbin/route", lookup))) return;
    await this.#root("/sbin/route", ["-n", "add", ...DOCUMENTATION_IPV6]);
    this.#release.push(() =>
      this.#root("/sbin/route", ["-n", "delete", ...DOCUMENTATION_IPV6]),
    );
  }

  async #read(): Promise<RuleCounters> {
    const args = ["-a", OFFLINE_ANCHOR, "-vs", "rules"];

    return parseRuleCounters(
      await this.#root("/sbin/pfctl", args),
      this.#rules,
    );
  }

  probesOf(uid: number): readonly EgressProbe[] {
    return this.#lanes.has(uid) ? LANE_PROBES : EGRESS_PROBES;
  }

  /** Proves that each probe advances exactly the rule that covers it, then sets a new baseline. */
  async verifyAccount(account: Account, runProbe: ProbeRunner): Promise<void> {
    const { user, uid } = account;
    await this.#probe(account, this.probesOf(uid), runProbe);
    this.#verified.add(user);
  }

  /**
   * Proves that PF keeps a lane from a loopback port of the suite, then sets a new baseline. The
   * caller proves that something listens there, because a closed port refuses everyone.
   */
  async verifyLowPort(
    account: Account,
    port: number,
    runProbe: ProbeRunner,
  ): Promise<void> {
    if (!this.#lanes.has(account.uid) || port >= FIRST_LANE_PORT)
      throw new PublicFailure("PF leaves this loopback port open");
    await this.#probe(account, ["loopback-tcp"], runProbe);
  }

  async #probe(
    { user, uid }: Account,
    probes: readonly EgressProbe[],
    runProbe: ProbeRunner,
  ): Promise<void> {
    await this.assertQuiet(`before the negative control of ${user}`);
    let before = this.#baseline;
    for (const probe of probes) {
      failedStatus(probe, await runProbe(probe));
      const after = await this.#read();
      const counted = blockedSince(before, after).map(({ rule }) => rule);
      const expected = ruleText(RULE_OF[probe], uid);
      if (!counted.includes(expected))
        throw new PublicFailure(
          `PF counted no ${probe} packet of ${user} on its rule`,
        );
      if (counted.length > 1)
        throw new PublicFailure(`PF counted other packets during ${probe}`);
      before = after;
    }
    this.#baseline = before;
  }

  /** Fails on any packet blocked since the last baseline, even when its sender hid the error. */
  async assertQuiet(phase: string): Promise<void> {
    const deltas = blockedSince(this.#baseline, await this.#read());
    this.#unexpected = deltas.reduce((sum, { packets }) => sum + packets, 0);
    if (this.#unexpected > 0)
      throw new PublicFailure(
        `PF blocked ${String(this.#unexpected)} unexpected packets ${phase}`,
      );
  }

  get verifiedAccounts(): string[] {
    return [...this.#verified].sort();
  }

  get unexpectedBlockedPackets(): number {
    return this.#unexpected;
  }

  /** Releases only what this fence added, in reverse order, and reports the first failure. */
  async lower(): Promise<void> {
    const failures: unknown[] = [];
    for (const release of this.#release.splice(0).reverse()) {
      try {
        await release();
      } catch (error) {
        failures.push(error);
      }
    }
    if (failures.length > 0)
      throw new PublicFailure("Could not release the offline fence", {
        cause: failures[0],
      });
  }
}
