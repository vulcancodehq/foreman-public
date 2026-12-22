# fix(github): share coordinator read evidence across CLI processes

## What changed

Observational coordinator commands validate their mutable GitHub envelope live and reuse a complete private hydrated generation for at most 60 seconds. Successful commit-pinned file, directory, comparison and workflow evidence is shared across processes with per-key claims, private atomic files and bounded retention. Conditional required-check reads retain their effective identity.

Authority and action entry points explicitly establish fresh read policy, including when invoked from an advisory context. Existing signatures and command JSON remain unchanged.

## Why

Separate CLI processes previously repeated full hydration and charged immutable downloads during each coordinator wake, exhausting a shared credential budget.

## Decisions

Use the issue's file-backed adapter design and coordinator Decision D1's entry-boundary enforcement. Partition by validated host, repository, principal and scope; token rotation does not key App evidence. Unresolved scope disables reuse. Keep live validation cost visible; this change does not eliminate mutable requests or claim production budget measurements.
