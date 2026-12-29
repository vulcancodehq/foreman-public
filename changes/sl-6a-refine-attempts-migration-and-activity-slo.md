# feat(telemetry): add 0023_refine_attempts migration and foreman activity --slo

## What changed

- `foremand` stores the outcome, failure code and stage latencies of every `refine --apply` attempt, also of dry runs, refusals and errors, for 90 days. `observability.list_refine_attempts` lists them.
- `foreman telemetry export` writes them as `refine_attempt` records.
- `foreman activity --slo` reports the share of eligible time without a running lane, the delay of admitted launches behind another refinement, and how refinement attempts ended.

## Why

Refinement churn and idle capacity could only be estimated from events, which do not say whether work was eligible.

## Decisions

- Time without valid admission evidence is reported as unknown. It is in no numerator or denominator, and an unknown ratio is `null`, not `0`.
- An admission record is valid for at most 31 minutes, because `events --wait-batch` waits up to 30.
- Records hold closed codes, numbers and IDs only. The export leaves out the hash of the issue body.
