# refactor(test): exercise reporting commands in process

## What changed

Activity, activity report, journal and lanes tests call the existing command entry points in process. CLI children remain for process exit and output wiring and the checks that external tools are not invoked.

## Why

Repeated command graph loading dominated these reporting tests. Keep the reporting assertions while avoiding a CLI process for each argument, policy and state variant.
