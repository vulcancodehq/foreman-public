# fix(watch): replay lane exits that were saved but not emitted

## What changed

Watch replays pending lane exits even when its saved baseline lists them, and waits for each output write before clearing the pending record.

## Why

A watch restart or failed stdout write after saving the baseline could silently drop a recorded lane exit.

## Decisions

The pending exit file tracks delivery. A process kill after a successful write but before clearing that file can repeat the event.
