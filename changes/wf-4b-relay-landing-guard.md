# feat(relayd): add workflow PR classifier and founder workflow landing RPCs

## What changed

- The founder can call `relay.classify_workflow_pr` to learn whether a pull request, at one exact head commit, changes no workflow file, is eligible for automated landing, needs a founder, or could not be verified.
- The founder can call `relay.workflow_land` to merge an eligible pull request or arm auto-merge on it. The relay classifies the pull request again first, and uses the workflow merge token only for that one mutation.
- Lanes are refused both operations. A PR-only relay refuses every landing.

## Why

A pull request that changes `.github/workflows/*` may land without a founder only when every change is proven safe. `foremand` needs one place that decides this and holds the token for it. Nothing calls these operations yet, and lane merge requests are not guarded until a later PR.

## Decisions

- The relay reads the pull request again after it lists the files. If the head, the base or the file count moved, the verdict is `unknown`.
- Both names of a renamed file count as changed. A file list that does not match the pull request's file count is `unknown`.
- A workflow pull request whose base is not the default branch, or that changes more than 16 workflow files, needs a founder.
- A host without a workflow policy for the repository holds every workflow pull request.
