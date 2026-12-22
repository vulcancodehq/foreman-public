# feat(coordinator): refine launchable candidates first and launch in the same wake

## What changed

The plan orders refinable candidates that do not conflict with running work first. When slots are free, the coordinator can draft up to that many candidates in parallel and launch newly ready work in the same wake.

## Why

Refining a candidate that cannot launch can leave a slot idle while other candidates are ready to refine. The same-wake launch removes the wait for another watch event after apply.
