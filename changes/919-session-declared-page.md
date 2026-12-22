# fix(pair): start visual QA sessions on the declared page and let covered details fail

## What changed

A replay `session` performs the selected check's captures that precede its first screenshot before it reports readiness, so reviewer inspection starts on the declared page. The assessment reviewer is told that coverage status means evidence completeness, so a detail with visible drift is covered and its mismatches are discrepancies.

## Why

In the second supervised pilot calibration run, an inspection screenshot showed a different, still-loading page under the declared state, and the reviewer marked fully visible details as partial whenever they had drift, so no assessment could fail.

## Decisions

Session setup replays exactly the captures before the first screenshot; later navigation stays a reviewer request. Coverage rules in code are unchanged.
