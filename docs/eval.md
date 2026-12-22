# Eval cases (retired in Foreman v2)

The legacy TypeScript `scripts/eval/` harness and `eval` CLI command were retired during the Foreman v2 cutover.

- Repository skill, CLI, contract, and prose consistency checks now run deterministically through `pnpm test:repo` and `pnpm test:workflow` (using the static Rust CLI inventory in `test/support/rust-inventory.ts`).
- Pinned host integration and loopback plugin/skill checks run locally via `pnpm test:hosts`; see [development](development.md) and [testing](testing.md).
