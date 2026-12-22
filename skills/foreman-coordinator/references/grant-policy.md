### Shared grant policy (interactive and AFK)

`--afk` sets availability only. Classify calls in one row; run `foreman authority check <repo> --action <class> --subject <issue> --json`, adding `--destination <owner/repo>` for organization intake. On `allow`, act in either mode. Unmatched or multiply matched calls are founder-only; silence grants nothing.

| Call                                                                                                    | Action class                |
| ------------------------------------------------------------------------------------------------------- | --------------------------- |
| Implementation choices inside the issue, excluding reverts; coordinator/investigation answers           | `implementation-choice`     |
| Done-when clarification or subtraction; never adding behaviour                                          | `scope-amendment`           |
| Duplicate closure                                                                                       | `issue-closure`             |
| Not-planned closure                                                                                     | `issue-closure-not-planned` |
| Closing a superseded PR through pr-close                                                                | `pr-closure`                |
| Human-to-agent conversion                                                                               | `issue-reclassification`    |
| Non-design acceptance-only PR approval on one head after Pair succeeds                                  | `acceptance-change`         |
| Design PR approval on one Pair-approved head, scoped to its product issue                               | `design-approval`           |
| Override repeated tool-attributable Visual QA failures on a Pair-approved UI head for its closing issue | `visual-qa-override`        |

See [Additional grant classes](grant-policy-extended.md#additional-grant-classes) and [Reserved and founder-only calls](grant-policy-reserved.md#reserved-and-founder-only-calls).
