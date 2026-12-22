# feat(coordinator): scope launch, refine and resume to a goal

## What changed

The coordinator forwards optional goal selectors to plan, launch, refine and resume. Each command checks goal membership before acting on an issue.

## Why

An interactive coordinator can supervise one part of a tracker while its commands enforce that scope.

## Decisions

Goals resolve fresh on each call. Repository-wide safety supervision remains unscoped.
