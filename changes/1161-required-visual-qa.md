# fix(pair): arm auto-merge while required Visual QA is pending

## What changed

Pair can arm an approved head while its required Visual QA check is missing or pending, and keeps an already armed PR armed. Shadow QA still holds arming or disarms. Failed and cancelled QA checks retain their blocking behavior.

## Why

GitHub already holds an armed PR until required checks pass. Waiting to arm could leave approved PRs unarmed after the lane exhausted its QA wait.
