# feat(lanes): isolate provider routes in a routed account

## What changed

Provider-route lanes select a separate configured OS account for their entire lifecycle. Routed model files accept only the provider key, the relay admits the routed caller with the existing repository pin, and doctor requires routed isolation for repositories declaring fallbacks. Setup documents provisioning, manual refresh, rollout and cross-account checks. The provider-route guard remains in place.

## Why

Primary Claude subscription tokens and Codex logins must be inaccessible to provider-route models while primary authentication and normal parallel admission remain unchanged.
