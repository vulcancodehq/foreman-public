# feat(issue-write): set spec, priority, area, type and milestone in edit mode

## What changed

Existing issues can receive contract labels, an existing issue type and an open milestone through issue-write. The setup skill applies approved conformance rows through this command.

## Why

Setup can complete approved tracker conformance without leaving these fields as founder steps.

## Decisions

`spec: ready` remains reserved for refinement; `spec: draft` is the only spec value edit mode accepts.
