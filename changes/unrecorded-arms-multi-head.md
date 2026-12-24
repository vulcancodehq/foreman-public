# fix(webhook): keep distinct pending arm heads in UnrecordedArms

## What changed

- If `foremand` cannot store the arm that a Visual QA pass allowed, it now remembers that arm for each head of the PR instead of one arm for each PR. A late arm for another head no longer replaces it.
- If two passes allow the same head, `foremand` keeps the later one, whichever arrives last.

## Why

A Visual QA wake for an abandoned head could end after `foremand` failed to store the arm of the current head. The late arm replaced the remembered one and was then dropped because its head was no longer current. The next catch-up found nothing to store, so the PR stayed unarmed until another check or review changed.

## Decisions

- An arm for an abandoned head is dropped by its own attempt or by the next catch-up, and closing the PR drops all of its arms. Without storage failures, nothing stays in memory.
