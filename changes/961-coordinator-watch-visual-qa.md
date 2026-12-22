# feat(coordinator): start Visual QA scheduling with watch

## What changed

The coordinator starts watch with `--run-visual-qa <checkout>` alongside PR checks. Its permitted invocation matches, and the existing command consistency check requires all three scheduling flags on every coordinator watch command.

## Why

Enrolled PR heads need automatic classification, gate refresh and UI replay without a separate watch invocation. Repositories without `visual_qa` remain unenrolled.
