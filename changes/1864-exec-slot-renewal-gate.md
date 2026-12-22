# fix(e2e): gate the exec slot renewal test on its heartbeat

## What changed

The mock daemon's first heartbeat unlocks the child command's stdin. The test verifies that the granted lease is renewed before its single release.

## Why

The previous three-second deadline could expire on a loaded runner before the heartbeat reached the mock daemon.
