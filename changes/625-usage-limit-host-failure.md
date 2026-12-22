# fix(lanes): preserve attempts on Codex usage limits

## What changed

Record terminal Codex usage limits as `usage_limit` host failures, preserving the automatic attempt budget. Parse and persist an optional reset time in the local host zone, expose it in lane and resume evidence, and refuse automatic resume until it passes or the founder overrides the gate. The coordinator reports the limit once and parks the lane.

## Why

Account usage limits are host outages. Retrying immediately spends effort without restoring the account and must not consume issue retries.
