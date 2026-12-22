# fix(tests): wait for a positive GitHub abort child pid

## What changed

The watch-poll abort test waits for a positive integer pid before aborting its fake GitHub child. Its fake child first writes an empty marker and delays the pid write to exercise the incomplete-marker window.

## Why

Reading the marker between creation and content publication previously accepted pid 0, making an otherwise successful transport abort check fail.

## Decisions

Keep the existing 200-attempt budget, failure message and shared fake helper. Empty, invalid and non-positive marker values continue waiting; production transport behavior is unchanged.
