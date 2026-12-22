# fix(visual): remove exempt paths from scenario obligations

## What changed

Visual QA ignores files matched by exemptions with nonblank reasons when finding UI and shared areas. Exempt-only changes owe no scenarios; mixed changes still owe the matching areas’ recipes. Explicit scenario declarations and acceptance input checks remain effective.

## Why

Generated clients, tests and other exempt files inside UI globs incorrectly required unrelated visual replays. The same filtering also removes false visual readiness gaps during refinement.
