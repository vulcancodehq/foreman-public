# refactor(test): build expensive fixtures once per file

## What changed

Release-history pagination and draft inventory faults use a small signed repository and injected publisher commands instead of rebuilding the distribution. Doctor setups share one lazily generated PEM string and write separate private key files.

## Why

Avoid a second full release build and repeated RSA generation while retaining every existing case and assertion.
