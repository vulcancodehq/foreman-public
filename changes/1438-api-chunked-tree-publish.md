# fix(pair): publish large API commits through bounded tree requests

## What changed

API publication builds each commit tree through consecutive requests of at most
100 entries, chaining each result as the next base tree. Complete trees are
verified before creating commits, preserving local commit boundaries and messages.

## Why

GitHub can time out when one tree request contains hundreds of changed paths.
Smaller requests let a lane publish its tested history without splitting commits.

## Decisions

Verify only each completed tree. Propagate tree-request failures without adding
retries, and update the branch only after all commits have been verified.
