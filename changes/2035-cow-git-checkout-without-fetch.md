# perf(lanes): eliminate per-lane git fetch during APFS workspace checkout

## What changed

On macOS, `foremand` keeps a read-only Git directory beside each base tree that restricted lanes use, at `<bases_root>/bases/<owner>/<repo>/<sha>.git`. It holds a detached `HEAD` and an index at the base commit, and the mirror's branches as `refs/remotes/origin/*`. Each restricted lane copies it with APFS copy-on-write instead of fetching from the mirror.

Before each launch `foremand` checks the directory against the mirror and sends the lane its digest. The lane copies the directory and uses the copy only if it has the same digest. Otherwise the lane fetches from the mirror as before. A lane also fetches when its workspace is on a different volume.

## Why

The local `git fetch` took most of the time needed to create a lane workspace. With this repository's mirror, preparing one lane fell from 971 ms to 169 ms, and four lanes from 1,737 ms to 298 ms (medians, one local account, without `sudo`).

## Decisions

The digest accepts only the files that `foremand` creates, so an unexpected file, link or loose ref makes the lane fetch. It covers pack files by name and size, because hashing their contents would slow launches of large repositories.

`foremand` prepares the directory when it launches restricted lanes, so existing base trees need no migration and the review and diagnostic sidecars do no extra work. It records the digest beside the directory when it builds it, in `<sha>.git.digest`. Before each launch it replaces the directory if the digest or the mirror's branches differ. The replacement reuses only the pack files of the repository's newest unchanged directory, so it fetches only new objects. `foremand` keeps the four newest directories of each repository.
