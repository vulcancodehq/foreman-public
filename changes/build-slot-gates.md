# perf(scheduler): grant 3 build slots by default and queue local Cargo gates

## What changed

`foremand` grants 3 build slots by default instead of 6. `AGENTS.md` tells every session on a shared Mac to run workspace-wide Rust checks through `foreman exec --slot build`. Pair's implement skill tells Foreman lanes to wait up to 10 minutes for a slot instead of failing at once when all slots are busy.

## Why

One Cargo build can use every core, so 6 at once overloaded a 12-core host. Founder-started sessions ran Cargo without a slot, so the limit never applied to them.

## Decisions

- `governor.max_builds` still overrides the default.
- A check runs without a slot only if `foreman` is not installed or cannot connect to `foremand`. A busy host is never a reason to skip the slot.
- No slot is reserved for lanes, and waiting callers have no order.
