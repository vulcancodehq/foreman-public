# perf(git,doctor): compare snapshot packed-refs in-process and check caches and worktrees for Spotlight

## What changed

- `foreman-git`'s warm Git snapshot reuse path (`ensure_git_snapshot`) now validates the snapshot's already digest-checked `packed-refs` file against the mirror's branch listing in-process instead of spawning a second `git for-each-ref` subprocess.
- `foreman doctor`'s macOS `spotlight_indexing` check now also inspects configured `caches_dir` (when present) and existing `.worktrees` directories under registered repositories' `checkout_path`, without causing `Skip` on hosts with `caches_root: null` or repositories without `.worktrees`.
- `.github/workflows/ci.yml` (and the matching check lists in `AGENTS.md` and `docs/development.md`) now include `.cargo/config.toml` in the `rust` CI path filter.

## Why

- After `#2046`, every warm restricted-lane launch still spawned two `git for-each-ref` processes during snapshot validation. Comparing the single mirror listing against the already verified, loose-ref-free `packed-refs` removes the extra subprocess while keeping strict ref and `refs/replace` rejection.
- Unexcluded `.worktrees` and `caches_dir` directories caused sustained Spotlight indexing churn even while `foreman doctor` passed `spotlight_indexing`.
- Config-only edits to `.cargo/config.toml` (introduced in `#2050`) previously bypassed the `rust` CI path filter.

## Decisions

- Kept `check_refs` via Git on the cold snapshot build path (`check_current`) as an independent cross-check against Git's own ref parser; only the warm reuse path uses in-process `check_packed_refs`.
- Treated `caches_dir` and repo `.worktrees` as optional additions to `spotlight_indexing` rather than required `ROOT_FIELDS`, and checked `symlink_metadata().is_dir()` so missing or symlinked `.worktrees` paths never turn a healthy host into `Skip`.
