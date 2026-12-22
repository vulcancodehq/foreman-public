# feat(pair): read roles from a protected machine config

## What changed

Pair and Foreman inherit role settings from `/etc/pair/config.json` below user configuration. Both refuse files not owned by root, writable by group or others, or containing invalid or non-role keys. Review results retain the source of configured model and effort.

## Why

The founder can configure lane and delegated reviewer roles in one protected file without allowing lane-writable inputs to choose the reviewer.

## Decisions

The shared path is fixed. Account configuration remains private; the founder creates the optional file after release. Resume retains launch-time roles.
