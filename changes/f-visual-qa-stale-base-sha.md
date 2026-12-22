# fix(qa): resolve live base revision when backfilling non-UI Visual QA

## What changed

Foreman resolves the live pull request base for the evaluated head. It uses that
commit for Visual QA policy, changed-file confirmation, and gate publication. The
cache repair preserves the pull request's update timestamp, and Foreman rechecks
the live revision before publishing a classification.

## Why

A merge to the default branch can advance the base of other open pull requests
before their cached records catch up. Backfill and pull request webhooks can now
classify those revisions as soon as the live base is available.
