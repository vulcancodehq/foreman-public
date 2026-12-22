# fix(planner): keep release commits from making lane specs stale

## What changed

Release-shaped changes to the root package version and changelog no longer make lane specs stale. Explicit reads or touches of `package.json#version` still become stale.

## Why

Routine release commits made otherwise current lane specs require manual refreshes.

## Decisions

Compare file contents without relying on commit metadata. Fetch text for release-managed files within the existing 10-file limit.
