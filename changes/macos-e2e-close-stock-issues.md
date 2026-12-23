# fix(e2e): close each stock issue when its lane ends

## What changed

The stock suite of `scripts/macos-e2e` now closes every issue that it seeds. When a lane's work ends, `withLane` sends a signed `issues` webhook with the action `closed` and waits until `foreman plan` no longer lists the issue as ready. If that fails, the scenario fails.

If the work or the launch fails, the suite tries to stop the lane and close the issue, then reports the original failure. The process lifecycle scenario now reads the first marker of lanes #22 and #23 inside `withLane`, so a missing marker no longer leaves the lane running.

A webhook that seeds or closes an issue is now aborted after 15 seconds, or as soon as the run is interrupted. An interrupted run sends no further webhook.

## Why

A hosted `macos-15` run failed with `Timed out waiting for issue #21 to be ready`. The isolation scenario had stopped its two lanes but left issues #11 and #12 open. `foreman plan` admitted both again, and they filled the default two slots of `lanes.max_parallel`.

## Decisions

- Each update of an issue is at least one whole second later than the previous one. `foremand` compares whole seconds. If two different versions share one, it reads the issue from GitHub, which the stock suite cannot reach.
- The fixture keeps the default `lanes.max_parallel`. A higher limit would hide the open issues.
