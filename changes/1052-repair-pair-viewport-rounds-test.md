# fix(pair): repair the viewport rounds publication test fixtures

## What changed

The `viewport rounds jointly cover a screen without changing their receipts`
test in `packages/pair/test/pair-qa-publish.test.mjs` now declares acceptance
details that name no viewport width, and its uncovered-detail expectations quote
the new text. Every case in the test and its assertions remain.

## Why

The nine subtests failed in the `pair` job on `main` at `4e693fd`, turning the
aggregate `check` red. The test ran each width's scenario with a detail naming
all three widths, and the scenario validator refuses a detail naming a width
other than the scenario's own declared `viewport.width`. The validator is
correct; the fixture was stale.
