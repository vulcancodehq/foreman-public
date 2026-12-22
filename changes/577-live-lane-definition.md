# fix(lanes): share recorded process identity across lane consumers

## What changed

Lane reads, admission, verification, re-arm and watch share the resume process identity check. Missing processes and reused pids free slots without waiting for watch. Lanes projects an exit reason; status alerts on unrecorded exits. Read commands leave the ledger unchanged. Launch records the pid and start time together after spawning, and process start reads use the C locale.

## Why

Ledger status and pid existence alone kept dead lanes occupied or mistook unrelated processes for running lanes. A shared conservative verdict keeps uncertain identities occupied and lets watch record confirmed exits safely.
