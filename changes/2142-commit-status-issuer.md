# fix(ingress): use one commit-status issuer across webhooks and sync

## What changed

Status webhooks and delta sync now derive the issuer of a commit status with the same function: `status:<login>`, from the webhook `sender` or the REST `creator`. A missing or blank login leaves the issuer absent, which health reports as `unknown`.

## Why

Webhooks preferred the commit author, so one commit status became two checks with different issuers. The stale one could hold up arming and main-health recovery.

## Decisions

- An absent issuer is stored as no issuer, as it is for check runs, instead of the invented `status:github`.
- Without an issuer, a check run and a commit status of the same name stay separate; the run id tells them apart.
- A `{name, app}` health entry never matches a check without an issuer, even for an App named `unknown`.
- Failures saved with `status:github` are read as `unknown`, so they still recover after an upgrade. Failures saved under a commit author are not remapped, because the author does not show who created the status.
