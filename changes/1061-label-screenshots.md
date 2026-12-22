# feat(pair): label every screenshot in the PR body and the Visual QA review

## What changed

The Visual QA review puts a visible bold label line directly above every image, both in screen sections and in the folded block. Reference labels follow the scenario's reference kind: `approved_design` reads Approved design and `accepted_regression_baseline` reads Accepted baseline with the reference revision's first seven characters. Captures read This PR with the implementation's short SHA, the viewport, and the capture name when a round has more than one screenshot.

`merge-plan` defers or disarms a UI-attested PR when a counted `## Screens` image has no visible label line directly above it, naming the image. The implement skill, Pair READMEs and docs describe grouping `## Screens` by viewport with visible Before, After and optional Design labels.

## Why

In #1851 the labels existed only as image alt text, which GitHub does not display, so readers could not tell the mockup from the web app or the base from the branch. The review also hard-coded Approved design for accepted regression baselines.

## Decisions

Labels are bold lines followed by a blank line and the image, with the alt text repeating the same words without the markers. A label is the nearest non-blank line above a counted image and must contain visible text; the check does not parse its wording. Captures in the folded block append their evidence capture name only when the round has more than one screenshot.
