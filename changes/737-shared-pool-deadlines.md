# test(tests): replace shared-pool deadlines with readiness gates

## What changed

Sweep concurrency waits for its injected spawn boundary. Restart recovery waits for child progress lines, and diagnostic cancellation waits for a readiness filesystem event. Ledger and notices process concurrency, restart recovery, and diagnostic seed tests run in the serial group.

## Why

Shared-pool scheduling and filesystem load must not exhaust fixed polling windows before a synthetic child becomes ready. Existing behavioural assertions remain intact.

## Decisions

Move the whole diagnostic seed file to serial execution because splitting its cancellation case would require extracting the substantial seed and diagnostic boundary fixture. The other mixed files retain their shared cases and extract small common fixtures. Production lock and process timeouts remain unchanged.
