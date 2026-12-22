# refactor(pair): run host-independent config cases once

## What changed

Run shared configuration and standalone-package cases once on the canonical runner. Keep the publication matrix and repeated reviews on Codex, with one Claude review covering its result envelope and explicit reviewer model. Retain the schema layer matrix.

## Why

Both host names resolve to the same configuration CLI. Removing duplicate pipelines preserves configuration coverage while shortening the suite.
