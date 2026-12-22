# fix(coordinator): preserve drafting child read failure diagnostics

## What changed

Drafting child failures retain the first bounded, redacted broker reason and recognizable read operation instead of always reporting a missing initial brief read. Nonzero child read-command exits also reject a returned draft; git grep's normal no-match exit remains valid evidence. Parent command-refusal handling is unchanged.

Root-tree inspection accepts the single literal `git show <sha>:` operation. The refinement brief, child prompt, coordinator skill and README teach it and the exact supported `git log --oneline -n 20` history argv, with the existing credential filtering and read-only boundaries.

## Why

A child could read its brief successfully, encounter a refused exploratory command, and return a draft. The wrapper discarded the real failure and made the coordinator diagnose the wrong operation.

## Decisions

Any failed child broker call invalidates its draft for that episode, even if subsequent reads succeed. Report denied exploratory reads and their supported alternatives; genuinely unavailable required evidence ends refinement without a usable draft. Do not retry delegation or widen permissions.

Pair round 1 identified inherited API-key values missing from the new diagnostic redaction. Redact known API keys and configured provider environment/header credentials as well as the GitHub token and generated provider values, matching longer overlapping secrets first. Regression cases verify both turn failures and process stderr; they fail before this correction.

Validation uses synthetic event streams plus installed Codex with a loopback scripted Responses provider. The full parent broker obtains a realistic refinement brief, invokes its read-only drafting child, reads a synthetic issue and committed code/tests/root/history, and extracts a schema-valid draft through source and compiled brokers. Separate cases cover a denied command after the initial read, a missing initial read and an unavailable required file. No live model smoke test, paid model request or real tracker operation is included in these tests.
