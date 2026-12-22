# feat(coordinator): supervise an already-running watch by heartbeat

## What changed

Route an already-running watch refusal through the status heartbeat. A poll within 10 minutes keeps supervision on the existing watch; a stale or missing heartbeat is reported once for founder action without a start retry. The refusal leaves the AFK re-arm allowance intact, and the coordinator never stops or kills the recorded watch pid.

## Why

A refused second start can leave a healthy watch running. Treating that refusal as a startup failure needlessly stalls supervision.
