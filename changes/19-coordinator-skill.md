# feat(coordinator): add episodic foreman-run skill

## What changed

Added a single-file coordinator skill, six synthetic version 1 briefs, and drift tests for its commands, sandbox rules, event table, and brief shape. Coordinator sessions can read lane artefacts but cannot start nested run, watch, or migrate commands.

## Why

A short session can supervise one event batch from Foreman's durable state without carrying context between episodes.

## Decisions

Kept the skill self-contained because the coordinator sandbox cannot read sibling skill files. The test reads command help and the canonical watch event list, so future command changes must update the skill deliberately.
