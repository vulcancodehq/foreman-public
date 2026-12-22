# fix(pair): fail visual assessments on visible discrepancies despite coverage gaps

## What changed

Validated visual discrepancies produce a failed assessment even when evidence for other details or states is incomplete. Failed reports retain coverage gaps in limitations. Repair loops preserve prior unresolved findings without current matches, including their round open ids.

## Why

Incomplete data states hid actionable visible discrepancies behind an inconclusive verdict. Allowing those assessments to fail must also keep findings on uncovered details open for later verification.
