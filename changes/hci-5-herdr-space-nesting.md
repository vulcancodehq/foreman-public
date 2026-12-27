# feat(pane-bridge): integrate Herdr Desktop spaces and dynamic coordinator parent nesting

## What changed

`foreman-pane-bridge` nests the `hc` pane of each lane, review and Visual QA assessment under the live coordinator of its repository: first the newest terminal labeled `foreman_coordinator=<repo>`, then its own coordinator pane. Without either, the pane joins a Herdr Desktop space, which `--hc-space` sets and which is otherwise found from the terminals of the machine. An explicit `--parent` still wins.

`foreman bootstrap <repo> --startup` labels the `hc` terminal that it runs in as the coordinator of the repository.

## Why

Herdr Desktop hides an `hc` terminal that has neither a space nor a parent in one, so mirrored panes were invisible unless someone passed `--parent` by hand.

## Decisions

- A nested terminal never gets a space label, which would turn it into a tab.
- If a discovered parent ends before the pane is created, the bridge falls back to the next choice. A missing `--parent` stays an error.
- The bridge asks for the coordinator's health before anything else and creates no pane until it is answered. Otherwise lanes could be created before the pane that they nest under.
- With several spaces and no match, or several equally good matches, a pane gets no space instead of a guessed one. The working directory of a mirror counts for nothing, because it is the one of the bridge.
- The identifier of a coordinator pane has the repository in lowercase, so `--repo` works in any spelling. A recorded pane of an earlier version in another spelling is replaced at startup.
- Terminals of other machines are skipped before anything reads them, so an unreachable machine blocks no pane and the bridge removes nothing there.
- Labeling the terminal is best effort. It has a two-second limit and never changes the output or exit status of `bootstrap`.
