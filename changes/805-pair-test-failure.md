# fix(pair): finish background review before test fixture cleanup

## What changed

The start-lock contention test waits for its detached review job to finish before deleting the synthetic repository. A delayed synthetic reviewer verifies that the test cannot return while that job is still running.

## Why

Main CI run 40026638883 failed with ENOTEMPTY in this test's fixture cleanup. The test returned after the background start, while the worker was still writing files inside the directory being removed.
