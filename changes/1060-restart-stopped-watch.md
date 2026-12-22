# fix(watch): restart a stopped watch service when a coordinator attaches

## What changed

`foreman watch-service attach` now enables and starts an installed service that is stopped, using its recorded flags and checkout, waits for its heartbeat and tails its events. Its summary reports `restarted: true` for that case, distinct from a fresh installation. A service stopped while attach waits for its heartbeat still refuses `service-stopped`.

The coordinator skill and `docs/commands.md` describe the restart instead of leaving a stopped service down and notifying the founder.

## Why

A coordinator that started against a stopped service refused to attach and left the repository without a watch, so no Visual QA or PR checks ran and no PR could merge until a founder restarted it. A watch that stays up now needs no founder step.
