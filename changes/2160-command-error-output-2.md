# fix(contract): align the command error schema with live CLI errors

## What changed

`contract/schema/command-error.schema.json` is now `urn:foreman:output:2:command-error`. It accepts `exit` 1 or 2 and an optional non-empty `code`, and no longer accepts the retired `deferred` property. Tests validate the JSON that the CLI prints for daemon errors, tracker conflicts, origin mismatches and lane `gh` wrapper findings.

## Why

The schema allowed only `exit: 2` and rejected `code`, so real coded errors and exit 1 findings failed validation.

## Decisions

`exit: 1` is not tied to a particular `code`, because some findings carry none. CLI output and exit statuses are unchanged.
