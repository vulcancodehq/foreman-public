# fix(pair): accept after-change evidence covering red regressions

## What changed

Pair merge planning and Foreman rearm recognize an `Evidence covers:` assertion linking a passing after-change check to a failed regression. Both readers validate matching passes, ordering and the evidence repeat policy, retaining unresolved failures and the original results and SHAs. Command text stays literal, including JavaScript arrows; ambiguous command pairs clear nothing.

## Why

A repository can use its configured after-change check after reproducing a bug with a focused command, without repeating the focused run solely to clear its expected red failure.

## Decisions

Coverage is a lane-written assertion checked structurally by code and for truth by Pair review. Red-commit and review requirements and refactor or risky-change repeat cadence stay in force. Contract version 2 stays because this PR-body marker adds no schema field or lint rule.
