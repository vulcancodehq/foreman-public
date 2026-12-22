# feat(authority): allow every grantable class for up to 365 days

## What changed

Every grantable authority class, alone or mixed with others, accepts an expiry up to 365 days after issuance or renewal. Adding classes no longer requires shortening an existing expiry. Readiness and reminder renewal commands propose 365 days.

## Why

Unattended supervision should not require monthly founder renewals. Existing version-1 grants keep their recorded expiry, including revoked grants; no migration is needed.
