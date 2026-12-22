## Durable writes and escalation

Use the [shared grant policy](grant-policy.md#shared-grant-policy-interactive-and-afk) to classify calls that may need founder authority, and treat `--afk` as availability only. Check the [Legacy-question guard](durable-writes-legacy-question-guard.md#legacy-question-guard-both-modes) before a decision-dependent action.

Use `gh` only for reads, including `gh api` GET requests. Every tracker write goes through `foreman issue-write`, `foreman decide`, `foreman design`, or the bounded `foreman issue-intake` operation using the Foreman App. The sole exception is [Decided founder step](durable-writes-decided-founder-step.md#decided-founder-step), which permits only its named `gh` writes; the other prohibitions in this reference still apply.

When a founder or coordinator ruling says a product issue needs a design, run `foreman design <repo> <issue> --json` to inspect existing design issues and scenarios, then `foreman design <repo> <issue> --file --dry-run --json` and `foreman design <repo> <issue> --file --json`. Filing uses a fixed template and adds no product scope. For an in-flight product (`in_flight: true`), check `design-adoption` authority on the product and add `--action design-adoption` to both filing commands on allow, or use `--founder` only for a current-session founder decision. Without coverage follow the founder-call path. Filing for a product without an active lane or open closing PR needs no grant. It creates the design issue and its native blocker relation; rerun to finish an interrupted relation write. Use the `refresh` disposition from `foreman refine <repo> --next --json` to re-stamp a stale ready design lane through `foreman refine <repo> <issue> --refresh`.

Adopting a hand-filed design uses `foreman design <repo> <product> --adopt <issue>` with a dry run before live writing. It needs `--action design-adoption` under a grant covering the product, or `--founder` only for a founder decision in the current session under [Decided founder step](durable-writes-decided-founder-step.md#decided-founder-step). Under AFK use a covering grant; without one leave the design untouched and follow the founder-call path.

- [Decide and preview](durable-writes-decide.md#decide-and-preview).
- [Append a decision or question](durable-writes-append-decision.md#append-a-decision-or-question).
- [Escalation](durable-writes-escalation.md#escalation).
- [Decided founder step](durable-writes-decided-founder-step.md#decided-founder-step).
- [Founder approval requests](durable-writes-founder-approval-requests.md#founder-approval-requests).
- [Decided PR close](durable-writes-decided-pr-close.md#decided-pr-close).
- [Founder notification](durable-writes-founder-notification.md#founder-notification).
- [Legacy-question guard (both modes)](durable-writes-legacy-question-guard.md#legacy-question-guard-both-modes).
