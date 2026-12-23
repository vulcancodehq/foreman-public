/** Stands in for the `claude` executable that `foreman-reviewerd` runs. The prompt picks the answer. */
import { randomUUID } from "node:crypto";
import { text } from "node:stream/consumers";

/** The pull request body names this marker to have its first round refused. */
const REQUEST_CHANGES = "FOREMAN_E2E_REVIEW=request-changes-once";
const FINDING = "Complete the scripted follow-up";
const OPEN_FINDING_RE = new RegExp(
  String.raw`"id":\s*"([^"]+)",\s*"status":\s*"open"[^{}]*"title":\s*"${FINDING}"`,
  "g",
);

export function scriptedReview(
  prompt: string,
  required: readonly unknown[],
): Record<string, unknown> {
  const round = Number(
    /\bReview PR #\d+ in \S+ round (\d+)/i.exec(prompt)?.[1],
  );
  const refuses = prompt.includes(REQUEST_CHANGES) && round === 1;
  if (required.includes("disposition"))
    return { disposition: "resolved", reply: "The follow-up is complete." };

  return {
    verdict: refuses ? "request_changes" : "approve",
    summary: "The scripted review is complete.",
    findings: refuses
      ? [
          {
            severity: "high",
            category: "defect",
            path: null,
            line: null,
            title: FINDING,
            body: "Publish the next revision of the fixture.",
            previous: null,
          },
        ]
      : [],
    resolutions: [...prompt.matchAll(OPEN_FINDING_RE)].map(([, finding]) => ({
      finding,
      disposition: "resolved",
      reply: "The next revision is present.",
    })),
    ...(required.includes("verification") ? { verification: [] } : {}),
  };
}

/** The result message that ends a `claude --output-format json` run. */
export const claudeResult = (output: unknown) =>
  JSON.stringify({
    type: "result",
    subtype: "success",
    is_error: false,
    session_id: `foreman-e2e-${randomUUID()}`,
    structured_output: output,
  });

if (import.meta.main) {
  const { argv } = process;
  const schema: unknown = JSON.parse(
    argv[argv.indexOf("--json-schema") + 1] ?? "{}",
  );
  const required: unknown =
    typeof schema === "object" && schema !== null
      ? Reflect.get(schema, "required")
      : [];
  console.log(
    claudeResult(
      scriptedReview(
        await text(process.stdin),
        Array.isArray(required) ? required : [],
      ),
    ),
  );
}
