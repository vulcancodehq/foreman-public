# fix(pair): repair the QA repair test assessor fixture

## What changed

The synthetic assessor in `packages/pair/test/pair-qa-repair.test.mjs` now
returns `severity: "minor"` instead of `"cosmetic"` for its discrepancies.

## Why

The assessor's model schema limits discrepancy severity to `major` or `minor`.
The fixture's out-of-set value made every assessment malformed, so the repair
loop refused to start and the file's tests failed. The fixture now matches the
schema; no production behaviour, assertion or test was changed to pass.
