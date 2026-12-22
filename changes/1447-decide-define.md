# refactor(decide): declare the command through the shared spec

## What changed

Declare decide flags and generated help through define, with the handler and authority modes in the decide domain module. Keep usage, refusal rules, exit codes, JSON reports and injected dependencies unchanged.

## Why

Remove the duplicated parser and help declarations while keeping the GitHub write boundary intact.
