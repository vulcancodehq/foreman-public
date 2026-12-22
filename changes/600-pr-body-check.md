# feat(ci): generate structured PR body checks

## What changed

Opt-in `ci.body_check` generates a checkout-free `PR body` workflow that checks four exact headings, a 60-line bound and `Closes #N`. CI profile generation and drift track it, and Pair's PR instructions produce the same shape. Foreman enables the check itself.

## Why

A predictable PR body gives reviewers the reason, change, scope and verification in the same places. The check reports structural failures without grading content or adding a required merge gate.
