# refactor(lanes): share one transport and policy table across the lane security boundary

## What changed

The lane and diagnostic boundaries build their sudo argument vectors in one module, `src/lanes/account-transport.ts`, with the same argv as before. The credential broker answers each request kind from one policy table and one mint path. Authority checks and readiness resolve grant goals through one resolver, and `authority` grants and roles confirm and commit through one helper. Diagnostic and founder-approval requests are unions on their mode, and the string-matched errors are error classes. The four protected-ancestor walks share one walk. `src/lanes/broker.ts` is now `src/lanes/supervisor.ts` and `src/lanes/relay.ts` is now `src/lanes/output-relay.ts`; liveness still recognises lanes started under the old supervisor name.

## Why

Each piece of the boundary was written several times, which made the boundary harder to review than the protection it gives. What each account can run or read does not change.

## Decisions

`boundaryArgv` and `displayBoundaryArgv` keep their signatures in `src/lanes/identity.ts` and are built on the shared transport, so their callers do not change. The protected-ancestor walk stats synchronously so that the credential relay's synchronous registration can use it. The renamed files keep their lint budgets under their new names.
