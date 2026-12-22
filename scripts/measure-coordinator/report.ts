import type { analyze } from "./analysis.ts";

type Report = ReturnType<typeof analyze>;

export function humanReport(report: Report): string {
  const { baseline_shape_match: shape, refinement } = report;
  const lines = [
    `Host baseline ${report.baseline_tokens} tokens`,
    ...Object.entries(shape).map(
      ([field, matches]) =>
        `Baseline ${field} match ${matches ? "true" : "false"}`,
    ),
    `Startup ${report.startup_tokens} tokens`,
    `Refinement opened ${refinement.pass_opened ? "true" : "false"}, complete ${refinement.pass_complete ? "true" : "false"}`,
    `Refinement ${refinement.total_tokens} tokens, shared ${refinement.shared_tokens}, unrelated ${refinement.unrelated_tokens}`,
    ...refinement.issues.map(
      ({ issue, direct_tokens, shared_tokens, total_tokens }) =>
        `Issue #${issue} ${total_tokens} tokens, direct ${direct_tokens}, shared ${shared_tokens}`,
    ),
    `Post-pass ${report.post_pass_tokens} tokens`,
    `API calls ${report.api_calls}, compactions ${report.compaction_events}, negative arrivals ${report.negative_arrivals}`,
    `Trailing output ${report.trailing_output_tokens} tokens`,
    "",
    "Coordinator reference reads outside the startup set",
    ...report.extra_reference_reads.map(
      ({ path, phase, reads, arrival_tokens }) =>
        `${phase} ${path} ${reads} reads, ${arrival_tokens} arrival tokens`,
    ),
    "",
    "Steps",
    ...report.steps.map(
      ({ phase, step, commands, tokens, bytes, refinement }) =>
        [
          phase,
          step,
          ...commands,
          `${tokens} tokens`,
          `${bytes} bytes`,
          ...(refinement
            ? [
                `direct ${refinement.direct}`,
                `shared ${refinement.shared}`,
                `unrelated ${refinement.unrelated}`,
              ]
            : []),
        ].join(" · "),
    ),
  ];

  return lines.join("\n");
}
