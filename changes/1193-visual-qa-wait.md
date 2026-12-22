fix(pair): allow a separate wait budget for Visual QA

## What

Add `qa_wait_seconds` (default 1800, range 60–7200) to shared Pair configuration and merge-plan output. Check and land waiters accept `--qa-timeout` for a lone unfinished required Visual QA check. Skills carry the remaining budget across pieces and use it for shadow QA waits.

## Why

Healthy armed UI pull requests can need more than the existing 600-second CI budget for independent Visual QA. CI discovery and other checks keep that budget; existing stopping outcomes and auto-merge policy stay intact.

## Checks

Fake GitHub and an injected polling clock reproduce expiry at 600 seconds and show completion after 900 seconds with the separate budget. Configuration, merge planning and waiter tests cover compatibility and stopping outcomes. The live UI run remains a coordinator check after installation.
