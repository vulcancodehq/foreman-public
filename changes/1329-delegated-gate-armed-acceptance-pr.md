# fix(visual): gate lane-armed acceptance PRs

## What changed

Watch runs the delegated acceptance gate after Pair review succeeds on enrolled acceptance-only PRs, whether auto-merge is armed or unarmed. The gate publishes the required Visual QA result under the existing authority checks. Design approval arming and transient retries retain their behavior.

## Why

A lane that armed auto-merge before watch evaluated acceptance could leave its PR blocked indefinitely without a Visual QA check.
