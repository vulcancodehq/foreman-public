# feat(qa): install replay dependencies offline in the private clone

## What changed

UI replay validates the PR head's pnpm seed, then defers the offline install until qa-replay has cloned the app and frozen trusted inputs. Failed installs, missing seeds and unsupported lockfiles block the environment without spending QA repair rounds. Dependency material and caches are removed with diagnostic scratch.

## Why

Real web apps need their dependencies before the replay recipe can launch them. Installing in the boundary checkout alone does not populate qa-replay's independent clone.

## Decisions

Reuse the diagnostic seed path and a generic Pair `--setup-argv` option. UI replay refuses online npm installs. The coordinator's recorded pnpm experiment is the live feasibility evidence; this lane uses synthetic tests only.
