# fix(ci): install pnpm deps in routed-parity and align v2 schema-guard map

## What changed

The `routed-parity` job installs the pnpm dependencies before it runs the loopback tests.

The macOS E2E schema guard checks `foreman authority check` against `v2-authority-check`. It no longer checks `foreman authority show`, and lists it with the other commands that have no output schema.

## Why

The loopback tests load `ajv` through the schema guard, so `routed-parity` failed with `ERR_MODULE_NOT_FOUND`. The guard also compared `authority show` with the legacy `authority-show` schema, which the v2 output does not match, so `loopback-visual-qa-and-delegated` failed.

## Decisions

- `authority show` stays without a schema until the contract defines its v2 output.
