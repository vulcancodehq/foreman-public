# feat(health): alert on detected default-branch release failures

## What changed

Status and watch detect publication workflows when no release policy is configured, report their source and alert with failing job and run evidence. The coordinator reports detected failures to the founder.

## Why

Repositories with local PR validation can publish through Actions without declaring main health, leaving release failures invisible to coordinators.

## Decisions

Config takes precedence. Detected releases remain advisory and recover only after the head passes; configured releases retain existing recovery and admission behavior. Workflow reads are cached by default-branch SHA in watch.
