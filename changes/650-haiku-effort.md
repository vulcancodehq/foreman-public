# fix(refiner): accept explicit effort with haiku

## What changed

Haiku refinement drafters accept low, medium, high, xhigh and max effort in coordinator.json. Context resolves the preference and doctor reports it as valid. Invalid efforts retain the existing repair guidance.

## Why

The Haiku-specific refusal prevented the founder from choosing an explicit refinement effort.
