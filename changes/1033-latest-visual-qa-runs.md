# fix(pair): show only the latest run per scenario in the Visual QA review

## What changed

Visual QA reviews show one status row and comparison section for each scenario’s latest run on the current head. Screen-level uncovered criteria appear once, while round sections keep the detail id, coverage status and specific reason. Superseded reports, images, findings and receipt digests remain in the collapsed review data.

## Why

Repeated runs and acceptance criteria made reviews difficult to read. The visible review now describes the same latest rounds as the existing screen verdicts, without changing verdicts, coverage rules or merge gates.
