# fix(supervision): pr-opened payload, main-head refresh and fast-forward notice

## What changed

`watch` includes closing issues, branch, head and auto-merge state in `pr-opened`, and refreshes its snapshot after a default-branch head change. `verify` fast-forwards only when its default-branch checkout is behind the remote-tracking ref.

## Why

The coordinator needs the PR details without an extra request, and must refresh derived states after a direct push. Equal checkouts should not report or attempt a fast-forward.

## Decisions

The PR fields come from the existing watch poll. A dry-run verify uses the last-fetched remote-tracking ref.
