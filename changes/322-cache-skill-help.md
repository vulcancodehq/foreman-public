# test(skills): cache CLI help output in the skill guidance tests

## What changed

The coordinator and setup guidance tests lazily cache CLI help output per command for each test run. The coordinator test also reuses one lazy global-help result. All documented flag assertions and help-process failure messages remain unchanged.

## Why

Repeated help processes accounted for about 120 seconds in CI. Reusing their output reduces test time as the guidance grows while retaining the same checks.
