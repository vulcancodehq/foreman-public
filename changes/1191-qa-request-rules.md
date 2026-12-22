# feat(pair): let Visual QA recipe checks hold or fail a request and wait on a named condition

## What changed

A reviewed recipe check can declare named request rules (`routes`) that hold, abort or fulfill an application request, and named wait conditions (`waits`) on a selector becoming visible or hidden. The new `route`, `release` and `wait` capture steps apply them in order. As a result, loading placeholders and failed-request panels can be captured and certified like any other scenario. `qa-replay.mjs plan` refuses unknown names, paths outside the application origin, body files outside the recipe directory and malformed entries before any launch. Reviewer sessions cannot add, change or release a rule. The manifest records each step as evidence, and assessment validates that evidence and compares it for pass reuse. The design skill now certifies loading and failure states through these steps.

## Why

Visual QA could only capture a page after every request had settled. A pilot added loading and failure states that the gate could not check.

## Decisions

- A rule matches one exact normalized path for any method or query. `fulfill` takes a status from 200 to 599 and an optional body file, whose extension sets the content type.
- Releasing a rule that matched no request fails the capture, so a check cannot certify a loading state that its page never requested.
- A wait checks the first element that matches its selector. It runs within the remaining session budget, and expiry is `timed_out` with `Wait condition expired: <name>`.
- Reviewer sessions may still request a `wait`, because a wait changes no application response.
- The capture worker handles `close` without queuing it behind a running wait, so cancelling a session does not stall cleanup.
