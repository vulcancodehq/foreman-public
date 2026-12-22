# chore(tests): remove tests without behavioural coverage

## What changed

Delete seven redundant or prose-only test files and the unused lesson fixtures. Move the shared skill readers unchanged into test support. Preserve investigation packaging and command consistency checks in the skills tests and two watch cases in the watch tests.

## Why

Keep the suite focused on shipped behaviour and mechanical consistency rather than wording, configuration or fixtures that only test themselves.

## Decisions

The stalled-review and overdue-lane behaviours already have coverage in the watch and overdue suites. Retain the non-required-workflow and disarm reason/owner cases in the owning watch suite. Host install tests already exercise both hosts, replacement, rollback and installed Pair configuration. Status tests cover `holds_release`.

Drop the format-command case: the existing script checks cover CI selection or hermetic preloads, and there is no owning formatting/tooling test beyond the deleted file. Lint and format continue to exercise repository configuration.
