# fix(doctor): report missing lane commit status permission

## What changed

`lane-token-scope` now requires broker-requested `statuses: write` alongside its existing repository and permission boundaries. Setup guidance names the App grant, installation acceptance and broker edit order, and records the accepted self-attestation trade-off.

## Why

Broker-issued lane tokens use a fixed permission set. Omitting commit status write can leave locally verified PRs blocked with HTTP 403; doctor previously accepted that set. Confirmation of the deployed configuration and permission changes remain founder steps.
