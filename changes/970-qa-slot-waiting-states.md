# feat(visual): add QA slot leases and waiting recovery states

## What changed

Add a machine-wide Foreman QA slot with owner identity, renewable leases and locked atomic writes. Visual QA rows support resource waiting, terminal cleanup failure, published rounds and a run deadline. Watch prioritizes waiting heads when capacity is free and status never treats waiting or failed cleanup as success.

Restart watch after upgrading. Downgrading after a ledger records `resource_waiting` or `cleanup_failed` makes the ledger unreadable until those rows are removed.

## Why

The replay runner needs durable scheduling primitives that retain capacity after its founder process dies and preserve published work across waits and recovery. Real replay integration remains #959.
