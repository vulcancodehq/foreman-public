# feat(setup): add interactive foreman-setup skill

## What changed

Added the packaged setup skill and Codex metadata, its command-boundary tests, and the README and design decision for interactive onboarding.

## Why

Founders need a guided path from doctor findings through a verified configuration PR and reviewed issue conformance.

## Decisions

The skill uses issue-write for approved bodies and relations. Labels, type and milestone remain founder steps until #235 extends edit mode.
