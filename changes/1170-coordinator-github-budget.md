# fix(github): reserve shared capacity for automated coordinator reads

## What changed

Coordinator reads carry a global `--automated-read <owner/repo>` origin marker, select the existing owner App where permitted, and reserve shared credential and bucket capacity before transport attempts. Budget deferrals include a structured UTC eligibility time and remain deferrals through command and optional-evidence handling. Coordinator guidance and its scenario keep local child supervision active while heavy reads wait for recovery.

## Why

Automated coordinator CLI processes previously retained the foreground operator exemption, allowing concurrent reads to consume capacity reserved for founder operations.

## Decisions

Keep origin, credential, authority and evidence freshness independent. Retain version-1 budget observations and store admission reservations separately under the same short lock. Bound REST pagination per page and GraphQL connection work per attempt; retain uncertain spending until reset. Coordination covers participating processes sharing one OS account and state root.
