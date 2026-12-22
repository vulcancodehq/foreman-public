# fix(health): keep a skipped or neutral release head from reopening a recovered incident

## What changed

Release publications consisting entirely of skipped or neutral matching checks, with satisfied prerequisites and complete policy evidence, report `none`. They leave recovery at the newest real release result for configured and detected releases. Status and verify show `none`; watch preserves one-time recovery events and fresh-baseline behavior.

## Why

A filtered release job could reopen an already recovered incident and stop ordinary admission without a new publication failure.

## Decisions

Keep pending, missing, failed, mixed publication results and non-head-only policies unchanged. Registration holds still apply to heads awaiting publication checks. The contract stays at version 2 with no config, schema, lint rule or persisted format change. A stale guard that concludes SUCCESS remains indistinguishable from a real publication, and the existing five-commit visibility limit remains.
