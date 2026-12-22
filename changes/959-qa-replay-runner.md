# feat(visual): run independent QA replay for each UI head

## What changed

UI heads now run trusted-input diagnostic replay, founder-only assessment, round publication and the QA gate under a machine-wide QA slot. Published decisive rounds survive retries; waiting, bounded resumption and cleanup failure use the existing ledger and watch recovery.

## Why

Enrolled UI heads need fresh independent verdicts instead of the replay environment stub, including heads pushed by QA repair.

## Decisions

Keep the diagnostic lease at 15 minutes plus 120 seconds and the existing six-attempt cap. Publish a failed gate only when an attested recorded round failed. Restart watch after upgrading; provisioned heads carrying the old environment stub need one explicit run. Live host verification remains a coordinator step after merge.
