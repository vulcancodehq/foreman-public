# fix(lanes): allow toolchain caches on single-account hosts

## What changed

`foremand` accepts `caches_root` when both lane routes use one account. Launch, resume and doctor use the `primary` cache directory for that account.

## Why

The daemon refused to start when a host configured managed caches and mapped both routes to the primary account.
