# fix(pair): clarify pair push lane binding flags and attempt mismatch error

## What changed

The implement skill, its review loop and the Claude host README no longer list `--issue` and `--attempt-id` in the routine `pair push` command. `pair push --help` describes both flags as optional assertions to omit in a Foreman lane. Capability mismatch errors for the repository, issue, attempt and account now name the requested or peer value and the value bound to the token.

## Why

A lane generated a random UUID for `--attempt-id`. The refusal said it "expected" that UUID, so the lane retried with the same value before handing back. The lane's capability token already binds the issue and attempt.

## Decisions

Both flags keep working as a matching pair, and capability verification is unchanged.
