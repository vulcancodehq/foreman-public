# feat(lanes): run lanes with Claude Code when configured

## What changed

Launch, resume, doctor and lane reporting now support Claude Code when `implementer.harness` is `claude`. A wrapper captures the Claude report and preserves its exit status.

## Why

Repositories can choose the implementer CLI that runs their issue lanes.

## Decisions

Resume uses the harness recorded in the ledger, so a config change cannot switch an existing session to another CLI.
