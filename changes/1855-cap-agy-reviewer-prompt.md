# fix(reviewerd): cap Antigravity prompts and show candidates before diffs

## What changed

The reviewer daemon fits Antigravity prompts to 128 KiB and marks inline diffs
it shortens. Split verification puts candidates before the diff and its file
list for every backend.

## Why

Antigravity can silently truncate oversized prompts, hiding parts of the diff
and the findings a verifier is there to check.
