# feat(visual-qa): overlap assessments with replay capture

## What changed

Visual QA runs one replay alongside up to two assessments. Failed head assessments queue their merge-base capture ahead of the next waiting head replay. Final rounds are recorded in screen order and published as one complete set.

## Why

The replay slot can capture the next screen while the model judges existing evidence, reducing idle time in a round. Stops drain in-flight work, retain the completed prefix of rounds and leave unrecorded screens for the next run.

## Decisions

Keep scheduling inside the command with its existing dependency interfaces. Any replay cleanup failure takes precedence over other stops, preserving the terminal hold on the head; other failures retain screen-order precedence. Carry, reuse, incremental assessment and baseline comparison retain their current inputs and compatibility fallbacks.
