# docs(agents): let hc-coordinator runs merge with admin rights

## What changed

`AGENTS.md` makes `admin` the standing merge policy for `hc-coordinator` runs in this repository. The coordinator merges the exact commit that every reviewer passed, without arming auto-merge or waiting for `Pair review`. Other sessions and lanes still arm squash auto-merge.

## Why

The founder chose `admin` for these runs. Without the exception, setup asked for a merge policy each time and reported a conflict with the repository's rules.

## Decisions

The run's own reviewers replace `Pair review` for these pull requests. The rules for titles, bodies, issues and change fragments do not change.
