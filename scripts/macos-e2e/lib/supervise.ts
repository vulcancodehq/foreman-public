import { publicMessage } from "./failure.ts";
import type { OfflineFence } from "./offline-fence.ts";
import {
  runProblems,
  type ExpectedRun,
  type RunFailure,
  type RunSummary,
} from "./summary.ts";

export interface SupervisedRun {
  fence: Pick<
    OfflineFence,
    "assertQuiet" | "lower" | "verifiedAccounts" | "unexpectedBlockedPackets"
  >;
  runScenarios: () => Promise<void>;
  /** Stops every lane and service. The fence stays up until this has ended. */
  quiesce: () => Promise<void>;
  interrupted: () => boolean;
  writeSummary: (summary: RunSummary) => void;
  report: (message: string) => void;
}

/**
 * Runs the scenarios, takes the last PF sample from a quiet host and always lowers the fence. Each
 * failure is recorded in `summary` and does not stop the later steps.
 */
export async function supervise(
  summary: RunSummary,
  expected: ExpectedRun,
  run: SupervisedRun,
): Promise<string[]> {
  const { fence } = run;

  const attempt = async (failure: RunFailure, work: () => Promise<void>) => {
    try {
      await work();

      return true;
    } catch (error) {
      summary.failures.push(failure);
      run.report(`${failure} failed: ${publicMessage(error)}`);

      return false;
    }
  };

  try {
    await attempt("scenario-run", run.runScenarios);
    await attempt("quiesce", run.quiesce);
    summary.offline.verified = await attempt("final-egress-check", () =>
      fence.assertQuiet("after the services stopped"),
    );
  } finally {
    await attempt("teardown", () => fence.lower());
  }
  if (run.interrupted()) summary.failures.push("interrupted");
  const ran = new Set(summary.scenarios.map(({ id }) => id));
  summary.skipped = expected.scenarios.filter((id) => !ran.has(id));
  summary.offline.verified_accounts = fence.verifiedAccounts;
  summary.offline.unexpected_blocked_packets = fence.unexpectedBlockedPackets;
  run.writeSummary(summary);

  return runProblems(summary, expected);
}
