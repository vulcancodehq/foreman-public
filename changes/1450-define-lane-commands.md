# refactor(cli): declare the lane and supervision commands through the define spec

## What changed

`launch`, `resume`, `stop`, `notify`, `watch`, `watch-service`, `lanes`, `reconcile`, `retire`, `disarm`, `status`, `hold`, `verify`, `pr-ready`, `recovery-prompt` and `credential-broker` are declared through `define`. Their help is generated from the spec. `define` gains the `repo-number`, `flags-only` and `action-repo` modes, a raw `--checkout`, unvalidated repository text, a `usageError` union with a `throw` kind, a declared `badFlag` behaviour and an injected signal. The spec types moved to `src/define-spec.ts`.

## Why

These commands parsed flags and printed help by hand, so each flag was declared twice and help blocks were copied per command.

## Decisions

Usage lines, exit codes, JSON output and budget attribution are unchanged. Generated help lines may differ in alignment, and the `--checkout` line now follows the command's own flags. When one call has a bad positional and also a bad `--start-timeout`, a bad `--route` combination or a bad integer flag value, the command now prints its usage line first. Help goes through an injected `deps.out` writer when the deps carry one, so `define` keeps three parameters.
