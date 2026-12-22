# fix(packaging): sync foreman-roles-helper version in Cargo.lock

## What changed

- Updated the `foreman-roles-helper` workspace package version in `Cargo.lock` from `0.280.16` to `0.280.17` to match `Cargo.toml` after release commit `be28b89b` raced with #1750.

## Why

- `cargo metadata --locked` requires every workspace member's `Cargo.lock` entry to match the workspace version in `Cargo.toml`.
