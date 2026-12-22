# fix(visual): bound QA retries after unaffected runs and helper failures

## What changed

Default-branch QA settles an existing attempt as passed when the commit has no affected scenarios. Commits without a record still return unaffected without creating one. PR coverage-helper failures use the existing exponential backoff and six-attempt limit, even when gate fingerprints are missing or change.

## Why

A transient default QA hold survived later unaffected runs, relaunching on every watch poll without spending another attempt. PR helper failures could also relaunch on fingerprint changes, exhausting the shared GitHub budget.
