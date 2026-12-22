# fix(lanes): take route models from the roles file

## What changed

Configure implementer models and effort per harness in `/etc/foreman/roles.json`. Explicit primary routes require a configured harness, and automatic failover skips harnesses with no entry. `foreman config --explain --route` reports the selected route, model and effort.

## Why

Cross-harness launches could use a built-in model or the harness CLI's defaults. Foreman now supplies the selected model on every native invocation.
