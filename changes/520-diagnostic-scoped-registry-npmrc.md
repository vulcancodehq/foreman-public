# fix(supervision): accept scoped HTTPS project registries for diagnostics

## What changed

Diagnostic seed preparation and execution accept credential-free HTTPS scoped registry mappings in project `.npmrc` files. Account configuration, YAML registry settings, unsafe URLs, credentials and transport overrides remain refused without exposing values.

## Why

A project can select a private scoped package source while the founder supplies credentials only during explicit seed preparation. Diagnostics continue to install offline from the prepared seed.
