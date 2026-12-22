# feat(pair): add hover and keyboard interactions to visual replay

## What changed

Reviewed recipes and bounded reviewer sessions can hover named targets, move keyboard focus and press an allowlisted key before later screenshots. Replay manifests and assessments retain the new request shapes; interactions require video for passing assessment.

## Why

Visual QA can certify hover popovers and keyboard focus rings without clicking their triggers or adding supporting screenshots for each key.

## Decisions

Keep interactions as standalone requests with optional selector maps and a fixed nine-key allowlist. Establish keyboard modality before focusing and verify `:focus-visible`, including after pointer input. Existing recipes and manifests retain their meaning.
