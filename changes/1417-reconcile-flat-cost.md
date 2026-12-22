# refactor(reconcile): read merge evidence only for lanes that can still owe an action

## What changed

`foreman reconcile` no longer reads lane merge evidence for `merged` lanes whose work is finished and verified. It still reads it for every other inactive lane, and for a `merged` lane whose issue is open, that has a ledger question row, or whose issue a merged PR behind one of the newest five main commits closes or names by branch. The merge read now follows the watch poll. The open pull request read behind disarm decisions requests at most 20 closing issues and 20 labels per issue.

## Why

Reconcile read closing pull requests and check rollups for every historical lane on each run, so its GitHub cost and run time grew with lane history. The output for the same repository state is unchanged.

## Decisions

- A `merged` lane is the ledger's record of a verified lane: verify ends it as `merged`, and `currentLaneMerge` already ignores it.
- The disarm read keeps its fail-closed truncation error at the lower limits; a pull request closing more than 20 issues, or an issue with more than 20 labels, fails the read.
