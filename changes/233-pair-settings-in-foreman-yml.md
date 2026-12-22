# chore(lanes): move foreman's Pair settings into .github/foreman.yml

## What changed

Set this repository's lane implementer effort to medium in `.github/foreman.yml` and remove `.pair.json`.

## Why

Foreman now accepts Pair settings in its repository config and passes them to its lanes.

## Decisions

Keep the implementer model in the global Pair config. A manual Pair session outside Foreman now inherits effort from the global file.
