# fix(visual): preserve attempts when QA runners are interrupted

## What changed

Visual QA runners lost before reporting a result reuse their attempt slot for up to three relaunches per head. Watch and status name the interruption limit when it holds a head. Explicit retries spend a normal attempt after that limit; at attempt six the attempt limit takes precedence. The `lanes --json` schema accepts the optional interruption count exposed by ledger rows.

## Why

Crashes and reboots should not exhaust a pull request's six QA attempts. A separate interruption cap bounds automatic recovery without charging infrastructure loss to the change. Older ledger rows remain readable with a default interruption count of zero.
