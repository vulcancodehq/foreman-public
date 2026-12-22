# fix(watch): re-alert review-blocked when a resumed lane exits again on the same head

## What changed

Watch keys review-blocked alerts by PR, head, and exited lane attempt. A second exit after resume emits a new alert, while unchanged polls stay quiet.

## Why

The previous PR and head key suppressed a new exit on the same head, leaving the coordinator without a new stuck-lane signal.

## Decisions

Watch reads attempts from the existing ledger and keeps prior keys while the PR remains open. Older saved keys cause one alert on upgrade; no migration is needed.
