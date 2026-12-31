# feat(pair): calibrate medium review findings by reachability and harm

## What changed

The review rubric asks every blocking `medium` defect to show that a real producer or caller can reach it and that the harm is material or lasting. Rare gaps in fail-closed best-effort heuristics and transients that heal by the next poll are `low` advisories or no finding.

## Why

Reviewers blocked merges over states that no producer emits and glitches that the next poll repairs.

## Decisions

The `blocker`, `high`, intent and `divergence` rules keep their force. Repeated wording elsewhere in the rubric is shortened because the embedded prompt had 217 bytes of headroom.
