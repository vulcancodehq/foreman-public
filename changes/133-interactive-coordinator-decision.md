# docs(coordinator): record the interactive coordinator decision

## What changed

The design record now describes the interactive coordinator session, watch wakeups, and a generated mechanical handover. It records the founder's decision to delete the headless run path.

## Why

The founder can give rulings and receive feedback in the session as work proceeds.

## Decisions

`foreman-coordinator` is the only coordinator entry point. GitHub remains the backlog and durable decision record.
