# fix(relay): preserve repository context for repo view

## What changed

The lane credential relay client supplies the resolved repository to `gh repo view` when no positional repository is given and preserves explicit repository arguments. It starts sudo from `/` to avoid shell startup warnings for unreadable lane working directories.

## Why

The relay runs gh in an empty directory, where `repo view` cannot infer the checkout's origin. Pair review and landing depend on this command to resolve their repository.
