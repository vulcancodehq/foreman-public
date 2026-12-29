# feat(coordinator): enforce single-owner full-duplex event reader during refinement

## What changed

The coordinator keeps one `foreman events` reader armed while refinement workers draft and verify. It handles an event batch or a worker completion, whichever comes first, and refills free slots with `foreman refine --next` without `--count`.

The new offline command `foreman refine pass-state` records the pending reader, the event cursor and the `in_progress`, `tried` and `written` issues in one private file. It refuses a second pending reader, a cursor that goes back, and a reservation of an issue that is in progress or written. A new pass keeps active and open written issues and frees the rest.

The coordinator fetches again only when a pinned commit is missing locally. On Codex, merge discovery still waits up to the poll interval while a worker runs, and the skill says so.

## Why

The coordinator stopped reading events until its refinement pass ended, so merges waited minutes for the next draft. Reading during refinement needs a mechanical guard, because an event and a worker completion can both ask for the same candidate or reader.

## Decisions

The command runs before the reader or draft starts, so a refusal prevents the duplicate. The state is local to one coordinator session, with no daemon or database change.
