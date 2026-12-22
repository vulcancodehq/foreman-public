# feat(refine): require design or explicit decision when extending an approved_design screen

## What changed

Visual validation refuses non-Bug drafts that extend another design's approved scenario without a product design issue or a live Decision covering the scenario. The refusal gives the command to file a design issue.

## Why

A scenario for an existing screen could let a draft add a UI section without design coverage for the addition.

## Decisions

For copy, label, or data updates within the approved design, a dated coordinator or founder Decision in the live issue body can record `existing design holds` for the exact scenario path. An identified Decision must still be in force.
