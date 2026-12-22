# feat(watch): persist repository watches as launchd services

## What changed

Added watch-service install, start, stop, status and attach commands on macOS. Coordinators attach to saved stdout and stderr offsets while launchd owns the watch independently of their sessions. Status exposes service state and the running Foreman version. Service identities encode repository components without collisions and refuse plists belonging to another repository.

## Why

A coordinator output-reader timeout must not restart the watch or cut across detached Visual QA work. Intentional stops remain disabled until explicitly started, and foreign watches are left alone.

## Decisions

Follow issue #999 decisions D1 and D2: LaunchAgents start at login, retain the install-time environment and checkout, and leave detached QA and PR-check runners to finish. Live launchd validation belongs to the coordinator after merge.
