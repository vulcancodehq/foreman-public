# fix(ci): give the Tracker token read access to checks and workflow runs

## What changed

The `Tracker` workflow's token can now read actions, checks and statuses, in addition to contents, issues and pull requests.

## Why

Since #406, the lint snapshot reads the default branch's check rollup, including each check suite's workflow run. The narrower token got `Resource not accessible by integration`, so every scheduled `Tracker` run had failed since 2026-10-16.

## Decisions

The workflow grants the read permissions instead of the query dropping fields, because lint's snapshot needs main health. `statuses: read` is included so commit statuses are not silently missing from the rollup.
