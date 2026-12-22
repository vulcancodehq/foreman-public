# ci: run PR title and tracker lint on llm-box behind CI_RUNS_ON

## What changed

The `Conventional PR title` and `Tracker lint` jobs read the organisation variable `CI_RUNS_ON` for their runner. Set to `["self-hosted","llm-box"]`, they run on the self-hosted `llm-box` runners; unset, they stay on `ubuntu-latest`.

## Why

The organisation is close to its monthly Actions quota, and the title check bills a full hosted minute for about two seconds of work.

## Decisions

One organisation variable is the switch, so clearing it returns these jobs to hosted runners without a code change. The `ci.yml` suites and `release` stay hosted until these jobs have run on `llm-box` for a few days.
