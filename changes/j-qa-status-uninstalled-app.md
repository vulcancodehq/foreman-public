# fix(qad): degrade qa.status cleanly when Visual QA App is not installed

## What changed

Optional Visual QA status requests return a projection when the repository is outside the Visual QA App's installation or broker configuration.
`pair status-qa` exits successfully and displays `state=unconfigured`. JSON includes `checks_readable: false` and `unavailable_reason: "qa_app_unconfigured"`.

## Why

Repositories without Visual QA can query status when the broker cannot mint a repository-scoped QA token.

## Decisions

An unconfigured response leaves verification undecided. Required Visual QA requests and QA operations that assess, publish, or change a gate still fail on token errors. Optional status requests still propagate broker transport, authentication, and server failures.
