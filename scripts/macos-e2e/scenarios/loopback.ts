import type { Host } from "../lib/host.ts";
import type { Check, NestedResult } from "../lib/summary.ts";
import { loopbackStage } from "../loopback/host-stage.ts";
import type { Stage } from "../loopback/stage.ts";
import { areDelivered, failedDeliveries } from "../loopback/webhooks.ts";

type StageScenario = (
  stage: Stage,
  check: Check,
  nested: NestedResult,
) => Promise<void>;

/** Runs a scenario on the host's loopback stage and then judges what the fake GitHub saw. */
export const onStage =
  (scenario: StageScenario) =>
  async (host: Host, check: Check, nested: NestedResult): Promise<void> => {
    const stage = await loopbackStage(host);
    const { github } = stage;
    const before = github.requests.length;
    const sent = github.webhooks.deliveries.length;
    await scenario(stage, check, nested);
    await github.webhooks.drain();
    const requests = github.requests.slice(before);
    check(
      "github: every request carried a synthetic App token",
      requests.length > 0 && requests.every(({ caller }) => caller !== null),
      requests.filter(({ caller }) => caller === null),
    );
    const delivered = github.webhooks.deliveries.slice(sent);
    check(
      "github: foremand accepted every webhook apart from a declared loss",
      areDelivered(delivered),
      failedDeliveries(delivered),
    );
    check(
      "github: the fake GitHub answered without an internal error",
      github.failure === undefined,
      String(github.failure),
    );
  };
