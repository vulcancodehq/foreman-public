# fix(test): isolate fallback route variables from the suite

## What changed

The shared hermetic test support removes ambient fallback route credentials,
model settings, and token limits before tests and their child processes run.
Tests that exercise routed lanes continue to set their own synthetic values.
The Pair discussion attribution test explicitly selects its primary provider.

## Why

Running the suite inside a fallback lane inherited route settings that made
primary launch environment assertions fail. The suite now starts with the same
route environment regardless of the shell that runs it.
