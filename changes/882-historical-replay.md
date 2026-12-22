# feat(pair): replay historical UI states with private evidence

## What changed

Add standalone plan, run and bounded reviewer sessions for exact historical web commits. Recipes pinned to full commit SHAs, isolated process groups, standard browser-cache discovery and pinned browser settings and a cross-repository QA slot produce private, digested evidence manifests. Include a synthetic application and capture driver, schema, distribution assets and failure/recovery coverage.

## Why

Visual QA needs reproducible historical evidence without an open PR or GitHub writes. The replay records which implementation, reference, fixture, recipe, environment and state produced each artifact and whether cleanup succeeded.

## Decisions

Run recipe scripts from the reviewed revision outside the historical checkout. Use Node's built-in SQLite transaction lock to serialize atomic slot-file replacement without a second stale-owner race. Browser execution uses a separate process group behind the capture protocol so forced cleanup also reaches browser children. Real Playwright fidelity and the credential-free QA account remain the supervised pilot's responsibility.
