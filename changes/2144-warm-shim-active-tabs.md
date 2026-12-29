# fix(diagd): keep the warm browser shim alive while replays use it

## What changed

A replay that needs another Playwright or browser version now waits until every active tab and replay lease on the warm shim ends. Later requests queue behind the waiting switch. Cancellation, the replay deadline and daemon shutdown all end the wait.

## Why

`foreman-diagd` shares one warm shim across concurrent replays. A replay pinned to another version used to kill the shim, which failed the tabs still open on it.

## Decisions

Version switches are serialized over one shim instead of pooling shims, so memory use stays bounded. The timeout of a replay against a supplied `app_origin` now includes the wait for the browser.
