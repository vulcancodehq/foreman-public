# fix(cli): list each command's options in --help

## What changed

Every command now prints its usage and accepted options on stdout for `--help`. Global help lists shared option lines once.

## Why

Users could not discover a command's flags, including goal selectors, from that command's help.

## Decisions

Each command continues to parse `--help` itself, preserving its existing argument handling. The shared help lines are reused by commands so their descriptions match global help.
