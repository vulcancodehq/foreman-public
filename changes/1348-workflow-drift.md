# fix(pair): refuse upstream workflow drift before API publication

## What changed

API publication and dry runs fetch the declared default branch and refuse upstream workflow changes in paths the lane did not change, before writing Git objects or refs. The error names the branch, paths and rebase remedy.

## Why

A lane head that predates an upstream workflow change can require workflow permission when creating a branch, stranding finished work behind a GitHub 403. Lane tokens deliberately lack that permission.

## Decisions

Lane-authored workflow changes remain outside the refusal. Missing common history retains the existing GitHub diagnostics. Git transport is unchanged.
