# feat(measure): judge and publish performance evidence

## What changed

Judge stored observations with ordered eligibility and interval-statistic rules, publish a versioned public decision through the Foreman App, and preview or republish it with `measure refresh`. Record published ticketed judgements in a durable, deduplicated local results log.

## Why

Performance evidence needs a deterministic verdict bound to the reviewed workload, accepted budget, current specification, parameters and staging authority before arming can trust it.

## Decisions

Compare thresholds using exact decimal products and retain every config-valid unit in decisions and logs. Follow #1360's ordered verdict rule and newest-App-check selection contract. Keep private evidence and attempt details out of publications; unavailable budgets and unbounded or unavailable statistic bounds are null. Publication and network reads remain outside the local store lock.
