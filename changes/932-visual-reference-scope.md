# feat(pair): scope visual references to one viewport

## What changed

Add optional `reference.scope: "viewport"` to visual QA scenarios. A full-viewport capture can establish complete detail coverage alongside supporting scroll, region or click captures, including in stored assessments consumed by repair. Supporting captures alone remain partial, and discrepancies still fail assessment.

## Why

A reference of the first viewport should allow a clean scrolled panel to pass and repaired findings to resolve. Existing declarations retain their coverage behavior and review identity.
