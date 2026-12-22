# fix(tests): align macOS Seatbelt sandbox probes across CLI and daemon tests

## What changed

The lane wrapper, upgrade asset, and daemon lifecycle tests use the same
Seatbelt probe. It detects an enclosing sandbox even when `FOREMAN_LANE_CAP`
is unset.

## Why

An allow-default probe can succeed inside a Seatbelt sandbox. The tests can
then fail when macOS strips set-ID bits from a fixture or rejects a nested
write-fence profile.
