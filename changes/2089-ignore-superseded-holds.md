# fix(release): exclude superseded held prereleases from active holds

## What changed

`pnpm release:status` and `pnpm release:cut --watch` no longer list or select a held prerelease that is older than `latest`. `pnpm release:retry` refuses one, with or without its tag. `pnpm release:status <tag>` still reports it.

## Why

An abandoned prerelease is immutable and stays a prerelease on GitHub, so every later report warned about it, and a retry could verify an old release again.

## Decisions

A `latest` release whose own candidate record is still `held_prerelease` supersedes nothing, so a manual edit cannot hide older holds. Without a tag, `release:status` also skips candidate records older than `latest`, so a `latest` release without a record is selected over an abandoned one.
