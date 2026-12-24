# perf(lanes): consolidate launch sudo calls into workspace-op prepare-launch and prepare-batch

## What changed

- A restricted launch or resume uses two `sudo` calls instead of four. One lane command, `workspace-op prepare-launch` or `prepare-resume`, prepares the workspace, the private tmpdir and the launcher file and checks the model credentials. The other call spawns the lane.
- A batch prepares all its lanes of one account with a single `workspace-op prepare-batch`, so `N` lanes use `1 + N` calls instead of `4N`. It works on up to 16 lanes at a time, and a lane that fails removes only the files created for it.
- A checkout starts two fewer `git` processes. Foreman writes the temporary `safe.directory` file and the `origin` remote itself.
- `foremand` logs `prep_ms`, `spawn_ms` and `total_ms` for each launch batch, measured from admission to the last activation.

## Why

Each restricted lane paid for four `sudo` starts and seven or eight `git` starts before its harness ran, which grew with every lane in a batch.

## Decisions

- The sudoers rule is unchanged. The request travels on stdin, so launcher contents never appear in the arguments or in errors.
- A batch still fails as a whole: when any lane fails, Foreman rolls back its siblings.
- `foremand` accepts only paths that it asked for in the reply, because the reply comes from the lane account. If a reply is missing or unusable, a launch reclaims its own workspace and tmpdirs, unless every reply for that lane says that the workspace already existed. A resume reclaims only tmpdirs and never touches the workspace.
- The request names three possible tmpdirs, so a name that is already in use does not cost another `sudo` call.
- `prepare-batch` raises its own soft limit on open files. `launchd` gives the daemon 256, which 16 concurrent checkouts can exceed.
- The earlier `provision`, `resume` and `private` operations stay, because a running daemon can call a newly installed binary until it restarts.
