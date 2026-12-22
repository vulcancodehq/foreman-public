# fix(cli): allow primary-only doctor checks and expose founder-notice --ack

## What changed

`foremand` starts and `foreman doctor --strict` passes on primary-only hosts without the optional routed account.
Doctor checks a shared primary and routed account once.
Use `foreman founder-notice --ack <NOTICE_ID>` to close an open founder notice.
Add `--dry-run` to preview the change or `--json` for structured output.

## Why

The workspace reclaimer required both accounts at startup, and doctor tried to run commands as the missing routed user.
Founders could list notices but had no way to acknowledge them.

## Decisions

Doctor still fails on lookup errors, a missing primary user, or failed access checks for either installed account.
Acknowledging an unknown or already acknowledged ID succeeds with `acknowledged: false`.
