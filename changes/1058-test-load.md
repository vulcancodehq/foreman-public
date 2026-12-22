# fix(ci): stop real-process tests timing out under full-suite load

## What changed

Replay cleanup deadlines are an injected dependency (`cleanupTimeoutMs`, default
5 s) covering the recordings read and recipe cleanup stages, and the capture
driver's closing bound. The cleanup, interrupted-replay, verification-worker and
seeded-diagnostic tests now gate their deadlines on the operations and readiness
signals they wait for instead of wall-clock expiry. Readiness and release gates
in the fixture doctor and these tests poll their signal file rather than racing a
directory watcher.

## Why

Every lane in the 2026-11-10 Visual QA batch saw the same real-process tests time
out or expire an operation budget during the full suite while each file passed
alone. A bounded run of two concurrent Pair suites plus the diagnostic file at
doubled load reproduced the interrupted-replay timeout in both suites on its
first run. The reproductions ended at `Operation budget expired: recordings
read`, `recipe cleanup` and `recipe doctor`, and at `diagnostic budget exhausted
during seed validation`; a hung process tree also showed the fixture doctor
waiting with its readiness file already written. Tests no longer depend on a
timer winning against a loaded machine, and no test was skipped, removed or given
a longer timeout.

## Decisions

`cleanupTimeoutMs` is one dependency for both cleanup stages rather than a
separate knob per stage: they share the owner's cleanup path and the same
production default. The real replay child in the repair test is started through a
test fixture that supplies the owner's injected schedule, so the failure is
reproduced deterministically in a real process rather than by raising a bound.
