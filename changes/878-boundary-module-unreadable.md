# fix(lanes): name an unreadable boundary module

## What changed

The founder execution guard and doctor name the boundary module when the lane user cannot read it, with guidance to use a readable Foreman install. A readability check runs as the lane user only after an exit-1 boundary failure with empty stdout.

## Why

Node cannot load the boundary module from a source checkout in a private founder home. The generic probe failure previously sent the founder to a doctor check that gave no explanation.
