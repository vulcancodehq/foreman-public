# feat(status): show advisory default-branch health per repository

## What changed

- `foreman status --json` adds an optional `main_health` object to each `repos[]` entry: the newest default-branch commit, the last one that passed or failed with its open incident, and the same for the declared release checks.
- `foreman status` prints one advisory line for each repository that has this object.
- `foremand` evaluates it from its stored commits and cached configuration, without a GitHub request. The field is absent when either is missing.

## Why

Default-branch failures are advisory and no longer appear in the plan, and the watcher announces no failure that was already there at its first observation. Nothing showed an operator at startup that the default branch was red.

## Decisions

- Default-branch health changes neither the exit status nor what the plan admits.
- Only release checks declared in `.github/foreman.yml` are evaluated. Releases detected from workflow files are left out.
- `bootstrap` shares the schema definition but does not populate the field.
