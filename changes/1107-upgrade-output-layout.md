# feat(upgrade): show structured progress and a clear verdict

## What changed

Upgrade prints each step once on stderr, with coloured status markers, bold titles and indented host, account and helper results. The final verdict names the target or failed-step count, followed by command remedies on separate lines and the session restart notice. Dry runs use the same layout; NO_COLOR always disables colour.

## Why

Duplicated progress and a dense closing summary buried failures and their remedies. JSON stdout and exit codes keep their existing shape and meaning, including across the phase-two child boundary.

## Decisions

Keep display fields out of serialized steps. Carry failed child command remedies in a separate results-file map, which older parents ignore; accept older children without that map.
