# fix(visual): preview delegated acceptance and silence schema warnings

## What changed

Acceptance-only Visual QA dry runs preview success under a covering grant when Pair review has succeeded, naming the grant, revision and decision issue without writing or publishing. Other helper conclusions and uncovered acceptance retain their outcomes.

The visual attestation schema explicitly types the three conditional obligations arrays, removing strict type warnings without changing valid documents.

## Why

A dry run discarded a resolved delegation and incorrectly requested a founder bypass that the live run did not need. Shared schema compilation also polluted Visual QA command diagnostics with three warnings.
