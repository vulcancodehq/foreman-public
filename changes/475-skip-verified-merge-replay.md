# fix(watch): skip verified merge replay after restart

## What changed

A restored watch omits merge and successful source CI events when every closing issue has a merged ledger lane and a valid Foreman block declaring no post-merge check. It shares run-check's Foreman-block parser and reads each candidate issue once on the restart poll.

## Why

Coordinator restarts and Monitor re-arms should not wake on work the ledger already records as verified. Checks still owed, uncertain issue evidence, failures, recovery signals, approval gates and lane exits retain their replay. Later polls retain normal merge events.
