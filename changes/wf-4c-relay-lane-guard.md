# feat(relayd): add unconditional lane workflow landing guard and dispatch refusal tests

## What changed

- The relay classifies every pull request that a lane merges with `gh pr merge` or arms with `enablePullRequestAutoMerge`, and pins the request to the classified head commit. A plain `--disable-auto` is unchanged.
- A pull request without workflow changes lands with the lane token. One that is eligible for automated landing uses the workflow merge token, in a request that does nothing else. Any other is refused.
- `gh pr merge` needs exactly one pull request number, URL or branch. `enablePullRequestAutoMerge` needs its input in a GraphQL variable.

## Why

Hosts share one lanes App, so a host without a workflow policy could otherwise land a workflow change that another host holds.

## Decisions

- The guard runs on every host. Without a workflow policy for the repository, every workflow pull request needs a founder.
- A branch selector is refused when a fork has an open pull request from a branch of the same name. Use the number instead.
