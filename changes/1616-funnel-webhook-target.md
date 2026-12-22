# fix(doctor): validate Tailscale Funnel webhook proxy target and document GitHub webhook setup

## What changed

`foreman doctor` warns when the Funnel webhook handler points to the wrong target or the target is unreadable. It prints a repair command using the listener address. Setup now covers Foreman App subscriptions, delivery verification and duplicate hooks.

## Why

Tailscale strips the mount path before forwarding. The old command sent deliveries to `POST /`, where `foremand` returned 404 even though doctor passed the route.

## Decisions

Check the exact bind address and receiver path in both JSON and text output. A warning makes `foreman doctor --strict` exit 1 while keeping webhooks optional.
