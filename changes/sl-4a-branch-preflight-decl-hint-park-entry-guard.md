# feat(lanes): enforce branch ownership preflight, launcher declaration hint, and manual park entry guard

## What changed

- `foreman-relayd` accepts a lane's ref creation, commit or `gh pr create` only for a branch named `<type>/<issue>-<slug>` with the issue of the verified capability. `pair push` refuses other names before it calls the relay. The reviewer and Visual QA refusals name the format.
- Foreman writes `declaration_identity` to the launcher file, and `pair merge-plan` uses it when `--declaration-identity` is omitted. When there is performance evidence to judge, `foreman-reviewerd` computes the identity from the default branch.
- `foremand` parks a lane on request only if GitHub shows an open pull request of its repository and issue with auto-merge armed. A merged pull request settles the lane.

## Why

Lanes learned that a branch name was wrong only after opening a pull request, guessed the declaration identity, and could park for a pull request that nothing would merge.

## Decisions

- Pushes to `pr-pictures` stay allowed, because contract §7 has every lane commit its author screenshots there. A pull request cannot be opened from it.
- The declaration identity from a caller is an expectation. A different one, or an unreadable declaration, blocks with `declaration-differs`.
- The park guard applies on entry. A later disarm, a repeated request and a resume rollback leave the lane parked. `LaneLifecycle.tla` checks this with `ParkEntersArmed`, and a mutation removes the guard.
