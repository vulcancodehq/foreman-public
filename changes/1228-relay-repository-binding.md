# feat(relay): bind requests to each lane's launched repository

## What changed

The credential relay checks the nearest registered broker ancestor and refuses requests for another repository before minting a token. Missing binding configuration fails closed. Broker startup registers its process identity and cleans it up on exit; doctor registers temporarily and checks positive access plus an unassigned-repository refusal.

## Why

Keeping tokens outside the lane account did not stop lanes naming another broker-allowlisted repository. Founder-owned bindings constrain requests across primary Claude, Codex and routed lanes. Setup documents the shared installation rollout, real-machine founder checks and accepted same-account planting residual.
