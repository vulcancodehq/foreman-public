# fix(pair): synchronize API pushes in single-branch clones

## What changed

API publication adds the published branch to origin's fetch configuration when Git cannot set its upstream. Local HEAD, the tracking ref and `@{push}` then resolve to the published head, including on repeated pushes.

## Why

Single-branch and shallow clones can fetch the published commit explicitly but refuse upstream setup when their fetch refspec covers only the default branch.

## Decisions

Try Git's upstream setup first, then use `git remote set-branches --add` and retry on failure. Existing wildcard fetch configuration needs no change.
