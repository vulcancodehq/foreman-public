# fix(doctor): reject invalid options using the installed Pair schema

## What changed

Doctor's existing `pair-config` check validates the launcher config layer against the implementer host's installed Pair schema. It reports rejected keys with their values and corrections, and diagnoses missing, incompatible or ambiguous schema capabilities.

## Why

Invalid pass-through options such as `pair: {triage: true}` previously passed doctor and failed only when Pair read the lane launcher.

## Decisions

Reuse the existing host plugin listing and leave cross-key compatibility to Pair after layers merge. Configurations without Pair options retain the existing probes and require no schema read. No tracker contract or Pair semantics change.
