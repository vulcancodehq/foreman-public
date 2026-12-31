# feat(pane-bridge): carry harness, model, skill and issue metadata

## What changed

- `vps-observe` shows the skill of lanes, the issues and harness of review jobs and Visual QA assessments, and the role, harness and model of `generation_start` lane log records.
- `foreman-pane-bridge` reads these fields from both sources. A resumed lane, or one on another route, no longer keeps the model and harness of its last generation.
- The bridge can name the issue of a pull request if all its tracked attempts agree on one.

## Why

Logos and pane names need these facts, which Foreman already reports but the bridge and the observer dropped.

## Decisions

- `state.json` stays at version 1, and older files load without the new fields.
- Unknown harness, role or skill values never drop an otherwise valid row or record.
