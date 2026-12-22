# ci(config): require the Conventional PR title check

## What changed

Foreman's own configuration now requires `Conventional PR title` alongside `Pair review` and `check`. The README lists all three checks for this repository.

## Why

The title determines the release bump, so a title that fails validation must block the PR from merging.
