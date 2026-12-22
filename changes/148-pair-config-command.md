# fix(doctor): point the Pair fix at /pair:config

## What changed

Doctor now names Pair's config command for Claude Code and Codex when the global Pair settings differ. The setup docs use the current reviewer setting names.

## Why

Pair renamed its config command and reviewer settings; the previous fix directed users to a deprecated command.
