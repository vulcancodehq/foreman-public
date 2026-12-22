# fix(pair): restore read preapprovals for served Claude reviewers

## What changed

Served Claude reviewers explicitly preapprove reads and searches in the review checkout and read-only Git inspection. Verifiers also preapprove their candidate file. Git output writes are denied. Both host READMEs describe the reviewer account's read boundary.

## Why

The credential subprocess scrub forces Claude Code from plan mode to default mode, leaving candidate-file reads without approval and degrading delegated reviews. Direct reviews retain their existing flags.

## Decisions

Per #791 D1, file access follows the reviewer OS account's permissions. The preapprovals supplement Claude Code's built-in read-only access; they do not confine filesystem reads. The credential scrub remains enabled.
