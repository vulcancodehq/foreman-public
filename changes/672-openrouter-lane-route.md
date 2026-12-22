# feat(lanes): run Claude implementers on explicit OpenRouter routes

## What changed

Launch accepts a declared Claude fallback route. The ledger retains the route for resume and notify; admission and dry runs check the key without exposing it. The lane boundary supplies provider credentials only to routed lanes. Pair records the provider, attributes the routed model and removes route overrides from reviewer and verifier environments.

## Why

Manual fallback routing lets lanes use OpenRouter while reviewers retain their own models and subscription login.

## Decisions

Use the spike's preset verbatim, preserve the recorded model across restarts, and keep automatic selection and queued route requests for later work.
