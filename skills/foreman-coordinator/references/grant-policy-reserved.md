### Reserved and founder-only calls

| Call                                                                                                       | Action class            |
| ---------------------------------------------------------------------------------------------------------- | ----------------------- |
| Dropping work (reverts without re-landing), out-of-scope commitments or lane questions, business direction | `product` (reserved)    |
| Outward actions and other repositories beyond bounded organization intake                                  | `external` (reserved)   |
| Spend                                                                                                      | `spend` (reserved)      |
| Accounts, credentials and security boundaries                                                              | `credential` (reserved) |
| Other merge approvals, holds and decided founder steps                                                     | Founder-only; no class  |

No grant needed: `foreman hold`, `foreman design --file` when not in flight, subtractive rulings, context-exhaustion narrowing, permitted issue filing, evidence-only merged-PR/completed-Epic closure, automatic recovery rungs, and refinement answers from the issue, AGENTS.md, contract or implementation details. See its playbook.

`design --adopt` or in-flight `design --file`: product `design-adoption` or `--founder` under [Decided founder step](durable-writes-decided-founder-step.md#decided-founder-step). AFK: grant or founder-call path.

For decisions, follow [Durable writes](durable-writes-decide.md#decide-and-preview) and [Ruling notice](playbook-ruling-notice.md#ruling-notice).

Follow [Acceptance-only merge](playbook-acceptance-only-merge.md#acceptance-only-merge) after Pair succeeds: design PRs use `design-approval` on the product; other acceptance-only PRs use `acceptance-change` on their closing issue.

Uncovered calls use [Uncovered authority call](playbook-uncovered-authority-call.md#uncovered-authority-call).
