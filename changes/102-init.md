# feat(init): set up a repository in one command

## What changed

Added a dry-run-first init command that plans and applies contract labels, a control issue, checkout config, and the coordinator skill link, then runs doctor.

## Why

New users can complete the automatable repository setup steps with one command and see the remaining human actions.

## Decisions

Init reuses migrate's gate and App writes, and leaves repository settings and committing the generated config to the operator.
