# fix(health): recover detected release incidents past commits with no release result

## What changed

Workflow-detected release incidents recover at the newest commit with a release result, skipping commits without one. Watch emits recovery once for that commit, including when it is behind a release commit with no checks.

## Why

Successful publication can push a `chore(release): …` commit without checks. Evaluating only that head kept recovered release incidents open indefinitely. A pending or failed newer release result still blocks recovery.
