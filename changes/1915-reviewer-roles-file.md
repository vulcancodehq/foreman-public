# docs(pair): point review adapters to the roles file

## What changed

The Claude Code, Codex and Antigravity Pair review adapters and the Claude Code host README name `/etc/foreman/roles.json` as the source of the reviewer model and effort.

## Why

Foreman retired the legacy role-selection layers. Operators use the roles file to configure the reviewer model and effort.
