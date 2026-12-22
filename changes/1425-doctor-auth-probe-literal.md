# fix(doctor): pass the gh auth status probe as literal arguments

## What changed

Doctor's local credential probe passes `gh auth status --active --hostname github.com --json hosts` as an array of literal arguments again, so the GitHub boundary test recognises it as the allowed `auth status` probe. The command and its output handling are unchanged.

## Why

#1422 built the arguments with `.split(" ")`, which the boundary test reads as one argument and reports as a `gh` call outside the transport, turning `main` red at 57dd1ea.
