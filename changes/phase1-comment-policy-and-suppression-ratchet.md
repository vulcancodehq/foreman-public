# chore(lint): codify code comment policy and ratchet Rust suppressions and fossils

## What changed

Documented the five permitted categories of code comments and removed section banners from the Cargo and Oxlint configuration. The Rust invariant check tracks cast and type complexity suppressions, Rustfmt skips, and comments carrying porting references or orphaned review IDs.

## Why

The budgets prevent those counts from growing and require a lower baseline as findings are removed.

## Decisions

All four suppression ratchets scan Rust code with comments and literals excluded. The fossil ratchet counts markers in Rust comments, including backticked Foreman v1 paths. Changes to the scanner trigger Rust CI and select its focused test locally.
