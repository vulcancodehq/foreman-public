# fix(refine): identify unclosed fences hiding draft sections

## What changed

Refine apply reports the opening line and trimmed fence text when an unclosed Markdown fence hides a draft section heading. The finding appears in human and JSON output, including dry runs, alongside existing missing-section findings.

## Why

Missing-section findings alone pointed authors at a heading that was already present instead of the earlier fence that needed closing.
