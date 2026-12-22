# fix(run): skip stopped-session investigation and use fixed-string searches

## What changed

The coordinator skips investigation after a normal stopped session. Failed and timed-out session investigation reads only bounded run logs and counts denials with fixed strings. The coordinator and drafter use fixed-string git searches and directory paths.

## Why

Regex searches, shell globs, and a read outside the allowed directories caused permission denials during a refining episode.

## Decisions

Keep the run command's session permissions unchanged. The coordinator will check the next live refining episode after merge.
