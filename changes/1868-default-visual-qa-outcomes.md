# fix(qad): preserve default-branch Visual QA outcomes

## What changed

Default-branch Visual QA records merge outcomes in `qad.db` and adds scenario results or a redacted failure cause to the GitHub check and QA daemon feed. The daemon also logs the redacted cause on a blocked assessment.

## Why

An operator can identify the failing capture or assessment from the check, log or database.

## Decisions

The daemon saves the outcome before check publication. A retry for the same merge and policy replaces the stored outcome.
